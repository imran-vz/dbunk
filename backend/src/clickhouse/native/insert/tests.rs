use super::*;

#[test]
fn lowers_one_insert_with_explicit_destination_and_scalar_columns() {
    let input = "/* load */ INSERT INTO db.t(id, s) VALUES (1, 'it''s;ok'), (-2, NULL);";
    assert_eq!(prepare(input).unwrap(),
        "INSERT INTO `db`.`t`(`id`,`s`) SELECT tupleElement(_dbunk_row,1),tupleElement(_dbunk_row,2) FROM (SELECT arrayJoin([tuple(1,'it''s;ok'),tuple(-2,NULL)]) AS _dbunk_row)");
    let single = "insert into t values ('x')";
    assert_eq!(prepare(single).unwrap(),
        "INSERT INTO `t` SELECT tupleElement(_dbunk_row,1) FROM (SELECT arrayJoin([tuple('x')]) AS _dbunk_row)");
    assert_eq!(
        prepare("INSERT INTO t FORMAT Values\n('x')").unwrap(),
        prepare(single).unwrap()
    );
    for sql in [
        "INSERT INTO tbl SELECT * FROM incoming",
        "SELECT 1",
        "INSERT INTO tbl WITH 7 AS id SELECT id",
    ] {
        assert!(matches!(prepare(sql), Ok(Cow::Borrowed(text)) if text == sql));
    }
}

#[test]
fn decimals_and_large_integers_stay_exact_at_every_nesting_level() {
    let result = prepare("INSERT INTO t VALUES (1,1234567890123456789012345678.123456789,['it''s','a\\nb'],(-7,'x\\\\y'),[[1,2],[3]]),(2,-0.010000001,[],(8,'ok'),[[],[4]])").unwrap();
    assert!(result.contains(r"tuple(1,toDecimal128('1234567890123456789012345678.123456789',9),['it''s','a\nb'],tuple(-7,'x\\y'),[[1,2],[3]])"));
    assert!(result.contains("tuple(2,toDecimal128('-0.010000001',9),[],tuple(8,'ok'),[[],[4]])"));
    let numbers = prepare(
        "INSERT INTO t VALUES ([(1.2,18446744073709551615), (20,-2)]), (array(tuple(.000004,3)))",
    )
    .unwrap();
    assert!(numbers.contains("tuple(toDecimal32('1.2',6),toInt128('18446744073709551615'))"));
    assert!(numbers.contains("tuple(toDecimal32('20',6),toInt128('-2'))"));
    assert!(numbers.contains("tuple(toDecimal32('0.000004',6),toInt128('3'))"));
    let money = prepare("INSERT INTO t VALUES (0.01),(9999999999999999.999999999)").unwrap();
    assert!(money.contains("toDecimal128('0.01',9)"));
    assert!(money.contains("toDecimal128('9999999999999999.999999999',9)"));
    let scientific = prepare("INSERT INTO t VALUES (9007199254740993.12E-2),(1e+3)").unwrap();
    assert!(scientific.contains("toDecimal64('90071992547409.9312',4)"));
    assert!(scientific.contains("toDecimal64('1000',4)"));
}

#[test]
fn raw_binary_and_quoted_strings_are_preserved_even_at_query_boundaries() {
    let input = r#"INSERT INTO "odd""db".`t``x` (`value`) VALUES ('a\'b; --x\x00\xFF\n\\'), ('x''; DROP TABLE t; --')"#;
    let result = prepare(input).unwrap();
    assert!(result.starts_with("INSERT INTO `odd\"db`.`t\\`x`(`value`) SELECT "));
    assert!(result.contains(r"tuple('a\'b; --x\x00\xFF\n\\'),tuple('x''; DROP TABLE t; --')"));
    let bools = prepare("INSERT INTO t VALUES (tuple(true)), (tuple(NULL))").unwrap();
    assert!(bools.contains("tuple(tuple(true)),tuple(tuple(NULL))"));
}

#[test]
fn rejects_unparsed_text_nonliteral_expressions_and_shape_changes() {
    for sql in [
        "INSERT INTO t VALUES (1), (2,3)",
        "INSERT INTO t (s) VALUES (1, 'extra')",
        "INSERT INTO t VALUES (now())",
        "INSERT INTO t VALUES (1e-200)",
        "INSERT INTO t VALUES (1); SELECT 2",
        "INSERT INTO t VALUES (1),",
        "INSERT INTO t FORMAT CSV",
        "INSERT INTO t FORMAT Values",
        "INSERT INTO t VALUES",
        r"INSERT INTO t VALUES ('truncated\x0')",
        r"INSERT INTO t VALUES ('unknown\u1234')",
        r"INSERT INTO `a\nb` VALUES (1)",
        "INSERT INTO t VALUES (['a',3])",
        "INSERT INTO t VALUES ([(1,2),(3,4,5)])",
        "INSERT INTO t VALUES ([(1,2),(3,4] )",
        "INSERT INTO t VALUES (array(1,rand()))",
        "INSERT INTO t VALUES (((1)))",
        "INSERT INTO t VALUES ([1]),(NULL)",
        "INSERT INTO t VALUES ('x') SETTINGS async_insert=1",
    ] {
        assert!(prepare(sql).is_err(), "{sql}");
    }
}

