//! Keep the reviewed text and the parameterized statement in lockstep.
//! Never parse the review or interpolate untrusted data for execution.
use super::*;
use sqlx::{query::Query, sqlite::SqliteArguments};

// Stay below SQLite's expression-depth limit even with a full old-row guard.
pub(super) const MAX_COLUMNS: usize = 256;
const INVALID: &str =
    "The value is not an exact SQLite integer, finite real, text or complete x'…' blob";
const COERCED: &str =
    "SQLite would change the value or its storage type. Check the column affinity";

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

impl Kind {
    pub(super) fn capture(row: &SqliteRow, i: usize, value: &Option<String>) -> Option<Self> {
        let raw = row.try_get_raw(i).ok()?;
        if raw.is_null() {
            return value.is_none().then_some(Self::Null);
        }
        let text = value.as_deref()?;
        let info = raw.type_info();
        match info.name() {
            "INTEGER" => Some(Self::Integer),
            "REAL" if text.parse::<f64>().is_ok_and(f64::is_finite) => Some(Self::Real),
            "BLOB" => Some(Self::Blob),
            "TEXT" => {
                // The grid can show invalid UTF-8 lossily. Never match the
                // replacement characters against another row.
                (row.try_get::<&str, _>(i).ok()? == text).then_some(Self::Text)
            }
            _ => None,
        }
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer => "integer",
            Self::Real => "real",
            Self::Text => "text",
            Self::Blob => "blob",
        }
    }
}

enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    fn parse(kind: Kind, cell: &Option<String>) -> Result<Self, String> {
        let Some(text) = cell else {
            return Ok(Self::Null);
        };
        Ok(match kind {
            Kind::Null => return Err(INVALID.into()),
            Kind::Text => Self::Text(text.clone()),
            Kind::Integer => {
                let n = text.parse::<i64>().map_err(|_| INVALID)?;
                if n.to_string() != *text {
                    return Err(INVALID.into());
                }
                Self::Int(n)
            }
            Kind::Real => {
                let n = text.parse::<f64>().map_err(|_| INVALID)?;
                if !n.is_finite() || (format_real(n) != *text && n.to_string() != *text) {
                    return Err(INVALID.into());
                }
                Self::Real(n)
            }
            Kind::Blob => {
                let hex = text
                    .strip_prefix("x'")
                    .or_else(|| text.strip_prefix("X'"))
                    .and_then(|v| v.strip_suffix('\''))
                    .ok_or(INVALID)?;
                if !hex.len().is_multiple_of(2)
                    || hex.len() > SQLITE_BLOB_PREVIEW_BYTES * 2
                    || !hex.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(INVALID.into());
                }
                let bytes = (0..hex.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| INVALID)?;
                Self::Blob(bytes)
            }
        })
    }

    fn input(col: &ColumnInfo, cell: &Option<String>) -> Result<Self, String> {
        let Some(text) = cell else {
            if col.key || col.not_null {
                return Err(
                    "A required column cannot be NULL. Omit automatically generated keys".into(),
                );
            }
            return Ok(Self::Null);
        };
        let ty = col.declared.to_ascii_uppercase();
        let kind = if ty.contains("INT") {
            Kind::Integer
        } else if ty.is_empty() || ["CHAR", "CLOB", "TEXT"].into_iter().any(|t| ty.contains(t)) {
            Kind::Text
        } else if ty.contains("BLOB") {
            Kind::Blob
        } else if ["REAL", "FLOA", "DOUB"].into_iter().any(|t| ty.contains(t)) {
            Kind::Real
        } else if text.parse::<i64>().is_ok() {
            Kind::Integer
        } else if text.parse::<f64>().is_ok() {
            Kind::Real
        } else {
            Kind::Text
        };
        Self::parse(kind, cell)
    }

    fn literal(&self) -> String {
        match self {
            Self::Null => "NULL".into(),
            Self::Int(n) => n.to_string(),
            Self::Real(n) => format!("{n:?}"),
            Self::Text(text) => format!("'{}'", text.replace('\'', "''")),
            Self::Blob(bytes) => blob_preview(bytes).0,
        }
    }

    fn matches(&self, row: &SqliteRow, index: usize) -> bool {
        let Ok(raw) = row.try_get_raw(index) else {
            return false;
        };
        match self {
            Self::Null => raw.is_null(),
            Self::Int(n) => {
                raw.type_info().name() == "INTEGER"
                    && row.try_get::<i64, _>(index).is_ok_and(|v| v == *n)
            }
            Self::Real(n) => {
                raw.type_info().name() == "REAL"
                    && row
                        .try_get::<f64, _>(index)
                        .is_ok_and(|v| v.to_bits() == n.to_bits())
            }
            Self::Text(s) => {
                raw.type_info().name() == "TEXT"
                    && row.try_get::<&str, _>(index).is_ok_and(|v| v == s)
            }
            Self::Blob(b) => {
                raw.type_info().name() == "BLOB"
                    && row.try_get::<&[u8], _>(index).is_ok_and(|v| v == b)
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Statement {
    pub(super) preview: String,
    sql: String,
    args: Vec<Value>,
    insert: bool,
    returned: usize,
    zeros: Option<(String, Vec<usize>)>,
}

impl Statement {
    fn push(&mut self, part: &str) {
        self.sql.push_str(part);
        self.preview.push_str(part);
    }

    fn value(&mut self, arg: Value) {
        self.preview.push_str(&arg.literal());
        self.args.push(arg);
        self.sql.push_str(&format!("?{}", self.args.len()));
    }

    fn guard(&mut self, table: &Table, row: &Cells, kinds: &[Kind]) -> Result<(), String> {
        let start = self.sql.len();
        let mut zeros = Vec::new();
        let mut names = Vec::new();
        for (i, col) in table.columns.iter().enumerate() {
            self.push(if i == 0 { " WHERE " } else { " AND " });
            let value = Value::parse(kinds[i], &row[i])?;
            let name = quote_double(&col.name);
            if col.key {
                if row[i].is_none() {
                    return Err("Select rows with complete non-NULL primary keys".into());
                }
                // Keep an indexable predicate as well as the binary guard.
                self.push(&format!("{name} = "));
                self.value(Value::parse(kinds[i], &row[i])?);
                self.push(" AND ");
            }
            if matches!(value, Value::Real(v) if v == 0.0) {
                names.push(name.clone());
                zeros.push(self.args.len());
            }
            // Unary + removes column affinity, BINARY overrides NOCASE/RTRIM.
            self.push(&format!(
                "typeof({name}) = '{}' AND +{name} COLLATE BINARY IS ",
                kinds[i].sql()
            ));
            self.value(value);
        }
        if !zeros.is_empty() {
            // SQLite equality cannot distinguish the two signs of REAL zero.
            // Read their exact bits under the same write lock.
            self.zeros = Some((
                format!(
                    "SELECT {} FROM {}{}",
                    names.join(", "),
                    table.name,
                    &self.sql[start..]
                ),
                zeros,
            ));
        }
        Ok(())
    }

    pub(super) fn new(
        table: &Table,
        row: &Cells,
        kinds: &[Kind],
        action: &Action,
        index: usize,
    ) -> Result<Option<Self>, String> {
        let mut stmt = Self::default();
        let name = &table.name;
        let mut returned = Vec::new();
        match action {
            Action::Insert => {
                stmt.insert = true;
                returned = table
                    .columns
                    .iter()
                    .map(|c| quote_double(&c.name))
                    .collect();
                stmt.push(&format!(
                    "INSERT OR ABORT INTO {name} ({}) VALUES (",
                    returned.join(", ")
                ));
                for (i, column) in table.columns.iter().enumerate() {
                    if i > 0 {
                        stmt.push(", ");
                    }
                    stmt.value(Value::input(column, &row[i])?);
                }
                stmt.push(")");
                stmt.returned = returned.len();
            }
            Action::Update { .. } | Action::UpdateEach { .. } => {
                let values = action.values_for(index).ok_or(STALE)?;
                stmt.push(&format!("UPDATE OR ABORT {name} SET "));
                for (i, cell) in values {
                    if cell == &row[*i] {
                        continue;
                    }
                    let column = &table.columns[*i];
                    if !returned.is_empty() {
                        stmt.push(", ");
                    }
                    let field = quote_double(&column.name);
                    stmt.push(&format!("{field} = "));
                    stmt.value(Value::input(column, cell)?);
                    returned.push(field);
                }
                if returned.is_empty() {
                    return Ok(None);
                }
                stmt.returned = returned.len();
                stmt.guard(table, row, kinds)?;
            }
            Action::Delete => {
                stmt.push(&format!("DELETE FROM {name}"));
                stmt.guard(table, row, kinds)?;
                returned.push("1".to_string());
            }
        }
        stmt.push(&format!(" RETURNING {};", returned.join(", ")));
        Ok(Some(stmt))
    }

    fn bind<'a>(&'a self, sql: &'a str) -> Query<'a, Sqlite, SqliteArguments<'a>> {
        // Inserts bind every value. Reuse the prepared statement while
        // checking each RETURNING row independently inside the transaction.
        let mut query = sqlx::query(sql).persistent(self.insert);
        for arg in &self.args {
            query = match arg {
                Value::Null => query.bind(None::<i64>),
                Value::Int(n) => query.bind(*n),
                Value::Real(n) => query.bind(*n),
                Value::Text(s) => query.bind(s.as_str()),
                Value::Blob(b) => query.bind(b.as_slice()),
            };
        }
        query
    }

    pub(super) async fn execute(self, db: &mut SqliteConnection) -> Result<(), String> {
        if let Some((sql, indices)) = &self.zeros {
            let current = self
                .bind(sql)
                .fetch_optional(&mut *db)
                .await
                .map_err(database_error)?
                .ok_or(CONFLICT)?;
            if indices
                .iter()
                .enumerate()
                .any(|(i, &arg)| !self.args[arg].matches(&current, i))
            {
                return Err(CONFLICT.into());
            }
        }
        let rows = self
            .bind(&self.sql)
            .fetch_all(db)
            .await
            .map_err(database_error)?;
        let [row] = rows.as_slice() else {
            return Err(CONFLICT.into());
        };
        if self.args[..self.returned]
            .iter()
            .enumerate()
            .any(|(i, arg)| !arg.matches(row, i))
        {
            return Err(COERCED.into());
        }
        Ok(())
    }
}
