use super::*;

#[test]
fn postgres_adds_builtin_arrays_and_sets_missing_defaults_without_replacing_existing_ones() {
    let mut shape = postgres_shape();
    let baseline = Snapshot::postgres("public", "t", &shape).unwrap();
    shape.columns[0].default_expression = Some("42".into());
    shape.columns.push(StructureColumn {
        data_type: "text[]".into(),
        ..pg_column("tags", 2)
    });
    shape.columns.push(StructureColumn {
        data_type: "character varying(32)".into(),
        default_expression: Some("'O''Brien'::character varying".into()),
        ..pg_column("actor", 3)
    });
    let left = Snapshot::postgres("public", "t", &shape).unwrap();
    let diff = compare(&left, &baseline).unwrap();
    assert_eq!(diff.manual, 0);
    assert_eq!(diff.migration.unwrap(),concat!(
        "ALTER TABLE ONLY \"public\".\"t\" ALTER COLUMN \"id\" SET DEFAULT 42;\n",
        "ALTER TABLE ONLY \"public\".\"t\" ADD COLUMN \"tags\" pg_catalog.text[];\n",
        "ALTER TABLE ONLY \"public\".\"t\" ADD COLUMN \"actor\" pg_catalog.varchar(32) DEFAULT 'O''Brien';\n",
    ));
    shape.columns[0].default_expression = Some("43".into());
    shape.columns[1].data_type = "custom.status[]".into();
    shape.columns[2].default_expression = Some("'x'::text || current_user".into());
    let changed = Snapshot::postgres("public", "t", &shape).unwrap();
    let diff = compare(&changed, &left).unwrap();
    assert_eq!((diff.changed, diff.manual), (3, 3));
    assert!(diff.migration.is_none());
}

#[test]
fn sqlite_rebuilds_constants_without_replaying_expressions_or_appending_required_columns() {
    let mut schema = sqlite();
    let target = Snapshot::sqlite("main", "t", &schema).unwrap();
    for (name, ty, expr) in [
        ("label", "text", "'Bob''s order'"),
        ("payload", "blob", "x'00ff'"),
        ("tries", "integer", "((3))"),
        ("bad", "blob", "X'0'"),
        ("multi", "text", "'x'; DELETE FROM target; --'"),
        ("computed", "integer", "(random())"),
        ("required", "integer", "1"),
    ] {
        schema.columns.push(SqliteColumn {
            default_value: Some(expr.into()),
            not_null: name == "required",
            ..sqlite_column(name, ty)
        });
    }
    let diff = compare(&Snapshot::sqlite("main", "s", &schema).unwrap(), &target).unwrap();
    assert_eq!(diff.manual, 4);
    assert_eq!(
        diff.migration.unwrap(),
        concat!(
            "ALTER TABLE \"main\".\"t\" ADD COLUMN \"label\" TEXT DEFAULT 'Bob''s order';\n",
            "ALTER TABLE \"main\".\"t\" ADD COLUMN \"payload\" BLOB DEFAULT X'00FF';\n",
            "ALTER TABLE \"main\".\"t\" ADD COLUMN \"tries\" INTEGER DEFAULT 3;\n",
        )
    );
}

#[test]
fn mysql_respects_column_ranges_and_ambiguous_mariadb_quoting() {
    let mut shape = MySqlStructure {
        primary_key: vec!["id".into()],
        columns: vec![
            mysql_column("id", "int"),
            mysql_column("count", "tinyint unsigned"),
        ],
        ..Default::default()
    };
    let target = Snapshot::mysql("db", "t", &shape).unwrap();
    shape.columns[1].default_value = Some("255".into());
    for (name, ty, expr) in [
        ("rate", "decimal(4,2)", "12.30"),
        ("overflow", "decimal(4,2)", "100.00"),
        ("lossy", "decimal(4,2)", "1.001"),
        ("negative", "int unsigned", "-1"),
        ("bad", "int", "1 OR 1"),
        ("text", "varchar(20)", "'NULL'"),
    ] {
        shape.columns.push(MySqlColumn {
            default_value: Some(expr.into()),
            ..mysql_column(name, ty)
        });
    }
    let diff = compare(&Snapshot::mysql("db", "s", &shape).unwrap(), &target).unwrap();
    assert_eq!(diff.manual, 5);
    assert_eq!(
        diff.migration.unwrap(),
        concat!(
            "ALTER TABLE `db`.`t` ALTER COLUMN `count` SET DEFAULT 255;\n",
            "ALTER TABLE `db`.`t` ADD COLUMN `rate` decimal(4,2) NULL DEFAULT 12.30;\n",
        )
    );
}