#[test]
fn refuses_excess_scale_across_values_and_limits_recursion_and_output_size() {
    let whole = "9".repeat(75);
    let sql = format!("INSERT INTO t VALUES ({whole}.1),(0.01)");
    assert!(prepare(&sql).is_err());
    let sql = format!("INSERT INTO t VALUES ({whole}.1)");
    assert!(prepare(&sql).unwrap().contains("toDecimal256("));
    let sql = format!(
        "INSERT INTO t VALUES ({}1{})",
        "[".repeat(1000),
        "]".repeat(1000)
    );
    assert!(prepare(&sql).is_err());
    let sql = format!("INSERT INTO t VALUES ('{}')", "a".repeat(MAX_BYTES - 30));
    assert!(sql.len() < MAX_BYTES);
    assert!(prepare(&sql).is_err());
}

#[test]
fn map_literals_keep_key_order_and_exact_nested_values() {
    let lowered =
        prepare("INSERT INTO db.t VALUES (map('x',[1.2],'x',[2])),({'y':[0.004]}),({})").unwrap();
    assert!(lowered.contains("map('x',[toDecimal32('1.2',3)],'x',[toDecimal32('2',3)])"));
    assert!(lowered.contains("map('y',[toDecimal32('0.004',3)])"));
    assert!(lowered.contains("tuple(map())"));
    let nested = prepare("INSERT INTO t FORMAT Values\n([{'a':map(1,'hi')}])").unwrap();
    assert!(nested.contains("[map('a',map(1,'hi'))]"));
    for bad in [
        "map('a')",
        "map(NULL,1)",
        "map('a',1,2,3)",
        "map('a',now())",
        "{'a':1,'b'}",
        "{'a':1,'b':'x'}",
        "{'a',1}",
        "{1:1,}",
        "map([1],2)",
        "map('x',1); SELECT 1",
    ] {
        assert!(
            prepare(&format!("INSERT INTO t VALUES ({bad})")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn integer_columns_use_the_full_256_bit_domain_or_refuse_to_wrap() {
    use num_bigint::BigUint;
    let signed_limit = BigUint::from(1u8) << 255usize;
    let unsigned_limit = BigUint::from(1u8) << 256usize;
    let signed_max = &signed_limit - 1u8;
    let unsigned_max = &unsigned_limit - 1u8;
    let sql =
        format!("INSERT INTO t VALUES ({unsigned_max},[-{signed_limit},{signed_max}]),(0,[-1])");
    let prepared = prepare(&sql).unwrap();
    assert!(prepared.contains(&format!("toUInt256('{unsigned_max}')")));
    assert!(prepared.contains(&format!("toInt256('-{signed_limit}')")));
    assert!(prepared.contains("toUInt256('0')"));
    for impossible in [
        format!("({unsigned_limit})"),
        format!("(-{})", &signed_limit + 1u8),
        format!("({unsigned_max}),(-1)"),
        format!("([{unsigned_max},0.1])"),
    ] {
        assert!(prepare(&format!("INSERT INTO t VALUES {impossible}")).is_err());
    }
}

#[test]
fn typed_literals_are_validated_at_every_nested_position() {
    let input = "INSERT INTO t VALUES (toDate32('1969-12-31'), [toDateTime64('1969-12-31 23:59:59.9999',4,'UTC')], toTime64('-25:01:00.000001',6), map(toIPv4('127.0.0.1'), toDecimal128('123456789012345678901.2300',4)))";
    let sql = prepare(input).unwrap();
    assert!(sql.contains("toDateTime64('1969-12-31 23:59:59.9999',4,'UTC')"));
    assert!(sql.contains("map(toIPv4('127.0.0.1'),toDecimal128('123456789012345678901.2300',4))"));
    assert!(sql.contains("toTime64('-25:01:00.000001',6)"));
    let folded = prepare(
        "INSERT INTO t VALUES (toDateTime64('2024-11-03T01:30:00.120-05:00',3,'America/New_York'))",
    )
    .unwrap();
    assert!(folded.contains(
        "toTimeZone(toDateTime64('2024-11-03 06:30:00.120',3,'UTC'),'America/New_York')"
    ));
    for invalid in [
        "toDate('2024-02-31')",
        "toDateTime64('2024-11-03 01:30:00',3,'America/New_York')",
        "toDateTime64('2025-01-01 01:01:01.1234',3,'UTC')",
        "toDateTime64('2025-01-01 01:01:01',10,'UTC')",
        "toDateTime(now(),'UTC')",
        "toDateTime('2025-01-02 12:00:00','UTC''; SELECT 1')",
        "toTime64('10:66:00',3)",
        "toDecimal32('12345678.01',2)",
        "toDecimal64('1.234',2)",
        "toDecimal64('1''+rand()',2)",
        "toUUID('secret')",
        "toIPv4('::1')",
        "[toTime64('10:00:00',3),toTime64('10:00:00',6)]",
        "arrayMap(x->x, [1])",
    ] {
        assert!(
            prepare(&format!("INSERT INTO t VALUES ({invalid})")).is_err(),
            "{invalid}"
        );
    }
}
