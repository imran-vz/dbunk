use super::catalog::{Column, Shape};
use super::*;

fn shape() -> Shape {
    let mut shape = Shape::default();
    for (name, column) in [
        (
            "tenant",
            Column {
                ty: "int".into(),
                unsigned: true,
                key: Some(1),
                ..Column::default()
            },
        ),
        (
            "id",
            Column {
                ty: "bigint".into(),
                unsigned: true,
                key: Some(2),
                auto: true,
                ..Column::default()
            },
        ),
        (
            "s`tr",
            Column {
                ty: "varchar".into(),
                nullable: true,
                charset: "utf8mb4".into(),
                char_limit: 80,
                ..Column::default()
            },
        ),
        (
            "price",
            Column {
                ty: "decimal".into(),
                precision: 6,
                scale: 2,
                ..Column::default()
            },
        ),
    ] {
        shape.columns.insert(name.into(), column);
    }
    shape
}

fn change() -> Change {
    Change {
        namespace: "a`b".into(),
        table: "t".into(),
        columns: vec!["id".into(), "s`tr".into(), "tenant".into(), "price".into()],
        rows: vec![vec![
            Some(u64::MAX.to_string()),
            Some("O'Brien ".into()),
            Some("7".into()),
            Some("-0.50".into()),
        ]],
        action: Action::Update {
            values: vec![(1, Some("a\\b'\n🦀".into())), (3, Some("99.99".into()))],
        },
    }
}

#[test]
fn mysql_guards_exact_original_values_and_uses_mode_independent_literals() {
    let changes = change();
    let batch = plan::build(&changes, &shape()).unwrap();
    assert_eq!(batch.statements.len(), 1);
    let sql = &batch.statements[0];
    let check = batch.checks[0].as_deref().unwrap();
    assert!(check.contains("615C62270AF09FA680"));
    assert!(check.contains("`price` = 99.99 LIMIT 1"));
    assert!(!check.contains("O''Brien"));
    assert!(sql.starts_with("UPDATE `a``b`.`t` SET `s``tr` = CONVERT(X'615C62270AF09FA680' USING utf8mb4), `price` = 99.99"));
    assert!(sql.contains("WHERE `tenant` = 7 AND `id` = 18446744073709551615 AND"));
    assert!(sql.contains(
        "CAST(CONVERT(`s``tr` USING utf8mb4) AS BINARY) = CAST(_utf8mb4'O''Brien ' AS BINARY)"
    ));
    assert!(sql.ends_with("AND `price` = -0.5 LIMIT 1;"));
}

#[test]
fn per_row_updates_guard_matching_columns_and_check_each_new_value() {
    let mut edit = change();
    let mut second = edit.rows[0].clone();
    second[0] = Some("5".into());
    edit.rows.push(second);
    edit.action = Action::UpdateEach {
        rows: vec![vec![(1, None)], vec![(3, Some("7.50".into()))]],
    };
    let batch = plan::build(&edit, &shape()).unwrap();
    assert_eq!(batch.counts, [1, 1]);
    assert!(batch.statements[0].contains("SET `s``tr` = NULL WHERE"));
    assert!(batch.statements[0].contains("AND `price` = -0.5"));
    assert!(batch.statements[1].contains("SET `price` = 7.5 WHERE `tenant` = 7 AND `id` = 5"));
    assert!(batch.statements[1].contains("O''Brien "));
    assert!(batch.checks[0]
        .as_ref()
        .unwrap()
        .contains("`s``tr` IS NULL"));
    assert!(batch.checks[1].as_ref().unwrap().contains("`price` = 7.5"));
    let mut layout = shape();
    layout.columns.get_mut("price").unwrap().generated = true;
    assert!(plan::build(&edit, &layout).is_err());
    if let Action::UpdateEach { rows } = &mut edit.action {
        rows[1] = vec![(3, Some("-0.50".into()))];
    }
    assert!(plan::build(&edit, &shape()).is_err());
}

#[test]
fn legacy_write_preflight_checks_new_values_and_only_their_column_encoding() {
    let mut target = shape();
    let mut edit = change();
    let many = (0x400..0x550)
        .filter_map(char::from_u32)
        .collect::<String>();
    edit.action = Action::Update {
        values: vec![(1, Some(many))],
    };
    // An expression in an unrelated UTF-8 column is not narrowed.
    assert!(super::repertoires(&target, &edit).unwrap().is_empty());
    target.columns.get_mut("s`tr").unwrap().charset = "gb18030".into();
    assert!(super::repertoires(&target, &edit)
        .unwrap()
        .contains_key("gb18030"));
    target.columns.get_mut("s`tr").unwrap().charset = "latin1".into();
    assert!(super::repertoires(&target, &edit).is_err());
    edit.action = Action::Update {
        values: vec![(1, Some("café".into()))],
    };
    assert!(super::repertoires(&target, &edit)
        .unwrap()
        .contains_key("latin1"));
}

