//! One reviewed update of a browsed base-table cell. The original key and
//! value are compared by the server in the write, never in a prior SELECT.
use super::catalog::{bracket, cell, check_names, literal};
use super::{gate, Limits, RemoteSession, Request, Review, Rows};
use crate::safety::policy::{assert_permitted, AuditDisposition, SafetyRefusal, WriteIntent};
use crate::{quote_double, DatabaseEngine};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

const STALE: &str = "The table or session changed. Reload the table and review the edit again";
const CONFLICT: &str = "The original row or value changed. No update was applied. Reload the table";
const UNCERTAIN: &str = "Could not confirm the update. Check the stored value before retrying";
const UNSUPPORTED: &str = "This column type cannot be edited losslessly. Use the query editor";
const INVALID: &str = "The value does not match the column type";
const CATALOG: Limits = Limits {
    max_rows: 4096,
    max_bytes: 2 * 1024 * 1024,
};
const MAX_VALUE: usize = 64 * 1024;
const MAX_SQL: usize = 1024 * 1024;

pub struct CellChange {
    pub database: String,
    pub table: String,
    pub columns: Vec<String>,
    pub row: Vec<Option<String>>,
    pub index: usize,
    pub value: Option<String>,
    pub epoch: Uuid,
}

/// The visible SQL cannot be replaced without invalidating the private
/// review. Consuming a review also advances the socket's generation.
pub struct CellReview {
    pub sql: String,
    token: Review,
    database: String,
    table: String,
    shape: Shape,
}

#[derive(PartialEq, Eq)]
struct Column {
    ty: String,
    // (partition or clustering, ordinal). SQL Server has a single key.
    key: Option<(u8, i32)>,
    writable: bool,
    nullable: bool,
    length: i32,
    exact_numeric: Option<(u8, u8)>,
}

#[derive(PartialEq, Eq)]
struct Shape {
    identity: String,
    columns: BTreeMap<String, Column>,
}

fn sql_metadata(schema: &str, table: &str) -> String {
    let object = literal(&format!("{}.{}", bracket(schema), bracket(table)));
    // A caller-owned transaction could roll back after OUTPUT. Do not silently
    // join it, or start a new transaction in IMPLICIT_TRANSACTIONS mode.
    format!(
        r#"IF @@TRANCOUNT <> 0 OR (@@OPTIONS & 2) <> 0
    THROW 50001, 'Finish the transaction and turn off implicit transactions before editing cells', 1;
SELECT c.name, t.name, ic.key_ordinal, c.is_identity, c.is_nullable, c.max_length,
       CONCAT(DB_ID(), ':', o.object_id, ':', CONVERT(varchar(33), o.modify_date, 126)),
       CASE WHEN t.is_user_defined=0 AND c.is_computed=0 AND c.generated_always_type=0
                 AND c.is_masked=0 AND c.encryption_type IS NULL AND c.is_hidden=0
            THEN 1 ELSE 0 END, c.precision, c.scale
FROM sys.tables AS o
JOIN sys.columns AS c ON o.object_id=c.object_id
JOIN sys.types AS t ON c.user_type_id=t.user_type_id
JOIN sys.indexes AS i ON i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0
LEFT JOIN sys.index_columns AS ic ON ic.object_id=i.object_id AND ic.index_id=i.index_id
    AND ic.column_id=c.column_id AND ic.key_ordinal>0
WHERE o.object_id=OBJECT_ID(N{object}, N'U') AND o.is_ms_shipped=0
ORDER BY c.column_id"#
    )
}

fn sql_shape(result: Rows) -> Result<Shape, String> {
    if result.truncated || !result.additional.is_empty() {
        return Err(STALE.into());
    }
    let first = result
        .rows
        .first()
        .ok_or("Editing requires a base table with an enabled primary key")?;
    let identity = cell(first, 6)?.to_owned();
    let mut columns = BTreeMap::new();
    for row in &result.rows {
        let key = row
            .get(2)
            .ok_or(STALE)?
            .as_deref()
            .map(|s| s.parse::<i32>().map(|i| (0, i)))
            .transpose()
            .map_err(|_| STALE)?;
        let usable = cell(row, 7)? == "1";
        if key.is_some() && !usable {
            return Err(
                "The primary key contains a hidden, computed, masked or unsupported column".into(),
            );
        }
        let column = Column {
            key,
            ty: cell(row, 1)?.to_owned(),
            writable: usable && key.is_none() && cell(row, 3)? == "0",
            nullable: cell(row, 4)? == "1",
            length: cell(row, 5)?.parse().map_err(|_| STALE)?,
            exact_numeric: Some((
                cell(row, 8)?.parse().map_err(|_| STALE)?,
                cell(row, 9)?.parse().map_err(|_| STALE)?,
            )),
        };
        if cell(row, 6)? != identity || columns.insert(cell(row, 0)?.to_owned(), column).is_some() {
            return Err(STALE.into());
        }
    }
    Ok(Shape { identity, columns })
}

