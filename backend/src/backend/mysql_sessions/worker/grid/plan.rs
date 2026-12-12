use super::catalog::{table, Column, Shape};
use super::{Action, Change, STALE};
use crate::backend::grid_changes::INSERT_BATCH;
use crate::quote_backtick;
use std::collections::{BTreeMap, HashMap, HashSet};

const KEY: &str = "Load every part of a non-NULL MySQL primary key";
const LOCKED: &str = "Primary keys, generated and AUTO_INCREMENT columns cannot be updated";
const LIMIT: &str = "The MySQL review exceeds 1 MiB. Select fewer rows or columns";
const MAX_BYTES: usize = 1024 * 1024;

pub(super) struct Plan {
    pub statements: Vec<String>,
    // SQLx negotiates CLIENT_FOUND_ROWS. Verify the new values as well
    // as the match count before committing an update.
    pub checks: Vec<Option<String>>,
    pub counts: Vec<usize>,
}

struct Projection<'a> {
    object: String,
    columns: Vec<(String, &'a Column)>,
    key: Vec<usize>,
}

impl<'a> Projection<'a> {
    fn new(change: &Change, shape: &'a Shape) -> Result<Self, String> {
        let insert = matches!(change.action, Action::Insert);
        let mut columns = Vec::new();
        let mut indices = HashMap::new();
        for (i, name) in change.columns.iter().enumerate() {
            let column = shape
                .columns
                .get(name)
                .ok_or("Unknown MySQL column. Check the column names and reload")?;
            if insert && column.generated {
                return Err("Omit generated columns from an insert".into());
            }
            indices.insert(name.as_str(), i);
            columns.push((quote_backtick(name), column));
        }
        for values in change.action.updates() {
            for (index, _) in values {
                let (_, spec) = columns.get(*index).ok_or(STALE)?;
                if spec.key.is_some() || spec.auto || spec.generated {
                    return Err(LOCKED.into());
                }
            }
        }
        if matches!(change.action, Action::Delete) && columns.len() != shape.columns.len() {
            return Err(
                "Deletion requires every original column, including invisible columns".into(),
            );
        }
        let mut keys = BTreeMap::new();
        for (name, spec) in &shape.columns {
            let index = indices.get(name.as_str()).copied();
            if let Some(ordinal) = spec.key {
                if spec.generated
                    || index.is_none() && !(insert && spec.auto)
                    || keys.insert(ordinal, index).is_some()
                {
                    return Err(KEY.into());
                }
            } else if insert
                && index.is_none()
                && !spec.nullable
                && !spec.auto
                && !spec.generated
                && !spec.defaulted
            {
                return Err(format!("Missing required column {name}"));
            }
        }
        if keys.is_empty() || keys.keys().copied().ne(1..=keys.len()) {
            return Err(KEY.into());
        }
        let key = if keys.values().any(Option::is_none) {
            // A generated AUTO_INCREMENT key makes each inserted row unique.
            Vec::new()
        } else {
            keys.into_values().flatten().collect()
        };
        Ok(Self {
            object: table(change),
            columns,
            key,
        })
    }

