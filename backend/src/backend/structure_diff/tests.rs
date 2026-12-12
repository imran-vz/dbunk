use super::*;
use crate::backend::{
    clickhouse::{ClickHouseStructure, ClickHouseStructureColumn},
    mysql_sessions::{MySqlColumn, MySqlStructure},
    sqlite_session::{SqliteColumn, SqliteForeignKey, SqliteIndex, SqliteStructure, SqliteTrigger},
    table_structure::*,
};

fn sqlite_column(name: &str, ty: &str) -> SqliteColumn {
    SqliteColumn {
        name: name.into(),
        declared_type: ty.into(),
        not_null: false,
        default_value: None,
        primary_key: 0,
        hidden: 0,
    }
}

fn sqlite() -> SqliteStructure {
    SqliteStructure {
        kind: "table".into(),
        definition: Some("CREATE TABLE t (id INTEGER PRIMARY KEY)".into()),
        columns: vec![SqliteColumn {
            primary_key: 1,
            ..sqlite_column("id", "INTEGER")
        }],
        ..Default::default()
    }
}

#[test]
fn sqlite_reports_all_objects_and_only_appends_eligible_columns_in_source_order() {
    let mut source = sqlite();
    source.columns.extend([
        sqlite_column("z\"ip", "TEXT"),
        sqlite_column("a", "real"),
        sqlite_column("parent", "INTEGER"),
        SqliteColumn {
            hidden: 3,
            ..sqlite_column("derived", "TEXT")
        },
        SqliteColumn {
            default_value: Some("unsafe_default()".into()),
            ..sqlite_column("tag", "TEXT")
        },
        sqlite_column("payload", "TEXT); DROP TABLE t; --"),
    ]);
    source.foreign_keys.push(SqliteForeignKey {
        id: 0,
        columns: vec!["parent".into()],
        table: "parents".into(),
        referenced: vec!["id".into()],
        on_update: "NO ACTION".into(),
        on_delete: "CASCADE".into(),
    });
    source.indexes.push(SqliteIndex {
        name: "idx".into(),
        unique: false,
        origin: "c".into(),
        partial: true,
        columns: vec!["<expression>".into()],
    });
    source.triggers.push(SqliteTrigger {
        name: "change".into(),
        definition: Some("CREATE TRIGGER example".into()),
    });
    let mut target = sqlite();
    target.columns[0].not_null = true;
    target.columns.push(sqlite_column("obsolete", "TEXT"));
    let a = Snapshot::sqlite("left", "source", &source).unwrap();
    let b = Snapshot::sqlite("right", "t\"name", &target).unwrap();
    let diff = compare(&a, &b).unwrap();
    assert_eq!(
        (diff.added, diff.removed, diff.changed, diff.manual),
        (9, 1, 1, 9)
    );
    assert_eq!(diff.migration.unwrap(),
        "ALTER TABLE \"right\".\"t\"\"name\" ADD COLUMN \"z\"\"ip\" TEXT;\nALTER TABLE \"right\".\"t\"\"name\" ADD COLUMN \"a\" REAL;\n");
    let report: serde_json::Value = serde_json::from_str(&diff.report).unwrap();
    assert_eq!(report["summary"]["manual"], 9);
    assert_eq!(report["source"]["namespace"], "left");
    assert!(diff.report.contains("CASCADE") && diff.report.contains("unsafe_default()"));
    assert!(diff.report.contains("CREATE TRIGGER example"));
    let mut view = target;
    view.kind = "view".into();
    assert!(
        compare(&a, &Snapshot::sqlite("right", "name", &view).unwrap())
            .unwrap()
            .migration
            .is_none()
    );
}

fn mysql_column(name: &str, ty: &str) -> MySqlColumn {
    MySqlColumn {
        name: name.into(),
        data_type: ty.into(),
        nullable: true,
        default_value: None,
        primary_key: false,
        generated: None,
    }
}

