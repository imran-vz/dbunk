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
        key_options: vec![(false, Some("BINARY".into()))],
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
fn sql_server_widens_matching_binary_and_decimal_types_only() {
    let snapshot = |size, precision, scale| {
        let data = ClickHouseStructure {
            engine: "USER TABLE".into(),
            columns: vec![
                column("id", "int NOT NULL"),
                column("body]", &format!("varbinary({size}) NULL")),
                column("amount", &format!("decimal({precision},{scale}) NULL")),
                column("title", &format!("nvarchar({size}) NULL")),
            ],
            sorting_key: vec!["id".into()],
            ..Default::default()
        };
        Snapshot::tabular("SQL Server", "dbo", "t", &data).unwrap()
    };
    let source = snapshot(200, 18, 4);
    let target = snapshot(100, 12, 4);
    let diff = compare(&source, &target).unwrap();
    assert_eq!((diff.changed, diff.manual), (3, 1));
    assert_eq!(diff.migration.unwrap(),"ALTER TABLE [dbo].[t] ALTER COLUMN [body]]] varbinary(200) NULL;\nALTER TABLE [dbo].[t] ALTER COLUMN [amount] decimal(18,4) NULL;\n");
    assert!(compare(&target, &source).unwrap().migration.is_none());
    assert!(compare(&snapshot(100, 18, 3), &target)
        .unwrap()
        .migration
        .is_none());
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

fn pg_column(name: &str, number: i32) -> StructureColumn {
    StructureColumn {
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
    }
}

fn postgres_shape() -> TableStructureSnapshot {
    TableStructureSnapshot {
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
        columns: vec![pg_column("id", 1)],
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
    }
}

#[test]
fn postgres_catalog_identity_is_local_and_security_changes_remain_manual() {
    let mut shape = postgres_shape();
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    shape.identity.relation_oid += 1;
    shape.columns[0].number = 2;
    assert_eq!(
        compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target)
            .unwrap()
            .changed,
        0
    );
    let mut extended = shape.clone();
    extended.columns[0].data_type = "character varying(128)".into();
    let larger = Snapshot::postgres("public", "t", &extended).unwrap();
    extended.columns[0].data_type = "character varying(64)".into();
    let smaller = Snapshot::postgres("public", "t", &extended).unwrap();
    assert_eq!(
        compare(&larger, &smaller).unwrap().migration.unwrap(),
        r#"ALTER TABLE ONLY "public"."t" ALTER COLUMN "id" TYPE pg_catalog.varchar(128);
"#
    );
    assert!(compare(&smaller, &larger).unwrap().migration.is_none());
    extended.columns[0].default_expression = Some("'active'".into());
    let constrained = Snapshot::postgres("public", "t", &extended).unwrap();
    assert!(compare(&larger, &constrained).unwrap().migration.is_none());
    shape.columns.push(pg_column("qty", 3));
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

#[test]
fn selections_match_exact_names_and_only_add_to_qualified_existing_targets() {
    let mut source = Selection::new();
    let mut target = Selection::new();
    let mut desired = sqlite();
    desired.columns.push(sqlite_column("new\"col", "TEXT"));
    for name in ["z", "missing", "a\"orders"] {
        source
            .push(Snapshot::sqlite("src", name, &desired).unwrap())
            .unwrap();
    }
    for name in ["extra", "a\"orders", "z"] {
        target
            .push(Snapshot::sqlite("d\"st", name, &sqlite()).unwrap())
            .unwrap();
    }
    let diff = compare_selection(&source, &target).unwrap();
    assert_eq!(
        (diff.added, diff.removed, diff.changed, diff.manual),
        (3, 1, 0, 2)
    );
    assert_eq!(
        diff.migration.as_deref(),
        Some(concat!(
            "ALTER TABLE \"d\"\"st\".\"a\"\"orders\" ADD COLUMN \"new\"\"col\" TEXT;\n",
            "ALTER TABLE \"d\"\"st\".\"z\" ADD COLUMN \"new\"\"col\" TEXT;\n",
        ))
    );
    let report: serde_json::Value = serde_json::from_str(&diff.report).unwrap();
    let tables = report["tables"].as_array().unwrap();
    assert_eq!(tables[0]["name"], "a\"orders");
    assert_eq!(tables[0]["target"]["namespace"], "d\"st");
    assert_eq!(tables[0]["differences"][0]["manual"], false);
    assert_eq!(tables[1]["action"], "remove");
    assert_eq!(tables[1]["target"]["table"], "extra");
    assert_eq!(tables[2]["action"], "add");
    assert_eq!(tables[2]["source"]["table"], "missing");
    assert_eq!(tables[1]["manual"], true);
    assert_eq!(tables[2]["manual"], true);
    assert_eq!(tables[3]["name"], "z");
    assert_eq!(report["summary"]["manual"], 2);
}

#[test]
fn selection_admission_is_atomic_and_single_preserves_explicit_name_mapping() {
    let mut source = Selection::default();
    let mut target = Selection::new();
    assert!(compare_selection(&source, &target).is_err());
    let mut shape = sqlite();
    shape.columns.push(sqlite_column("flag", "INT"));
    source
        .push(Snapshot::sqlite("main", "a", &shape).unwrap())
        .unwrap();
    assert!(source
        .push(Snapshot::sqlite("main", "a", &sqlite()).unwrap())
        .is_err());
    assert!(source
        .push(Snapshot::sqlite("wrong", "b", &sqlite()).unwrap())
        .is_err());
    let mysql = MySqlStructure {
        columns: vec![mysql_column("id", "int")],
        ..Default::default()
    };
    assert!(source
        .push(Snapshot::mysql("main", "b", &mysql).unwrap())
        .is_err());
    let missing = compare_selection(&source, &target).unwrap();
    assert_eq!((missing.added, missing.manual), (1, 1));
    assert!(missing.migration.is_none());
    target
        .push(Snapshot::sqlite("other", "b", &sqlite()).unwrap())
        .unwrap();
    let explicit = compare(source.single().unwrap(), target.single().unwrap()).unwrap();
    assert_eq!(
        explicit.migration.as_deref(),
        Some("ALTER TABLE \"other\".\"b\" ADD COLUMN \"flag\" INT;\n")
    );
    let selected = compare_selection(&source, &target).unwrap();
    assert_eq!(
        (selected.added, selected.removed, selected.manual),
        (1, 1, 2)
    );
    assert!(selected.migration.is_none());
    let original = source.clone();
    source
        .push(Snapshot::sqlite("main", "b", &shape).unwrap())
        .unwrap();
    assert!(source.single().is_none());
    assert_eq!(source.names().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(original.names().collect::<Vec<_>>(), ["a"]);
}

#[test]
fn ambiguous_table_identity_and_dialect_changes_stay_manual() {
    let mut source = Selection::new();
    let mut shape = sqlite();
    shape.columns.push(sqlite_column("note", "TEXT"));
    source
        .push(Snapshot::sqlite("main", "Orders", &shape).unwrap())
        .unwrap();
    let mut target = Selection::new();
    target
        .push(Snapshot::sqlite("prod", "Orders", &sqlite()).unwrap())
        .unwrap();
    target
        .push(Snapshot::sqlite("prod", "orders", &sqlite()).unwrap())
        .unwrap();
    let diff = compare_selection(&source, &target).unwrap();
    assert_eq!((diff.added, diff.removed, diff.manual), (1, 1, 2));
    assert!(diff.migration.is_none());

    let mut other = Selection::new();
    let mysql = MySqlStructure {
        columns: vec![mysql_column("id", "int")],
        ..Default::default()
    };
    other
        .push(Snapshot::mysql("db", "Orders", &mysql).unwrap())
        .unwrap();
    let cross = compare_selection(&source, &other).unwrap();
    assert!(cross.migration.is_none());
    assert!(cross.added > 0);
    assert_eq!(cross.manual, cross.added + cross.removed + cross.changed);
}

#[test]
fn selection_limits_apply_to_each_side_and_the_combined_report() {
    let mut count = Selection::new();
    for i in 0..64 {
        count
            .push(Snapshot::sqlite("main", &i.to_string(), &sqlite()).unwrap())
            .unwrap();
    }
    assert!(count
        .push(Snapshot::sqlite("main", "next", &sqlite()).unwrap())
        .is_err());
    assert_eq!(count.len(), 64);

    let mut large = sqlite();
    large.definition = Some("x".repeat(3_500_000));
    let mut metadata = Selection::new();
    for name in ["a", "b", "c", "d"] {
        metadata
            .push(Snapshot::sqlite("main", name, &large).unwrap())
            .unwrap();
    }
    assert!(metadata
        .push(Snapshot::sqlite("main", "e", &large).unwrap())
        .is_err());
    metadata
        .push(Snapshot::sqlite("main", "e", &sqlite()).unwrap())
        .unwrap();

    // JSON escaping makes each table individually fit while the pair exceeds
    // the shared output limit. Never hand back just the first table's report.
    let mut wide = sqlite();
    for i in 0..380 {
        wide.columns.push(sqlite_column(
            &format!("{}-{i}", "\u{1}".repeat(2000)),
            "TEXT",
        ));
    }
    let mut source = Selection::new();
    let mut target = Selection::new();
    for name in ["a", "b"] {
        source
            .push(Snapshot::sqlite("src", name, &wide).unwrap())
            .unwrap();
        target
            .push(Snapshot::sqlite("dst", name, &sqlite()).unwrap())
            .unwrap();
        if name == "a" {
            assert!(compare_selection(&source, &target).is_ok());
        }
    }
    assert_eq!(
        compare_selection(&source, &target).err().as_deref(),
        Some(OUTPUT_LIMIT)
    );
}

mod defaults;
mod objects;