fn cql_shape(table: Rows, result: Rows) -> Result<Shape, String> {
    if table.truncated || table.rows.len() != 1 || result.truncated || result.rows.is_empty() {
        return Err("Editing requires a Cassandra base table with complete key metadata".into());
    }
    let identity = cell(&table.rows[0], 0)?.to_owned();
    let mut columns = BTreeMap::new();
    for row in &result.rows {
        let kind = cell(row, 2)?;
        let position = cell(row, 3)?.parse::<i32>().map_err(|_| STALE)?;
        let key = match kind {
            "partition_key" => Some((0, position)),
            "clustering" => Some((1, position)),
            "regular" | "static" => None,
            _ => return Err(STALE.into()),
        };
        let column = Column {
            ty: cell(row, 1)?.to_owned(),
            key,
            writable: kind == "regular",
            nullable: true,
            length: -1,
            exact_numeric: None,
        };
        if columns.insert(cell(row, 0)?.to_owned(), column).is_some() {
            return Err(STALE.into());
        }
    }
    Ok(Shape { identity, columns })
}

impl RemoteSession {
    /// A snapshot must be taken on an idle socket. A query can change the
    /// current database, principal, transaction state or visible data.
    pub fn data_epoch(&self) -> Option<Uuid> {
        let slot = self.0.socket.try_lock().ok()?;
        if self.is_closed() {
            return None;
        }
        Some(slot.as_ref()?.generation)
    }

