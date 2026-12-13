//! Validate the complete projection and every row before sending any write.
//! Track source spans as statements are generated. User values may contain
//! semicolons, quotes, comments and newlines, so never split the review text.
use super::batch::Statement;
use super::*;
use std::collections::HashSet;

use crate::backend::grid_changes::{IMPORT_CELLS, IMPORT_ROWS, IMPORT_SQL_BYTES};
const TOO_LARGE: &str = "The review exceeds 1 MiB. Select fewer rows or columns";
const KEY_REQUIRED: &str = "Every primary-key column must be loaded and non-NULL";
const LOCKED: &str =
    "Primary keys, generated, identity, masked and static columns cannot be changed";

pub(super) fn validate_bounds(change: &RowsChange) -> Result<(), String> {
    let max_rows = if matches!(change.action, RowsAction::Insert) {
        IMPORT_ROWS
    } else {
        1000
    };
    if change.rows.is_empty() || change.rows.len() > max_rows {
        return Err(format!("Review between 1 and {max_rows} rows at a time"));
    }
    if matches!(
        change.action,
        RowsAction::Insert | RowsAction::UpdateEach { .. }
    ) && change.rows.len().saturating_mul(change.columns.len()) > IMPORT_CELLS
    {
        return Err("Review up to 100,000 cells at once".into());
    }
    if change.columns.is_empty()
        || change.columns.len() > CATALOG.max_rows
        || change
            .rows
            .iter()
            .any(|row| row.len() != change.columns.len())
    {
        return Err("Each row must match the named columns".into());
    }
    if matches!(&change.action, RowsAction::UpdateEach { rows } if rows.len() != change.rows.len())
    {
        return Err("Match one set of replacements to each selected row".into());
    }
    for values in change.action.updates() {
        if values.is_empty() || values.len() > change.columns.len() {
            return Err("Choose at least one column to update".into());
        }
        let mut targets = HashSet::new();
        for (i, value) in values {
            if *i >= change.columns.len() || !targets.insert(*i) {
                return Err("Update each column at most once".into());
            }
            if value
                .as_ref()
                .is_some_and(|v| v.len() > MAX_VALUE || v.contains('\0'))
            {
                return Err("A grid value exceeds 64 KiB or contains NUL".into());
            }
        }
    }
    Ok(())
}

struct Projection<'a> {
    tds: bool,
    object: String,
    identity: String,
    columns: Vec<(String, &'a Column)>,
    // SQL Server may generate one part of an inserted key. In that case
    // the database allocates the identity and enforces the PK constraint.
    key: Option<Vec<usize>>,
}

impl<'a> Projection<'a> {
    fn new(engine: DatabaseEngine, shape: &'a Shape, change: &RowsChange) -> Result<Self, String> {
        let tds = engine == DatabaseEngine::SqlServer;
        let quote = |s: &str| if tds { bracket(s) } else { quote_double(s) };
        let object = format!("{}.{}", quote(&change.database), quote(&change.table));
        let identity = if tds {
            let id = literal(&shape.identity);
            let name = literal(&object);
            format!("EXISTS (SELECT 1 FROM sys.tables AS t WHERE t.object_id = OBJECT_ID(N{name}, N'U') AND CONCAT(DB_ID(), ':', t.object_id, ':', CONVERT(varchar(33), t.modify_date, 126)) = N{id})")
        } else {
            String::new()
        };
        let mut columns = Vec::with_capacity(change.columns.len());
        let mut indices = HashMap::new();
        let insert = matches!(change.action, RowsAction::Insert);
        for (i, name) in change.columns.iter().enumerate() {
            let spec = shape
                .columns
                .get(name)
                .ok_or("Unknown column. Reload the table and check the names")?;
            if indices.insert(name.as_str(), i).is_some() {
                return Err("Repeated column name".into());
            }
            if insert && !spec.insertable {
                return Err(
                    "Omit identity, generated, masked and static columns from inserts".into(),
                );
            }
            columns.push((quote(name), spec));
        }
        for values in change.action.updates() {
            for (i, _) in values {
                let (_, spec) = columns.get(*i).ok_or(STALE)?;
                if !spec.writable || spec.key.is_some() {
                    return Err(LOCKED.into());
                }
            }
        }
        if matches!(change.action, RowsAction::Delete) && columns.len() != shape.columns.len() {
            return Err("Delete requires the complete original row".into());
        }
        let mut key = BTreeMap::new();
        let mut generated = false;
        for (name, spec) in &shape.columns {
            let index = indices.get(name.as_str()).copied();
            if let Some(position) = spec.key {
                if index.is_none() {
                    if !insert || !tds || spec.insertable || !spec.optional_insert {
                        return Err(KEY_REQUIRED.into());
                    }
                    generated = true;
                }
                if key.len() == 128 || key.insert(position, index).is_some() {
                    return Err(STALE.into());
                }
            } else if insert && index.is_none() && !spec.optional_insert {
                return Err(format!("Missing required column {name}"));
            }
        }
        if !key.keys().any(|(kind, _)| *kind == 0) {
            return Err("No primary key is available".into());
        }
        let mut expected = [i32::from(tds), 0];
        for &(kind, position) in key.keys() {
            let next = expected.get_mut(usize::from(kind)).ok_or(STALE)?;
            if *next != position {
                return Err(STALE.into());
            }
            *next += 1;
        }
        let key = (!generated).then(|| key.into_values().flatten().collect());
        Ok(Self {
            tds,
            object,
            identity,
            columns,
            key,
        })
    }

