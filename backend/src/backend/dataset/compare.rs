use super::{Dataset, Output, TOO_LARGE};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

pub struct Comparison {
    pub added: usize,
    pub missing: usize,
    pub changed: usize,
    pub unchanged: usize,
    /// JSON with the key and exact before/after cells of every difference.
    /// Both sides use the column order of the first result.
    pub report: String,
}

type Cell = Option<String>;
type Key<'a> = Vec<&'a str>;

#[derive(Serialize)]
struct Report<'a> {
    columns: &'a [String],
    keys: &'a [String],
    added: usize,
    missing: usize,
    changed: usize,
    unchanged: usize,
    differences: Vec<Difference<'a>>,
}

#[derive(Serialize)]
struct Difference<'a> {
    kind: &'static str,
    key: Key<'a>,
    before: Option<&'a [Cell]>,
    after: Option<Vec<&'a Cell>>,
}

pub(super) fn positions(columns: &[String], names: &[String]) -> Result<Vec<usize>, String> {
    let index: HashMap<_, _> = columns
        .iter()
        .enumerate()
        .map(|(i, name)| (name, i))
        .collect();
    names
        .iter()
        .map(|name| {
            index.get(name).copied().ok_or_else(|| {
                "Comparison columns and key names must exist in both results".to_owned()
            })
        })
        .collect()
}

fn key<'a>(row: &'a [Cell], indices: &[usize]) -> Result<Key<'a>, String> {
    indices
        .iter()
        .map(|&i| {
            row[i]
                .as_deref()
                .ok_or_else(|| "Choose comparison keys without NULL values".to_owned())
        })
        .collect()
}

/// Exact, case-sensitive comparison of the retained representations, without
/// type coercion, collation or delimiter-based composite keys.
pub fn compare(before: &Dataset, after: &Dataset, keys: &[String]) -> Result<Comparison, String> {
    before.validate()?;
    after.validate()?;
    if before.columns.len() != after.columns.len() {
        return Err("Both results must have the same named columns".into());
    }
    if keys.is_empty()
        || keys.len() > before.columns.len()
        || keys.iter().any(|key| key.len() > 1024)
        || keys.iter().collect::<HashSet<_>>().len() != keys.len()
    {
        return Err("Choose one or more distinct comparison key columns".into());
    }
    let order = positions(&after.columns, &before.columns)?;
    let old_key = positions(&before.columns, keys)?;
    let new_key = positions(&after.columns, keys)?;
    let mut old = HashMap::new();
    let duplicate = "The selected key does not uniquely identify each row";
    for row in &before.rows {
        if old.insert(key(row, &old_key)?, row.as_slice()).is_some() {
            return Err(duplicate.into());
        }
    }
    let mut seen = HashSet::new();
    let mut differences = Vec::new();
    let (mut added, mut changed, mut unchanged) = (0, 0, 0);
    for row in &after.rows {
        let id = key(row, &new_key)?;
        if !seen.insert(id.clone()) {
            return Err(duplicate.into());
        }
        let previous = old.remove(&id);
        if previous.is_some_and(|cells| cells.iter().eq(order.iter().map(|&i| &row[i]))) {
            unchanged += 1;
            continue;
        }
        let kind = if previous.is_some() {
            changed += 1;
            "changed"
        } else {
            added += 1;
            "added"
        };
        differences.push(Difference {
            kind,
            key: id,
            before: previous,
            after: Some(order.iter().map(|&i| &row[i]).collect()),
        });
    }
    // Preserve source order instead of iterating a randomized hash table.
    let missing = old.len();
    for row in &before.rows {
        if old.is_empty() {
            break;
        }
        let id = key(row, &old_key)?;
        if let Some(cells) = old.remove(&id) {
            differences.push(Difference {
                kind: "missing",
                key: id,
                before: Some(cells),
                after: None,
            });
        }
    }
    let mut output = Output::default();
    serde_json::to_writer_pretty(
        &mut output,
        &Report {
            columns: &before.columns,
            keys,
            added,
            missing,
            changed,
            unchanged,
            differences,
        },
    )
    .map_err(|_| TOO_LARGE)?;
    Ok(Comparison {
        added,
        missing,
        changed,
        unchanged,
        report: output.finish()?,
    })
}