    async fn edit_shape(&self, schema: &str, table: &str, id: &str) -> Result<Shape, String> {
        check_names(schema, table)?;
        match self.engine() {
            DatabaseEngine::SqlServer => sql_shape(
                self.metadata(&sql_metadata(schema, table), CATALOG, id)
                    .await?,
            ),
            DatabaseEngine::Cassandra => {
                if schema == "system" || schema.starts_with("system_") {
                    return Err("System keyspaces are not editable".into());
                }
                let filter = format!(
                    "keyspace_name = {} AND table_name = {}",
                    literal(schema),
                    literal(table)
                );
                let table = self
                    .metadata(
                        &format!("SELECT id FROM system_schema.tables WHERE {filter}"),
                        CATALOG,
                        id,
                    )
                    .await?;
                let columns = self.metadata(&format!(r#"SELECT column_name, "type", kind, "position" FROM system_schema.columns WHERE {filter}"#), CATALOG, id).await?;
                cql_shape(table, columns)
            }
            _ => Err(UNSUPPORTED.into()),
        }
    }

    pub async fn review_cell(&self, change: CellChange) -> Result<CellReview, String> {
        if let Err(SafetyRefusal::Blocked { reason, .. }) =
            assert_permitted(&self.0.policy, &WriteIntent::RowMutation, false)
        {
            return Err(reason.into());
        }
        if self.data_epoch() != Some(change.epoch) {
            return Err(STALE.into());
        }
        let shape = self
            .edit_shape(&change.database, &change.table, &Uuid::new_v4().to_string())
            .await?;
        let sql = statement(self.engine(), &shape, &change)?;
        let generation = self
            .data_epoch()
            .filter(|epoch| *epoch == change.epoch)
            .ok_or(STALE)?;
        Ok(CellReview {
            token: Review::new(generation, &sql),
            sql,
            shape,
            database: change.database,
            table: change.table,
        })
    }

    pub async fn apply_cell(&self, review: CellReview, id: &str) -> Result<(), String> {
        let intent = WriteIntent::RowMutation;
        let authorization = assert_permitted(&self.0.policy, &intent, true)
            .map_err(|_| "This connection does not allow cell updates")?;
        let epoch = self.data_epoch().ok_or(STALE)?;
        if review.sql.len() > MAX_SQL
            || review.token != Review::new(epoch, &review.sql)
            || self.edit_shape(&review.database, &review.table, id).await? != review.shape
        {
            return Err(STALE.into());
        }
        // Request::User rechecks both the exact SQL and the generation under
        // the execution lock, covering intervening commands in another tab.
        let result = self
            .run(
                &review.sql,
                Limits {
                    max_rows: 2,
                    max_bytes: 512 * 1024,
                },
                id,
                Request::User(Some(review.token)),
            )
            .await
            .map_err(|error| {
                if self.engine() == DatabaseEngine::Cassandra {
                    // An LWT may have been applied even if it timed out. A
                    // fresh connection must discard all older paging state.
                    self.0.invalidate();
                    format!("{error}. {UNCERTAIN}")
                } else {
                    error
                }
            })?;
        match applied(self.engine(), &result) {
            Some(true) => {}
            Some(false) => return Err(CONFLICT.into()),
            None => {
                self.0.invalidate();
                return Err(UNCERTAIN.into());
            }
        }
        if authorization.audit_disposition() == AuditDisposition::RequiredAfterSuccess {
            let operation = if self.engine() == DatabaseEngine::SqlServer {
                "sql_server_cell_edit"
            } else {
                "cassandra_cell_edit"
            };
            gate::record_override(&self.0.pool, &self.0.id, operation, &intent).await;
        }
        Ok(())
    }
}

fn applied(engine: DatabaseEngine, result: &Rows) -> Option<bool> {
    if result.truncated || !result.additional.is_empty() {
        return None;
    }
    let label = result.columns.first()?.0.as_str();
    match engine {
        DatabaseEngine::SqlServer if label == "dbunk_applied" && result.columns.len() == 1 => {
            match result.rows.as_slice() {
                [] => Some(false),
                [row] if cell(row, 0).ok() == Some("1") => Some(true),
                _ => None,
            }
        }
        DatabaseEngine::Cassandra if label == "[applied]" && result.rows.len() == 1 => {
            cell(&result.rows[0], 0).ok()?.parse().ok()
        }
        _ => None,
    }
}

impl Column {
    fn encode(&self, tds: bool, value: &str, new: bool) -> Result<String, String> {
        if value.len() > MAX_VALUE || value.contains('\0') {
            return Err("A grid value or primary key exceeds 64 KiB or contains NUL".into());
        }
        let invalid = || INVALID.to_owned();
        let check_length = |bytes: usize| {
            if self.length >= 0 && bytes > self.length as usize {
                Err("Value exceeds the column length".to_owned())
            } else {
                Ok(())
            }
        };
        let ty = self.ty.as_str();
        match (tds, ty) {
            (true, "nvarchar" | "nchar" | "varchar" | "char") => {
                if matches!(ty, "varchar" | "char") {
                    // A non-Unicode code page can silently replace a character
                    // with '?'. Never infer the server's code page from the UI.
                    if new && !value.is_ascii() {
                        return Err(
                            "Use the query editor for non-ASCII writes to a non-Unicode column"
                                .into(),
                        );
                    }
                    if new {
                        check_length(value.len())?;
                    }
                } else {
                    check_length(value.encode_utf16().count() * 2)?;
                }
                Ok(format!("N{}", literal(value)))
            }
            (false, "text" | "varchar" | "ascii") => {
                if ty == "ascii" && !value.is_ascii() {
                    return Err(invalid());
                }
                Ok(literal(value))
            }
            (true, "bit") => match value {
                "0" | "false" => Ok("0".into()),
                "1" | "true" => Ok("1".into()),
                _ => Err(invalid()),
            },
            (false, "boolean") => value
                .parse::<bool>()
                .map(|v| v.to_string())
                .map_err(|_| invalid()),
            (_, "tinyint" | "smallint" | "int" | "bigint") => {
                let n = value.parse::<i64>().map_err(|_| invalid())?;
                let fits = match ty {
                    "tinyint" if tds => u8::try_from(n).is_ok(),
                    "tinyint" => i8::try_from(n).is_ok(),
                    "smallint" => i16::try_from(n).is_ok(),
                    "int" => i32::try_from(n).is_ok(),
                    _ => true,
                };
                if !fits {
                    return Err(invalid());
                }
                Ok(n.to_string())
            }
            (true, "numeric" | "decimal") => {
                let (precision, scale) = self.exact_numeric.ok_or(STALE)?;
                if !(1..=38).contains(&precision) || scale > precision {
                    return Err(STALE.into());
                }
                let unsigned = value.strip_prefix('-').unwrap_or(value);
                let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
                if whole.is_empty()
                    || !whole
                        .bytes()
                        .chain(fraction.bytes())
                        .all(|b| b.is_ascii_digit())
                    || whole.trim_start_matches('0').len() > usize::from(precision - scale)
                    || fraction.len() > usize::from(scale)
                {
                    return Err(invalid());
                }
                // Canonicalization also makes no-op detection independent of
                // zero padding. Never round to fit the declared scale.
                let whole = whole.trim_start_matches('0');
                let fraction = fraction.trim_end_matches('0');
                let sign = if value.starts_with('-') && !(whole.is_empty() && fraction.is_empty()) {
                    "-"
                } else {
                    ""
                };
                let point = if fraction.is_empty() { "" } else { "." };
                let whole = if whole.is_empty() { "0" } else { whole };
                Ok(format!(
                    "CONVERT(decimal({precision},{scale}), '{sign}{whole}{point}{fraction}')"
                ))
            }
            (false, "varint") if value.len() <= 4096 => value
                .parse::<num_bigint::BigInt>()
                .map(|n| n.to_string())
                .map_err(|_| invalid()),
            (true, "uniqueidentifier") | (false, "uuid" | "timeuuid") => {
                let uuid = Uuid::parse_str(value).map_err(|_| invalid())?;
                if ty == "timeuuid" && uuid.get_version_num() != 1 {
                    return Err(invalid());
                }
                if tds {
                    Ok(literal(&uuid.to_string()))
                } else {
                    Ok(uuid.to_string())
                }
            }
            (false, "inet") => value
                .parse::<std::net::IpAddr>()
                .map(|ip| literal(&ip.to_string()))
                .map_err(|_| invalid()),
            (_, "date") => {
                let date = value.parse::<chrono::NaiveDate>().map_err(|_| invalid())?;
                if tds {
                    Ok(format!("CONVERT(date, '{}', 112)", date.format("%Y%m%d")))
                } else {
                    Ok(literal(&date.to_string()))
                }
            }
            (false, "timestamp") => {
                if let Ok(ms) = value.parse::<i64>() {
                    return Ok(ms.to_string());
                }
                let date = chrono::DateTime::parse_from_rfc3339(value).map_err(|_| invalid())?;
                if !date.timestamp_subsec_nanos().is_multiple_of(1_000_000) {
                    return Err(invalid());
                }
                Ok(date.timestamp_millis().to_string())
            }
            (true, "varbinary") | (false, "blob") => {
                let hex = value.strip_prefix("0x").ok_or(INVALID)?;
                if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid());
                }
                check_length(hex.len() / 2)?;
                Ok(value.to_ascii_lowercase())
            }
            _ => Err(UNSUPPORTED.into()),
        }
    }

