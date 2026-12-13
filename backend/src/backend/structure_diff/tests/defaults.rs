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

#[test]
fn numeric_widening_protects_integral_and_fractional_digits() {
    let pg = |data_type: &str| {
        let mut shape = postgres_shape();
        shape.columns[0].data_type = data_type.to_owned();
        Snapshot::postgres("public", "t", &shape).unwrap()
    };
    for (old, new, ty) in [
        ("smallint", "bigint", "int8"),
        ("character varying(30)", "character varying", "varchar"),
        ("numeric(7,2)", "numeric", "numeric"),
        ("numeric(7,2)", "numeric(9,4)", "numeric(9,4)"),
        (
            "timestamp(0) with time zone",
            "timestamp(6) with time zone",
            "timestamptz(6)",
        ),
    ] {
        let (old, new) = (pg(old), pg(new));
        assert_eq!(
            compare(&new, &old).unwrap().migration.unwrap(),
            format!(
                "ALTER TABLE ONLY \"public\".\"t\" ALTER COLUMN \"id\" TYPE pg_catalog.{ty};\n"
            )
        );
        assert!(compare(&old, &new).unwrap().migration.is_none());
    }
    for (old, new) in [
        ("numeric(7,2)", "numeric(8,4)"),
        ("numeric(7,2)", "numeric(12,1)"),
        ("integer", "real"),
        (
            "timestamp(1) with time zone",
            "timestamp(6) without time zone",
        ),
        ("time(1) with time zone", "time(7) with time zone"),
    ] {
        assert!(compare(&pg(new), &pg(old)).unwrap().migration.is_none());
    }

    let sql = |types: [&str; 4]| {
        let shape = ClickHouseStructure {
            engine: "USER TABLE".into(),
            columns: ["id", "amount", "clock", "payload"]
                .into_iter()
                .zip(types)
                .map(|(name, ty)| column(name, ty))
                .collect(),
            ..Default::default()
        };
        Snapshot::tabular("SQL Server", "dbo", "t", &shape).unwrap()
    };
    let base = sql(["tinyint", "decimal(12,2)", "datetime2(3)", "varbinary(256)"]);
    let larger = sql(["int", "decimal(15,5)", "datetime2(7)", "varbinary(max)"]);
    let diff = compare(&larger, &base).unwrap();
    assert_eq!(diff.manual, 0);
    assert_eq!(
        diff.migration.unwrap(),
        concat!(
            "ALTER TABLE [dbo].[t] ALTER COLUMN [id] int NULL;\n",
            "ALTER TABLE [dbo].[t] ALTER COLUMN [amount] decimal(15,5) NULL;\n",
            "ALTER TABLE [dbo].[t] ALTER COLUMN [clock] datetime2(7) NULL;\n",
            "ALTER TABLE [dbo].[t] ALTER COLUMN [payload] varbinary(max) NULL;\n",
        )
    );
    assert!(compare(&base, &larger).unwrap().migration.is_none());
}

#[test]
fn sqlite_finite_reals_and_sql_server_binary_defaults_preserve_literal_values() {
    let mut shape = sqlite();
    let target = Snapshot::sqlite("main", "t", &shape).unwrap();
    let overflow = "9".repeat(400);
    for (name, raw) in [
        ("ratio", "(-1.25)"),
        ("bad", "2 UNION SELECT 1"),
        ("over", overflow.as_str()),
    ] {
        shape.columns.push(SqliteColumn {
            default_value: Some(raw.to_string()),
            ..sqlite_column(name, "REAL")
        });
    }
    let diff = compare(&Snapshot::sqlite("main", "t", &shape).unwrap(), &target).unwrap();
    assert_eq!(
        diff.migration.as_deref(),
        Some("ALTER TABLE \"main\".\"t\" ADD COLUMN \"ratio\" REAL DEFAULT -1.25;\n")
    );
    assert_eq!(diff.manual, 2);
    let mut shape = ClickHouseStructure {
        engine: "USER TABLE".into(),
        columns: vec![column("id", "int")],
        ..Default::default()
    };
    let baseline = Snapshot::tabular("SQL Server", "dbo", "t", &shape).unwrap();
    for (name, raw) in [
        ("stamp", "(0xABcd)"),
        ("overflow", "0x123456"),
        ("odd", "0x1"),
        ("invalid", "0xFA OR 1"),
    ] {
        shape.columns.push(ClickHouseStructureColumn {
            default: Some(raw.into()),
            ..column(name, "varbinary(2)")
        });
    }
    let diff = compare(
        &Snapshot::tabular("SQL Server", "dbo", "t", &shape).unwrap(),
        &baseline,
    )
    .unwrap();
    assert_eq!(diff.manual, 3);
    assert_eq!(
        diff.migration.as_deref(),
        Some("ALTER TABLE [dbo].[t] ADD [stamp] varbinary(2) NULL DEFAULT 0xABCD;\n")
    );
}

