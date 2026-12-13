use super::*;
use DatabaseEngine::{Cassandra, SqlServer};

fn statement(engine: DatabaseEngine, shape: &Shape, change: &CellChange) -> Result<String, String> {
    plan::render(engine, shape, &change.clone().into()).map(|(source, _)| source)
}

fn rows(data: &[&[&str]]) -> Rows {
    Rows {
        rows: data
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| (!value.is_empty()).then(|| (*value).to_string()))
                    .collect()
            })
            .collect(),
        ..Rows::default()
    }
}

fn change() -> CellChange {
    CellChange {
        epoch: Uuid::new_v4(),
        database: "d]b".into(),
        table: "t\"able".into(),
        columns: vec!["name".into(), "id".into(), "tenant".into()],
        row: vec![
            Some("O'Brien ".into()),
            Some("42".into()),
            Some("west".into()),
        ],
        index: 0,
        value: Some("a'; DROP TABLE t; --".into()),
    }
}

fn sql_columns() -> Shape {
    sql_shape(rows(&[
        &[
            "id", "bigint", "2", "1", "0", "8", "1:2:3", "1", "19", "0", "1", "3",
        ],
        &[
            "name", "nvarchar", "", "0", "1", "80", "1:2:3", "1", "0", "0", "1", "3",
        ],
        &[
            "tenant", "varchar", "1", "0", "0", "16", "1:2:3", "1", "0", "0", "0", "3",
        ],
    ]))
    .unwrap()
}

#[test]
fn tds_compares_exact_text_and_rejects_missing_or_malformed_keys() {
    let shape = sql_columns();
    let mut edit = change();
    let sql = statement(SqlServer, &shape, &edit).unwrap();
    assert!(
        sql.starts_with("UPDATE TOP (1) [d]]b].[t\"able] SET [name] = N'a''; DROP TABLE t; --'")
    );
    assert!(sql.contains("OUTPUT 1 AS [dbunk_applied]"));
    assert!(sql.contains("DATALENGTH(CONVERT(nvarchar(max), [name])) = 16"));
    assert!(sql.contains("CONVERT(varbinary(max), N'O''Brien ')"));
    assert!(sql.contains("[id] = 42"));
    edit.row[0] = None;
    assert!(statement(SqlServer, &shape, &edit)
        .unwrap()
        .contains("[name] IS NULL"));
    edit.row[1] = Some("0 OR 1=1".into());
    assert!(statement(SqlServer, &shape, &edit).is_err());
    edit.columns.remove(1);
    edit.row.remove(1);
    assert!(statement(SqlServer, &shape, &edit).is_err());
}

#[test]
fn numeric_scale_does_not_round_and_forbidden_columns_cannot_be_written() {
    let mut shape = sql_columns();
    let mut edit = change();
    let name = shape.columns.get_mut("name").unwrap();
    name.ty = "decimal".into();
    name.exact_numeric = Some((5, 2));
    edit.row[0] = Some("-0.25".into());
    edit.value = Some("999.99".into());
    assert!(statement(SqlServer, &shape, &edit)
        .unwrap()
        .contains("decimal(5,2), '999.99'"));
    for value in ["1000.00", "0.259", "-00.25", "1'); DELETE FROM t; --"] {
        edit.value = Some(value.into());
        assert!(statement(SqlServer, &shape, &edit).is_err());
    }
    edit.index = 1;
    assert!(statement(SqlServer, &shape, &edit).is_err());
    edit.index = 0;
    edit.value = Some("1.00".into());
    shape.columns.get_mut("name").unwrap().writable = false;
    assert!(statement(SqlServer, &shape, &edit).is_err());
}

#[test]
fn cql_requires_partition_clustering_and_an_existing_regular_value() {
    let shape = cql_shape(
        rows(&[&["table-id"]]),
        rows(&[
            &["id", "int", "clustering", "0"],
            &["tenant", "text", "partition_key", "0"],
            &["name", "text", "regular", "-1"],
        ]),
    )
    .unwrap();
    let mut edit = change();
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert_eq!(sql, "UPDATE \"d]b\".\"t\"\"able\" SET \"name\" = 'a''; DROP TABLE t; --'\nWHERE \"tenant\" = 'west' AND \"id\" = 42\nIF \"name\" = 'O''Brien ';");
    for index in 0..3 {
        let prior = edit.row[index].take();
        assert!(statement(Cassandra, &shape, &edit).is_err());
        edit.row[index] = prior;
    }
}

