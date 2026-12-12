use super::{Dialect, Kind, Scalar, Snapshot, INVALID, SNAPSHOT_LIMIT};
use crate::backend::{
    clickhouse::{ClickHouseStructure, SqlServerCheckState, SqlServerIndexDetails},
    mysql_sessions::MySqlStructure,
    sqlite_session::SqliteStructure,
};
use serde::Serialize;
use std::collections::HashSet;

#[derive(Default, Serialize)]
pub(super) struct Column<'a> {
    pub position: Option<usize>,
    pub data_type: &'a str,
    pub nullable: Option<bool>,
    pub default_expression: Option<&'a str>,
    pub key_member: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collation: Option<(Option<&'a str>, Option<&'a str>)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<u32>,
}

#[derive(Default, Serialize)]
struct Index<'a> {
    columns: Option<&'a [String]>,
    unique: Option<bool>,
    primary: Option<bool>,
    method: Option<&'a str>,
    expression: Option<&'a str>,
    partial: Option<bool>,
    origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_options: Option<&'a [(bool, Option<String>)]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_server: Option<&'a SqlServerIndexDetails>,
}

#[derive(Serialize)]
struct ForeignKey<'a> {
    columns: &'a [String],
    referenced_schema: Option<&'a str>,
    referenced_table: &'a str,
    referenced_columns: &'a [String],
    on_update: Option<&'a str>,
    on_delete: Option<&'a str>,
}

#[derive(Serialize)]
struct Constraint<'a> {
    kind: &'a str,
    definition: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_server: Option<&'a SqlServerCheckState>,
}

impl Snapshot {
    pub(super) fn column(
        &mut self,
        name: &str,
        column: Column<'_>,
        ordinal: usize,
        eligible: bool,
    ) -> Result<(), String> {
        let plain = eligible
            && self.allow_add
            && column.nullable == Some(true)
            && !column.key_member
            && column.generated.is_none()
            && column.identity.is_none()
            && column.comment.is_none()
            && column.hidden.unwrap_or(0) == 0;
        let add_type = if plain {
            Scalar::parse(
                self.endpoint.engine,
                column.data_type,
                ordinal,
                column.default_expression,
            )
        } else {
            None
        };
        self.insert(Kind::Column, name, &column, add_type)
    }

