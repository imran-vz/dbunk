use super::*;

fn block(ty: &str, n: u8) -> Vec<u8> {
    let mut reply = vec![1, 0, 0, 1, n];
    field(&mut reply, "value", ty);
    reply
}

fn dynamic(reply: &mut Vec<u8>, version: u64, types: &[&str]) {
    reply.extend(version.to_le_bytes());
    if version == 1 {
        reply.push(32);
    }
    put_var(reply, types.len() as u64);
    for ty in types {
        put_text(reply, ty);
    }
    if version != 3 {
        reply.extend(0u64.to_le_bytes());
    }
}

#[tokio::test]
async fn json_reassembles_typed_and_sparse_paths_with_per_block_dynamic_layouts() {
    let ty = r#"JSON(max_dynamic_paths=16, id UInt128, SKIP REGEXP 'debug.*')"#;
    let mut reply = block(ty, 2);
    reply.extend(0u64.to_le_bytes());
    reply.extend([16, 3]);
    for name in ["details.active", "details.note", "tags"] {
        put_text(&mut reply, name);
    }
    dynamic(&mut reply, 1, &["Bool"]);
    dynamic(&mut reply, 1, &["String"]);
    dynamic(&mut reply, 1, &["Array(String)"]);
    reply.extend(u128::MAX.to_le_bytes());
    reply.extend(9u128.to_le_bytes());
    reply.extend([0, 255, 1]); // Bool sorts before SharedVariant
    reply.extend([1, 1]); // String sorts after SharedVariant
    put_text(&mut reply, "quote: \"");
    put_text(&mut reply, "雪");
    reply.extend([255, 0]);
    reply.extend(2u64.to_le_bytes());
    put_text(&mut reply, "a");
    put_text(&mut reply, "b");
    reply.extend([0; 16]); // empty JSON shared data
    reply.extend(block(ty, 1));
    reply.extend(2u64.to_le_bytes());
    reply.push(1);
    put_text(&mut reply, "details.note");
    dynamic(&mut reply, 2, &["UInt64"]);
    reply.extend(4u128.to_le_bytes());
    reply.push(1);
    reply.extend(u64::MAX.to_le_bytes());
    reply.extend([0; 8]);
    reply.push(5);
    let result = response(reply).await.unwrap();
    assert_eq!(result.columns[0].type_name, ty);
    assert_eq!(
        result.rows[0][0].as_deref(),
        Some(
            r#"{"details":{"active":true,"note":"quote: \""},"id":340282366920938463463374607431768211455}"#
        )
    );
    assert_eq!(
        result.rows[1][0].as_deref(),
        Some(r#"{"details":{"note":"雪"},"id":9,"tags":["a","b"]}"#)
    );
    assert_eq!(
        result.rows[2][0].as_deref(),
        Some(r#"{"details":{"note":18446744073709551615},"id":4}"#)
    );
}

#[tokio::test]
async fn flattened_json_and_dynamic_use_the_transmitted_order_and_last_index_for_null() {
    let mut reply = block("Array(JSON)", 1);
    reply.extend(3u64.to_le_bytes());
    reply.push(1);
    put_text(&mut reply, "value");
    dynamic(&mut reply, 3, &["UInt8", "String"]);
    reply.extend(3u64.to_le_bytes());
    reply.extend([1, 2, 0, 42]);
    put_text(&mut reply, "ok");
    reply.push(5);
    assert_eq!(
        response(reply).await.unwrap().rows[0][0].as_deref(),
        Some(r#"[{"value":"ok"},{},{"value":42}]"#)
    );
}

#[tokio::test]
async fn shared_overflow_uses_row_binary_for_each_value_and_preserves_precision() {
    let mut reply = block("JSON(max_dynamic_paths=0)", 2);
    reply.extend(0u64.to_le_bytes());
    reply.extend([0, 0]);
    reply.extend(2u64.to_le_bytes());
    reply.extend(3u64.to_le_bytes());
    for key in ["x", "y", "z"] {
        put_text(&mut reply, key);
    }
    reply.extend([7, 0x19, 9, 3]);
    reply.extend((-1200i32).to_le_bytes());
    reply.extend([6, 0x1e, 1, 3, 1, 2, 3]);
    reply.extend([4, 0x15, 2, b'h', b'i', 5]);
    let rows = response(reply).await.unwrap().rows;
    assert_eq!(rows[0][0].as_deref(), Some(r#"{"x":-1.200,"y":[1,2,3]}"#));
    assert_eq!(rows[1][0].as_deref(), Some(r#"{"z":"hi"}"#));

    let mut reply = block("Array(Dynamic(max_types=1))", 1);
    dynamic(&mut reply, 1, &["Int8"]);
    reply.extend(3u64.to_le_bytes());
    reply.extend([1, 0, 255, 254, 4, 0x15, 2, b'h', b'i', 5]);
    assert_eq!(
        response(reply).await.unwrap().rows[0][0].as_deref(),
        Some(r#"["hi",-2,null]"#)
    );
}

#[tokio::test]
async fn compact_variant_accepts_only_a_complete_bounded_granule() {
    let packet = |bytes: &[u8]| {
        let mut reply = block("Variant(String, UInt8)", 3);
        reply.extend(1u64.to_le_bytes());
        reply.extend_from_slice(bytes);
        reply.push(5);
        reply
    };
    let rows = response(packet(&[3, 1, 1, 7, 8, 9])).await.unwrap().rows;
    assert_eq!(rows[1][0].as_deref(), Some("8"));
    let rows = response(packet(&[3, 0, 255, 0, 1, 1, b'x', 8]))
        .await
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![None], vec![Some("x".into())], vec![Some("8".into())]]
    );
    for bad in [&[4, 0][..], &[3, 1, 2], &[3, 2, 1]] {
        assert_eq!(
            response(packet(bad)).await.unwrap_err().kind,
            Kind::Protocol
        );
    }
}

#[tokio::test]
async fn malformed_dynamic_metadata_and_spill_values_never_cross_column_boundaries() {
    let mut duplicate = block("Dynamic", 1);
    dynamic(&mut duplicate, 2, &["UInt8", "UInt8"]);
    let mut invalid_index = block("Dynamic", 1);
    dynamic(&mut invalid_index, 3, &["String"]);
    invalid_index.push(2);
    let mut wide = block("JSON", 1);
    wide.extend(2u64.to_le_bytes());
    put_var(&mut wide, 100_000);
    let mut conflict = block("JSON", 1);
    conflict.extend(3u64.to_le_bytes());
    conflict.push(2);
    for key in ["x", "x.y"] {
        put_text(&mut conflict, key);
    }
    for _ in 0..2 {
        dynamic(&mut conflict, 3, &["UInt8"]);
    }
    conflict.extend([0, 2, 0, 4]);
    let mut trailing = block("Dynamic", 1);
    dynamic(&mut trailing, 1, &[]);
    trailing.extend([0, 3, 0x01, 42, 0]);
    let mut unknown = block("Dynamic", 1);
    dynamic(&mut unknown, 1, &[]);
    unknown.extend([0, 2, 0xff, 1]);
    for mut bad in [duplicate, invalid_index, wide, conflict, trailing, unknown] {
        bad.push(5);
        assert_eq!(response(bad).await.unwrap_err().kind, Kind::Protocol);
    }
}

#[tokio::test]
async fn typed_nullable_and_tuple_paths_remain_json_even_without_dynamic_fields() {
    let mut reply = block("JSON(a Nullable(String), b Tuple(String, UInt64))", 1);
    reply.extend(0u64.to_le_bytes());
    reply.extend([0, 0, 1, 0]); // no dynamic paths, NULL flag, empty underlying string
    put_text(&mut reply, "a");
    reply.extend(17u64.to_le_bytes());
    reply.extend([0; 8]);
    reply.push(5);
    let rows = response(reply).await.unwrap().rows;
    assert_eq!(rows[0][0].as_deref(), Some(r#"{"a":null,"b":["a",17]}"#));
}