fn cql_columns() -> Shape {
    cql_shape(
        rows(&[&["table-id"]]),
        rows(&[
            &["id", "int", "clustering", "0"],
            &["tenant", "text", "partition_key", "0"],
            &["name", "text", "regular", "-1"],
            &["quantity", "smallint", "regular", "-1"],
        ]),
    )
    .unwrap()
}

#[test]
fn cql_null_update_requires_a_live_regular_cell_in_the_same_row() {
    let mut edit: RowsChange = change().into();
    edit.columns.push("quantity".into());
    edit.rows[0][0] = None;
    edit.rows[0].push(Some("7".into()));
    let (source, _) = plan::render(Cassandra, &cql_columns(), &edit).unwrap();
    assert!(source.ends_with(r#"IF "name" = null AND "quantity" = 7;"#));
    edit.rows[0][3] = None;
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
}

#[test]
fn updates_keep_original_row_numbers_and_guard_every_changed_value() {
    let mut edit: RowsChange = change().into();
    edit.columns.push("quantity".into());
    edit.rows[0].push(Some("4".into()));
    edit.rows.push(vec![
        Some("new".into()),
        Some("43".into()),
        Some("west".into()),
        Some("5".into()),
    ]);
    edit.rows.push(vec![
        Some("new".into()),
        Some("44".into()),
        Some("west".into()),
        Some("1".into()),
    ]);
    edit.action = RowsAction::Update {
        values: vec![(0, Some("new".into())), (3, Some("05".into()))],
    };
    let (sql, statements) = plan::render(Cassandra, &cql_columns(), &edit).unwrap();
    assert_eq!(statements.len(), 2);
    let first = &sql[statements[0].span.clone()];
    assert!(first.contains(r#"SET "name" = 'new', "quantity" = 5"#));
    assert!(first.ends_with(r#"IF "name" = 'O''Brien ' AND "quantity" = 4;"#));
    assert_eq!(statements[1].row, 3);
    let last = &sql[statements[1].span.clone()];
    assert!(last.ends_with(r#"IF "quantity" = 1;"#));
    assert!(!last.contains("name"));
    edit.rows[2][1] = Some("042".into());
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
    edit.action = RowsAction::Update {
        values: vec![(0, None), (0, Some("x".into()))],
    };
    assert!(plan::validate_bounds(&edit).is_err());
}

#[test]
fn matched_rows_keep_distinct_assignments_and_guard_unchanged_columns() {
    let mut edit: RowsChange = change().into();
    edit.columns.push("quantity".into());
    edit.rows[0].push(Some("4".into()));
    edit.rows.push(vec![
        Some("east".into()),
        Some("43".into()),
        Some("west".into()),
        Some("8".into()),
    ]);
    edit.action = RowsAction::UpdateEach {
        rows: vec![vec![(0, Some("first".into()))], vec![(3, Some("9".into()))]],
    };
    let (sql, statements) = plan::render(Cassandra, &cql_columns(), &edit).unwrap();
    let first = &sql[statements[0].span.clone()];
    let second = &sql[statements[1].span.clone()];
    assert!(first.contains(r#"SET "name" = 'first'"#));
    assert!(first.ends_with(r#"IF "name" = 'O''Brien ' AND "quantity" = 4;"#));
    assert!(second.contains(r#"SET "quantity" = 9"#));
    assert!(second.ends_with(r#"IF "name" = 'east' AND "quantity" = 8;"#));

    let mut quantity = sql_columns().columns.remove("name").unwrap();
    quantity.ty = "smallint".into();
    let mut shape = sql_columns();
    shape.columns.insert("quantity".into(), quantity);
    let (sql, statements) = plan::render(SqlServer, &shape, &edit).unwrap();
    let first = &sql[statements[0].span.clone()];
    let second = &sql[statements[1].span.clone()];
    assert!(first.contains("SET [name] = N'first'"));
    assert!(first.contains("[id] = 42 AND"));
    assert!(first.contains("[quantity] = 4"));
    assert!(second.contains("SET [quantity] = 9"));
    assert!(second.contains("[id] = 43 AND"));
    assert!(second.contains("CONVERT(varbinary(max), N'east')"));

    shape.columns.get_mut("name").unwrap().writable = false;
    edit.rows.remove(0);
    assert!(plan::validate_bounds(&edit).is_err());
    edit.action = RowsAction::UpdateEach {
        rows: vec![vec![(3, Some("9".into()))]],
    };
    assert!(plan::render(SqlServer, &shape, &edit).is_err());
    edit.rows[0][0] = None;
    edit.rows[0][3] = None;
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
}

#[test]
fn sql_insert_omits_generated_columns_and_cannot_split_literal_text() {
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Insert;
    let shape = sql_columns();
    assert!(plan::render(SqlServer, &shape, &edit).is_err());
    edit.columns.remove(1);
    edit.rows[0].remove(1);
    edit.rows[0][0] = Some("📎';\nGO\nDELETE FROM t; --".into());
    edit.rows.push(vec![None, Some("west".into())]);
    let (source, statements) = plan::render(SqlServer, &shape, &edit).unwrap();
    assert_eq!(statements.len(), 2);
    let first = &source[statements[0].span.clone()];
    let second = &source[statements[1].span.clone()];
    assert!(first.contains("SELECT N'📎'';\nGO\nDELETE FROM t; --', N'west'"));
    assert!(second.contains("SELECT NULL, N'west'"));
    assert_eq!(source, format!("{first}\n{second}"));
    edit.columns.pop();
    for row in &mut edit.rows {
        row.pop();
    }
    assert!(plan::render(SqlServer, &shape, &edit).is_err());
}

#[test]
fn imports_check_all_values_and_only_insert_absent_keys() {
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Insert;
    let mut sql = sql_columns();
    sql.columns.get_mut("id").unwrap().insertable = true;
    let (source, _) = plan::render(SqlServer, &sql, &edit).unwrap();
    assert!(source.contains("NOT EXISTS (SELECT 1 FROM [d]]b].[t\"able] WITH (UPDLOCK, HOLDLOCK) WHERE [tenant] = N'west' AND [id] = 42)"));
    let (source, _) = plan::render(Cassandra, &cql_columns(), &edit).unwrap();
    assert!(source.ends_with("VALUES ('O''Brien ', 42, 'west') IF NOT EXISTS;"));
    edit.rows.push(vec![
        None,
        Some("42; DROP TABLE t;".into()),
        Some("west".into()),
    ]);
    let failure = plan::render(Cassandra, &cql_columns(), &edit)
        .err()
        .unwrap();
    assert!(failure.starts_with("Row 2:"));
    edit.rows[1][1] = Some("42".into());
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
}

#[test]
fn delete_checks_all_original_values_and_rejects_partial_projections() {
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Delete;
    edit.rows[0][0] = None;
    let (source, _) = plan::render(SqlServer, &sql_columns(), &edit).unwrap();
    assert!(source.starts_with("DELETE TOP (1) FROM"));
    assert!(source.contains("[id] = 42 AND [name] IS NULL AND EXISTS"));
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
    edit.columns.push("quantity".into());
    edit.rows[0].push(None);
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
    edit.rows[0][3] = Some("3".into());
    let (source, _) = plan::render(Cassandra, &cql_columns(), &edit).unwrap();
    assert!(source.ends_with(r#"IF "name" = null AND "quantity" = 3;"#));
}

#[test]
fn incomplete_metadata_and_oversized_reviews_fail_before_any_write() {
    let incomplete = rows(&[&[
        "id", "int", "1", "0", "0", "4", "1:2:3", "1", "10", "0", "0", "2",
    ]]);
    assert!(sql_shape(incomplete).is_err());
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Insert;
    edit.rows = vec![edit.rows[0].clone(); 10_000];
    assert!(plan::validate_bounds(&edit).is_ok());
    edit.rows.push(edit.rows[0].clone());
    assert!(plan::validate_bounds(&edit).is_err());
    // Quoted values double in size in the generated CQL. The statement
    // budget applies to the complete review, even across batch boundaries.
    edit.rows = (0..65)
        .map(|i| {
            vec![
                Some("'".repeat(MAX_VALUE)),
                Some(i.to_string()),
                Some("west".into()),
            ]
        })
        .collect();
    assert!(plan::render(Cassandra, &cql_columns(), &edit).is_err());
}

#[test]
fn only_unambiguous_server_acknowledgements_count_as_updates() {
    let mut sql = Rows::new(vec![("dbunk_applied".into(), "int".into())]);
    assert_eq!(applied(SqlServer, &sql), Some(false));
    sql.rows.push(vec![Some("1".into())]);
    assert_eq!(applied(SqlServer, &sql), Some(true));
    sql.rows.push(vec![Some("1".into())]);
    assert_eq!(applied(SqlServer, &sql), None);
    let mut cql = Rows::new(vec![("[applied]".into(), "boolean".into())]);
    cql.rows
        .push(vec![Some("false".into()), Some("stale".into())]);
    assert_eq!(applied(Cassandra, &cql), Some(false));
    cql.rows[0] = vec![Some("true".into())];
    assert_eq!(applied(Cassandra, &cql), Some(true));
    cql.truncated = true;
    assert_eq!(applied(Cassandra, &cql), None);
}

#[test]
fn sql_row_version_is_a_guard_never_an_assignment() {
    let mut shape = sql_columns();
    let mut edit = change();
    let mut version = sql_columns().columns.remove("name").unwrap();
    version.ty = "timestamp".into();
    version.writable = false;
    version.insertable = false;
    version.row_version = true;
    shape.columns.insert("stamp".into(), version);
    edit.columns.push("stamp".into());
    edit.row.push(Some("0x0123456789abcdef".into()));
    let sql = statement(SqlServer, &shape, &edit).unwrap();
    assert!(sql.contains("AND [stamp] = 0x0123456789abcdef"));
    edit.row[3] = Some("0x0123456789abcdef;".into());
    assert!(statement(SqlServer, &shape, &edit).is_err());
    edit.index = 3;
    assert!(statement(SqlServer, &shape, &edit).is_err());
}

#[test]
fn cassandra_decimal_preserves_partition_scale_without_accepting_expressions() {
    let mut shape = cql_columns();
    let quantity = shape.columns.get_mut("quantity").unwrap();
    quantity.ty = "decimal".into();
    assert_eq!(
        quantity.encode(false, "-000.0200", true).unwrap(),
        "-0.0200"
    );
    for malformed in ["-.", ".5", "1; DELETE", "1.0e99999999", "0x20"] {
        assert!(quantity.encode(false, malformed, true).is_err());
    }
}

fn collection_shape(ty: &str) -> Shape {
    let mut shape = cql_columns();
    shape.columns.get_mut("name").unwrap().ty = ty.into();
    shape
}

#[test]
fn cql_collection_updates_quote_both_the_new_json_and_the_original_cql() {
    use scylla::value::CqlValue;
    let shape = collection_shape("list<text>");
    let mut edit = change();
    edit.row[0] = Some(
        CqlValue::List(
            ["O'Neil", "a,b:c", r"x\y", ""]
                .map(|s| CqlValue::Text(s.into()))
                .into(),
        )
        .to_string(),
    );
    edit.value = Some(r#"["new","O'Neil","x']; DELETE FROM t; --","x\\y","new"]"#.into());
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert!(sql.contains(r#"SET "name" = ['new','O''Neil','x'']; DELETE FROM t; --','x\y','new']"#));
    assert!(sql.ends_with(r#"IF "name" = ['O''Neil','a,b:c','x\y',''];"#));
    edit.value = Some(r#"["O'Neil","a,b:c","x\\y",""]"#.into());
    assert!(statement(Cassandra, &shape, &edit)
        .unwrap_err()
        .contains("not changed"));
    edit.value = Some("['a''b']".into());
    assert!(statement(Cassandra, &shape, &edit)
        .unwrap()
        .contains("['a''b']"));
}

#[test]
fn cql_map_and_set_comparisons_use_whole_typed_values_without_number_rounding() {
    use scylla::value::CqlValue;
    let shape = collection_shape("map<text, bigint>");
    let mut edit = change();
    edit.row[0] = Some(
        CqlValue::Map(vec![
            (
                CqlValue::Text("a:b".into()),
                CqlValue::BigInt(9007199254740993),
            ),
            (CqlValue::Text("x".into()), CqlValue::BigInt(-7)),
        ])
        .to_string(),
    );
    edit.value = Some(r#"{"x":-7,"a:b":9007199254740995}"#.into());
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert!(sql.contains(r#"SET "name" = {'a:b':9007199254740995,'x':-7}"#));
    assert!(sql.ends_with(r#"IF "name" = {'a:b':9007199254740993,'x':-7};"#));
    let shape = collection_shape("frozen<set<int>>");
    edit.row[0] = Some("{2,10}".into());
    edit.value = Some("[10,2]".into());
    assert!(statement(Cassandra, &shape, &edit)
        .unwrap_err()
        .contains("not changed"));
    edit.value = Some("[-1,2]".into());
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert!(sql.ends_with(r#"IF "name" = {10,2};"#));
    let mut insert: RowsChange = edit.into();
    insert.action = RowsAction::Insert;
    insert.rows[0][0] = Some("[-1,2]".into());
    assert!(plan::render(Cassandra, &shape, &insert)
        .unwrap()
        .0
        .ends_with("VALUES ({-1,2}, 42, 'west') IF NOT EXISTS;"));
}

#[test]
fn empty_or_null_collections_are_not_evidence_of_a_live_cassandra_row() {
    let mut edit: RowsChange = change().into();
    let mut shape = collection_shape("list<text>");
    edit.rows[0][0] = None;
    edit.action = RowsAction::Update {
        values: vec![(0, Some(r#"["new"]"#.into()))],
    };
    assert!(plan::render(Cassandra, &shape, &edit).is_err());
    edit.columns.push("quantity".into());
    edit.rows[0].push(Some("7".into()));
    assert!(plan::render(Cassandra, &shape, &edit)
        .unwrap()
        .0
        .ends_with(r#"IF "name" = null AND "quantity" = 7;"#));
    shape.columns.get_mut("quantity").unwrap().ty = "set<int>".into();
    edit.rows[0][3] = Some("{}".into());
    assert!(plan::render(Cassandra, &shape, &edit).is_err());
    edit.action = RowsAction::Delete;
    assert!(plan::render(Cassandra, &shape, &edit).is_err());
    edit.rows[0][3] = Some("{1}".into());
    assert!(plan::render(Cassandra, &shape, &edit)
        .unwrap()
        .0
        .ends_with(r#"IF "name" = null AND "quantity" = {1};"#));
    edit.action = RowsAction::Update {
        values: vec![(3, None)],
    };
    assert!(plan::render(Cassandra, &shape, &edit)
        .unwrap()
        .0
        .contains(r#"SET "quantity" = NULL"#));
}

#[test]
fn cql_collection_json_uses_declared_types_for_keys_and_elements() {
    for (ty, json, cql) in [
        (
            "map<int, text>",
            r#"{"2":"b","1":"a\u0027b"}"#,
            "{1:'a''b',2:'b'}",
        ),
        ("list<boolean>", "[true,false,true]", "[true,false,true]"),
        ("frozen<list<text>>", r#"["a,b","x:y"]"#, "['a,b','x:y']"),
        ("set<blob>", r#"["0xaB","0x00"]"#, "{0x00,0xab}"),
        (
            "map<inet, smallint>",
            r#"{"2001:db8::1":-1}"#,
            "{'2001:db8::1':-1}",
        ),
    ] {
        let shape = collection_shape(ty);
        let column = &shape.columns["name"];
        assert_eq!(column.encode(false, json, true).unwrap(), cql);
        assert_eq!(column.encode(false, cql, false).unwrap(), cql);
    }
}

#[test]
fn cql_collections_reject_ambiguous_types_duplicates_and_non_literals() {
    for (ty, raw) in [
        ("map<text,int>", r#"{"k":1,"\u006b":2}"#),
        ("map<int,text>", r#"{"01":"x","1":"y"}"#),
        ("map<text, text>", r#"{"x":null}"#),
        (
            "set<uuid>",
            r#"["67eff1b5-7199-4b08-b317-ab0277a9befa","67EFF1B5-7199-4B08-B317-AB0277A9BEFA"]"#,
        ),
        ("set<int>", "[1,1]"),
        ("list<text>", "[null]"),
        ("list<text>", "[]"),
        ("set<float>", "[0.1,0.10]"),
        ("set<decimal>", "[1e1,10.00]"),
        ("map<decimal,text>", r#"{"-0.0":"x","0":"y"}"#),
        ("set<frozen<tuple<decimal,int>>>", "[[1.0,2],[1,2]]"),
        ("list<text>", r#"["\u0000"]"#),
        ("list<int>", "[1,]"),
        ("list<int>", "[1e2]"),
        ("list<int>", "[1); DELETE FROM t; --]"),
        ("list<smallint>", "[32768]"),
        ("list<ascii>", r#"["é"]"#),
        ("map<text,frozen<list<int>>>", r#"{"x":[null]}"#),
        ("list<uuid>", "[uuid()]"),
        ("list<blob>", r#"["0x1"]"#),
        ("list<text>", "['unterminated]"),
        ("list<text>", "['x'] IF a = ['y']"),
    ] {
        let shape = collection_shape(ty);
        assert!(
            shape.columns["name"].encode(false, raw, true).is_err(),
            "{ty} {raw}"
        );
    }
    let shape = collection_shape("list<int>");
    let too_many = format!("[{}1]", "1,".repeat(4096));
    assert!(shape.columns["name"]
        .encode(false, &too_many, true)
        .is_err());
    for ty in [
        "list<int>",
        "map<text,int>",
        "set<int>",
        "frozen<tuple<duration,text>>",
        "vector<float, 2>",
    ] {
        let mut shape = cql_columns();
        let key = shape.columns.get_mut("tenant").unwrap();
        key.ty = ty.into();
        assert!(key.encode(false, "[1]", true).is_err());
    }
}

#[test]
fn cql_tuples_and_nested_collections_preserve_null_order_precision_and_dates() {
    let shape = collection_shape(
        "map<text, frozen<list<frozen<tuple<text, varint, decimal, timestamp, time, date>>>>>",
    );
    let column = &shape.columns["name"];
    let json = r#"{"key":[[null,18446744073709551617,"1.2300","1970-01-01T00:00:00.001Z","12:34:56.000000123","1970-01-01"],["null",0,-0.01,null,null,"4294967295"]]}"#;
    let expected = "{'key':[(null,18446744073709551617,1.2300,1,'12:34:56.000000123',2147483648),('null',0,-0.01,null,null,4294967295)]}";
    assert_eq!(column.encode(false, json, true).unwrap(), expected);
    assert_eq!(column.encode(false, expected, false).unwrap(), expected);

    let shape = collection_shape("frozen<tuple<text,bigint>>");
    let mut edit = change();
    edit.row[0] = Some("('O''Neil',9007199254740993)".into());
    edit.value = Some(r#"[null,9007199254740995]"#.into());
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert!(sql.contains(r#"SET "name" = (null,9007199254740995)"#));
    assert!(sql.ends_with(r#"IF "name" = ('O''Neil',9007199254740993);"#));
    for invalid in [
        r#"["one"]"#,
        r#"["x",1,2]"#,
        r#"["x",now()]"#,
        "('x',1) IF EXISTS",
    ] {
        edit.value = Some(invalid.into());
        assert!(statement(Cassandra, &shape, &edit).is_err());
    }
}

#[test]
fn cql_udts_resolve_nested_fields_and_recheck_the_full_definition() {
    let user_type = |nested: &str| {
        let mut shape = collection_shape("frozen<profile>");
        collection::bind(
            &mut shape,
            &rows(&[
                &[
                    "profile",
                    "['display\"name','address','scores']",
                    "['text','frozen<address>','frozen<list<int>>']",
                ],
                &["address", "['city','zip']", nested],
            ]),
        )
        .unwrap();
        shape
    };
    let shape = user_type("['text','int']");
    assert!(shape != user_type("['text','bigint']"));
    let mut edit = change();
    edit.row[0] = Some(
        r#"{"display""name":'O''Brien',"address":{"city":'Paris',"zip":75001},"scores":[7,8]}"#
            .into(),
    );
    edit.value=Some(r#"{"scores":[2,1],"address":{"zip":null,"city":"x'}; DELETE FROM t; --"},"display\"name":"A"}"#.into());
    let sql = statement(Cassandra, &shape, &edit).unwrap();
    assert!(sql.contains(r#"SET "name" = {"display""name":'A',"address":{"city":'x''}; DELETE FROM t; --',"zip":null},"scores":[2,1]}"#));
    assert!(sql.ends_with(r#"IF "name" = {"display""name":'O''Brien',"address":{"city":'Paris',"zip":75001},"scores":[7,8]};"#));
    for invalid in [
        r#"{"display\"name":"missing","scores":[1]}"#,
        r#"{"display\"name":"x","address":null,"wrong":[]}"#,
        r#"{"display\"name":"x","address":null,"address":null}"#,
        r#"{"display\"name":null,"address":null,"scores":null}"#,
        r#"{"display\"name":"x","address":{"city":"A","zip":"bad"},"scores":[1]}"#,
    ] {
        edit.value = Some(invalid.into());
        assert!(statement(Cassandra, &shape, &edit).is_err());
    }
}

#[test]
fn cql_udt_metadata_must_be_complete_acyclic_and_unambiguous() {
    let mut shape = collection_shape("list<frozen<profile>>");
    for invalid in [
        rows(&[&["other", "['x']", "['int']"]]),
        rows(&[&["profile", "['x']", "['frozen<profile>']"]]),
        rows(&[&["profile", "['x','y']", "['text']"]]),
        rows(&[&["profile", "['x','x']", "['text','text']"]]),
        rows(&[
            &["profile", "['x']", "['text']"],
            &["profile", "['y']", "['int']"],
        ]),
    ] {
        assert!(collection::bind(&mut shape, &invalid).is_err());
    }
    let mut truncated = rows(&[&["profile", "['x']", "['text']"]]);
    truncated.truncated = true;
    assert!(collection::bind(&mut shape, &truncated).is_err());
    let deep = format!("{}int{}", "list<".repeat(128), ">".repeat(128));
    assert!(collection_shape(&deep).columns["name"]
        .encode(false, "[1]", true)
        .is_err());
}

#[test]
fn cql_vectors_and_numeric_inputs_do_not_round_or_admit_expressions() {
    let shape = collection_shape("vector<float, 3>");
    let column = &shape.columns["name"];
    assert_eq!(
        column.encode(false, "[-0, 1e-2, 0.1]", true).unwrap(),
        "[-0.0,0.01,0.1]"
    );
    for invalid in [
        "[1,2]",
        "[1,2,3,4]",
        "[1,2,null]",
        "[1,2,16777217]",
        "[1,2,NaN]",
        "[1,2,1e500]",
    ] {
        assert!(column.encode(false, invalid, true).is_err());
    }
    for (ty, raw, expected) in [
        ("double", "-0", "-0.0"),
        ("decimal", "12.3400e2", "1234.00"),
        ("decimal", "-120e3", "-120e3"),
        ("duration", "-1mo2d3ns", "-1mo2d3ns"),
    ] {
        assert_eq!(
            collection_shape(ty).columns["name"]
                .encode(false, raw, true)
                .unwrap(),
            expected
        );
    }
    for (ty, raw) in [
        ("double", "9007199254740993"),
        ("float", "1.0000000000000000001"),
        ("decimal", "1e-2147483648"),
        ("varint", "1_0"),
        ("duration", "1mo-2d3ns"),
        ("duration", "1mo2d3ns; DROP TABLE t"),
    ] {
        assert!(collection_shape(ty).columns["name"]
            .encode(false, raw, true)
            .is_err());
    }
}

fn keyed_shape(partition: &str, clustering: &str) -> Shape {
    cql_shape(
        rows(&[&["id"]]),
        rows(&[
            &["tenant", partition, "partition_key", "0"],
            &["id", clustering, "clustering", "0"],
            &["name", "text", "regular", "-1"],
        ]),
    )
    .unwrap()
}

#[test]
fn frozen_udt_and_tuple_keys_bind_the_original_row_in_all_three_writes() {
    let mut shape = keyed_shape("frozen<loc>", "frozen<tuple<int,text>>");
    collection::bind(
        &mut shape,
        &rows(&[&["loc", "['city','zip']", "['text','int']"]]),
    )
    .unwrap();
    let mut edit: RowsChange = change().into();
    edit.rows[0][1] = Some("(7,'north')".into());
    edit.rows[0][2] = Some(r#"{"city":'O''Brien',"zip":42}"#.into());
    let key = r#"WHERE "tenant" = {"city":'O''Brien',"zip":42} AND "id" = (7,'north')"#;
    let sql = plan::render(Cassandra, &shape, &edit).unwrap().0;
    assert!(sql.contains(key));
    assert!(sql.ends_with(r#"IF "name" = 'O''Brien ';"#));
    edit.action = RowsAction::Delete;
    let sql = plan::render(Cassandra, &shape, &edit).unwrap().0;
    assert!(sql.contains(key));
    assert!(sql.ends_with(r#"IF "name" = 'O''Brien ';"#));
    edit.action = RowsAction::Insert;
    edit.rows[0][1] = Some(r#"[7,"north"]"#.into());
    edit.rows[0][2] = Some(r#"{"zip":42,"city":"O'Brien"}"#.into());
    let sql = plan::render(Cassandra, &shape, &edit).unwrap().0;
    assert!(sql.ends_with(
        r#"VALUES ('O''Brien ', (7,'north'), {"city":'O''Brien',"zip":42}) IF NOT EXISTS;"#
    ));
    let mut duplicate = edit.rows[0].clone();
    duplicate[1] = Some("(7,'north')".into());
    duplicate[2] = Some(r#"{"city":'O''Brien',"zip":42}"#.into());
    edit.rows.push(duplicate);
    assert!(plan::render(Cassandra, &shape, &edit)
        .err()
        .unwrap()
        .contains("more than once"));
    edit.action = RowsAction::Update {
        values: vec![(1, None)],
    };
    assert!(plan::render(Cassandra, &shape, &edit)
        .err()
        .unwrap()
        .contains("cannot be changed"));
}

#[test]
fn ordered_components_and_unordered_frozen_keys_have_distinct_identities() {
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Insert;
    let shape = keyed_shape("frozen<map<text,int>>", "frozen<set<int>>");
    edit.rows[0][1] = Some("[10,2]".into());
    edit.rows[0][2] = Some(r#"{"b":2,"a":1}"#.into());
    let mut second = edit.rows[0].clone();
    second[1] = Some("[2,10]".into());
    second[2] = Some(r#"{"a":1,"b":2}"#.into());
    edit.rows.push(second);
    assert!(plan::render(Cassandra, &shape, &edit)
        .err()
        .unwrap()
        .contains("more than once"));
    let ordered = keyed_shape("frozen<map<text,int>>", "frozen<list<int>>");
    assert_eq!(plan::render(Cassandra, &ordered, &edit).unwrap().1.len(), 2);
    edit.rows[1][1] = Some("[2,2]".into());
    assert!(plan::render(Cassandra, &shape, &edit)
        .err()
        .unwrap()
        .contains("Duplicate"));
}

#[test]
fn cql_decimal_identity_uses_partition_scale_and_clustering_comparison() {
    let shape = keyed_shape("decimal", "tuple<text,decimal>");
    let mut edit: RowsChange = change().into();
    edit.action = RowsAction::Insert;
    edit.rows[0][1] = Some(r#"["x","1.0"]"#.into());
    edit.rows[0][2] = Some("2.0".into());
    let mut second = edit.rows[0].clone();
    second[1] = Some(r#"["x","1.00"]"#.into());
    second[2] = Some("2.00".into());
    edit.rows.push(second);
    let (sql, statements) = plan::render(Cassandra, &shape, &edit).unwrap();
    assert_eq!(statements.len(), 2);
    assert!(sql.contains("('x',1.00), 2.00"));
    edit.rows[1][2] = Some("20e-1".into());
    assert!(plan::render(Cassandra, &shape, &edit)
        .err()
        .unwrap()
        .contains("more than once"));
}

#[test]
fn compound_map_keys_and_finite_float_members_round_trip_without_aliases() {
    let shape = collection_shape("map<frozen<tuple<int,text>>,frozen<set<float>>>");
    let column = &shape.columns["name"];
    let json = r#"[[[42,"a'b"],[0.1,-2]]]"#;
    let cql = "{(42,'a''b'):{-2.0,0.1}}";
    assert_eq!(column.encode(false, json, true).unwrap(), cql);
    assert_eq!(column.encode(false, cql, false).unwrap(), cql);
    for invalid in [
        r#"[[[42,"x"],[1]],[[42,"x"],[2]]]"#,
        r#"[[[42,"x"],[0.1,0.100]]]"#,
        r#"[[[42,"x"],[16777217]]]"#,
        "{(42,'x'):{NaN}}",
        "{(42,'x'):{1.0}} IF EXISTS",
    ] {
        assert!(column.encode(false, invalid, true).is_err());
    }
}

#[test]
fn scalar_key_aliases_preserve_time_precision_and_reject_address_collapse() {
    let shape = keyed_shape("inet", "time");
    let mut edit = change();
    edit.row[1] = Some("'00:00:00.000000123'".into());
    edit.row[2] = Some("::ffff:192.0.2.1".into());
    assert!(statement(Cassandra, &shape, &edit).is_err());
    edit.row[2] = Some("2001:db8::1".into());
    let mut insert: RowsChange = edit.into();
    insert.action = RowsAction::Insert;
    let mut second = insert.rows[0].clone();
    second[1] = Some("123".into());
    second[2] = Some("2001:db8:0:0:0:0:0:1".into());
    insert.rows.push(second);
    assert!(plan::render(Cassandra, &shape, &insert)
        .err()
        .unwrap()
        .contains("more than once"));
    assert!(temporal::cql("time", "86400000000000").is_err());
    assert_eq!(
        temporal::cql("timestamp", "1970-01-01 01:00:00.001+0100").unwrap(),
        "1"
    );
}

#[test]
fn conditional_batch_requires_every_partition_component_to_match() {
    let mut shape = cql_columns();
    shape.columns.get_mut("quantity").unwrap().key = Some((0, 1));
    let mut edit: RowsChange = change().into();
    edit.columns.push("quantity".into());
    edit.rows[0].push(Some("8".into()));
    edit.rows.push(edit.rows[0].clone());
    edit.rows[1][1] = Some("43".into());
    let render = |edit: &RowsChange| {
        let (mut sql, mut statements) = plan::render(Cassandra, &shape, edit).unwrap();
        batch::group_partition(&shape, edit, &mut sql, &mut statements);
        (sql, statements)
    };
    let (sql, statements) = render(&edit);
    assert_eq!(statements.len(), 1);
    assert_eq!(statements[0].count, 2);
    assert_eq!(statements[0].span, 0..sql.len());
    assert!(sql.starts_with("BEGIN BATCH") && sql.ends_with("APPLY BATCH;"));
    edit.rows[1][3] = Some("9".into());
    assert_eq!(render(&edit).1.len(), 2);
}
