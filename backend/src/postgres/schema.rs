//! Table structure and schema relationship introspection.

use std::collections::HashMap;

use tokio_postgres::{types::Type, Client, Row};

use crate::{
    ColumnInfo, ConstraintInfo, ForeignKeyInfo, IndexInfo, PolicyCommand, PolicyInfo,
    PrivilegeInfo, RowSecurityInfo, SchemaForeignKey, SchemaRelationships, SchemaTableColumn,
    SchemaTableNode, SchemaTableTrigger, StoredConnection, StructureCapabilities, TableStructure,
    TriggerEnabledState, TriggerInfo,
};

use super::query::{database_error, field, session, snapshot};
use super::relationship_metadata::{
    classify_cardinality, detect_junction_tables, fk_columns_nullable, trigger_enabled,
    trigger_events, trigger_orientation, trigger_timing, unique_set_covers, OutgoingFk,
    RELATIONSHIP_TYPE_FOREIGN_KEY,
};

pub(super) fn fk_action_label(code: &str) -> Option<String> {
    match code {
        "a" => Some("NO ACTION".to_string()),
        "r" => Some("RESTRICT".to_string()),
        "c" => Some("CASCADE".to_string()),
        "n" => Some("SET NULL".to_string()),
        "d" => Some("SET DEFAULT".to_string()),
        _ => None,
    }
}

fn constraint_kind(code: &str) -> &'static str {
    match code {
        "c" => "check",
        "u" => "unique",
        "x" => "exclusion",
        "p" => "primary key",
        "f" => "foreign key",
        _ => "constraint",
    }
}

pub async fn fetch_table_structure(
    connection: &StoredConnection,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    let mut connection = session(connection).await?;
    let tx = snapshot(&mut connection).await?;
    let structure = fetch_table_structure_on(tx.client(), schema, table).await?;
    tx.commit().await.map_err(database_error)?;
    connection.close().await;
    Ok(structure)
}