    fn key(&self, row: &[Option<String>]) -> Result<String, &'static str> {
        let mut predicates = Vec::new();
        let mut bytes = 0;
        for &index in &self.key {
            let (name, spec) = &self.columns[index];
            let value = row[index].as_deref().ok_or(KEY)?;
            let guard = spec.guard(name, Some(value))?;
            bytes += guard.len();
            if bytes > MAX_BYTES {
                return Err(LIMIT);
            }
            predicates.push(guard);
        }
        Ok(predicates.join(" AND "))
    }

    fn insert_values(&self, row: &[Option<String>]) -> Result<String, &'static str> {
        let mut values = Vec::new();
        let mut bytes = 0;
        for ((name, spec), cell) in self.columns.iter().zip(row) {
            let value = spec.encode(cell.as_deref())?;
            if spec.auto && (value == "0" || value.starts_with('-') || cell.is_none()) {
                return Err("Omit AUTO_INCREMENT columns or supply a positive key");
            }
            bytes += name.len() + value.len();
            if bytes > MAX_BYTES {
                return Err(LIMIT);
            }
            values.push(value);
        }
        Ok(format!("({})", values.join(", ")))
    }

    fn insert_prefix(&self) -> String {
        let names = self
            .columns
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        format!("INSERT INTO {} ({}) VALUES ", self.object, names.join(", "))
    }

    fn update(
        &self,
        key: &str,
        row: &[Option<String>],
        values: &[(usize, Option<String>)],
        guard_row: bool,
    ) -> Result<Option<(String, String)>, &'static str> {
        let mut assignments = Vec::new();
        let mut guards = Vec::new();
        let mut expected = Vec::new();
        let mut bytes = 0;
        for (index, value) in values {
            let (name, spec) = &self.columns[*index];
            let old = row[*index].as_deref();
            let new = spec.encode(value.as_deref())?;
            if spec.encode(old)? == new {
                continue;
            }
            if !guard_row {
                let guard = spec.guard(name, old)?;
                bytes += guard.len();
                guards.push(guard);
            }
            expected.push(spec.guard(name, value.as_deref())?);
            bytes += name.len() + new.len();
            if bytes > MAX_BYTES {
                return Err(LIMIT);
            }
            assignments.push(format!("{name} = {new}"));
        }
        if assignments.is_empty() {
            return Ok(None);
        }
        let mut sql = format!(
            "UPDATE {} SET {} WHERE {key}",
            self.object,
            assignments.join(", ")
        );
        // A pinned comparison can match on columns outside the primary key.
        if guard_row {
            self.guard_original(&mut sql, row)?;
        } else {
            sql.push_str(" AND ");
            sql.push_str(&guards.join(" AND "));
        }
        sql.push_str(" LIMIT 1;");
        let check = format!(
            "SELECT 1 FROM {} WHERE {key} AND {} LIMIT 1",
            self.object,
            expected.join(" AND ")
        );
        Ok(Some((sql, check)))
    }

    fn guard_original(&self, sql: &mut String, row: &[Option<String>]) -> Result<(), &'static str> {
        for ((name, spec), cell) in self.columns.iter().zip(row) {
            if spec.key.is_none() {
                sql.push_str(" AND ");
                sql.push_str(&spec.guard(name, cell.as_deref())?);
                if sql.len() > MAX_BYTES {
                    return Err(LIMIT);
                }
            }
        }
        Ok(())
    }

    fn delete(&self, key: &str, row: &[Option<String>]) -> Result<String, &'static str> {
        let mut sql = format!("DELETE FROM {} WHERE {key}", self.object);
        self.guard_original(&mut sql, row)?;
        sql.push_str(" LIMIT 1;");
        Ok(sql)
    }
}

pub(super) fn build(change: &Change, shape: &Shape) -> Result<Plan, String> {
    change.validate()?;
    let table = Projection::new(change, shape)?;
    let mut seen = HashSet::new();
    let mut statements: Vec<String> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    let prefix = matches!(change.action, Action::Insert).then(|| table.insert_prefix());
    let mut checks = Vec::new();
    let mut bytes = 0;
    for (i, row) in change.rows.iter().enumerate() {
        let error = |reason: &str| format!("Row {}: {reason}", i + 1);
        let key = table.key(row).map_err(error)?;
        if !key.is_empty() && !seen.insert(key.clone()) {
            return Err(error("Duplicate primary key"));
        }
        let (sql, check) = match &change.action {
            Action::Insert => {
                let values = table.insert_values(row).map_err(error)?;
                if let (Some(sql), Some(count)) = (statements.last_mut(), counts.last_mut()) {
                    if *count < INSERT_BATCH && sql.len() + values.len() + 2 <= MAX_BYTES {
                        sql.pop(); // Replace the generated statement terminator.
                        sql.push_str(", ");
                        sql.push_str(&values);
                        sql.push(';');
                        *count += 1;
                        bytes += values.len() + 2;
                        if bytes > change.sql_limit() {
                            return Err("MySQL insert review exceeds 8 MiB".into());
                        }
                        continue;
                    }
                }
                (
                    format!("{}{values};", prefix.as_deref().ok_or(STALE)?),
                    None,
                )
            }
            Action::Update { .. } | Action::UpdateEach { .. } => {
                let values = change.action.values_for(i).ok_or(STALE)?;
                let guard_row = matches!(change.action, Action::UpdateEach { .. });
                let Some((sql, check)) =
                    table.update(&key, row, values, guard_row).map_err(error)?
                else {
                    if guard_row {
                        return Err(error(
                            "The replacement matches the stored value after conversion",
                        ));
                    }
                    continue;
                };
                (sql, Some(check))
            }
            Action::Delete => (table.delete(&key, row).map_err(error)?, None),
        };
        bytes += sql.len() + 1;
        if sql.len() > MAX_BYTES || bytes > change.sql_limit() {
            return Err("Review at most 1 MiB per MySQL statement and 8 MiB per import".into());
        }
        counts.push(1);
        statements.push(sql);
        checks.push(check);
    }
    if statements.is_empty() {
        return Err("The selected values have not changed".into());
    }
    Ok(Plan {
        statements,
        checks,
        counts,
    })
}
