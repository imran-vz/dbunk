//! Shared input and immutable reviews for the dedicated SQLx sessions.
//! Every statement is held separately. Never re-split review text on a
//! semicolon, which can be part of an identifier or a literal.
mod session;
mod stream;
pub use session::{Approved, Driver};
use std::collections::HashSet;
pub(in crate::backend) use stream::Import;
pub use stream::{FileImport, ImportPage, TablePin};
use uuid::Uuid;

pub(crate) const IMPORT_ROWS: usize = 10_000;
pub(crate) const IMPORT_CELLS: usize = 100_000;
pub(crate) const IMPORT_SQL_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const INSERT_BATCH: usize = 500;
const LIMIT: usize = 1024 * 1024;
const LARGE: &str =
    "Review up to 10,000 inserts or 1,000 edits, 100,000 cells and 64 KiB per value";
const SHAPE: &str = "Select a named table and complete rows with unique column names";

pub type Replacements = Vec<(usize, Option<String>)>;

#[derive(Clone)]
pub enum Action {
    Update {
        values: Replacements,
    },
    /// One nonempty assignment list per original row, in grid selection order.
    UpdateEach {
        rows: Vec<Replacements>,
    },
    Insert,
    Delete,
}

impl Action {
    pub fn updates(&self) -> impl Iterator<Item = &[(usize, Option<String>)]> {
        let lists: &[Replacements] = match self {
            Self::Update { values } => std::slice::from_ref(values),
            Self::UpdateEach { rows } => rows,
            Self::Insert | Self::Delete => &[],
        };
        lists.iter().map(Vec::as_slice)
    }

    pub fn values_for(&self, index: usize) -> Option<&[(usize, Option<String>)]> {
        match self {
            Self::Update { values } => Some(values),
            Self::UpdateEach { rows } => rows.get(index).map(Vec::as_slice),
            Self::Insert | Self::Delete => None,
        }
    }
}

#[derive(Clone)]
pub struct Change {
    pub namespace: String,
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub action: Action,
}

impl Change {
    pub(crate) fn sql_limit(&self) -> usize {
        if matches!(self.action, Action::Insert) {
            IMPORT_SQL_BYTES
        } else {
            LIMIT
        }
    }
    pub fn validate(&self) -> Result<(), String> {
        let width = self.columns.len();
        let mut unique = HashSet::new();
        let name = |s: &str| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control);
        if !name(&self.namespace)
            || !name(&self.table)
            || !(1..=4096).contains(&width)
            || self.columns.iter().any(|s| !name(s) || !unique.insert(s))
            || self.rows.is_empty()
            || self.rows.iter().any(|row| row.len() != width)
        {
            return Err(SHAPE.into());
        }
        let max_rows = if matches!(self.action, Action::Insert) {
            IMPORT_ROWS
        } else {
            1000
        };
        if self.rows.len() > max_rows || self.rows.len().saturating_mul(width) > IMPORT_CELLS {
            return Err(LARGE.into());
        }
        let mut bytes = 0;
        let mut check = |cell: &Option<String>, count: usize| -> Result<(), String> {
            if let Some(value) = cell {
                if value.contains('\0') {
                    return Err("A grid value contains NUL".into());
                }
                if value.len() > 65536 {
                    return Err(LARGE.into());
                }
                bytes += value.len() * count;
                if bytes > 16 * LIMIT {
                    return Err(LARGE.into());
                }
            }
            Ok(())
        };
        for cell in self.rows.iter().flatten() {
            check(cell, 1)?
        }
        if matches!(&self.action, Action::UpdateEach { rows } if rows.len() != self.rows.len()) {
            return Err("Each selected row needs its own replacement values".into());
        }
        let repeats = if matches!(self.action, Action::Update { .. }) {
            self.rows.len()
        } else {
            1
        };
        for values in self.action.updates() {
            let mut seen = HashSet::new();
            if values.is_empty() {
                return Err("Choose columns to change".into());
            }
            for (index, value) in values {
                if *index >= width || !seen.insert(*index) {
                    return Err("Use each replacement column once".into());
                }
                check(value, repeats)?;
            }
        }
        Ok(())
    }
}

pub struct Review {
    pub(in crate::backend) import: Option<Box<Import>>,
    epoch: Uuid,
    change: Change,
    schema: String,
    statements: Vec<String>,
    sql: String,
}

impl Review {
    pub(crate) fn new(
        epoch: Uuid,
        change: Change,
        schema: String,
        statements: Vec<String>,
    ) -> Result<Self, String> {
        change.validate()?;
        if statements.is_empty() {
            return Err("No rows would change".into());
        }
        if statements.len() > change.rows.len()
            || statements
                .iter()
                .any(|s| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(SHAPE.into());
        }
        if statements
            .iter()
            .fold(0usize, |n, s| n.saturating_add(s.len() + 1))
            > change.sql_limit()
            || schema.len() > 8 * LIMIT
        {
            return Err(LARGE.into());
        }
        let sql = statements.join("\n");
        Ok(Self {
            import: None,
            epoch,
            change,
            schema,
            statements,
            sql,
        })
    }
    pub fn sql(&self) -> &str {
        &self.sql
    }
    pub fn count(&self) -> usize {
        if let Some(import) = &self.import {
            return import.total;
        }
        if matches!(
            self.change.action,
            Action::Insert | Action::UpdateEach { .. }
        ) {
            self.change.rows.len()
        } else {
            self.statements.len()
        }
    }
    pub(crate) fn change(&self) -> &Change {
        &self.change
    }
    pub(crate) fn schema(&self) -> &str {
        &self.schema
    }
    pub(crate) fn statements(&self) -> &[String] {
        &self.statements
    }
    pub(crate) fn matches(&self, epoch: Uuid) -> bool {
        self.epoch == epoch
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub applied: usize,
    pub total: usize,
    pub error: Option<String>,
    pub uncertain: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_malformed_or_ambiguous_edits_before_sql_generation() {
        let mut change = Change {
            namespace: "app".into(),
            table: "items".into(),
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![Some("1".into()), None]],
            action: Action::Update {
                values: vec![(1, None), (1, Some("x".into()))],
            },
        };
        assert!(change.validate().is_err());
        change.action = Action::Insert;
        assert!(change.validate().is_ok());
        change.rows.push(vec![None]);
        assert!(change.validate().is_err());
        change.rows.pop();
        change.columns[1] = "id".into();
        assert!(change.validate().is_err());
    }
}