#[test]
fn mysql_quotes_names_and_never_infers_renames_from_case_or_reuses_type_fragments() {
    let mut base = MySqlStructure {
        primary_key: vec!["id".into()],
        columns: vec![MySqlColumn {
            primary_key: true,
            nullable: false,
            ..mysql_column("id", "int")
        }],
        ..Default::default()
    };
    let mut source = base.clone();
    base.columns.push(mysql_column("Name", "varchar(30)"));
    source.columns.extend([
        mysql_column("name", "varchar(30)"),
        mysql_column("tax`amount", "decimal(18, 4) unsigned"),
        mysql_column("bad", "varchar(30) COLLATE utf8mb4_bin"),
        mysql_column("bad2", "varchar(20); DELETE FROM t; --"),
        mysql_column("bad3", "decimal(5,9)"),
        MySqlColumn {
            generated: Some("STORED".into()),
            ..mysql_column("total", "bigint")
        },
    ]);
    let a = Snapshot::mysql("a", "orders", &source).unwrap();
    let b = Snapshot::mysql("b`org", "dest", &base).unwrap();
    let diff = compare(&a, &b).unwrap();
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE `b``org`.`dest` ADD COLUMN `tax``amount` decimal(18,4) unsigned NULL;\n"
    );
    assert_eq!((diff.added, diff.removed, diff.manual), (6, 1, 6));
    let cross = compare(&a, &Snapshot::sqlite("main", "items", &sqlite()).unwrap()).unwrap();
    assert!(cross.migration.is_none());
    assert_eq!(cross.manual, cross.added + cross.removed + cross.changed);
    assert!(cross.report.contains("Different dialects"));
}

fn column(name: &str, ty: &str) -> ClickHouseStructureColumn {
    ClickHouseStructureColumn {
        name: name.into(),
        type_name: ty.into(),
        ..Default::default()
    }
}

#[test]
fn sql_server_preserves_check_and_index_metadata_while_excluding_computed_identity_and_required_columns(
) {
    let base = ClickHouseStructure {
        engine: "USER TABLE".into(),
        columns: vec![column("id", "int NOT NULL")],
        sorting_key: vec!["id".into()],
        ..Default::default()
    };
    let mut source = base.clone();
    source.columns.extend([
        column("label]", "nvarchar(120)"),
        column("seq", "int IDENTITY"),
        column("other", "int NOT NULL"),
        column("bad", "int; DROP TABLE t"),
        ClickHouseStructureColumn {
            default: Some("AS ([id]+1)".into()),
            ..column("computed", "int")
        },
    ]);
    source.constraints.push(("chk".into(), "([id] > 0)".into()));
    source
        .skip_indexes
        .push(crate::backend::clickhouse::ClickHouseSkipIndex {
            name: "ix".into(),
            kind: "UNIQUE".into(),
            expression: "[label]]] DESC".into(),
        });
    let source = Snapshot::tabular("SQL Server", "dbo", "a", &source).unwrap();
    let target = Snapshot::tabular("SQL Server", "d]bo", "t", &base).unwrap();
    let diff = compare(&source, &target).unwrap();
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE [d]]bo].[t] ADD [label]]] nvarchar(120) NULL;\n"
    );
    assert!(diff.report.contains("UNIQUE") && diff.report.contains("([id] > 0)"));
}