#[test]
fn clickhouse_wide_defaults_never_pass_through_floating_point() {
    let mut shape = ClickHouseStructure {
        engine: "MergeTree".into(),
        columns: vec![column("attempts", "Nullable(Int128)")],
        ..Default::default()
    };
    let target = Snapshot::tabular("ClickHouse", "db", "t", &shape).unwrap();
    shape.columns[0].default = Some("DEFAULT 123".into());
    let max = "340282366920938463463374607431768211455";
    for (name, raw) in [
        ("wide", max),
        ("negative", "-1"),
        ("overflow", "340282366920938463463374607431768211456"),
    ] {
        shape.columns.push(ClickHouseStructureColumn {
            default: Some(format!("DEFAULT {raw}")),
            ..column(name, "Nullable(UInt128)")
        });
    }
    let diff = compare(
        &Snapshot::tabular("ClickHouse", "db", "s", &shape).unwrap(),
        &target,
    )
    .unwrap();
    assert_eq!(diff.manual, 2);
    assert_eq!(diff.migration.unwrap(),format!("ALTER TABLE `db`.`t` MODIFY COLUMN `attempts` DEFAULT 123;\nALTER TABLE `db`.`t` ADD COLUMN `wide` Nullable(UInt128) DEFAULT CAST('{max}' AS UInt128);\n"));
}

#[test]
fn static_columns_require_the_same_clustered_partition() {
    let mut shape = ClickHouseStructure {
        engine: "Cassandra".into(),
        columns: vec![
            column("id", "int"),
            ClickHouseStructureColumn {
                in_sorting_key: true,
                ..column("ts", "timestamp")
            },
        ],
        partition_by: Some("\"id\"".into()),
        sorting_key: vec!["\"ts\" DESC".into()],
        ..Default::default()
    };
    let snapshot =
        |shape: &ClickHouseStructure| Snapshot::tabular("Cassandra", "ks", "t", shape).unwrap();
    let target = snapshot(&shape);
    shape.columns.push(column("notes", "text STATIC"));
    assert_eq!(
        compare(&snapshot(&shape), &target)
            .unwrap()
            .migration
            .as_deref(),
        Some("ALTER TABLE \"ks\".\"t\" ADD \"notes\" text STATIC;\n")
    );
    shape.sorting_key[0] = "\"ts\" ASC".into();
    assert!(compare(&snapshot(&shape), &target)
        .unwrap()
        .migration
        .is_none());
    shape.sorting_key.clear();
    shape.columns.remove(1);
    let source = snapshot(&shape);
    shape.columns.pop();
    assert!(compare(&source, &snapshot(&shape))
        .unwrap()
        .migration
        .is_none());
}

#[test]
fn nested_cassandra_columns_require_matching_keys_and_builtin_types() {
    let mut shape = ClickHouseStructure {
        engine: "Cassandra".into(),
        partition_by: Some("\"id\"".into()),
        columns: vec![column("id", "int")],
        ..Default::default()
    };
    let snapshot =
        |shape: &ClickHouseStructure| Snapshot::tabular("Cassandra", "ks", "t", shape).unwrap();
    let target = snapshot(&shape);
    shape.columns.extend([
        column("series", "map<text, frozen<list<tuple<int,text>>>>"),
        column("location", "vector<double, 2>"),
        column("addr", "frozen<tuple<int, address>>"),
        column("malformed", "vector<int,0>"),
    ]);
    let diff = compare(&snapshot(&shape), &target).unwrap();
    assert_eq!(diff.manual, 2);
    assert_eq!(
        diff.migration.as_deref(),
        Some(concat!(
            "ALTER TABLE \"ks\".\"t\" ADD \"series\" map<text, frozen<list<tuple<int, text>>>>;\n",
            "ALTER TABLE \"ks\".\"t\" ADD \"location\" vector<double, 2>;\n",
        ))
    );
    shape.columns[0].type_name = "uuid".into();
    assert!(compare(&snapshot(&shape), &target)
        .unwrap()
        .migration
        .is_none());
}

