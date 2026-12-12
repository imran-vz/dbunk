//! Offline, directional table comparison. Snapshots own bounded, typed
//! catalog observations only. This module has no session or execution API.
mod capture;
pub mod create;
mod objects;
mod postgres;
mod selection;
mod suggest;

pub use selection::{compare_selection, Selection};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use suggest::Scalar;

const SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
const OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const SNAPSHOT_LIMIT: &str = "Table metadata exceeds the 4 MiB comparison limit";
const OUTPUT_LIMIT: &str = "The comparison exceeds the 8 MiB output limit";
const INVALID: &str = "Table metadata is incomplete or contains duplicate names";
const DIRECTION: &str =
    "Bring target toward source. Additions are source-only. Removals are target-only.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Dialect {
    #[serde(rename = "SQLite")]
    Sqlite,
    #[serde(rename = "MySQL")]
    Mysql,
    #[serde(rename = "PostgreSQL")]
    Postgres,
    ClickHouse,
    #[serde(rename = "SQL Server")]
    SqlServer,
    Cassandra,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Table,
    Column,
    PrimaryKey,
    SortingKey,
    PartitionKey,
    ClusteringKey,
    SamplingKey,
    Index,
    ForeignKey,
    InboundForeignKey,
    Constraint,
    Trigger,
    Rule,
    Policy,
    Privileges,
    Parent,
    Partition,
}

#[derive(Clone, Serialize)]
struct Endpoint {
    engine: Dialect,
    namespace: String,
    table: String,
    captured: &'static [Kind],
    limitations: &'static [&'static str],
    /// A CREATE statement can contain credentials (for example an external
    /// table engine). Keep a fingerprint only. Never tokenize it into DDL.
    definition_sha256: Option<String>,
}

#[derive(Clone)]
struct Fact {
    // Compact serialized values bound the retained storage independently
    // of the number of empty strings or nested arrays in catalog results.
    data: Box<[u8]>,
    add_type: Option<Scalar>,
}

impl Serialize for Fact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value: serde_json::Value =
            serde_json::from_slice(&self.data).map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

#[derive(Clone)]
pub struct Snapshot {
    endpoint: Endpoint,
    items: BTreeMap<Kind, BTreeMap<String, Fact>>,
    remaining: usize,
    allow_add: bool,
}

#[derive(Clone)]
pub struct Diff {
    pub report: String,
    /// Review text for the target. Always absent for different dialects.
    pub migration: Option<String>,
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    pub manual: usize,
}

// Limit the writer rather than measuring an already-allocated serialization.
struct Limited {
    data: Vec<u8>,
    limit: usize,
}
impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.data.len()) {
            return Err(io::Error::other("comparison size limit"));
        }
        self.data.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(data: &impl Serialize, limit: usize) -> Result<Box<[u8]>, String> {
    let mut buffer = Limited {
        data: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut buffer, data).map_err(|_| SNAPSHOT_LIMIT)?;
    Ok(buffer.data.into_boxed_slice())
}

fn name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 4096 && !name.contains('\0')
}