#[test]
fn sql_server_distinguishes_literal_defaults_from_computed_or_protected_columns() {
    let mut shape = ClickHouseStructure {
        engine: "USER TABLE".into(),
        columns: vec![column("count]", "int")],
        ..Default::default()
    };
    let target = Snapshot::tabular("SQL Server", "dbo", "t", &shape).unwrap();
    shape.columns[0].default = Some("((12))".into());
    for (name, ty, expr) in [
        ("status", "nvarchar(8)", "(N'完了')"),
        ("tiny", "tinyint", "((256))"),
        ("total", "int", "AS ([count]]]+1)"),
        ("secret", "int MASKED", "((0))"),
        ("oversized", "nvarchar(1)", "(N'🙌')"),
    ] {
        shape.columns.push(ClickHouseStructureColumn {
            default: Some(expr.into()),
            ..column(name, ty)
        });
    }
    let diff = compare(
        &Snapshot::tabular("SQL Server", "dbo", "s", &shape).unwrap(),
        &target,
    )
    .unwrap();
    assert_eq!(diff.manual, 4);
    assert_eq!(
        diff.migration.unwrap(),
        concat!(
            "ALTER TABLE [dbo].[t] ADD DEFAULT (12) FOR [count]]];\n",
            "ALTER TABLE [dbo].[t] ADD [status] nvarchar(8) NULL DEFAULT N'完了';\n",
        )
    );
}

#[test]
fn clickhouse_rejects_aliases_functions_and_out_of_range_values() {
    let mut shape = ClickHouseStructure {
        engine: "MergeTree".into(),
        columns: vec![column("id", "UInt64")],
        ..Default::default()
    };
    let target = Snapshot::tabular("ClickHouse", "db", "t", &shape).unwrap();
    for (name, ty, expr) in [
        (
            "mode",
            "LowCardinality(Nullable(String))",
            "DEFAULT 'ready'",
        ),
        ("tries", "Nullable(UInt8)", "DEFAULT 4"),
        ("a", "Nullable(UInt8)", "ALIAS 4"),
        ("b", "Nullable(UInt8)", "DEFAULT 256"),
        ("c", "Nullable(String)", "DEFAULT currentUser()"),
    ] {
        shape.columns.push(ClickHouseStructureColumn {
            default: Some(expr.into()),
            ..column(name, ty)
        });
    }
    let diff = compare(
        &Snapshot::tabular("ClickHouse", "db", "s", &shape).unwrap(),
        &target,
    )
    .unwrap();
    assert_eq!(diff.manual, 3);
    assert_eq!(diff.migration.unwrap(),concat!(
        "ALTER TABLE `db`.`t` ADD COLUMN `mode` LowCardinality(Nullable(String)) DEFAULT 'ready';\n",
        "ALTER TABLE `db`.`t` ADD COLUMN `tries` Nullable(UInt8) DEFAULT 4;\n",
    ));
}

#[test]
fn cassandra_collections_need_compatible_keys_and_known_element_types() {
    let mut shape = ClickHouseStructure {
        engine: "Cassandra".into(),
        partition_by: Some("\"id\"".into()),
        columns: vec![column("id", "int")],
        ..Default::default()
    };
    let target = Snapshot::tabular("Cassandra", "ks", "t", &shape).unwrap();
    shape.columns.extend([
        column("items", "frozen<map<int, text>>"),
        column("labels", "set<unknown>"),
        column("invalid", "list<int> STATIC"),
    ]);
    let diff = compare(
        &Snapshot::tabular("Cassandra", "ks", "s", &shape).unwrap(),
        &target,
    )
    .unwrap();
    assert_eq!(diff.manual, 2);
    assert_eq!(
        diff.migration.unwrap(),
        "ALTER TABLE \"ks\".\"t\" ADD \"items\" frozen<map<int, text>>;\n"
    );
    shape.columns[0].type_name = "text".into();
    let changed_key = Snapshot::tabular("Cassandra", "ks", "s", &shape).unwrap();
    assert!(compare(&changed_key, &target).unwrap().migration.is_none());
}
