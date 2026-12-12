//! PostgreSQL object and attribute numbers are local catalog identities.
//! Keep names, key order, definitions, security and inheritance metadata.
use super::{capture::Column, encode, name_ok, Dialect, Kind, Snapshot, INVALID, SNAPSHOT_LIMIT};
use crate::backend::table_structure::{
    StructureGeneratedKind, StructureIdentityKind, StructureRelationKind, TableStructureSnapshot,
};
use serde::Serialize;
use serde_json::Value;

impl Snapshot {
    pub fn postgres(
        namespace: &str,
        table: &str,
        data: &TableStructureSnapshot,
    ) -> Result<Self, String> {
        if namespace != data.schema || table != data.table || data.checked_heap_bytes().is_none() {
            return Err(INVALID.into());
        }
        let mut snapshot = Self::new(
            Dialect::Postgres,
            namespace,
            table,
            &[
                Kind::Table,
                Kind::Column,
                Kind::PrimaryKey,
                Kind::PartitionKey,
                Kind::Index,
                Kind::Constraint,
                Kind::ForeignKey,
                Kind::InboundForeignKey,
                Kind::Trigger,
                Kind::Policy,
                Kind::Privileges,
                Kind::Rule,
                Kind::Parent,
                Kind::Partition,
            ],
            &[
                "Relation and attribute IDs, capture time and server version are excluded.",
                "Definitions and expressions are compared verbatim.",
                "Trigger functions, roles and user-defined types are referenced by name only.",
            ],
            None,
            data.kind == StructureRelationKind::Table
                && !data.is_partition
                && data.parents.is_empty()
                && data.partitions.is_empty(),
        )?;
        snapshot.record(Kind::Table, "kind", &data.kind)?;
        snapshot.record(Kind::Table, "owner", &data.owner)?;
        snapshot.record(Kind::Table, "comment", &data.comment)?;
        snapshot.record(Kind::Table, "row_security", &data.row_security)?;
        snapshot.record(Kind::Table, "is_partition", &data.is_partition)?;
        snapshot.record(Kind::Table, "partition_bound", &data.partition_bound)?;
        if let Some(partition) = &data.partition_key {
            snapshot.record(Kind::PartitionKey, "partition", partition)?;
        }
        if let Some(key) = &data.primary_key {
            snapshot.pg(Kind::PrimaryKey, "primary", key)?;
        }
        for key in &data.outbound {
            snapshot.pg(Kind::ForeignKey, &key.name, key)?;
        }
        for key in &data.inbound {
            let name = qualified(&[&key.source_schema, &key.source_table, &key.name])?;
            snapshot.pg(Kind::InboundForeignKey, &name, key)?;
        }
        for index in &data.indexes {
            snapshot.pg(Kind::Index, &index.name, index)?;
        }
        for constraint in &data.constraints {
            snapshot.pg(Kind::Constraint, &constraint.name, constraint)?;
        }
        for trigger in &data.triggers {
            snapshot.pg(Kind::Trigger, &trigger.name, trigger)?;
        }
        for rule in &data.rules {
            snapshot.pg(Kind::Rule, &rule.name, rule)?;
        }
        for policy in &data.policies {
            snapshot.pg(Kind::Policy, &policy.name, policy)?;
        }
        if !data.privileges.is_empty() {
            if data.privileges.len() > 16384 {
                return Err(SNAPSHOT_LIMIT.into());
            }
            let mut grants = data.privileges.iter().collect::<Vec<_>>();
            grants.sort_unstable_by_key(|&grant| {
                (
                    &grant.grantor,
                    &grant.grantee,
                    &grant.privilege,
                    grant.grantable,
                )
            });
            snapshot.record(Kind::Privileges, "grants", &grants)?;
        }
        for parent in &data.parents {
            snapshot.pg(
                Kind::Parent,
                &qualified(&[&parent.schema, &parent.name])?,
                parent,
            )?;
        }
        for part in &data.partitions {
            snapshot.pg(
                Kind::Partition,
                &qualified(&[&part.schema, &part.name])?,
                part,
            )?;
        }
        for (i, c) in data.columns.iter().enumerate() {
            let identity = match c.identity {
                StructureIdentityKind::None => None,
                StructureIdentityKind::Always => Some("always"),
                StructureIdentityKind::ByDefault => Some("by default"),
            };
            let generated = match c.generated {
                StructureGeneratedKind::None => None,
                StructureGeneratedKind::Virtual => Some("virtual"),
                StructureGeneratedKind::Stored => Some("stored"),
            };
            let collation = (c.collation_schema.as_deref(), c.collation_name.as_deref());
            let plain = matches!(
                collation,
                (None, None) | (Some("pg_catalog"), Some("default"))
            ) && !data
                .outbound
                .iter()
                .any(|fk| fk.columns.iter().any(|p| p.source == c.name))
                && !data.indexes.iter().any(|idx| {
                    idx.unique
                        && idx
                            .keys
                            .iter()
                            .any(|k| k.column_name.as_deref() == Some(c.name.as_str()))
                });
            snapshot.column(
                &c.name,
                Column {
                    position: Some(i + 1),
                    data_type: &c.data_type,
                    nullable: Some(c.nullable),
                    default_expression: c.default_expression.as_deref(),
                    key_member: c.primary_key_position.is_some(),
                    generated,
                    identity,
                    comment: c.comment.as_deref(),
                    collation: (collation != (None, None)).then_some(collation),
                    hidden: None,
                },
                i,
                plain,
            )?;
        }
        snapshot.complete()
    }

    fn pg(&mut self, kind: Kind, name: &str, data: &impl Serialize) -> Result<(), String> {
        let bounded = encode(data, self.remaining)?;
        let mut value: Value = serde_json::from_slice(&bounded).map_err(|_| INVALID)?;
        if kind == Kind::Index {
            // The OID itself is local. Its presence distinguishes an index
            // maintained by a constraint from an independently created one.
            value["constraint_backed"] = Value::Bool(!value["constraint_oid"].is_null());
        }
        scrub(&mut value);
        self.record(kind, name, &value)
    }
}

fn qualified(parts: &[&str]) -> Result<String, String> {
    if !parts.iter().all(|name| name_ok(name)) {
        return Err(INVALID.into());
    }
    Ok(parts
        .iter()
        .map(|s| crate::quote_double(s))
        .collect::<Vec<_>>()
        .join("."))
}

fn scrub(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::Object(fields) => {
            fields.retain(|key, _| {
                !matches!(
                    key.as_str(),
                    "oid" | "number" | "column_number" | "target_number" | "source_number"
                ) && !key.ends_with("_oid")
            });
            fields.values_mut().for_each(scrub);
        }
        _ => {}
    }
}
