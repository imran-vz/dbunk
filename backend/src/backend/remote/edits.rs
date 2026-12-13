//! Reviewed base-table edits. The driver compares keys and original values
//! in each write, and reports the verified prefix if any row fails.
mod batch;
mod collection;
mod plan;
pub(super) mod temporal;
use super::catalog::{bracket, cell, check_names, literal};
use super::{gate, Limits, RemoteSession, Request, Review, Rows};
use crate::safety::policy::{assert_permitted, AuditDisposition, SafetyRefusal, WriteIntent};
use crate::{quote_double, DatabaseEngine};
pub use batch::{RowsAction, RowsChange, RowsOutcome, RowsReview};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

const STALE: &str = "The table or session changed. Reload the table and review the edit again";
const CONFLICT: &str = "The row already exists or the original data changed. Reload the table";
const UNCERTAIN: &str = "Could not confirm the write. Check the stored data before retrying";
const UNSUPPORTED: &str = "This column type cannot be edited losslessly. Use the query editor";
const INVALID: &str = "The value does not match the column type";
const CATALOG: Limits = Limits {
    max_rows: 4096,
    max_bytes: 2 * 1024 * 1024,
};
const MAX_VALUE: usize = 64 * 1024;
const MAX_SQL: usize = 1024 * 1024;

#[derive(Clone)]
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
    plan: batch::Reviewed,
}

#[derive(PartialEq, Eq)]
struct Column {
    ty: String,
    // Expanded field order and types participate in the apply-time schema
    // check even when ALTER TYPE leaves system_schema.columns unchanged.
    user_type: Option<Box<collection::Type>>,
    // (partition or clustering, ordinal). SQL Server has a single key.
    key: Option<(u8, i32)>,
    writable: bool,
    insertable: bool,
    optional_insert: bool,
    row_version: bool,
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
            THEN 1 ELSE 0 END, c.precision, c.scale,
       CASE WHEN c.is_identity=1 OR c.is_computed=1 OR c.generated_always_type<>0
                 OR c.is_nullable=1 OR c.default_object_id<>0 OR c.system_type_id=189
            THEN 1 ELSE 0 END, COUNT(*) OVER ()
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
        // SET ROWCOUNT can truncate metadata without a driver truncation
        // signal. Never treat an incomplete composite key as a full key.
        if cell(row, 11)?.parse::<usize>().ok() != Some(result.rows.len()) {
            return Err(STALE.into());
        }
        let row_version =
            cell(row, 7)? == "1" && matches!(cell(row, 1)?, "timestamp" | "rowversion");
        let usable = cell(row, 7)? == "1" && !row_version;
        if key.is_some() && !usable {
            return Err(
                "The primary key contains a hidden, computed, masked or unsupported column".into(),
            );
        }
        let column = Column {
            key,
            ty: cell(row, 1)?.to_owned(),
            user_type: None,
            writable: usable && key.is_none() && cell(row, 3)? == "0",
            insertable: usable && cell(row, 3)? == "0",
            optional_insert: cell(row, 10)? == "1",
            row_version,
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
        let ty = cell(row, 1)?;
        if ty == "counter" {
            return Err("Cassandra counter tables do not support conditional writes".into());
        }
        let column = Column {
            ty: ty.to_owned(),
            user_type: None,
            key,
            writable: kind == "regular",
            insertable: kind != "static",
            optional_insert: key.is_none(),
            row_version: false,
            nullable: key.is_none(),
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
                let mut shape = cql_shape(table, columns)?;
                if shape
                    .columns
                    .values()
                    .any(|col| collection::needs_schema(&col.ty))
                {
                    let types = self.metadata(
                        &format!("SELECT type_name, field_names, field_types FROM system_schema.types WHERE keyspace_name = {}", literal(schema)),
                        CATALOG,
                        id,
                    ).await?;
                    collection::bind(&mut shape, &types)?;
                }
                Ok(shape)
            }
            _ => Err(UNSUPPORTED.into()),
        }
    }

    pub async fn review_cell(&self, change: CellChange) -> Result<CellReview, String> {
        let RowsReview { sql, plan, .. } = self.review_rows(change.into()).await?;
        Ok(CellReview { sql, plan })
    }

    pub async fn apply_cell(&self, review: CellReview, id: &str) -> Result<(), String> {
        let result = self
            .apply_rows(
                RowsReview {
                    sql: review.sql,
                    count: 1,
                    plan: review.plan,
                },
                id,
            )
            .await?;
        match result.error {
            Some(message) => Err(message),
            None => Ok(()),
        }
    }
}

fn applied(engine: DatabaseEngine, result: &Rows) -> Option<bool> {
    // A failed conditional batch can return a current row for every
    // conflict. The first explicit false is definitive even at the row cap.
    if engine == DatabaseEngine::Cassandra
        && result.additional.is_empty()
        && result.columns.first()?.0 == "[applied]"
        && cell(result.rows.first()?, 0).ok()? == "false"
    {
        return Some(false);
    }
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
        if !tds && (self.ty.contains('<') || self.user_type.is_some()) {
            return collection::encode(self, value, new);
        }
        if !tds && self.key.is_some() && matches!(self.ty.as_str(), "counter" | "duration") {
            return Err(UNSUPPORTED.into());
        }
        self.scalar(tds, &self.ty, value, new)
    }

    fn scalar(&self, tds: bool, ty: &str, value: &str, new: bool) -> Result<String, String> {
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
            (false, "decimal" | "varint" | "float" | "double" | "duration") => {
                collection::number(ty, value)
            }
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
            (false, "inet") => {
                let ip = value.parse::<std::net::IpAddr>().map_err(|_| invalid())?;
                // InetAddress.getByName collapses a mapped IPv6 address to
                // four bytes, which can select a different partition.
                if matches!(ip, std::net::IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some()) {
                    return Err(UNSUPPORTED.into());
                }
                Ok(literal(&ip.to_string()))
            }
            (
                true,
                "date" | "time" | "datetime" | "smalldatetime" | "datetime2" | "datetimeoffset",
            ) => temporal::sql(ty, value, self.exact_numeric.ok_or(STALE)?.1),
            (false, "date" | "time" | "timestamp") => temporal::cql(ty, value),
            (true, "varbinary" | "binary") | (false, "blob") => {
                let hex = value.strip_prefix("0x").ok_or(INVALID)?;
                if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid());
                }
                check_length(hex.len() / 2)?;
                if ty == "binary" && hex.len() / 2 != self.length as usize {
                    return Err("Fixed binary values must match the column length".into());
                }
                Ok(value.to_ascii_lowercase())
            }
            _ => Err(UNSUPPORTED.into()),
        }
    }

    fn compare(&self, tds: bool, name: &str, old: &str) -> Result<String, String> {
        if self.row_version {
            let hex = old.strip_prefix("0x").ok_or(INVALID)?;
            if hex.len() != 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(INVALID.into());
            }
            return Ok(format!("{name} = {old}"));
        }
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
        if tds && self.ty == "datetimeoffset" {
            return Ok(format!(
                "{name} = {value} AND DATEPART(tzoffset, {name}) = DATEPART(tzoffset, {value})"
            ));
        }
        Ok(format!("{name} = {value}"))
    }
}

#[cfg(test)]
mod tests;