    fn keys(&self, row: &[Option<String>], insert: bool) -> Result<(String, Vec<String>), String> {
        let Some(key) = &self.key else {
            return Ok((String::new(), Vec::new()));
        };
        let mut predicates = Vec::new();
        let mut identity = Vec::with_capacity(key.len());
        let mut bytes = 0;
        for &i in key {
            let (name, spec) = &self.columns[i];
            let value = row[i].as_deref().ok_or(KEY_REQUIRED)?;
            bytes += value.len();
            if bytes > MAX_SQL / 4 {
                return Err("The primary key is too large to review".into());
            }
            if self.tds {
                let predicate = if insert {
                    format!("{name} = {}", spec.encode(true, value, true)?)
                } else {
                    spec.compare(true, name, value)?
                };
                identity.push(predicate.clone());
                predicates.push(predicate);
            } else {
                // Cassandra hashes the actual partition-key bytes but
                // locates clustering rows with the typed comparator. Keep
                // components separate and never put an identity in CQL.
                let literal = spec.encode(false, value, insert)?;
                identity.push(if matches!(spec.key, Some((1, _))) {
                    collection::clustering_identity(spec, value, insert, &literal)?
                } else {
                    literal.clone()
                });
                predicates.push(format!("{name} = {literal}"));
            }
        }
        Ok((predicates.join(" AND "), identity))
    }

    fn insert(&self, row: &[Option<String>], keys: &str) -> Result<String, String> {
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut size = 0;
        for ((name, spec), cell) in self.columns.iter().zip(row) {
            let value = new_value(spec, self.tds, cell.as_deref())?;
            size += name.len() + value.len();
            if size > MAX_SQL {
                return Err(TOO_LARGE.into());
            }
            names.push(name.as_str());
            values.push(value);
        }
        let object = &self.object;
        let names = names.join(", ");
        let values = values.join(", ");
        let insert = format!("INSERT INTO {object} ({names})");
        if self.tds {
            let absent = if keys.is_empty() {
                String::new()
            } else {
                format!("\nAND NOT EXISTS (SELECT 1 FROM {object} WITH (UPDLOCK, HOLDLOCK) WHERE {keys})")
            };
            Ok(format!(
                "{insert}\nOUTPUT 1 AS [dbunk_applied]\nSELECT {values}\nWHERE {}{absent};",
                self.identity
            ))
        } else {
            Ok(format!("{insert}\nVALUES ({values}) IF NOT EXISTS;"))
        }
    }

    fn update(
        &self,
        row: &[Option<String>],
        keys: &str,
        values: &[(usize, Option<String>)],
        guard_all: bool,
    ) -> Result<Option<String>, String> {
        let mut assignments = Vec::new();
        let mut guards = Vec::new();
        let mut size = 0;
        let mut guarded_existing = false;
        for (i, value) in values {
            let (name, spec) = &self.columns[*i];
            let old = row[*i].as_deref();
            if old == value.as_deref() {
                continue;
            }
            let new = new_value(spec, self.tds, value.as_deref())?;
            if let Some(old) = old {
                if spec.encode(self.tds, old, false)? == new {
                    continue;
                }
                guarded_existing = true;
            }
            if !guard_all {
                let guard = compare(spec, self.tds, name, old)?;
                size += guard.len();
                guards.push(guard);
            }
            size += name.len() + new.len();
            if size > MAX_SQL {
                return Err(TOO_LARGE.into());
            }
            assignments.push(format!("{name} = {new}"));
        }
        if assignments.is_empty() {
            return Ok(None);
        }
        if guard_all {
            // A comparison can match on columns other than the primary key.
            // Include their original values even if they aren't being edited.
            guards = self.original_guards(row)?;
        } else if !self.tds && !guarded_existing {
            // IF col = null alone can recreate a deleted row. Require an
            // existing regular cell from this specific clustering row too.
            let guard = self
                .columns
                .iter()
                .zip(row)
                .find_map(|((name, spec), cell)| {
                    if !spec.writable {
                        return None;
                    }
                    spec.compare(false, name, cell.as_deref()?).ok()
                })
                .ok_or("Cannot safely edit a missing Cassandra value. Use the query editor")?;
            guards.push(guard);
        } else if self.tds {
            for ((name, spec), cell) in self.columns.iter().zip(row) {
                if spec.row_version {
                    guards.push(compare(spec, self.tds, name, cell.as_deref())?);
                }
            }
        }
        let prefix = if self.tds { "UPDATE TOP (1)" } else { "UPDATE" };
        let sql = format!("{prefix} {} SET {}", self.object, assignments.join(", "));
        Ok(Some(self.guarded(&sql, keys, guards)))
    }

