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
    edit.rows = vec![edit.rows[0].clone(); 1001];
    assert!(plan::validate_bounds(&edit).is_err());
    edit.rows = (0..16)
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
        ("set<float>", "[0.1]"),
        ("list<text>", r#"["\u0000"]"#),
        ("list<int>", "[1,]"),
        ("list<int>", "[1e2]"),
        ("list<int>", "[1); DELETE FROM t; --]"),
        ("list<smallint>", "[32768]"),
        ("list<ascii>", r#"["é"]"#),
        ("map<text,frozen<list<int>>>", r#"{"x":[1]}"#),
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
    let mut shape = collection_shape("frozen<list<int>>");
    let key = shape.columns.get_mut("name").unwrap();
    key.key = Some((0, 0));
    assert!(key.encode(false, "[1]", false).is_err());
}
