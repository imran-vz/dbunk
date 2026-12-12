//! Source-only indexes and constraints. All names must resolve to unambiguous
//! target columns, including any that the preceding column preview will add.
//! Never copy SQL fragments from catalog results into a migration.
mod check;
mod cql;
mod foreign;
mod indexes;
mod tokens;

use super::{folds_names, suggest, Dialect, Difference, Kind, Observation, Snapshot, OUTPUT_LIMIT};
use crate::{backend::clickhouse::quote_identifier, quote_backtick, quote_double};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PARTS: usize = 32;
const MAX_TEXT: usize = 16 * 1024;

fn normalized(db: Dialect, name: &str) -> String {
    if folds_names(db) {
        name.to_lowercase()
    } else {
        name.into()
    }
}

fn scoped(db: Dialect, kind: Kind) -> bool {
    matches!(
        (db, kind),
        (
            Dialect::Postgres | Dialect::Sqlite | Dialect::Cassandra,
            Kind::Index
        ) | (
            Dialect::Mysql | Dialect::SqlServer,
            Kind::Constraint | Kind::ForeignKey
        )
    )
}

/// Some engines share an index or constraint namespace across tables.
/// Check every selected destination object, not just its matching table.
#[derive(Default)]
pub(super) struct Scope {
    blocked: BTreeSet<String>,
    parents: BTreeMap<String, foreign::Parent>,
}

impl Scope {
    pub(super) fn for_tables<'a>(
        source: impl Iterator<Item = &'a Snapshot>,
        target: impl Iterator<Item = &'a Snapshot>,
    ) -> Self {
        let source = source.collect::<Vec<_>>();
        let target = target.collect::<Vec<_>>();
        let mut scope = Self {
            parents: foreign::parents(&source, &target),
            ..Self::default()
        };

        let mut seen = BTreeSet::new();
        for (table, existing) in source
            .into_iter()
            .map(|table| (table, false))
            .chain(target.into_iter().map(|table| (table, true)))
        {
            let db = table.endpoint.engine;
            if existing && matches!(db, Dialect::Postgres | Dialect::Sqlite | Dialect::SqlServer) {
                scope.blocked.insert(normalized(db, &table.endpoint.table));
            }
            for (&kind, items) in &table.items {
                if !scoped(db, kind) {
                    continue;
                }
                for name in items.keys() {
                    let key = normalized(db, name);
                    if existing || !seen.insert(key.clone()) {
                        scope.blocked.insert(key);
                    }
                }
            }
        }
        scope
    }
}

#[derive(Deserialize)]
struct Column {
    data_type: String,
    key_member: bool,
    #[serde(default)]
    hidden: u32,
    generated: Option<String>,
    default_expression: Option<String>,
}

struct Plan<'a> {
    source: &'a Snapshot,
    db: Dialect,
    table: String,
    namespace: String,
    qualified: String,
    columns: BTreeMap<&'a str, Column>,
    blocked: BTreeSet<String>,
    existing: BTreeSet<(Kind, [u8; 32])>,
}

// Equivalent objects under another name need manual review. PostgreSQL
// includes the object name in its catalog SQL. Schema names vary by side.
fn signature(db: Dialect, kind: Kind, data: &[u8]) -> Option<[u8; 32]> {
    if db != Dialect::Postgres && kind != Kind::ForeignKey {
        return Some(Sha256::digest(data).into());
    }
    let mut item: Value = serde_json::from_slice(data).ok()?;
    let fields = item.as_object_mut()?;
    fields.remove("name");
    if kind == Kind::Index {
        fields.remove("definition");
    }
    if kind == Kind::ForeignKey {
        for name in [
            "source_schema",
            "source_table",
            "target_schema",
            "referenced_schema",
        ] {
            fields.remove(name);
        }
    }
    Some(Sha256::digest(serde_json::to_vec(&item).ok()?).into())
}

pub(super) fn quote(db: Dialect, name: &str) -> String {
    match db {
        Dialect::Mysql => quote_backtick(name),
        Dialect::ClickHouse => quote_identifier(name),
        Dialect::SqlServer => format!("[{}]", name.replace(']', "]]")),
        _ => quote_double(name),
    }
}