    fn compare(&self, tds: bool, name: &str, old: &str) -> Result<String, String> {
        let value = self.encode(tds, old, false)?;
        if tds && matches!(self.ty.as_str(), "nvarchar" | "nchar" | "varchar" | "char") {
            // SQL collations may ignore case, accents or trailing spaces.
            // Compare both length and UTF-16 bytes, including for key columns.
            let bytes = old.encode_utf16().count() * 2;
            return Ok(format!("DATALENGTH(CONVERT(nvarchar(max), {name})) = {bytes} AND CONVERT(varbinary(max), CONVERT(nvarchar(max), {name})) = CONVERT(varbinary(max), {value})"));
        }
        if tds && self.ty == "varbinary" {
            return Ok(format!(
                "DATALENGTH({name}) = {} AND {name} = {value}",
                (value.len() - 2) / 2
            ));
        }
        Ok(format!("{name} = {value}"))
    }
}

fn statement(engine: DatabaseEngine, shape: &Shape, change: &CellChange) -> Result<String, String> {
    let tds = engine == DatabaseEngine::SqlServer;
    if change.columns.len() != change.row.len() || change.columns.len() > CATALOG.max_rows {
        return Err(STALE.into());
    }
    let quote = |s: &str| if tds { bracket(s) } else { quote_double(s) };
    let mut row = HashMap::new();
    for (name, cell) in change.columns.iter().zip(&change.row) {
        if !shape.columns.contains_key(name) || row.insert(name, cell.as_deref()).is_some() {
            return Err(STALE.into());
        }
    }
    let name = change.columns.get(change.index).ok_or(STALE)?;
    let target = shape.columns.get(name).ok_or(STALE)?;
    if !target.writable || target.key.is_some() {
        return Err(
            "Primary keys, generated, identity, masked and static columns cannot be edited".into(),
        );
    }
    let old = row[name];
    if old == change.value.as_deref() {
        return Err("The cell value has not changed".into());
    }
    let new = match change.value.as_deref() {
        Some(value) => target.encode(tds, value, true)?,
        None if target.nullable => "NULL".into(),
        None => return Err("This column does not accept NULL".into()),
    };
    if let Some(old) = old {
        if target.encode(tds, old, false)? == new {
            return Err("The cell value has not changed".into());
        }
    }
    let name = quote(name);
    let guard = match old {
        Some(value) => target.compare(tds, &name, value)?,
        None if tds => format!("{name} IS NULL"),
        // IF col = null also matches a deleted row and can re-create it.
        None => {
            return Err("Cannot safely edit a missing Cassandra value. Use the query editor".into())
        }
    };
    let mut key = BTreeMap::new();
    for (column, spec) in &shape.columns {
        if let Some(position) = spec.key {
            if key.len() >= 128 || key.insert(position, (column, spec)).is_some() {
                return Err(STALE.into());
            }
        }
    }
    if !key.keys().any(|(kind, _)| *kind == 0) {
        return Err("No primary key is available".into());
    }
    let mut expected = [i32::from(tds), 0];
    let mut predicates = Vec::new();
    let mut bytes = 0;
    for ((kind, position), (column, spec)) in key {
        let next = expected.get_mut(usize::from(kind)).ok_or(STALE)?;
        if *next != position {
            return Err(STALE.into());
        }
        *next += 1;
        let value = row
            .get(column)
            .copied()
            .flatten()
            .ok_or("Every primary-key column must be loaded and non-NULL")?;
        bytes += value.len();
        if bytes > MAX_SQL / 4 {
            return Err("The primary key is too large to review".into());
        }
        predicates.push(spec.compare(tds, &quote(column), value)?);
    }
    let object = format!("{}.{}", quote(&change.database), quote(&change.table));
    let keys = predicates.join(" AND ");
    let sql = if tds {
        let identity = literal(&shape.identity);
        let object_name = literal(&object);
        format!("UPDATE TOP (1) {object} SET {name} = {new}\nOUTPUT 1 AS [dbunk_applied]\nWHERE {keys} AND {guard}\nAND EXISTS (SELECT 1 FROM sys.tables AS t WHERE t.object_id = OBJECT_ID(N{object_name}, N'U') AND CONCAT(DB_ID(), ':', t.object_id, ':', CONVERT(varchar(33), t.modify_date, 126)) = N{identity});")
    } else {
        format!("UPDATE {object} SET {name} = {new}\nWHERE {keys}\nIF {guard};")
    };
    if sql.len() > MAX_SQL {
        return Err("The cell update exceeds 1 MiB".into());
    }
    if tds && super::sql_server::batches::split(&sql)?.as_slice() != [sql.as_str()] {
        return Err("The edit contains an ambiguous SQL Server batch boundary".into());
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseEngine::{Cassandra, SqlServer};

    fn rows(data: &[&[&str]]) -> Rows {
        Rows {
            rows: data
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| (!value.is_empty()).then(|| (*value).to_string()))
                        .collect()
                })
                .collect(),
            ..Rows::default()
        }
    }

    fn change() -> CellChange {
        CellChange {
            epoch: Uuid::new_v4(),
            database: "d]b".into(),
            table: "t\"able".into(),
            columns: vec!["name".into(), "id".into(), "tenant".into()],
            row: vec![
                Some("O'Brien ".into()),
                Some("42".into()),
                Some("west".into()),
            ],
            index: 0,
            value: Some("a'; DROP TABLE t; --".into()),
        }
    }

    fn sql_columns() -> Shape {
        sql_shape(rows(&[
            &["id", "bigint", "2", "1", "0", "8", "1:2:3", "1", "19", "0"],
            &[
                "name", "nvarchar", "", "0", "1", "80", "1:2:3", "1", "0", "0",
            ],
            &[
                "tenant", "varchar", "1", "0", "0", "16", "1:2:3", "1", "0", "0",
            ],
        ]))
        .unwrap()
    }

    #[test]
    fn tds_compares_exact_text_and_rejects_missing_or_malformed_keys() {
        let shape = sql_columns();
        let mut edit = change();
        let sql = statement(SqlServer, &shape, &edit).unwrap();
        assert!(sql
            .starts_with("UPDATE TOP (1) [d]]b].[t\"able] SET [name] = N'a''; DROP TABLE t; --'"));
        assert!(sql.contains("OUTPUT 1 AS [dbunk_applied]"));
        assert!(sql.contains("DATALENGTH(CONVERT(nvarchar(max), [name])) = 16"));
        assert!(sql.contains("CONVERT(varbinary(max), N'O''Brien ')"));
        assert!(sql.contains("[id] = 42"));
        edit.row[0] = None;
        assert!(statement(SqlServer, &shape, &edit)
            .unwrap()
            .contains("[name] IS NULL"));
        edit.row[1] = Some("0 OR 1=1".into());
        assert!(statement(SqlServer, &shape, &edit).is_err());
        edit.columns.remove(1);
        edit.row.remove(1);
        assert!(statement(SqlServer, &shape, &edit).is_err());
    }

    #[test]
    fn numeric_scale_does_not_round_and_forbidden_columns_cannot_be_written() {
        let mut shape = sql_columns();
        let mut edit = change();
        let name = shape.columns.get_mut("name").unwrap();
        name.ty = "decimal".into();
        name.exact_numeric = Some((5, 2));
        edit.row[0] = Some("-0.25".into());
        edit.value = Some("999.99".into());
        assert!(statement(SqlServer, &shape, &edit)
            .unwrap()
            .contains("decimal(5,2), '999.99'"));
        for value in ["1000.00", "0.259", "-00.25", "1'); DELETE FROM t; --"] {
            edit.value = Some(value.into());
            assert!(statement(SqlServer, &shape, &edit).is_err());
        }
        edit.index = 1;
        assert!(statement(SqlServer, &shape, &edit).is_err());
        edit.index = 0;
        edit.value = Some("1.00".into());
        shape.columns.get_mut("name").unwrap().writable = false;
        assert!(statement(SqlServer, &shape, &edit).is_err());
    }

    #[test]
    fn cql_requires_partition_clustering_and_an_existing_regular_value() {
        let shape = cql_shape(
            rows(&[&["table-id"]]),
            rows(&[
                &["id", "int", "clustering", "0"],
                &["tenant", "text", "partition_key", "0"],
                &["name", "text", "regular", "-1"],
            ]),
        )
        .unwrap();
        let mut edit = change();
        let sql = statement(Cassandra, &shape, &edit).unwrap();
        assert_eq!(sql, "UPDATE \"d]b\".\"t\"\"able\" SET \"name\" = 'a''; DROP TABLE t; --'\nWHERE \"tenant\" = 'west' AND \"id\" = 42\nIF \"name\" = 'O''Brien ';");
        for index in 0..3 {
            let prior = edit.row[index].take();
            assert!(statement(Cassandra, &shape, &edit).is_err());
            edit.row[index] = prior;
        }
    }

    #[test]
    fn only_unambiguous_server_acknowledgements_count_as_updates() {
        let mut sql = Rows::new(vec![("dbunk_applied".into(), "int".into())]);
        assert_eq!(applied(SqlServer, &sql), Some(false));
        sql.rows.push(vec![Some("1".into())]);
        assert_eq!(applied(SqlServer, &sql), Some(true));
        sql.rows.push(vec![Some("1".into())]);
        assert_eq!(applied(SqlServer, &sql), None);
        let mut cql = Rows::new(vec![("[applied]".into(), "boolean".into())]);
        cql.rows
            .push(vec![Some("false".into()), Some("stale".into())]);
        assert_eq!(applied(Cassandra, &cql), Some(false));
        cql.rows[0] = vec![Some("true".into())];
        assert_eq!(applied(Cassandra, &cql), Some(true));
        cql.truncated = true;
        assert_eq!(applied(Cassandra, &cql), None);
    }
}
