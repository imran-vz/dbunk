use super::*;
use serde_json::{json, Value};

fn strings<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.map(String::from).to_vec()
}

fn row<const N: usize>(values: [Option<&str>; N]) -> Vec<Option<String>> {
    values.map(|v| v.map(String::from)).to_vec()
}

fn single(ty: &str, value: &str) -> Dataset {
    Dataset {
        columns: strings(["v"]),
        types: strings([ty]),
        rows: vec![row([Some(value)])],
        truncated: false,
    }
}

#[test]
fn compare_matches_reordered_columns_and_structured_keys_without_coercion() {
    let before = Dataset {
        columns: strings(["a", "b", "v"]),
        rows: vec![
            row([Some("a|b"), Some("c"), None]),
            row([Some("a"), Some("b|c"), Some(" ")]),
            row([Some("0"), Some("1"), Some("null")]),
        ],
        ..Default::default()
    };
    let after = Dataset {
        columns: strings(["b", "v", "a"]),
        rows: vec![
            row([Some("b|c"), Some(" "), Some("a")]),
            row([Some("c"), Some(""), Some("a|b")]),
            row([Some("01"), Some("a\n\"b"), Some("0")]),
        ],
        ..Default::default()
    };
    let result = compare(&before, &after, &strings(["a", "b"])).unwrap();
    assert_eq!(
        (
            result.added,
            result.missing,
            result.changed,
            result.unchanged
        ),
        (1, 1, 1, 1)
    );
    let report: Value = serde_json::from_str(&result.report).unwrap();
    assert_eq!(report["columns"], json!(["a", "b", "v"]));
    assert_eq!(
        report["differences"],
        json!([
            {"kind":"changed", "key":["a|b","c"], "before":["a|b","c",null], "after":["a|b","c",""]},
            {"kind":"added", "key":["0","01"], "before":null, "after":["0","01","a\n\"b"]},
            {"kind":"missing", "key":["0","1"], "before":["0","1","null"], "after":null},
        ])
    );
}

#[test]
fn comparison_refuses_null_or_non_unique_keys_on_either_side() {
    let source = Dataset {
        columns: strings(["id", "v"]),
        rows: vec![row([Some("1"), Some("first")])],
        ..Default::default()
    };
    let keys = strings(["id"]);
    for id in [None, Some("1")] {
        let mut other = source.clone();
        other.rows.push(row([id, Some("second")]));
        assert!(compare(&source, &other, &keys).is_err());
        assert!(compare(&other, &source, &keys).is_err());
    }
    assert!(compare(&source, &source, &[]).is_err());
    assert!(compare(&source, &source, &strings(["v", "v"])).is_err());
    assert!(compare(&source, &source, &strings(["missing"])).is_err());
}

#[test]
fn neither_operation_can_misrepresent_incomplete_or_ambiguous_input() {
    let source = single("text", "a");
    let incomplete = Dataset {
        truncated: true,
        ..source.clone()
    };
    let ragged = Dataset {
        rows: vec![vec![]],
        ..source.clone()
    };
    let duplicate = Dataset {
        columns: strings(["id", "id"]),
        rows: vec![],
        ..Default::default()
    };
    for bad in [incomplete, ragged, duplicate] {
        assert!(compare(&bad, &bad, &strings(["id"])).is_err());
        assert!(insert_script(&bad, "SQLite", "", "t").is_err());
    }
    let mut repeated = source;
    repeated.rows.push(repeated.rows[0].clone());
    assert!(insert_script(&repeated, "Cassandra", "", "t").is_err());
}