impl Snapshot {
    fn new(
        engine: Dialect,
        namespace: &str,
        table: &str,
        captured: &'static [Kind],
        limitations: &'static [&'static str],
        definition: Option<&str>,
        allow_add: bool,
    ) -> Result<Self, String> {
        if !name_ok(table)
            || !(name_ok(namespace) || (engine == Dialect::ClickHouse && namespace.is_empty()))
        {
            return Err(INVALID.into());
        }
        let definition = definition.filter(|d| !d.is_empty());
        let remaining = SNAPSHOT_BYTES
            .checked_sub(definition.map_or(0, str::len))
            .ok_or(SNAPSHOT_LIMIT)?;
        let endpoint = Endpoint {
            engine,
            namespace: namespace.into(),
            table: table.into(),
            captured,
            limitations,
            definition_sha256: definition
                .map(|ddl| format!("{:x}", Sha256::digest(ddl.as_bytes()))),
        };
        let remaining = remaining - encode(&endpoint, remaining)?.len();
        Ok(Self {
            endpoint,
            items: BTreeMap::new(),
            remaining,
            allow_add,
        })
    }

    fn record(&mut self, kind: Kind, name: &str, details: &impl Serialize) -> Result<(), String> {
        self.insert(kind, name, details, None)
    }

    fn insert(
        &mut self,
        kind: Kind,
        name: &str,
        details: &impl Serialize,
        add_type: Option<Scalar>,
    ) -> Result<(), String> {
        if !name_ok(name) {
            return Err(INVALID.into());
        }
        // Also charge the tree entry, its identifier and migration type.
        let cost = 192 + name.len() + add_type.as_ref().map_or(0, Scalar::len);
        self.remaining = self.remaining.checked_sub(cost).ok_or(SNAPSHOT_LIMIT)?;
        let data = encode(details, self.remaining)?;
        self.remaining -= data.len();
        let replaced = self
            .items
            .entry(kind)
            .or_default()
            .insert(name.into(), Fact { data, add_type });
        if replaced.is_some() {
            return Err(INVALID.into());
        }
        Ok(())
    }

    fn complete(self) -> Result<Self, String> {
        if !self.items.contains_key(&Kind::Column) {
            return Err(INVALID.into());
        }
        Ok(self)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Observation<'a> {
    Fact(&'a Fact),
    Fingerprint(&'a str),
}

#[derive(Serialize)]
struct Difference<'a> {
    component: Kind,
    name: &'a str,
    action: &'static str,
    source: Option<Observation<'a>>,
    target: Option<Observation<'a>>,
    manual: bool,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Summary {
    added: usize,
    removed: usize,
    changed: usize,
    manual: usize,
}

#[derive(Serialize)]
struct Report<'a> {
    direction: &'static str,
    source: &'a Endpoint,
    target: &'a Endpoint,
    comparison: &'static str,
    definitions: &'static str,
    definition_status: &'static str,
    review: &'static str,
    summary: Summary,
    differences: Vec<Difference<'a>>,
}

/// Describe how to bring the target toward the source. An item seen only
/// on the source is an addition. A missing catalog capability on either
/// side is not evidence that the corresponding object has been removed.
pub fn compare(source: &Snapshot, target: &Snapshot) -> Result<Diff, String> {
    let scope = objects::Scope::for_tables(std::iter::once(source), std::iter::once(target));
    let (report, migration) = describe(source, target, true, OUTPUT_BYTES, &scope)?;
    render(&report, report.summary, migration)
}

fn folds_names(engine: Dialect) -> bool {
    matches!(
        engine,
        Dialect::Mysql | Dialect::SqlServer | Dialect::Sqlite
    )
}

// Both comparison APIs retain references to captured facts until the final
// bounded serialization. A selection never parses or concatenates JSON text.
fn describe<'a>(
    source: &'a Snapshot,
    target: &'a Snapshot,
    unambiguous: bool,
    migration_limit: usize,
    scope: &objects::Scope,
) -> Result<(Report<'a>, String), String> {
    let same = source.endpoint.engine == target.endpoint.engine;
    let allow_add = same && unambiguous && source.allow_add && target.allow_add;
    let compatible_keys =
        source.endpoint.engine != Dialect::Cassandra || (allow_add && source.same_cql_keys(target));
    let mut summary = Summary::default();
    let mut differences = Vec::new();
    let mut suggestions = Vec::new();
    let mut migration_bytes = 0usize;
    let mut folded = BTreeMap::new();
    if allow_add && folds_names(source.endpoint.engine) {
        for side in [source, target] {
            for name in side.items[&Kind::Column].keys() {
                *folded.entry(name.to_lowercase()).or_insert(0usize) += 1;
            }
        }
    }
    for &kind in source.endpoint.captured {
        if !target.endpoint.captured.contains(&kind)
            || (!same && !matches!(kind, Kind::Column | Kind::PrimaryKey))
        {
            continue;
        }
        let left = source.items.get(&kind);
        let right = target.items.get(&kind);
        let names = left
            .into_iter()
            .chain(right)
            .flat_map(|items| items.keys())
            .collect::<BTreeSet<_>>();
        for name in names {
            let from = left.and_then(|items| items.get(name));
            let to = right.and_then(|items| items.get(name));
            let mut manual = true;
            let action = match (from, to) {
                (Some(a), Some(b)) if a.data == b.data => continue,
                (Some(_), None) => {
                    summary.added += 1;
                    "add"
                }
                (None, Some(_)) => {
                    summary.removed += 1;
                    "remove"
                }
                (Some(_), Some(_)) => {
                    summary.changed += 1;
                    "change"
                }
                (None, None) => unreachable!("name from union"),
            };
            let occurrences = if to.is_some() { 2 } else { 1 };
            if allow_add
                && kind == Kind::Column
                && (folded.is_empty() || folded.get(&name.to_lowercase()) == Some(&occurrences))
            {
                let candidate = from.and_then(|item| item.add_type.as_ref()).and_then(|ty| {
                    if !compatible_keys && ty.needs_matching_keys() {
                        return None;
                    }
                    let old = match to {
                        Some(current) => Some(current.add_type.as_ref()?),
                        None => None,
                    };
                    ty.statement(target, name, old)
                });
                if let Some((position, sql)) = candidate {
                    migration_bytes += sql.len() + 1;
                    if migration_bytes > migration_limit {
                        return Err(OUTPUT_LIMIT.into());
                    }
                    suggestions.push((position, sql));
                    manual = false;
                }
            }
            summary.manual += usize::from(manual);
            differences.push(Difference {
                component: kind,
                name,
                action,
                source: from.map(Observation::Fact),
                target: to.map(Observation::Fact),
                manual,
            });
        }
    }
    suggestions.sort_by_key(|(position, _)| *position);
    let mut migration = String::with_capacity(migration_bytes);
    for (_, sql) in suggestions {
        migration.push_str(&sql);
        migration.push('\n');
    }
    if allow_add
        && differences.iter().any(|d| {
            d.action == "add"
                && matches!(
                    d.component,
                    Kind::Index | Kind::Constraint | Kind::ForeignKey
                )
        })
    {
        summary.manual -= objects::append(
            source,
            target,
            scope,
            &mut differences,
            &mut migration,
            migration_limit,
        )?;
    }
    let definition_status = match (
        &source.endpoint.definition_sha256,
        &target.endpoint.definition_sha256,
    ) {
        (Some(a), Some(b)) if same && a == b => "equal",
        (Some(_), Some(_)) if same => "different",
        _ => "not compared",
    };
    // A view body or a SQLite CHECK may be visible only in the native
    // definition. Flag unaccounted-for changes to the same named object,
    // without treating a new destination name as a schema difference.
    if definition_status == "different"
        && differences.is_empty()
        && source.endpoint.table == target.endpoint.table
        && source.endpoint.namespace == target.endpoint.namespace
    {
        summary.changed += 1;
        summary.manual += 1;
        differences.push(Difference {
            component: Kind::Table,
            name: "definition_sha256",
            action: "change",
            source: source
                .endpoint
                .definition_sha256
                .as_deref()
                .map(Observation::Fingerprint),
            target: target
                .endpoint
                .definition_sha256
                .as_deref()
                .map(Observation::Fingerprint),
            manual: true,
        });
    }
    let report = Report {
        direction: DIRECTION,
        source: &source.endpoint,
        target: &target.endpoint,
        comparison: if same {
            "Compare exact names and captured metadata in shared catalog categories."
        } else {
            "Different dialects. Compare columns and available primary keys as reported, without type translation."
        },
        definition_status,
        definitions: "Fingerprints include object names and formatting. The report excludes row counts, storage sizes and PostgreSQL catalog IDs.",
        review: "Suggestions cover eligible nullable columns, literal defaults, indexes and constraints. Defaults on new columns may populate existing rows. Check existing rows, schema-wide names, locks, permissions, dependencies and collations before use. No renames are inferred.",
        summary,
        differences,
    };
    Ok((report, migration))
}

fn render(report: &impl Serialize, summary: Summary, migration: String) -> Result<Diff, String> {
    let mut output = Limited {
        data: Vec::new(),
        limit: OUTPUT_BYTES
            .checked_sub(migration.len())
            .ok_or(OUTPUT_LIMIT)?,
    };
    serde_json::to_writer_pretty(&mut output, report).map_err(|_| OUTPUT_LIMIT)?;
    Ok(Diff {
        report: String::from_utf8(output.data).map_err(|_| OUTPUT_LIMIT)?,
        migration: (!migration.is_empty()).then_some(migration),
        added: summary.added,
        removed: summary.removed,
        changed: summary.changed,
        manual: summary.manual,
    })
}

#[cfg(test)]
mod tests;