    fn original_guards(&self, row: &[Option<String>]) -> Result<Vec<String>, String> {
        let mut guards = Vec::new();
        let mut size = 0;
        let mut has_value = false;
        for ((name, spec), cell) in self.columns.iter().zip(row) {
            if spec.key.is_some() {
                continue;
            }
            if !spec.writable && !spec.row_version {
                return Err("Cannot verify every non-key column before this change".into());
            }
            has_value |= cell.is_some();
            let guard = compare(spec, self.tds, name, cell.as_deref())?;
            size += guard.len();
            if size > MAX_SQL {
                return Err(TOO_LARGE.into());
            }
            guards.push(guard);
        }
        if !self.tds && !guards.is_empty() && !has_value {
            return Err("Cannot distinguish an absent Cassandra row from an all-NULL row".into());
        }
        Ok(guards)
    }

    fn delete(&self, row: &[Option<String>], keys: &str) -> Result<String, String> {
        let guards = self.original_guards(row)?;
        let prefix = if self.tds {
            "DELETE TOP (1) FROM"
        } else {
            "DELETE FROM"
        };
        Ok(self.guarded(&format!("{prefix} {}", self.object), keys, guards))
    }

    fn guarded(&self, statement: &str, keys: &str, mut guards: Vec<String>) -> String {
        if self.tds {
            guards.push(self.identity.clone());
            format!(
                "{statement}\nOUTPUT 1 AS [dbunk_applied]\nWHERE {keys} AND {};",
                guards.join(" AND ")
            )
        } else {
            let guard = if guards.is_empty() {
                "EXISTS".into()
            } else {
                guards.join(" AND ")
            };
            format!("{statement}\nWHERE {keys}\nIF {guard};")
        }
    }
}

fn new_value(column: &Column, tds: bool, value: Option<&str>) -> Result<String, String> {
    if !tds && value.is_none() {
        collection::check_null(column)?;
    }
    match value {
        Some(value) => column.encode(tds, value, true),
        None if column.nullable && column.key.is_none() => Ok("NULL".into()),
        None => Err("This column does not accept NULL".into()),
    }
}

fn compare(column: &Column, tds: bool, name: &str, value: Option<&str>) -> Result<String, String> {
    match value {
        Some(value) => column.compare(tds, name, value),
        None if tds => Ok(format!("{name} IS NULL")),
        None => {
            collection::check_null(column)?;
            Ok(format!("{name} = null"))
        }
    }
}

pub(super) fn render(
    engine: DatabaseEngine,
    shape: &Shape,
    change: &RowsChange,
) -> Result<(String, Vec<Statement>), String> {
    validate_bounds(change)?;
    let table = Projection::new(engine, shape, change)?;
    let mut statements = Vec::new();
    let mut source = String::new();
    let mut seen = HashSet::new();
    for (i, row) in change.rows.iter().enumerate() {
        let number = i + 1;
        let at_row = |error: String| format!("Row {number}: {error}");
        let (keys, identity) = table
            .keys(row, matches!(change.action, RowsAction::Insert))
            .map_err(at_row)?;
        let statement = match &change.action {
            RowsAction::Update { values } => table.update(row, &keys, values, false),
            RowsAction::UpdateEach { rows } => table.update(row, &keys, &rows[i], true),
            RowsAction::Insert => table.insert(row, &keys).map(Some),
            RowsAction::Delete => table.delete(row, &keys).map(Some),
        };
        let Some(statement) = statement.map_err(at_row)? else {
            if matches!(change.action, RowsAction::UpdateEach { .. }) {
                return Err(at_row(
                    "The replacement matches the stored value after conversion".into(),
                ));
            }
            continue;
        };
        if !identity.is_empty() && !seen.insert(identity) {
            return Err(at_row("A primary key occurs more than once".into()));
        }
        let start = source.len() + usize::from(!source.is_empty());
        let end = start + statement.len();
        if end > IMPORT_SQL_BYTES {
            return Err("The insert review exceeds 8 MiB. Select fewer rows".into());
        }
        if statement.len() > MAX_SQL
            || (end > MAX_SQL && !matches!(change.action, RowsAction::Insert))
        {
            return Err(TOO_LARGE.into());
        }
        if !source.is_empty() {
            source.push('\n');
        }
        source.push_str(&statement);
        statements.push(Statement {
            row: number,
            count: 1,
            span: start..end,
        });
    }
    if statements.is_empty() {
        return Err("The selected values have not changed".into());
    }
    Ok((source, statements))
}
