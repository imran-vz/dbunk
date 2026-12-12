//! A selection contains snapshots only. A name absent on one side means
//! "not selected" and is never treated as permission to create or drop it.
use super::{
    describe, folds_names, render, Diff, Endpoint, Report, Snapshot, Summary, DIRECTION,
    OUTPUT_BYTES, SNAPSHOT_BYTES,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAX_TABLES: usize = 64;
const MAX_METADATA: usize = 16 * 1024 * 1024;

/// Immutable snapshots can be shared with a comparison worker without
/// copying the retained catalog data or holding a database connection.
#[derive(Clone, Default)]
pub struct Selection {
    tables: BTreeMap<String, Arc<Snapshot>>,
    bytes: usize,
}

impl Selection {
    pub fn new() -> Self {
        Self::default()
    }

    /// The first table fixes the dialect and namespace for this side.
    /// Reject a failed addition without changing the previous selection.
    pub fn push(&mut self, snapshot: Snapshot) -> Result<(), String> {
        let meta = &snapshot.endpoint;
        if self.tables.values().next().is_some_and(|first| {
            first.endpoint.engine != meta.engine || first.endpoint.namespace != meta.namespace
        }) {
            return Err("Select tables from one engine and namespace on each side".into());
        }
        if self.tables.contains_key(&meta.table) {
            return Err("This table is already selected for comparison".into());
        }
        if self.len() == MAX_TABLES {
            return Err("Select at most 64 tables on each side".into());
        }
        // Snapshot capture already charged names, facts, native definition
        // bytes and migration types. Also charge the selection's index entry.
        let cost = SNAPSHOT_BYTES - snapshot.remaining
            + meta.table.len()
            + std::mem::size_of::<Snapshot>()
            + 64;
        if cost > MAX_METADATA - self.bytes {
            return Err("Selected table metadata exceeds the 16 MiB limit per side".into());
        }
        self.tables.insert(meta.table.clone(), Arc::new(snapshot));
        self.bytes += cost;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    /// The explicit one-to-one workflow can compare differently named tables.
    pub fn single(&self) -> Option<&Snapshot> {
        if self.len() == 1 {
            self.tables.values().next().map(Arc::as_ref)
        } else {
            None
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Table<'a> {
    Compare {
        name: &'a str,
        #[serde(flatten)]
        report: Report<'a>,
    },
    Add {
        name: &'a str,
        source: &'a Endpoint,
        manual: bool,
    },
    Remove {
        name: &'a str,
        target: &'a Endpoint,
        manual: bool,
    },
}

#[derive(Serialize)]
struct SelectionReport<'a> {
    direction: &'static str,
    scope: &'static str,
    review: &'static str,
    source_tables: usize,
    target_tables: usize,
    summary: Summary,
    tables: Vec<Table<'a>>,
}

/// Match exact table names in the two selected namespaces. Each unmatched
/// table counts as one manual item. Matched tables contribute their individual
/// differences, using the same rules as the single-table comparison.
pub fn compare_selection(source: &Selection, target: &Selection) -> Result<Diff, String> {
    let names: BTreeSet<_> = source.names().chain(target.names()).collect();
    if names.is_empty() {
        return Err("Select at least one table to compare".into());
    }
    // Case variants remain separate in the report. On engines that may
    // resolve them to the same table, suppress ambiguous ADD suggestions.
    let mut folded = BTreeMap::new();
    if source
        .tables
        .values()
        .next()
        .is_some_and(|s| folds_names(s.endpoint.engine))
    {
        for name in &names {
            *folded.entry(name.to_lowercase()).or_insert(0usize) += 1;
        }
    }
    let mut tables = Vec::with_capacity(names.len());
    let scope = super::objects::Scope::for_tables(
        source.tables.values().map(Arc::as_ref),
        target.tables.values().map(Arc::as_ref),
    );
    let mut summary = Summary::default();
    let mut migration = String::new();
    for name in names {
        tables.push(match (source.tables.get(name), target.tables.get(name)) {
            (Some(left), Some(right)) => {
                let unique = folded.is_empty() || folded.get(&name.to_lowercase()) == Some(&1);
                let (report, sql) =
                    describe(left, right, unique, OUTPUT_BYTES - migration.len(), &scope)?;
                summary.added += report.summary.added;
                summary.removed += report.summary.removed;
                summary.changed += report.summary.changed;
                summary.manual += report.summary.manual;
                migration.push_str(&sql);
                Table::Compare { name, report }
            }
            (Some(left), None) => {
                summary.added += 1;
                summary.manual += 1;
                Table::Add {
                    name,
                    source: &left.endpoint,
                    manual: true,
                }
            }
            (None, Some(right)) => {
                summary.removed += 1;
                summary.manual += 1;
                Table::Remove {
                    name,
                    target: &right.endpoint,
                    manual: true,
                }
            }
            (None, None) => unreachable!("name from selected tables"),
        });
    }
    let report = SelectionReport {
        direction: DIRECTION,
        scope: "Only selected tables are compared. An unmatched name does not establish absence in a database.",
        review: "Review unmatched tables manually. Only exact matches can suggest column, index or constraint changes. Check schema-wide names, dependencies and existing rows before use.",
        source_tables: source.len(),
        target_tables: target.len(),
        summary,
        tables,
    };
    render(&report, summary, migration)
}