#[test]
fn deletes_require_complete_rows_and_exact_keys_and_membership() {
    let mut edit = change();
    edit.action = Action::Delete;
    edit.rows[0][1] = None;
    let sql = plan::build(&edit, &shape()).unwrap();
    assert!(sql.statements[0].contains("AND `s``tr` IS NULL AND `price` = -0.5 LIMIT 1;"));
    let mut pages = Pages::default();
    let mut page = MySqlResult {
        columns: edit.columns.clone(),
        rows: edit.rows.clone(),
        ..MySqlResult::default()
    };
    assert!(!pages.accepts(&edit));
    pages.remember("a`b", "t", &page);
    assert!(pages.accepts(&edit));
    edit.rows[0][1] = Some(String::new());
    assert!(!pages.accepts(&edit));
    edit.rows[0][1] = None;
    page.truncated_cells = 1;
    pages.remember("a`b", "t", &page);
    assert!(!pages.accepts(&edit));
    edit.columns.remove(3);
    edit.rows[0].remove(3);
    assert!(plan::build(&edit, &shape()).is_err());
}

#[test]
fn inserts_may_omit_generated_ids_but_never_required_values() {
    let mut edit = change();
    edit.action = Action::Insert;
    edit.columns.remove(0);
    edit.rows[0].remove(0);
    edit.rows
        .push(vec![None, Some("7".into()), Some("5".into())]);
    let batch = plan::build(&edit, &shape()).unwrap();
    assert_eq!(batch.counts, [2]);
    assert!(batch.statements[0]
        .starts_with("INSERT INTO `a``b`.`t` (`s``tr`, `tenant`, `price`) VALUES ("));
    assert!(batch.statements[0].ends_with("), (NULL, 7, 5);"));
    edit.rows.resize(1001, edit.rows[1].clone());
    let batch = plan::build(&edit, &shape()).unwrap();
    assert_eq!(batch.counts, [500, 500, 1]);
    edit.columns.pop();
    for row in &mut edit.rows {
        row.pop();
    }
    assert!(plan::build(&edit, &shape()).is_err());
}

#[test]
fn a_new_sort_replaces_the_previous_pages_edit_proofs_for_that_table_only() {
    let mut pages = Pages::default();
    let mut old = change();
    let mut next = old.clone();
    next.rows[0][0] = Some("1".into());
    let page = |change: &Change| MySqlResult {
        columns: change.columns.clone(),
        rows: change.rows.clone(),
        ..MySqlResult::default()
    };
    pages.remember(&old.namespace, &old.table, &page(&old));
    pages.remember(&old.namespace, "other", &page(&old));
    assert!(pages.accepts(&old));
    pages.remember(&next.namespace, &next.table, &page(&next));
    assert!(!pages.accepts(&old));
    assert!(pages.accepts(&next));
    old.table = "other".into();
    assert!(pages.accepts(&old));
}

#[test]
fn guards_cannot_be_removed_with_malformed_keys_generated_targets_or_duplicate_rows() {
    let mut edit = change();
    let mut layout = shape();
    layout.columns.get_mut("s`tr").unwrap().generated = true;
    assert!(plan::build(&edit, &layout).is_err());
    edit.rows.push(edit.rows[0].clone());
    assert!(plan::build(&edit, &shape()).is_err());
    edit.rows[1][0] = Some("5 OR 1=1".into());
    assert!(plan::build(&edit, &shape()).is_err());
    edit.rows[1][0] = Some("5".into());
    edit.action = Action::Update {
        values: vec![(0, Some("9".into()))],
    };
    assert!(plan::build(&edit, &shape()).is_err());
    edit.action = Action::Update {
        values: vec![(3, Some("-00.5".into()))],
    };
    assert!(plan::build(&edit, &shape()).is_err());
}

#[test]
fn numbers_dates_and_binary_data_cannot_silently_round_or_change_type() {
    let layout = shape();
    for value in ["-1", "18446744073709551616", "1E2", "1; SELECT 1"] {
        assert!(layout.columns["id"].encode(Some(value)).is_err());
    }
    for value in ["1.001", "10000", "NaN", "1+1"] {
        assert!(layout.columns["price"].encode(Some(value)).is_err());
    }
    let mut column = Column {
        ty: "datetime".into(),
        temporal_scale: 3,
        ..Column::default()
    };
    assert_eq!(
        column.encode(Some("2024-02-29T00:03:04.125")).unwrap(),
        "'2024-02-29 00:03:04.125'"
    );
    for value in ["2025-02-29 00:03:04", "2024-02-29 00:03:04.1251"] {
        assert!(column.encode(Some(value)).is_err());
    }
    column.ty = "blob".into();
    assert!(column.encode(Some("0x4142")).is_err());
}