#[test]
fn insert_quotes_each_identifier_and_distinguishes_empty_text_and_null() {
    let data = Dataset {
        columns: strings(["from", "v", "empty"]),
        rows: vec![row([Some("O'Neil"), None, Some("")])],
        ..Default::default()
    };
    for (engine, table, expected) in [
        (
            "PostgreSQL",
            "a\"b",
            r#"INSERT INTO "s"."a""b" ("from", "v", "empty") VALUES (E'O''Neil', NULL, E'');"#,
        ),
        (
            "SQLite",
            "a.b",
            r#"INSERT INTO "s"."a.b" ("from", "v", "empty") VALUES ('O''Neil', NULL, '');"#,
        ),
        (
            "MySQL",
            "a`b",
            "INSERT INTO `s`.`a``b` (`from`, `v`, `empty`) VALUES ('O''Neil', NULL, '');",
        ),
        (
            "SQL Server",
            "a]b",
            "INSERT INTO [s].[a]]b] ([from], [v], [empty]) VALUES (N'O''Neil', NULL, N'');",
        ),
        (
            "ClickHouse",
            "table",
            "INSERT INTO `s`.`table` (`from`, `v`, `empty`) SELECT 'O''Neil', NULL, '';",
        ),
        (
            "Cassandra",
            "a\"b",
            r#"INSERT INTO "s"."a""b" ("from", "v", "empty") VALUES ('O''Neil', NULL, '');"#,
        ),
    ] {
        let script = insert_script(&data, engine, "s", table).unwrap();
        assert_eq!(script, format!("{expected}\n"));
    }
    assert!(insert_script(&data, "Redis", "", "t").is_err());
    assert!(insert_script(&data, "PostgreSQL", "", &"é".repeat(32)).is_err());
}

#[test]
fn quoted_data_cannot_change_statement_boundaries() {
    let hostile = single("text", "\\'); SELECT 1; --");
    let mysql = insert_script(&hostile, "MySQL", "", "t").unwrap();
    assert!(mysql.contains("CONVERT(X'5c27293b2053454c45435420313b202d2d' USING utf8mb4)"));
    let ch = insert_script(&hostile, "ClickHouse", "", "t").unwrap();
    assert!(ch.contains("unhex('5c27293b2053454c45435420313b202d2d')"));
    let pg = insert_script(&hostile, "PostgreSQL", "", "t").unwrap();
    assert!(pg.contains(r#"E'\\''); SELECT 1; --'"#));
    let sql = insert_script(&single("text", "ä\nGO\n"), "SQL Server", "", "t").unwrap();
    assert!(sql.contains("CONVERT(nvarchar(max), 0xe4000a0047004f000a00)"));
    assert!(insert_script(&single("text", "x\0y"), "SQLite", "", "t").is_err());
}

#[test]
fn binary_and_numeric_values_need_an_exact_supported_representation() {
    for (ty, text) in [
        ("bytea", "\\x00ff"),
        ("blob", "x'00ff'"),
        ("varbinary", "0x00ff"),
    ] {
        let data = single(ty, text);
        assert!(insert_script(&data, "PostgreSQL", "", "t")
            .unwrap()
            .contains("decode('00ff', 'hex')"));
        assert!(insert_script(&data, "Cassandra", "", "t")
            .unwrap()
            .contains("(0x00ff)"));
    }
    let text = single("text", "0x00ff");
    assert!(insert_script(&text, "Cassandra", "", "t")
        .unwrap()
        .contains("('0x00ff')"));
    for (ty, value) in [
        ("", "0x00ff"),
        ("blob", "0x1"),
        ("blob", "0x00'"),
        ("list<text>", "['v']"),
        ("int", "1); SELECT 1"),
        ("int", "0x10"),
        ("numeric", "1e9999"),
        ("boolean", "true OR false"),
    ] {
        assert!(insert_script(&single(ty, value), "Cassandra", "", "t").is_err());
    }
    let big = single("Nullable(UInt64)", "18446744073709551615");
    assert!(insert_script(&big, "SQLite", "", "t").is_err());
    assert!(insert_script(&big, "PostgreSQL", "", "t")
        .unwrap()
        .contains("(18446744073709551615)"));
    let price = single("Decimal(22, 4)", "-9007199254740993.0010");
    assert!(insert_script(&price, "ClickHouse", "", "t")
        .unwrap()
        .contains("toDecimal256('-9007199254740993.0010', 4)"));
    assert!(insert_script(&price, "SQLite", "", "t").is_err());
}

#[test]
fn budgets_apply_after_escaping_and_never_return_a_prefix() {
    let data = single("text", &"'".repeat(MAX_OUTPUT / 2));
    assert!(insert_script(&data, "SQLite", "", "t").is_err());
    let empty = Dataset {
        rows: vec![],
        ..data.clone()
    };
    assert!(compare(&data, &empty, &strings(["v"])).is_err());
}