/// Seeding reuses its session so host selection and role settings cannot
/// change between inspecting a table and writing its rows.
pub(super) async fn fetch_table_structure_on(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<TableStructure, String> {
    let pk_rows = client
        .query_typed(
            r#"
        SELECT kcu.column_name::text AS column_name
        FROM information_schema.table_constraints tc
        JOIN information_schema.key_column_usage kcu
          ON tc.constraint_name = kcu.constraint_name
         AND tc.table_schema = kcu.table_schema
         AND tc.table_name = kcu.table_name
        WHERE tc.constraint_type = 'PRIMARY KEY'
          AND tc.table_schema = $1
          AND tc.table_name = $2
        ORDER BY kcu.ordinal_position
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let primary_key_cols: Vec<String> = pk_rows
        .iter()
        .map(|row| field(row, "column_name"))
        .collect::<Result<_, _>>()?;

    let column_rows = client
        .query_typed(
            r#"
        SELECT c.column_name::text AS column_name,
               data_type::text AS data_type,
               format_type(a.atttypid, a.atttypmod) AS formatted_type,
               is_nullable::text AS is_nullable,
               column_default::text AS column_default,
               CASE WHEN coalesce(pg_catalog.to_jsonb(a)->>'attgenerated', '') <> '' THEN 'GENERATED'
                    WHEN a.attidentity = 'a' THEN 'IDENTITY ALWAYS'
                    WHEN a.attidentity = 'd' THEN 'IDENTITY BY DEFAULT'
               END AS derivation_kind,
               ordinal_position::int AS ordinal_position,
               character_maximum_length::int AS character_maximum_length,
               numeric_precision::int AS numeric_precision,
               numeric_scale::int AS numeric_scale
        FROM information_schema.columns c
        JOIN pg_namespace n ON n.nspname = c.table_schema
        JOIN pg_class t ON t.relnamespace = n.oid AND t.relname = c.table_name
        JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = c.ordinal_position
        WHERE c.table_schema = $1 AND c.table_name = $2
        ORDER BY ordinal_position
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let mut columns = Vec::with_capacity(column_rows.len());
    for row in column_rows {
        let name: String = field(&row, "column_name")?;
        let data_type: String = field(&row, "data_type")?;
        let is_nullable: String = field(&row, "is_nullable")?;
        let default_value = field(&row, "column_default")?;
        let ordinal_position = field(&row, "ordinal_position")?;
        let char_len: Option<i32> = field(&row, "character_maximum_length")?;
        let numeric_precision: Option<i32> = field(&row, "numeric_precision")?;
        let numeric_scale: Option<i32> = field(&row, "numeric_scale")?;

        let rendered_type = match data_type.as_str() {
            "character varying" => match char_len {
                Some(len) => format!("varchar({})", len),
                None => "varchar".to_string(),
            },
            "character" => match char_len {
                Some(len) => format!("char({})", len),
                None => "char".to_string(),
            },
            "numeric" => match (numeric_precision, numeric_scale) {
                (Some(p), Some(s)) if s != 0 => format!("numeric({},{})", p, s),
                (Some(p), _) => format!("numeric({})", p),
                _ => "numeric".to_string(),
            },
            "USER-DEFINED" | "ARRAY" => field(&row, "formatted_type")?,
            other => other.to_string(),
        };

        columns.push(ColumnInfo {
            name: name.clone(),
            data_type: rendered_type,
            nullable: is_nullable.eq_ignore_ascii_case("YES"),
            default_value,
            is_primary_key: primary_key_cols.iter().any(|pk| pk == &name),
            ordinal_position,
            derivation_kind: field(&row, "derivation_kind")?,
        });
    }

    let fk_rows = client
        .query_typed(
            r#"
        SELECT con.conname::text AS name,
               nsp_ref.nspname::text AS referenced_schema,
               cls_ref.relname::text AS referenced_table,
               con.confupdtype::text AS on_update,
               con.confdeltype::text AS on_delete,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.conrelid AND att.attnum = u.attnum
               ) AS columns,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.confkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.confrelid AND att.attnum = u.attnum
               ) AS referenced_columns
        FROM pg_constraint con
        JOIN pg_class cls ON cls.oid = con.conrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        JOIN pg_class cls_ref ON cls_ref.oid = con.confrelid
        JOIN pg_namespace nsp_ref ON nsp_ref.oid = cls_ref.relnamespace
        WHERE con.contype = 'f'
          AND nsp.nspname = $1
          AND cls.relname = $2
        ORDER BY con.conname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let mut foreign_keys = Vec::with_capacity(fk_rows.len());
    for row in fk_rows {
        foreign_keys.push(ForeignKeyInfo {
            name: field(&row, "name")?,
            columns: field(&row, "columns")?,
            referenced_schema: field(&row, "referenced_schema")?,
            referenced_table: field(&row, "referenced_table")?,
            referenced_columns: field(&row, "referenced_columns")?,
            on_update: fk_action_label(&field::<String>(&row, "on_update")?),
            on_delete: fk_action_label(&field::<String>(&row, "on_delete")?),
        });
    }

    let index_rows = client
        .query_typed(
            r#"
        SELECT i.relname::text AS index_name,
               ix.indisunique AS is_unique,
               ix.indisprimary AS is_primary,
               am.amname::text AS method,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(ix.indkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = ix.indrelid AND att.attnum = u.attnum
               ) AS columns
        FROM pg_class t
        JOIN pg_index ix ON t.oid = ix.indrelid
        JOIN pg_class i ON i.oid = ix.indexrelid
        JOIN pg_am am ON am.oid = i.relam
        JOIN pg_namespace n ON n.oid = t.relnamespace
        WHERE n.nspname = $1 AND t.relname = $2
        ORDER BY i.relname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let mut indexes = Vec::with_capacity(index_rows.len());
    for row in index_rows {
        indexes.push(IndexInfo {
            name: field(&row, "index_name")?,
            // An expression-only index has no plain attribute names.
            columns: field::<Option<Vec<String>>>(&row, "columns")?.unwrap_or_default(),
            is_unique: field(&row, "is_unique")?,
            is_primary: field(&row, "is_primary")?,
            method: field(&row, "method")?,
        });
    }

    let constraint_rows = client
        .query_typed(
            r#"
        SELECT con.conname::text AS name,
               con.contype::text AS contype,
               pg_get_constraintdef(con.oid) AS definition
        FROM pg_constraint con
        JOIN pg_class cls ON cls.oid = con.conrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        WHERE nsp.nspname = $1
          AND cls.relname = $2
          AND con.contype IN ('c', 'u', 'x')
        ORDER BY con.conname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let mut constraints = Vec::with_capacity(constraint_rows.len());
    for row in constraint_rows {
        let kind_code: String = field(&row, "contype")?;
        constraints.push(ConstraintInfo {
            name: field(&row, "name")?,
            kind: constraint_kind(&kind_code).to_string(),
            definition: field(&row, "definition")?,
        });
    }

    let triggers = fetch_table_triggers(client, schema, table).await?;
    let policies = fetch_table_policies(client, schema, table).await?;
    let privileges = fetch_table_privileges(client, schema, table).await?;
    let row_security = fetch_row_security(client, schema, table).await?;

    let primary_key = if primary_key_cols.is_empty() {
        None
    } else {
        Some(primary_key_cols)
    };

    let has_primary_key = primary_key.is_some();

    Ok(TableStructure {
        columns,
        primary_key,
        foreign_keys,
        indexes,
        constraints,
        triggers,
        policies,
        privileges,
        row_security,
        capabilities: StructureCapabilities {
            columns: true,
            primary_key: true,
            foreign_keys: true,
            indexes: true,
            constraints: true,
            triggers: true,
            policies: true,
            privileges: true,
            can_insert_rows: true,
            can_update_rows: has_primary_key,
            can_delete_rows: has_primary_key,
            can_alter_schema: true,
            uniqueness_guarantee: if has_primary_key {
                "exact".to_string()
            } else {
                "best-effort".to_string()
            },
        },
        table_engine: None,
        partition_by: None,
        sample_by: None,
    })
}

/// User triggers on one table. Mirrors the Trigger Indicator filter:
/// internal (FK-enforcement) triggers and partition-cloned copies stay
/// hidden. Rows decode into typed records so a catalog surprise is an error,
/// never a plausible default.
async fn fetch_table_triggers(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<TriggerInfo>, String> {
    let rows = client
        .query_typed(
            r#"
        SELECT tg.tgname::text AS name,
               tg.tgtype::int2 AS tgtype,
               tg.tgenabled::text AS enabled_state,
               fn_nsp.nspname::text AS function_schema,
               proc.proname::text AS function_name,
               pg_get_triggerdef(tg.oid, true) AS definition,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(tg.tgattr) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = tg.tgrelid AND att.attnum = u.attnum
               ) AS update_columns
        FROM pg_trigger tg
        JOIN pg_class cls ON cls.oid = tg.tgrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        JOIN pg_proc proc ON proc.oid = tg.tgfoid
        JOIN pg_namespace fn_nsp ON fn_nsp.oid = proc.pronamespace
        WHERE NOT tg.tgisinternal
          AND tg.tgparentid = 0
          AND nsp.nspname = $1
          AND cls.relname = $2
        ORDER BY tg.tgname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    rows.iter()
        .map(|row| {
            let tgtype = field(row, "tgtype")?;
            Ok(TriggerInfo {
                name: field(row, "name")?,
                timing: trigger_timing(tgtype).to_string(),
                events: trigger_events(tgtype),
                update_columns: field::<Option<Vec<String>>>(row, "update_columns")?
                    .unwrap_or_default(),
                level: trigger_orientation(tgtype).to_string(),
                enabled: trigger_enabled_state(&field::<String>(row, "enabled_state")?)?,
                function_schema: field(row, "function_schema")?,
                function_name: field(row, "function_name")?,
                definition: field(row, "definition")?,
            })
        })
        .collect()
}

/// `pg_trigger.tgenabled`: `O` origin, `D` disabled, `R` replica, `A` always.
fn trigger_enabled_state(tgenabled: &str) -> Result<TriggerEnabledState, String> {
    match tgenabled {
        "O" => Ok(TriggerEnabledState::Origin),
        "D" => Ok(TriggerEnabledState::Disabled),
        "R" => Ok(TriggerEnabledState::Replica),
        "A" => Ok(TriggerEnabledState::Always),
        other => Err(format!("unknown trigger enabled state {other:?}")),
    }
}

fn policy_command(cmd: &str) -> Result<PolicyCommand, String> {
    match cmd {
        "ALL" => Ok(PolicyCommand::All),
        "SELECT" => Ok(PolicyCommand::Select),
        "INSERT" => Ok(PolicyCommand::Insert),
        "UPDATE" => Ok(PolicyCommand::Update),
        "DELETE" => Ok(PolicyCommand::Delete),
        other => Err(format!("unknown policy command {other:?}")),
    }
}

fn policy_permissive(kind: &str) -> Result<bool, String> {
    match kind {
        "PERMISSIVE" => Ok(true),
        "RESTRICTIVE" => Ok(false),
        other => Err(format!("unknown policy kind {other:?}")),
    }
}

async fn fetch_table_policies(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<PolicyInfo>, String> {
    let rows = client
        .query_typed(
            r#"
        SELECT policyname::text AS name,
               permissive::text AS permissive,
               roles::text[] AS roles,
               cmd::text AS command,
               qual::text AS using_expression,
               with_check::text AS with_check
        FROM pg_policies
        WHERE schemaname = $1 AND tablename = $2
        ORDER BY policyname
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    rows.iter()
        .map(|row| {
            Ok(PolicyInfo {
                name: field(row, "name")?,
                permissive: policy_permissive(&field::<String>(row, "permissive")?)?,
                command: policy_command(&field::<String>(row, "command")?)?,
                roles: field(row, "roles")?,
                using: field(row, "using_expression")?,
                with_check: field(row, "with_check")?,
            })
        })
        .collect()
}

/// Explicit ACL entries only. `aclexplode(NULL)` yields no rows, so a
/// relation whose owner has never granted anything reports an empty list
/// rather than synthesized owner privileges.
async fn fetch_table_privileges(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Vec<PrivilegeInfo>, String> {
    let rows = client
        .query_typed(
            r#"
        SELECT CASE WHEN acl.grantee = 0 THEN 'PUBLIC'
                    ELSE pg_get_userbyid(acl.grantee)::text END AS grantee,
               acl.privilege_type::text AS privilege,
               acl.is_grantable AS grantable
        FROM pg_class cls
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        CROSS JOIN LATERAL aclexplode(cls.relacl) AS acl
        WHERE nsp.nspname = $1 AND cls.relname = $2
        ORDER BY 1, 2
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    rows.iter()
        .map(|row| {
            Ok(PrivilegeInfo {
                grantee: field(row, "grantee")?,
                privilege: field(row, "privilege")?,
                grantable: field(row, "grantable")?,
            })
        })
        .collect()
}

async fn fetch_row_security(
    client: &Client,
    schema: &str,
    table: &str,
) -> Result<Option<RowSecurityInfo>, String> {
    let row = client
        .query_typed_opt(
            r#"
        SELECT cls.relrowsecurity AS enabled, cls.relforcerowsecurity AS forced
        FROM pg_class cls
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        WHERE nsp.nspname = $1 AND cls.relname = $2 AND cls.relkind IN ('r', 'p')
        "#,
            &[(&schema, Type::TEXT), (&table, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    row.map(|row| {
        Ok(RowSecurityInfo {
            enabled: field(&row, "enabled")?,
            forced: field(&row, "forced")?,
        })
    })
    .transpose()
}

pub async fn fetch_schema_relationships(
    connection: &StoredConnection,
    schema: &str,
) -> Result<SchemaRelationships, String> {
    let mut connection = session(connection).await?;
    let tx = snapshot(&mut connection).await?;
    let client = tx.client();
    let table_rows = client
        .query_typed(
            r#"
        SELECT t.table_schema::text AS schema_name, t.table_name::text AS name
        FROM information_schema.tables t
        WHERE t.table_schema = $1
          AND t.table_type = 'BASE TABLE'
        ORDER BY t.table_name
        "#,
            &[(&schema, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    let mut tables = Vec::with_capacity(table_rows.len());
    for row in table_rows {
        tables.push((field(&row, "schema_name")?, field(&row, "name")?));
    }
    let columns = client
        .query_typed(
            r#"
        SELECT c.table_schema::text AS schema_name,
               c.table_name::text AS table_name,
               c.column_name::text AS column_name,
               CASE WHEN c.data_type IN ('USER-DEFINED', 'ARRAY')
                    THEN format_type(a.atttypid, a.atttypmod)
                    ELSE c.data_type::text END AS data_type,
               (c.is_nullable = 'YES') AS nullable,
               c.ordinal_position::int AS ordinal_position,
               (kcu.column_name IS NOT NULL) AS is_primary_key,
               d.description::text AS comment
        FROM information_schema.columns c
        LEFT JOIN pg_namespace pg_nsp
          ON pg_nsp.nspname = c.table_schema
        LEFT JOIN pg_class pg_cls
          ON pg_cls.relnamespace = pg_nsp.oid
         AND pg_cls.relname = c.table_name
        LEFT JOIN pg_attribute a
          ON a.attrelid = pg_cls.oid
         AND a.attname = c.column_name
         AND a.attnum > 0
        LEFT JOIN pg_description d
          ON d.objoid = pg_cls.oid
         AND d.objsubid = a.attnum
         AND d.classoid = 'pg_class'::regclass
        LEFT JOIN information_schema.table_constraints tc
          ON tc.constraint_type = 'PRIMARY KEY'
         AND tc.table_schema = c.table_schema
         AND tc.table_name = c.table_name
        LEFT JOIN information_schema.key_column_usage kcu
          ON kcu.constraint_name = tc.constraint_name
         AND kcu.table_schema = tc.table_schema
         AND kcu.table_name = tc.table_name
         AND kcu.column_name = c.column_name
        WHERE c.table_schema = $1
        ORDER BY c.table_name, c.ordinal_position
        "#,
            &[(&schema, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    let foreign_keys = client
        .query_typed(
            r#"
        SELECT con.conname::text AS name,
               nsp.nspname::text AS from_schema,
               cls.relname::text AS from_table,
               nsp_ref.nspname::text AS to_schema,
               cls_ref.relname::text AS to_table,
               con.confupdtype::text AS on_update,
               con.confdeltype::text AS on_delete,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.conrelid AND att.attnum = u.attnum
               ) AS from_columns,
               (
                   SELECT array_agg(att.attnotnull ORDER BY u.ord)
                   FROM unnest(con.conkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.conrelid AND att.attnum = u.attnum
               ) AS from_columns_not_null,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(con.confkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = con.confrelid AND att.attnum = u.attnum
               ) AS to_columns
        FROM pg_constraint con
        JOIN pg_class cls ON cls.oid = con.conrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        JOIN pg_class cls_ref ON cls_ref.oid = con.confrelid
        JOIN pg_namespace nsp_ref ON nsp_ref.oid = cls_ref.relnamespace
        WHERE con.contype = 'f'
          AND con.conparentid = 0
          AND nsp.nspname = $1
        ORDER BY cls.relname, con.conname
        "#,
            &[(&schema, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    // Unique (non-partial, non-expression) index key sets per table —
    // the authority for Relationship Cardinality and junction
    // detection. Partial/expression indexes don't guarantee row-level
    // uniqueness of the column values, so they are excluded.
    let unique_indexes = client
        .query_typed(
            r#"
        SELECT nsp.nspname::text AS schema_name, cls.relname::text AS table_name,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(ix.indkey) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = ix.indrelid AND att.attnum = u.attnum
                   WHERE u.ord <= ix.indnkeyatts
               ) AS columns
        FROM pg_index ix
        JOIN pg_class cls ON cls.oid = ix.indrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        WHERE nsp.nspname = $1
          AND cls.relkind IN ('r', 'p')
          AND ix.indisunique
          AND ix.indisvalid
          AND ix.indpred IS NULL
          AND ix.indexprs IS NULL
        ORDER BY cls.relname, ix.indexrelid
        "#,
            &[(&schema, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;

    // Compact Trigger Indicator metadata. User triggers only —
    // FK-enforcement triggers and the like stay hidden, as are
    // partition-cloned copies of a partitioned parent's trigger
    // (`tgparentid`, PostgreSQL 13+; every older release is EOL).
    let triggers = client
        .query_typed(
            r#"
        SELECT nsp.nspname::text AS schema_name, cls.relname::text AS table_name,
               tg.tgname::text AS name,
               tg.tgtype::int2 AS tgtype,
               tg.tgenabled::text AS enabled_state,
               proc.proname::text AS function_name,
               (
                   SELECT array_agg(att.attname::text ORDER BY u.ord)
                   FROM unnest(tg.tgattr) WITH ORDINALITY AS u(attnum, ord)
                   JOIN pg_attribute att
                     ON att.attrelid = tg.tgrelid AND att.attnum = u.attnum
               ) AS columns
        FROM pg_trigger tg
        JOIN pg_class cls ON cls.oid = tg.tgrelid
        JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace
        JOIN pg_proc proc ON proc.oid = tg.tgfoid
        WHERE NOT tg.tgisinternal
          AND tg.tgparentid = 0
          AND cls.relkind IN ('r', 'p')
          AND nsp.nspname = $1
        ORDER BY cls.relname, tg.tgname
        "#,
            &[(&schema, Type::TEXT)],
        )
        .await
        .map_err(database_error)?;
    tx.commit().await.map_err(database_error)?;
    connection.close().await;
    RelationshipRows {
        tables,
        columns,
        foreign_keys,
        unique_indexes,
        triggers,
    }
    .decode()
}

/// Both map scopes use the same row layout. The table-scoped map can cross
/// schema boundaries, including tables that share a name.
pub(super) struct RelationshipRows {
    pub tables: Vec<(String, String)>,
    pub columns: Vec<Row>,
    pub foreign_keys: Vec<Row>,
    pub unique_indexes: Vec<Row>,
    pub triggers: Vec<Row>,
}

fn relation_key(schema: &str, table: &str) -> String {
    format!(
        "{}.{}",
        crate::quote_double(schema),
        crate::quote_double(table)
    )
}

fn table_key(row: &Row) -> Result<String, String> {
    Ok(relation_key(
        &field::<String>(row, "schema_name")?,
        &field::<String>(row, "table_name")?,
    ))
}

impl RelationshipRows {
    pub(super) fn decode(self) -> Result<SchemaRelationships, String> {
        let mut columns_by_table: HashMap<String, Vec<SchemaTableColumn>> = HashMap::new();
        for row in self.columns {
            columns_by_table
                .entry(table_key(&row)?)
                .or_default()
                .push(SchemaTableColumn {
                    name: field(&row, "column_name")?,
                    data_type: field(&row, "data_type")?,
                    nullable: field(&row, "nullable")?,
                    is_primary_key: field(&row, "is_primary_key")?,
                    ordinal_position: field(&row, "ordinal_position")?,
                    comment: field(&row, "comment")?,
                });
        }

        let mut unique_sets_by_table: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        for row in self.unique_indexes {
            let columns: Vec<String> = field(&row, "columns")?;
            if !columns.is_empty() {
                unique_sets_by_table
                    .entry(table_key(&row)?)
                    .or_default()
                    .push(columns);
            }
        }

        let mut triggers_by_table: HashMap<String, Vec<SchemaTableTrigger>> = HashMap::new();
        for row in self.triggers {
            let tgtype = field(&row, "tgtype")?;
            let enabled: String = field(&row, "enabled_state")?;
            triggers_by_table
                .entry(table_key(&row)?)
                .or_default()
                .push(SchemaTableTrigger {
                    name: field(&row, "name")?,
                    table: field(&row, "table_name")?,
                    columns: field::<Option<Vec<String>>>(&row, "columns")?.unwrap_or_default(),
                    timing: trigger_timing(tgtype).to_string(),
                    events: trigger_events(tgtype),
                    orientation: trigger_orientation(tgtype).to_string(),
                    enabled: trigger_enabled(&enabled),
                    function_name: field(&row, "function_name")?,
                });
        }

        let mut foreign_keys = Vec::with_capacity(self.foreign_keys.len());
        let mut source_keys = Vec::with_capacity(self.foreign_keys.len());
        for row in self.foreign_keys {
            let from_schema: String = field(&row, "from_schema")?;
            let from_table: String = field(&row, "from_table")?;
            let from_columns: Vec<String> = field(&row, "from_columns")?;
            let not_null: Vec<bool> = field(&row, "from_columns_not_null")?;
            let key = relation_key(&from_schema, &from_table);
            let unique = unique_set_covers(
                &from_columns,
                unique_sets_by_table
                    .get(&key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let (cardinality, reason) = classify_cardinality(unique);
            let nullable = fk_columns_nullable(&from_columns, &not_null);
            source_keys.push(key);
            foreign_keys.push(SchemaForeignKey {
                constraint_name: field(&row, "name")?,
                from_schema,
                from_table,
                from_columns,
                to_schema: field(&row, "to_schema")?,
                to_table: field(&row, "to_table")?,
                to_columns: field(&row, "to_columns")?,
                relationship_type: Some(RELATIONSHIP_TYPE_FOREIGN_KEY.to_string()),
                cardinality: Some(cardinality.to_string()),
                cardinality_reason: Some(reason.to_string()),
                on_update: fk_action_label(&field::<String>(&row, "on_update")?),
                on_delete: fk_action_label(&field::<String>(&row, "on_delete")?),
                fk_columns_nullable: Some(nullable),
                fk_columns_unique: Some(unique),
                is_junction_participant: None,
            });
        }
        let outgoing: Vec<_> = foreign_keys
            .iter()
            .zip(&source_keys)
            .map(|(fk, key)| OutgoingFk {
                constraint: &fk.constraint_name,
                table: key,
                columns: &fk.from_columns,
            })
            .collect();
        let junctions = detect_junction_tables(&outgoing, &unique_sets_by_table);
        for (fk, key) in foreign_keys.iter_mut().zip(&source_keys) {
            fk.is_junction_participant = Some(junctions.is_participant(key, &fk.constraint_name));
        }

        let tables = self
            .tables
            .into_iter()
            .map(|(schema, name)| {
                let key = relation_key(&schema, &name);
                let columns = columns_by_table.remove(&key).unwrap_or_default();
                SchemaTableNode {
                    schema,
                    name,
                    column_count: columns.len() as u32,
                    columns,
                    is_junction_table: Some(junctions.tables.contains(&key)),
                    triggers: triggers_by_table.remove(&key).unwrap_or_default(),
                }
            })
            .collect();

        Ok(SchemaRelationships {
            tables,
            foreign_keys,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn security_catalog_codes_decode_into_closed_sets_or_fail() {
        use super::{policy_command, policy_permissive, trigger_enabled_state};
        use crate::{PolicyCommand, TriggerEnabledState};
        assert_eq!(trigger_enabled_state("O"), Ok(TriggerEnabledState::Origin));
        assert_eq!(
            trigger_enabled_state("D"),
            Ok(TriggerEnabledState::Disabled)
        );
        assert_eq!(trigger_enabled_state("R"), Ok(TriggerEnabledState::Replica));
        assert_eq!(trigger_enabled_state("A"), Ok(TriggerEnabledState::Always));
        assert!(trigger_enabled_state("").is_err());
        assert_eq!(policy_command("UPDATE"), Ok(PolicyCommand::Update));
        assert!(policy_command("MERGE").is_err());
        assert_eq!(policy_permissive("RESTRICTIVE"), Ok(false));
        assert!(policy_permissive("").is_err());
        assert_eq!(
            serde_json::to_value(TriggerEnabledState::Disabled).expect("serialize"),
            serde_json::json!("disabled")
        );
        assert_eq!(
            serde_json::to_value(PolicyCommand::All).expect("serialize"),
            serde_json::json!("ALL")
        );
    }

    #[test]
    fn relationship_metadata_does_not_cross_schema_or_identifier_boundaries() {
        use super::{detect_junction_tables, relation_key, OutgoingFk};
        let source = relation_key("orders", "archive.links");
        let columns = [vec!["a".to_owned()], vec!["b".to_owned()]];
        let outgoing = [
            OutgoingFk {
                constraint: "ref_a",
                table: &source,
                columns: &columns[0],
            },
            OutgoingFk {
                constraint: "ref_b",
                table: &source,
                columns: &columns[1],
            },
        ];
        let keys = [
            (
                relation_key("orders.archive", "links"),
                vec![vec!["a".to_owned(), "b".to_owned()]],
            ),
            (
                relation_key("other", "archive.links"),
                vec![vec!["a".to_owned(), "b".to_owned()]],
            ),
        ]
        .into_iter()
        .collect();
        assert!(detect_junction_tables(&outgoing, &keys).tables.is_empty());
    }

    use super::fk_action_label;

    #[test]
    fn fk_action_label_maps_every_pg_action_code() {
        assert_eq!(fk_action_label("a").as_deref(), Some("NO ACTION"));
        assert_eq!(fk_action_label("r").as_deref(), Some("RESTRICT"));
        assert_eq!(fk_action_label("c").as_deref(), Some("CASCADE"));
        assert_eq!(fk_action_label("n").as_deref(), Some("SET NULL"));
        assert_eq!(fk_action_label("d").as_deref(), Some("SET DEFAULT"));
    }

    #[test]
    fn fk_action_label_omits_unknown_codes_rather_than_guessing() {
        assert_eq!(fk_action_label(""), None);
        assert_eq!(fk_action_label("x"), None);
    }
}