#[test]
fn cassandra_distinguishes_partition_and_clustering_keys_and_rejects_static_or_counter_changes() {
    let base = ClickHouseStructure {
        engine: "Cassandra".into(),
        columns: vec![column("a,b", "text")],
        partition_by: Some(r#""a,b""#.into()),
        ..Default::default()
    };
    let mut source = base.clone();
    source.columns.extend([
        column("key", "uuid"),
        ClickHouseStructureColumn {
            in_sorting_key: true,
            ..column("time", "timestamp")
        },
        column("static_col", "text STATIC"),
        column("map", "map<int,text>"),
        column("c\"d", "text"),
    ]);
    source.partition_by = Some(r#""a,b", "key""#.into());
    source.sorting_key.push(r#""time" DESC"#.into());
    let target = Snapshot::tabular("Cassandra", "ks", "t", &base).unwrap();
    let diff = compare(
        &Snapshot::tabular("Cassandra", "ks", "s", &source).unwrap(),
        &target,
    )
    .unwrap();
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE \"ks\".\"t\" ADD \"c\"\"d\" text;\n"
    );
    assert!(diff.report.contains("clustering_key") && diff.report.contains("partition_key"));
    source.columns.push(column("count", "counter"));
    assert!(compare(
        &Snapshot::tabular("Cassandra", "ks", "s", &source).unwrap(),
        &target
    )
    .unwrap()
    .migration
    .is_none());
}

#[test]
fn clickhouse_uses_only_nullable_scalars_and_never_exports_raw_engine_ddl_or_inventory() {
    let mut table = ClickHouseStructure {
        engine: "MergeTree".into(),
        ddl: "CREATE TABLE t /* secret */".into(),
        columns: vec![column("id", "UInt64")],
        sorting_key: vec!["id".into()],
        ..Default::default()
    };
    let target = Snapshot::tabular("ClickHouse", "db", "dest", &table).unwrap();
    table.total_bytes = Some(900);
    table.total_rows = Some(100);
    assert_eq!(
        compare(
            &Snapshot::tabular("ClickHouse", "db", "src", &table).unwrap(),
            &target
        )
        .unwrap()
        .changed,
        0
    );
    table.columns.extend([
        column("p", "Nullable(Decimal(18, 5))"),
        column("r", "UInt32"),
        column("alias", "Nullable(String) ALIAS x"),
        column("bad", "Nullable(Int64)); DROP TABLE t; --"),
        column("complex", "Nullable(Tuple(Int32, String))"),
    ]);
    let source = Snapshot::tabular("ClickHouse", "db", "src", &table).unwrap();
    let diff = compare(&source, &target).unwrap();
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE `db`.`dest` ADD COLUMN `p` Nullable(Decimal(18,5));\n"
    );
    assert!(!diff.report.contains("secret"));
    assert!(diff.report.contains("sorting_key"));
    assert!(Snapshot::tabular("Unknown", "db", "src", &table).is_err());
}

#[test]
fn invalid_or_partial_metadata_and_excess_bytes_fail_closed() {
    let mut schema = sqlite();
    schema.columns.push(sqlite_column("id", "text"));
    assert!(Snapshot::sqlite("main", "t", &schema).is_err());
    schema.columns.pop();
    schema.definition = Some("CREATE TABLE t\n-- definition truncated".into());
    assert!(Snapshot::sqlite("main", "t", &schema).is_err());
    schema.definition = Some("x".repeat(SNAPSHOT_BYTES + 1));
    assert!(Snapshot::sqlite("main", "t", &schema).is_err());
    let mut huge = sqlite();
    for n in 0..800 {
        huge.columns.push(sqlite_column(
            &format!("{}-{n}", "\u{1}".repeat(2000)),
            "text",
        ));
    }
    let a = Snapshot::sqlite("main", "t", &huge).unwrap();
    let b = Snapshot::sqlite("main", "t", &sqlite()).unwrap();
    assert_eq!(compare(&a, &b).err().as_deref(), Some(OUTPUT_LIMIT));
}

#[test]
fn postgres_catalog_identity_is_local_and_security_changes_remain_manual() {
    let col = |name: &str, number| StructureColumn {
        number,
        name: name.into(),
        data_type: "integer".into(),
        nullable: true,
        default_expression: None,
        comment: None,
        identity: StructureIdentityKind::None,
        generated: StructureGeneratedKind::None,
        primary_key_position: None,
        collation_schema: None,
        collation_name: None,
    };
    let mut shape = TableStructureSnapshot {
        identity: TableIdentity {
            database_oid: 17,
            relation_oid: 13,
        },
        schema: "public".into(),
        table: "t".into(),
        kind: StructureRelationKind::Table,
        owner: "app".into(),
        comment: None,
        server_version: 160000,
        captured_at: "2026-01-01 00:00:00+00".into(),
        columns: vec![col("id", 1)],
        primary_key: None,
        outbound: vec![],
        inbound: vec![],
        indexes: vec![],
        constraints: vec![],
        triggers: vec![],
        row_security: StructureRowSecurity {
            enabled: false,
            forced: false,
        },
        policies: vec![],
        privileges: vec![],
        rules: vec![],
        partition_key: None,
        is_partition: false,
        partition_bound: None,
        parents: vec![],
        partitions: vec![],
    };
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    shape.identity.relation_oid += 1;
    shape.columns[0].number = 2;
    assert_eq!(
        compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target)
            .unwrap()
            .changed,
        0
    );
    shape.columns.push(col("qty", 3));
    shape.row_security.enabled = true;
    let diff = compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target).unwrap();
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE ONLY \"public\".\"t\" ADD COLUMN \"qty\" pg_catalog.int4;\n"
    );
    assert_eq!((diff.added, diff.changed, diff.manual), (1, 1, 1));
}

#[test]
fn ddl_only_changes_on_the_same_object_require_review_without_exposing_native_sql() {
    let original = Snapshot::sqlite("main", "t", &sqlite()).unwrap();
    let mut changed = sqlite();
    changed.definition = Some("CREATE TABLE t (id INTEGER PRIMARY KEY CHECK (id > 0))".into());
    let diff = compare(&original, &Snapshot::sqlite("main", "t", &changed).unwrap()).unwrap();
    assert_eq!((diff.changed, diff.manual), (1, 1));
    assert!(diff.migration.is_none());
    assert!(!diff.report.contains("CHECK (id > 0)"));
}
