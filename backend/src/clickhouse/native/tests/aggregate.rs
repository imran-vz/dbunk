use super::*;

// An ordinary following column makes over- and under-consumption visible.
fn packet(ty: &str, rows: u8, payload: &[u8]) -> Vec<u8> {
    let mut reply = vec![1, 0, 0, 2, rows];
    field(&mut reply, "state", ty);
    reply.extend(payload);
    field(&mut reply, "sentinel", "UInt8");
    reply.extend(0..rows);
    reply.push(5);
    reply
}

async fn check(ty: &str, payload: &[u8], expected: &[&str]) {
    let data = response(packet(ty, expected.len() as u8, payload))
        .await
        .unwrap();
    assert_eq!(data.columns[0].type_name, ty);
    for (index, value) in expected.iter().enumerate() {
        assert_eq!(
            data.rows[index],
            [Some(value.to_string()), Some(index.to_string())]
        );
    }
}

#[tokio::test]
async fn exact_accumulators_preserve_counts_and_do_not_finalize_averages() {
    check(
        "AggregateFunction(count)",
        &[0, 0xac, 2],
        &[r#"{"count":0}"#, r#"{"count":300}"#],
    )
    .await;
    check(
        "AggregateFunction(sum, Int8)",
        &(-1234_i64).to_le_bytes(),
        &[r#"{"sum":-1234}"#],
    )
    .await;
    check(
        "AggregateFunction(sumWithOverflow, UInt8)",
        &[9],
        &[r#"{"sum":9}"#],
    )
    .await;
    let mut average = (-123456_i128).to_le_bytes().to_vec();
    put_var(&mut average, 129);
    check(
        "AggregateFunction(avg, Decimal(15, 3))",
        &average,
        &[r#"{"sum":-123.456,"count":129}"#],
    )
    .await;
    let mut sum = vec![0, 1];
    sum.extend(u64::MAX.to_le_bytes());
    check(
        "AggregateFunction(sum, Nullable(UInt64))",
        &sum,
        &[r#"{"empty":true}"#, r#"{"sum":18446744073709551615}"#],
    )
    .await;
    check(
        "SimpleAggregateFunction(sum, UInt64)",
        &u64::MAX.to_le_bytes(),
        &["18446744073709551615"],
    )
    .await;
}

#[tokio::test]
async fn single_string_states_distinguish_absent_empty_and_embedded_nul() {
    let mut values = (-1_i32).to_le_bytes().to_vec();
    for s in ["", "a\0b", "雪"] {
        values.extend((s.len() as i32 + 1).to_le_bytes());
        values.extend(s.as_bytes());
        values.push(0);
    }
    check(
        "AggregateFunction(min, String)",
        &values,
        &[
            r#"{"min":null}"#,
            r#"{"min":""}"#,
            r#"{"min":"a\u0000b"}"#,
            r#"{"min":"雪"}"#,
        ],
    )
    .await;
    check(
        "AggregateFunction(max, UInt16)",
        &[0, 1, 1, 2],
        &[r#"{"max":null}"#, r#"{"max":513}"#],
    )
    .await;
    check(
        "AggregateFunction(groupArray(2), String)",
        b"\x02\x01x\x02yz\0",
        &[r#"{"groupArray":["x","yz"]}"#, r#"{"groupArray":[]}"#],
    )
    .await;
}

#[tokio::test]
async fn malformed_and_opaque_aggregate_states_are_never_skipped_or_guessed() {
    for (name, payload) in [
        ("max, Float32", &[2][..]),
        ("min, String", &[2, 0, 0, 0, b'a', 1][..]),
        ("any, String", &[0xff, 0xff, 0xff, 0x7f][..]),
        ("groupArray(1), UInt8", &[2, 3, 4][..]),
        ("groupArray, UInt8", &[0xff, 0xff, 0x7f][..]),
        ("avg, Nullable(Int64)", &[3][..]),
    ] {
        let ty = format!("AggregateFunction({name})");
        assert!(response(packet(&ty, 1, payload)).await.is_err(), "{name}");
    }
    for name in [
        "uniqExact, UInt64",
        "7, count",
        "groupArraySample(100), String",
        "avg, Array(UInt32)",
    ] {
        let ty = format!("AggregateFunction({name})");
        let err = response(packet(&ty, 1, b"x")).await.unwrap_err();
        assert!(err.message.contains("finalizeAggregation"), "{name}");
    }
}