impl<'a> Plan<'a> {
    fn new(source: &'a Snapshot, target: &Snapshot, changes: &[Difference<'a>]) -> Option<Self> {
        let db = source.endpoint.engine;
        let dest = &target.endpoint;
        if !suggest::eligible_target(db, &dest.namespace, &dest.table) {
            return None;
        }
        let table = quote(db, &dest.table);
        let namespace = quote(db, &dest.namespace);
        let qualified = format!("{namespace}.{table}");
        if db == Dialect::ClickHouse
            && source.items.get(&Kind::Table)?.get("kind")?.data
                != target.items.get(&Kind::Table)?.get("kind")?.data
        {
            return None;
        }
        let approved = changes
            .iter()
            .filter(|c| c.component == Kind::Column && !c.manual)
            .map(|c| c.name)
            .collect::<BTreeSet<_>>();
        let mut columns = BTreeMap::new();
        let mut blocked = BTreeSet::new();
        let mut existing = BTreeSet::new();
        for kind in [
            Kind::Column,
            Kind::Index,
            Kind::Constraint,
            Kind::ForeignKey,
        ] {
            let left = source.items.get(&kind);
            let right = target.items.get(&kind);
            let mut spellings = BTreeSet::new();
            let mut ambiguous = BTreeSet::new();
            for name in left
                .into_iter()
                .chain(right)
                .flat_map(|map| map.keys())
                .collect::<BTreeSet<_>>()
            {
                let key = normalized(db, name);
                if !spellings.insert(key.clone()) {
                    ambiguous.insert(key);
                }
            }
            if kind != Kind::Column {
                blocked.extend(ambiguous);
                for fact in right.into_iter().flat_map(|items| items.values()) {
                    existing.insert((kind, signature(db, kind, &fact.data)?));
                }
                blocked.extend(
                    right
                        .into_iter()
                        .flat_map(|items| items.keys())
                        .map(|name| normalized(db, name)),
                );
                continue;
            }
            for (name, item) in left? {
                if ambiguous.contains(&normalized(db, name)) || !suggest::identifier(db, name) {
                    continue;
                }
                let identical = right?.get(name).is_some_and(|old| old.data == item.data);
                if !identical && !approved.contains(name.as_str()) {
                    continue;
                }
                let column: Column = serde_json::from_slice(&item.data).ok()?;
                if column.hidden != 0
                    || column.generated.is_some()
                    || column.data_type.len() > 256
                    || (db == Dialect::SqlServer
                        && (column
                            .default_expression
                            .as_deref()
                            .is_some_and(|d| d.starts_with("AS "))
                            || [" ENCRYPTED ", " MASKED", " HIDDEN", " GENERATED ALWAYS"]
                                .iter()
                                .any(|flag| column.data_type.contains(flag))))
                {
                    continue;
                }
                columns.insert(name.as_str(), column);
            }
        }
        Some(Self {
            source,
            db,
            table,
            namespace,
            qualified,
            columns,
            blocked,
            existing,
        })
    }

    fn column(&self, name: &str) -> Option<String> {
        self.columns
            .contains_key(name)
            .then(|| quote(self.db, name))
    }

    fn statement(&self, diff: &Difference<'_>, scope: &Scope) -> Option<(String, Option<Kind>)> {
        if diff.action != "add"
            || !matches!(
                diff.component,
                Kind::Index | Kind::Constraint | Kind::ForeignKey
            )
            || !suggest::identifier(self.db, diff.name)
        {
            return None;
        }
        let key = normalized(self.db, diff.name);
        if self.blocked.contains(&key) || scope.blocked.contains(&key) {
            return None;
        }
        let Observation::Fact(fact) = diff.source.as_ref()? else {
            return None;
        };
        if fact.data.len() > MAX_TEXT
            || self.existing.contains(&(
                diff.component,
                signature(self.db, diff.component, &fact.data)?,
            ))
        {
            return None;
        }
        let data: Value = serde_json::from_slice(&fact.data).ok()?;
        match diff.component {
            Kind::Index => Some((self.index(diff.name, &data)?, None)),
            Kind::Constraint => Some((
                self.check(diff.name, &data)?,
                (self.db == Dialect::Postgres && data["kind"] == "unique").then_some(Kind::Index),
            )),
            Kind::ForeignKey => Some((
                self.foreign(diff.name, &data, scope)?,
                (self.db == Dialect::Postgres).then_some(Kind::Constraint),
            )),
            _ => None,
        }
    }
}

pub(super) fn append<'a>(
    source: &'a Snapshot,
    target: &Snapshot,
    scope: &Scope,
    changes: &mut [Difference<'a>],
    migration: &mut String,
    limit: usize,
) -> Result<usize, String> {
    let Some(plan) = Plan::new(source, target, changes) else {
        return Ok(0);
    };
    let mut count = 0;
    let mut backing = BTreeSet::new();
    for diff in changes.iter_mut() {
        if let Some((sql, companion)) = plan.statement(diff, scope) {
            if sql.len() + 1 > limit - migration.len() {
                return Err(OUTPUT_LIMIT.into());
            }
            migration.push_str(&sql);
            migration.push('\n');
            // PostgreSQL reports a UNIQUE constraint's backing index and
            // each FK's generic constraint as separate catalog observations.
            if let Some(kind) = companion {
                backing.insert((kind, diff.name));
            }
            diff.manual = false;
            count += 1;
        }
    }
    for diff in changes {
        if diff.action == "add" && diff.manual && backing.contains(&(diff.component, diff.name)) {
            diff.manual = false;
            count += 1;
        }
    }
    Ok(count)
}
