//! Restrict foreign keys to existing primary keys in the selected namespace.
//! Never guess a parent on another connection or reproduce cascading actions.
use super::{
    normalized, quote, suggest, Column, Dialect, Kind, Plan, Scope, Snapshot, Value, MAX_PARTS,
    MAX_TEXT,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Parent {
    table: String,
    keys: Vec<(String, String)>,
}

fn primary(table: &Snapshot) -> Option<Vec<String>> {
    let fact = table.items.get(&Kind::PrimaryKey)?.get("primary")?;
    if fact.data.len() > MAX_TEXT {
        return None;
    }
    let key: Value = serde_json::from_slice(&fact.data).ok()?;
    let names = match table.endpoint.engine {
        Dialect::Postgres if !key.get("deferrable")?.as_bool()? => key
            .get("columns")?
            .as_array()?
            .iter()
            .map(|column| Some(column.get("name")?.as_str()?.to_owned()))
            .collect::<Option<Vec<_>>>()?,
        Dialect::Mysql => serde_json::from_value(key).ok()?,
        _ => return None,
    };
    (1..=MAX_PARTS).contains(&names.len()).then_some(names)
}

fn parent(source: &Snapshot, target: &Snapshot) -> Option<Parent> {
    let db = source.endpoint.engine;
    let table = &target.endpoint.table;
    if source.endpoint.engine != target.endpoint.engine
        || !source.allow_add
        || !target.allow_add
        || !suggest::eligible_target(db, &target.endpoint.namespace, table)
    {
        return None;
    }
    let columns = primary(source)?;
    if columns != primary(target)? {
        return None;
    }
    let mut keys = Vec::new();
    for name in columns {
        let left = &source.items.get(&Kind::Column)?.get(&name)?.data;
        let right = &target.items.get(&Kind::Column)?.get(&name)?.data;
        if left != right || !suggest::identifier(db, &name) {
            return None;
        }
        let column: Column = serde_json::from_slice(left).ok()?;
        if !column.key_member
            || column.generated.is_some()
            || !matches!(
                column.data_type.split(['(', ' ']).next()?,
                "integer" | "smallint" | "bigint" | "int" | "tinyint" | "mediumint" | "uuid"
            )
        {
            return None;
        }
        keys.push((name, column.data_type));
    }
    Some(Parent {
        table: quote(db, table),
        keys,
    })
}

pub(super) fn parents(source: &[&Snapshot], target: &[&Snapshot]) -> BTreeMap<String, Parent> {
    let mut parents = BTreeMap::new();
    for left in source {
        let db = left.endpoint.engine;
        if !matches!(db, Dialect::Mysql | Dialect::Postgres) {
            continue;
        }
        let name = &left.endpoint.table;
        let right = if source.len() == 1 && target.len() == 1 {
            target[0]
        } else {
            let Some(right) = target.iter().find(|s| s.endpoint.table == *name) else {
                continue;
            };
            if db == Dialect::Mysql
                && source.iter().chain(target).any(|s| {
                    s.endpoint.table != *name
                        && normalized(db, &s.endpoint.table) == normalized(db, name)
                })
            {
                continue;
            }
            right
        };
        if let Some(key) = parent(left, right) {
            parents.insert(name.clone(), key);
        }
    }
    parents
}

fn action(value: &str) -> Option<&'static str> {
    match value {
        "NO ACTION" | "no_action" => Some("NO ACTION"),
        "RESTRICT" | "restrict" => Some("RESTRICT"),
        _ => None,
    }
}

impl Plan<'_> {
    pub(super) fn foreign(&self, name: &str, data: &Value, scope: &Scope) -> Option<String> {
        let source = &self.source.endpoint;
        let columns = data.get("columns")?.as_array()?;
        let (prefix, table) = match self.db {
            Dialect::Postgres => {
                if data.get("source_schema")?.as_str()? != source.namespace
                    || data.get("source_table")?.as_str()? != source.table
                    || data.get("target_schema")?.as_str()? != source.namespace
                    || data.get("match_type")? != "SIMPLE"
                    || !data.get("validated")?.as_bool()?
                    || data.get("deferrable")?.as_bool()?
                    || data.get("initially_deferred")?.as_bool()?
                {
                    return None;
                }
                let constraint = &self.source.items.get(&Kind::Constraint)?.get(name)?.data;
                if constraint.len() > MAX_TEXT {
                    return None;
                }
                let detail: Value = serde_json::from_slice(constraint).ok()?;
                if detail["kind"] != "foreign key"
                    || detail["validated"] != true
                    || detail
                        .get("definition")?
                        .as_str()?
                        .to_ascii_uppercase()
                        .contains("NOT ENFORCED")
                {
                    return None;
                }
                ("ONLY ", data.get("target_table")?.as_str()?)
            }
            Dialect::Mysql => {
                if data.get("referenced_schema")?.as_str()? != source.namespace
                    || data.get("referenced_columns")?.as_array()?.len() != columns.len()
                {
                    return None;
                }
                ("", data.get("referenced_table")?.as_str()?)
            }
            _ => return None,
        };
        let parent = scope.parents.get(table)?;
        if parent.keys.len() != columns.len() {
            return None;
        }
        let mut seen = BTreeSet::new();
        let mut child = Vec::new();
        let mut referenced = Vec::new();
        for (i, (pair, (primary, ty))) in columns.iter().zip(&parent.keys).enumerate() {
            let (local, foreign) = if self.db == Dialect::Postgres {
                (pair.get("source")?.as_str()?, pair.get("target")?.as_str()?)
            } else {
                (
                    pair.as_str()?,
                    data.get("referenced_columns")?.get(i)?.as_str()?,
                )
            };
            if foreign != primary
                || self.columns.get(local)?.data_type != *ty
                || !seen.insert(local)
            {
                return None;
            }
            child.push(self.column(local)?);
            referenced.push(quote(self.db, foreign));
        }
        let update = action(data.get("on_update")?.as_str()?)?;
        let delete = action(data.get("on_delete")?.as_str()?)?;
        Some(format!("ALTER TABLE {prefix}{} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {}.{} ({}) ON UPDATE {update} ON DELETE {delete};",
            self.qualified,quote(self.db,name),child.join(", "),self.namespace,parent.table,referenced.join(", ")))
    }
}