#[test]
fn postgres_rebuilds_typed_literals_and_preserves_json_numbers_and_quotes() {
    let mut shape = postgres_shape();
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    let id = "edd6472b-e185-4a82-8989-ed44327be032";
    let json = r#"{"id":123456789012345678901234567890,"name":"O''Brien"}"#;
    for (name, ty, expr) in [
        ("due", "date", "'2024-02-29'::date".to_owned()),
        ("ref", "uuid", format!("'{id}'::uuid")),
        ("data", "jsonb", format!("'{json}'::jsonb")),
        ("tags", "text[]", "'{}'::text[]".to_owned()),
        ("bad", "json", "'not json'::json".to_owned()),
        ("mismatch", "integer[]", "'{}'::text[]".to_owned()),
        (
            "clock",
            "time(3) without time zone",
            "'21:45:23.011'::time without time zone".to_owned(),
        ),
        ("dynamic", "date", "CURRENT_DATE".to_owned()),
    ] {
        shape.columns.push(StructureColumn {
            data_type: ty.into(),
            default_expression: Some(expr),
            ..pg_column(name, shape.columns.len() as i32 + 1)
        });
    }
    let diff = compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target).unwrap();
    assert_eq!(diff.manual, 3);
    let ddl = diff.migration.unwrap();
    for expected in [
        "pg_catalog.date DEFAULT '2024-02-29';".to_owned(),
        format!("pg_catalog.uuid DEFAULT '{id}';"),
        format!("pg_catalog.jsonb DEFAULT '{json}'::pg_catalog.jsonb;"),
        "pg_catalog.text[] DEFAULT '{}'::pg_catalog.text[];".to_owned(),
        "pg_catalog.time(3) DEFAULT '21:45:23.011';".to_owned(),
    ] {
        assert!(ddl.contains(&expected), "{ddl}");
    }
}

#[test]
fn temporal_defaults_never_round_or_drop_an_offset() {
    let draft = |db, ty, raw| Scalar::parse(db, ty, 0, Some(raw));
    use Dialect::*;
    for (db, ty, raw) in [
        (Mysql, "date", "2024-02-29"),
        (Mysql, "datetime(3)", "'2024-02-29 22:45:00.001'"),
        (
            SqlServer,
            "datetime2(7)",
            "(N'2024-02-29T22:45:00.1234567')",
        ),
        (SqlServer, "date", "'20240229'"),
        (ClickHouse, "Nullable(Date32)", "DEFAULT '1965-12-31'"),
        (
            Postgres,
            "timestamp without time zone",
            "'2024-02-29 22:45:00'::timestamp without time zone",
        ),
    ] {
        assert!(draft(db, ty, raw).is_some(), "{raw}");
    }
    for (db, ty, raw) in [
        (Mysql, "date", "0000-00-00"),
        (Mysql, "datetime(3)", "2024-02-29 22:45:00.0001"),
        (SqlServer, "date", "N'2023-02-29'"),
        (SqlServer, "time(7)", "'12:00:00.1234567+03:00'"),
        (ClickHouse, "Nullable(Date)", "DEFAULT '1965-12-31'"),
        (Postgres, "date", "'2024-02-29'::text::date"),
        (
            Postgres,
            "time without time zone",
            "'11:05:33'; SELECT 1; --'::time without time zone",
        ),
    ] {
        assert!(draft(db, ty, raw).is_none(), "{raw}");
    }
}

#[test]
fn clickhouse_zoned_types_validate_scale_and_iana_names() {
    let mut shape = ClickHouseStructure {
        engine: "MergeTree".into(),
        columns: vec![column("id", "UInt64")],
        ..Default::default()
    };
    let snapshot =
        |shape: &ClickHouseStructure| Snapshot::tabular("ClickHouse", "db", "t", shape).unwrap();
    let target = snapshot(&shape);
    shape.columns.extend([
        column("ts", "Nullable(DateTime64(9, 'Asia/Kolkata'))"),
        column("created", "Nullable(DateTime('UTC'))"),
        column("bad", "Nullable(DateTime64(10, 'UTC'))"),
        column("unknown", "Nullable(DateTime('Invalid/Zone'))"),
        column("appended", "Nullable(DateTime('UTC')); SELECT 1; --'))"),
    ]);
    let diff = compare(&snapshot(&shape), &target).unwrap();
    assert_eq!(diff.manual, 3);
    let ddl = diff.migration.unwrap();
    assert!(ddl.contains("Nullable(DateTime64(9, 'Asia/Kolkata'))"));
    assert!(ddl.contains("Nullable(DateTime('UTC'))"));
}