    pub fn sqlite(namespace: &str, table: &str, data: &SqliteStructure) -> Result<Self, String> {
        use Kind::*;
        // The SQLite reader caps each pragma. At a cap we cannot distinguish
        // the last row of the catalog from a cut in the middle of a key.
        if [
            data.columns.len(),
            data.indexes.len(),
            data.foreign_keys.len(),
            data.triggers.len(),
        ]
        .iter()
        .any(|&n| n >= 2000)
            || data
                .indexes
                .iter()
                .any(|idx| idx.columns.len() >= 2000 || idx.key_options.len() >= 2000)
            || data
                .indexes
                .iter()
                .map(|idx| idx.columns.len())
                .sum::<usize>()
                > 65536
            || data
                .foreign_keys
                .iter()
                .any(|fk| fk.columns.len() != fk.referenced.len())
            || data
                .foreign_keys
                .iter()
                .map(|fk| fk.columns.len())
                .sum::<usize>()
                >= 2000
        {
            return Err(
                "SQLite metadata reached its capture limit. A full comparison is unavailable"
                    .into(),
            );
        }
        let definition = data.definition.as_deref();
        if definition.is_some_and(truncated)
            || data
                .triggers
                .iter()
                .any(|t| t.definition.as_deref().is_some_and(truncated))
        {
            return Err("SQLite returned a truncated definition".into());
        }
        let regular = data.kind == "table"
            && definition.is_some_and(|sql| {
                let mut words = sql.split_ascii_whitespace();
                words
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("CREATE"))
                    && words
                        .next()
                        .is_some_and(|s| s.eq_ignore_ascii_case("TABLE"))
            });
        let mut snapshot = Self::new(
            Dialect::Sqlite,
            namespace,
            table,
            &[Table, Column, PrimaryKey, Index, ForeignKey, Trigger],
            &[
                "SQLite reports declared types and NOT NULL flags.",
                "CHECK clauses, collations and generated expressions are unavailable.",
                "Index expressions and partial predicates are unavailable.",
                "Foreign keys use local pragma identifiers instead of stable names.",
            ],
            definition,
            regular,
        )?;
        snapshot.record(Table, "kind", &data.kind)?;
        let linked = data
            .foreign_keys
            .iter()
            .flat_map(|fk| &fk.columns)
            .chain(
                data.indexes
                    .iter()
                    .filter(|idx| idx.unique)
                    .flat_map(|idx| &idx.columns),
            )
            .collect::<HashSet<_>>();
        let mut primary = Vec::new();
        for (i, c) in data.columns.iter().enumerate() {
            if c.primary_key > 0 {
                primary.push((c.primary_key, c.name.as_str()));
            }
            snapshot.column(
                &c.name,
                self::Column {
                    position: Some(i + 1),
                    data_type: &c.declared_type,
                    nullable: Some(!c.not_null),
                    default_expression: c.default_value.as_deref(),
                    key_member: c.primary_key > 0,
                    hidden: Some(c.hidden),
                    ..Default::default()
                },
                i,
                !linked.contains(&c.name),
            )?;
        }
        if !primary.is_empty() {
            primary.sort_by_key(|p| p.0);
            if primary
                .iter()
                .enumerate()
                .any(|(i, p)| p.0 as usize != i + 1)
            {
                return Err(INVALID.into());
            }
            let columns = primary
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>();
            snapshot.record(PrimaryKey, "primary", &columns)?;
        }
        for idx in &data.indexes {
            snapshot.record(
                Index,
                &idx.name,
                &self::Index {
                    columns: Some(&idx.columns),
                    unique: Some(idx.unique),
                    primary: Some(idx.origin == "pk"),
                    origin: Some(&idx.origin),
                    partial: Some(idx.partial),
                    key_options: Some(&idx.key_options),
                    ..Default::default()
                },
            )?;
        }
        for fk in &data.foreign_keys {
            snapshot.record(
                ForeignKey,
                &fk.id.to_string(),
                &self::ForeignKey {
                    columns: &fk.columns,
                    referenced_schema: None,
                    referenced_table: &fk.table,
                    referenced_columns: &fk.referenced,
                    on_delete: Some(&fk.on_delete),
                    on_update: Some(&fk.on_update),
                },
            )?;
        }
        for t in &data.triggers {
            snapshot.record(Trigger, &t.name, &t.definition)?;
        }
        snapshot.complete()
    }

    pub fn mysql(namespace: &str, table: &str, data: &MySqlStructure) -> Result<Self, String> {
        use Kind::*;
        if data.primary_key.len() > 4096
            || data.constraints.len() > 16384
            || data.columns.len() > 4096
            || data.indexes.len() > 16384
            || data.foreign_keys.len() > 16384
            || data
                .indexes
                .iter()
                .map(|idx| idx.columns.len())
                .sum::<usize>()
                > 65536
            || data
                .foreign_keys
                .iter()
                .map(|fk| fk.columns.len())
                .sum::<usize>()
                > 65536
            || data.indexes.iter().any(|idx| idx.columns.len() > 4096)
            || data.foreign_keys.iter().any(|fk| {
                fk.columns.len() > 4096 || fk.columns.len() != fk.referenced_columns.len()
            })
        {
            return Err(INVALID.into());
        }
        let mut snapshot = Self::new(
            Dialect::Mysql,
            namespace,
            table,
            &[Column, PrimaryKey, Index, ForeignKey, Constraint],
            &[
                "MySQL and MariaDB share this capture.",
                "Object kind, column collations and AUTO_INCREMENT are unavailable.",
                "Generation expressions, trigger definitions and engine options are unavailable.",
                "Suggestions require a key or index to establish base-table status.",
            ],
            None,
            !data.primary_key.is_empty() || !data.indexes.is_empty(),
        )?;
        if !data.primary_key.is_empty() {
            snapshot.record(PrimaryKey, "primary", &data.primary_key)?;
        }
        for idx in &data.indexes {
            snapshot.record(
                Index,
                &idx.name,
                &self::Index {
                    columns: Some(&idx.columns),
                    unique: Some(idx.unique),
                    primary: Some(idx.primary),
                    method: idx.method.as_deref(),
                    ..Default::default()
                },
            )?;
        }
        for fk in &data.foreign_keys {
            snapshot.record(
                ForeignKey,
                &fk.name,
                &self::ForeignKey {
                    columns: &fk.columns,
                    referenced_schema: Some(&fk.referenced_schema),
                    referenced_table: &fk.referenced_table,
                    referenced_columns: &fk.referenced_columns,
                    on_update: fk.on_update.as_deref(),
                    on_delete: fk.on_delete.as_deref(),
                },
            )?;
        }
        for c in &data.constraints {
            snapshot.record(
                Constraint,
                &c.name,
                &self::Constraint {
                    kind: &c.kind,
                    definition: &c.definition,
                    sql_server: None,
                },
            )?;
        }
        let linked = data
            .foreign_keys
            .iter()
            .flat_map(|fk| &fk.columns)
            .chain(
                data.indexes
                    .iter()
                    .filter(|idx| idx.unique || idx.primary)
                    .flat_map(|idx| &idx.columns),
            )
            .collect::<HashSet<_>>();
        for (i, c) in data.columns.iter().enumerate() {
            snapshot.column(
                &c.name,
                self::Column {
                    position: Some(i + 1),
                    data_type: &c.data_type,
                    nullable: Some(c.nullable),
                    default_expression: c.default_value.as_deref(),
                    generated: c.generated.as_deref(),
                    key_member: c.primary_key || data.primary_key.contains(&c.name),
                    ..Default::default()
                },
                i,
                !linked.contains(&c.name),
            )?;
        }
        snapshot.complete()
    }

    // Collection suggestions require matching partition and clustering
    // definitions, including the member types. A shared name isn't enough.
    pub(super) fn same_cql_keys(&self, other: &Self) -> bool {
        #[derive(serde::Deserialize)]
        struct Membership {
            key_member: bool,
        }
        let key = |kind, name: &str| {
            let left = self.items.get(&kind).and_then(|items| items.get(name));
            let right = other.items.get(&kind).and_then(|items| items.get(name));
            left.map(|fact| &fact.data) == right.map(|fact| &fact.data)
        };
        key(Kind::PartitionKey, "partition")
            && key(Kind::ClusteringKey, "clustering")
            && self.items[&Kind::Column].iter().all(|(name, fact)| {
                serde_json::from_slice::<Membership>(&fact.data)
                    .is_ok_and(|member| !member.key_member || key(Kind::Column, name))
            })
    }

    pub fn tabular(
        engine: &str,
        namespace: &str,
        table: &str,
        data: &ClickHouseStructure,
    ) -> Result<Self, String> {
        use Kind::*;
        let ddl = Some(data.ddl.as_str());
        if data.ddl.len() > super::SNAPSHOT_BYTES
            || data.columns.len() > 16384
            || data.sorting_key.len() > 16384
        {
            return Err(SNAPSHOT_LIMIT.into());
        }
        let partition = partition_count(data);
        let mut snapshot = match engine {
            "ClickHouse" => Self::new(
                Dialect::ClickHouse,
                namespace,
                table,
                &[
                    Table,
                    Column,
                    SortingKey,
                    PartitionKey,
                    SamplingKey,
                    Index,
                    Constraint,
                ],
                &[
                    "Sorting keys do not imply uniqueness. Indexes are data-skipping indexes.",
                    "An empty CHECK list can also mean the server did not expose constraints.",
                    "Codecs, TTL, projections, engine arguments and comments are unavailable.",
                ],
                ddl,
                matches!(
                    data.engine.as_str(),
                    "MergeTree"
                        | "ReplacingMergeTree"
                        | "SummingMergeTree"
                        | "AggregatingMergeTree"
                        | "CollapsingMergeTree"
                        | "VersionedCollapsingMergeTree"
                        | "Memory"
                ),
            )?,
            "SQL Server" => Self::new(
                Dialect::SqlServer,
                namespace,
                table,
                &[Table, Column, PrimaryKey, Index, Constraint],
                &[
                    "Column types include identity, nullability, masking and encryption flags. Key identities are not compared.",
                    "Computed expressions share the default-expression field.",
                    "Only visible CHECK definitions are included as constraints.",
                    "Foreign keys, triggers, collations and permissions are unavailable.",
                    "Identity seeds and index filter expressions are unavailable.",
                ],
                ddl,
                data.engine == "USER TABLE",
            )?,
            "Cassandra" => Self::new(
                Dialect::Cassandra,
                namespace,
                table,
                &[Column, PartitionKey, ClusteringKey, Index],
                &[
                    "Partition and clustering keys are distinct. Other columns can be absent.",
                    "Table options, default TTL and dropped columns are unavailable.",
                    "Verify both objects are base tables. View status is unavailable.",
                    "Static additions require matching partition and clustering keys. Counter tables require manual review.",
                ],
                ddl,
                partition.is_some()
                    && data.engine == "Cassandra"
                    && !data
                        .columns
                        .iter()
                        .any(|c| c.type_name.starts_with("counter")),
            )?,
            _ => return Err("Unsupported table comparison dialect".into()),
        };
        let dialect = snapshot.endpoint.engine;
        if dialect != Dialect::Cassandra {
            snapshot.record(Table, "kind", &data.engine)?;
        }
        if !data.sorting_key.is_empty() {
            let (kind, name) = match dialect {
                Dialect::ClickHouse => (SortingKey, "sorting"),
                Dialect::SqlServer => (PrimaryKey, "primary"),
                _ => (ClusteringKey, "clustering"),
            };
            snapshot.record(kind, name, &data.sorting_key)?;
        }
        if let Some(partition) = &data.partition_by {
            snapshot.record(PartitionKey, "partition", partition)?;
        }
        if let Some(sample) = &data.sample_by {
            snapshot.record(SamplingKey, "sampling", sample)?;
        }
        for idx in &data.skip_indexes {
            snapshot.record(
                Index,
                &idx.name,
                &self::Index {
                    expression: Some(&idx.expression),
                    method: Some(&idx.kind),
                    sql_server: data.sql_indexes.get(&idx.name),
                    ..Default::default()
                },
            )?;
        }
        for (name, definition) in &data.constraints {
            snapshot.record(
                Constraint,
                name,
                &self::Constraint {
                    kind: "CHECK",
                    definition,
                    sql_server: data.sql_checks.get(name),
                },
            )?;
        }
        for (i, c) in data.columns.iter().enumerate() {
            let ty = c.type_name.as_str();
            let mut column = self::Column {
                position: Some(i + 1),
                data_type: ty,
                default_expression: c.default.as_deref(),
                key_member: c.in_sorting_key,
                ..Default::default()
            };
            match dialect {
                Dialect::ClickHouse => {
                    column.nullable = Some(
                        ty.starts_with("Nullable(") || ty.starts_with("LowCardinality(Nullable("),
                    );
                    column.key_member |= data.sorting_key.contains(&c.name);
                }
                Dialect::SqlServer => {
                    column.nullable = Some(!ty.ends_with(" NOT NULL"));
                    column.key_member |= data.sorting_key.contains(&c.name);
                    if ty.contains(" IDENTITY") {
                        column.identity = Some("identity");
                    }
                }
                Dialect::Cassandra => {
                    column.position = None;
                    column.key_member |= partition.is_some_and(|count| i < count);
                    column.nullable = partition.map(|_| !column.key_member);
                }
                _ => unreachable!(),
            }
            // A generated ADD must never drop the protection applied by
            // the source database or copy a server-managed column as plain data.
            let eligible = dialect != Dialect::SqlServer
                || ![" ENCRYPTED ", " MASKED", " GENERATED ALWAYS", " HIDDEN"]
                    .iter()
                    .any(|marker| ty.contains(marker));
            snapshot.column(&c.name, column, i, eligible)?;
        }
        snapshot.complete()
    }
}

fn truncated(ddl: &str) -> bool {
    ddl.ends_with("-- definition truncated")
}

// The CQL reader emits the partition columns first, in key order, and
// quotes each as a separate identifier. Do not split embedded commas.
fn partition_count(data: &ClickHouseStructure) -> Option<usize> {
    let mut remaining = data.partition_by.as_deref()?;
    for (i, c) in data.columns.iter().enumerate() {
        if !super::name_ok(&c.name) {
            return None;
        }
        remaining = remaining.strip_prefix(crate::quote_double(&c.name).as_str())?;
        if remaining.is_empty() {
            return Some(i + 1);
        }
        remaining = remaining.strip_prefix(", ")?;
    }
    None
}
