use super::*;

// One Dynamic column using only the implicit SharedVariant and a following
// ordinary column. Column 2 catches accidental reads past a declared payload.
fn packet(values: &[Vec<u8>]) -> Vec<u8> {
    let mut reply = vec![1, 0, 0, 2, values.len() as u8];
    field(&mut reply, "mixed", "Dynamic(max_types=0)");
    reply.extend(1u64.to_le_bytes());
    reply.extend([0, 0]);
    reply.extend(0u64.to_le_bytes());
    reply.extend(vec![0; values.len()]);
    for value in values {
        put_var(&mut reply, value.len() as u64);
        reply.extend(value);
    }
    field(&mut reply, "sentinel", "UInt8");
    reply.extend(vec![99; values.len()]);
    reply.push(5);
    reply
}

#[tokio::test]
async fn maps_nested_tuples_inline_variants_and_nulls_are_row_major() {
    let mut tuple = vec![0x2f, 2];
    put_text(&mut tuple, "id");
    tuple.push(0x01);
    put_text(&mut tuple, "note");
    tuple.extend([0x23, 0x15, 2, 1, 1, 2, 0]);
    put_text(&mut tuple, "雪");
    let values = [
        vec![0x27, 0x15, 0x1e, 0x01, 2, 1, b'a', 2, 1, 2, 1, b'b', 1, 3],
        vec![0x1e, 0x1e, 0x15, 2, 2, 1, b'a', 1, b'b', 1, 1, b'c'],
        vec![0x1e, 0x2b, 8, 4, 0x2d, 1, 0x00, 0x15, 1, b'x', 0x07, 255],
        vec![0x1e, 0x2a, 2, 0x15, 0x01, 3, 1, 42, 0, 1, b'y', 255],
        vec![0x1f, 2, 0x26, 0x15, 0x16, 3, 2, b'o', b'k', b'a', 0, 0],
        tuple,
    ];
    let rows = response(packet(&values)).await.unwrap().rows;
    let expected = [
        r#"{"a":[1,2],"b":[3]}"#,
        r#"[["a","b"],["c"]]"#,
        r#"[true,null,"x",-1]"#,
        r#"[42,"y",null]"#,
        r#"("ok","a\u0000\u0000")"#,
        r#"[{"id":1,"note":null},{"id":2,"note":"雪"}]"#,
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, expected) in rows.iter().zip(expected) {
        assert_eq!(row[0].as_deref(), Some(expected));
        assert_eq!(row[1].as_deref(), Some("99"));
    }
}

#[tokio::test]
async fn shared_json_arrays_decode_schema_once_and_dynamic_values_per_element() {
    // Array(JSON(id UInt128, SKIP private)). The typed value has no inline
    // type byte. Other paths carry one per value and can change type.
    let mut payload = vec![0x1e, 0x30, 0, 16, 8, 1];
    put_text(&mut payload, "id");
    payload.extend([0x05, 1]);
    put_text(&mut payload, "private");
    payload.extend([0, 2]);
    for id in [1, u128::MAX] {
        payload.push(2);
        put_text(&mut payload, "id");
        payload.extend(id.to_le_bytes());
        put_text(&mut payload, "meta.status");
        if id == 1 {
            payload.extend([0x15, 2, b'o', b'k']);
        } else {
            payload.extend([0x2d, 1]);
        }
    }
    let rows = response(packet(&[payload])).await.unwrap().rows;
    assert_eq!(
        rows[0][0].as_deref(),
        Some(
            r#"[{"id":1,"meta":{"status":"ok"}},{"id":340282366920938463463374607431768211455,"meta":{"status":true}}]"#
        )
    );
}

#[tokio::test]
async fn shared_timestamps_enum_labels_and_long_decimals_are_exact() {
    let mut zoned = vec![0x14, 9];
    put_text(&mut zoned, "Asia/Kolkata");
    zoned.extend((-1i64).to_le_bytes());
    let mut label = vec![0x18, 2];
    put_text(&mut label, "neg");
    label.extend((-345i16).to_le_bytes());
    put_text(&mut label, "pos");
    label.extend(1234i16.to_le_bytes());
    label.extend((-345i16).to_le_bytes());
    let values = [
        zoned,
        [vec![0x13, 4], 1234i64.to_le_bytes().to_vec()].concat(),
        [vec![0x34, 3], (-1i64).to_le_bytes().to_vec()].concat(),
        label,
        [vec![0x3a, 153, 80], vec![255; 64]].concat(),
    ];
    let rows = response(packet(&values)).await.unwrap().rows;
    assert_eq!(
        rows[0][0].as_deref(),
        Some("1970-01-01T05:29:59.999999999+05:30")
    );
    assert_eq!(
        rows[1][0].as_deref(),
        Some("1970-01-01T00:00:00.1234+00:00")
    );
    assert_eq!(rows[2][0].as_deref(), Some("-00:00:00.001"));
    assert_eq!(rows[3][0].as_deref(), Some("neg"));
    assert_eq!(rows[4][0], Some(format!("-0.{}1", "0".repeat(79))));
}

#[tokio::test]
async fn native_512_bit_scalars_keep_the_high_limb_and_decimal_sign() {
    let mut reply = vec![1, 0, 0, 3, 1];
    field(&mut reply, "u", "UInt512");
    reply.extend([255; 64]);
    field(&mut reply, "i", "Int512");
    reply.extend([0; 63]);
    reply.push(128);
    field(&mut reply, "d", "Decimal(120, 3)");
    reply.extend([255; 64]);
    reply.push(5);
    let rows = response(reply).await.unwrap().rows;
    let sign = num_bigint::BigInt::from(1) << 511usize;
    assert_eq!(rows[0][0], Some(((&sign << 1usize) - 1u8).to_string()));
    assert_eq!(rows[0][1], Some((-sign).to_string()));
    assert_eq!(rows[0][2].as_deref(), Some("-0.001"));
}

#[tokio::test]
async fn malformed_row_binary_cannot_escape_its_frame_or_trigger_unbounded_work() {
    for value in [
        vec![0x2c, 1, b'X'],                         // opaque custom type
        vec![0x14, 10],                              // invalid timestamp precision
        vec![0x3a, 154, 0],                          // impossible decimal precision
        vec![0x1e, 0x23, 0x01, 1, 2],                // invalid nullable marker
        vec![0x1e, 0x2a, 1, 0x01, 1, 2],             // unknown alternative
        vec![0x30, 2],                               // unsupported JSON schema version
        vec![0x30, 0, 1, 1, 1, 1, b'x', 1, 0, 0, 0], // missing typed path
        vec![0x17, 1, 1, b'a', 1, 2],                // undeclared enum value
        vec![0x1e, 1, 0xff, 0xff, 0x7f],             // hostile array size
        vec![0x1e; 40],                              // hostile type depth
        vec![0x15, 5, b'a'],                         // would consume the next column
    ] {
        assert_eq!(
            response(packet(&[value])).await.unwrap_err().kind,
            Kind::Protocol
        );
    }
}

#[tokio::test]
async fn shared_simple_aggregate_reads_the_declared_result_type() {
    let mut value = vec![0x2e];
    put_text(&mut value, "sum");
    value.extend([0, 1, 0x04]);
    value.extend(123u64.to_le_bytes());
    let data = response(packet(&[value.clone()])).await.unwrap();
    assert_eq!(data.rows[0], [Some("123".into()), Some("99".into())]);
    value[5] = 1;
    assert!(response(packet(&[value])).await.is_err());
}
