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
        "uniqTheta, UInt64",
        "uniqCombined(21), UInt64",
        "7, count",
        "groupArraySample(0), String",
        "avg, Array(UInt32)",
    ] {
        let ty = format!("AggregateFunction({name})");
        let err = response(packet(&ty, 1, b"x")).await.unwrap_err();
        assert!(err.message.contains("finalizeAggregation"), "{name}");
    }
}

#[tokio::test]
async fn distinct_states_distinguish_original_numbers_and_irreversible_hashes() {
    check(
        "AggregateFunction(uniqExact, UInt16)",
        &[2, 1, 0, 0, 2, 0],
        &[r#"{"uniqExact":[1,512]}"#, r#"{"uniqExact":[]}"#],
    )
    .await;
    for name in [
        "uniqExact, String",
        "uniqExact, IPv6",
        "uniqExact, UInt64, String",
        "uniqExact, Tuple(Int32, String)",
    ] {
        let mut raw = vec![1];
        raw.extend(0..16);
        check(
            &format!("AggregateFunction({name})"),
            &raw,
            &[r#"{"uniqExactHashes":["0x000102030405060708090a0b0c0d0e0f"]}"#],
        )
        .await;
    }
    check(
        "AggregateFunction(uniq, UInt64)",
        &[2, 1, 4, 0, 0, 0],
        &[r#"{"skipDegree":2,"hashes":[4]}"#],
    )
    .await;
}

#[tokio::test]
async fn exact_samples_and_tdigest_centroids_keep_state_instead_of_returning_a_percentile() {
    let mut samples = vec![2];
    samples.extend((-7_i32).to_le_bytes());
    samples.extend(216_i32.to_le_bytes());
    check(
        "AggregateFunction(quantilesExact(0.5, 0.95), Decimal(9, 2))",
        &samples,
        &[r#"{"samples":[-0.07,2.16]}"#],
    )
    .await;
    let mut centroids = vec![2];
    for n in [1.25_f32, 2., 3., 5.] {
        centroids.extend(n.to_le_bytes());
    }
    check(
        "AggregateFunction(quantileTDigest(0.75), UInt64)",
        &centroids,
        &[r#"{"centroids":[[1.25,2],[3,5]]}"#],
    )
    .await;
    check(
        "AggregateFunction(quantilesTDigestWeighted(0.5, 0.95), Float64, UInt16)",
        &centroids,
        &[r#"{"centroids":[[1.25,2],[3,5]]}"#],
    )
    .await;
    let mut last = vec![2, 3, 2];
    last.extend(3_u64.to_le_bytes());
    check(
        "AggregateFunction(groupArrayLast(2), UInt8)",
        &last,
        &[r#"{"groupArrayLast":[3,2],"totalValues":3}"#],
    )
    .await;
}

#[tokio::test]
async fn frame_boundaries_distinguish_contiguous_arrays_and_serialized_nested_groups() {
    check(
        "AggregateFunction(groupUniqArray, Array(UInt16))",
        &[2, 4, 1, 0, 0, 2, 0],
        &[r#"{"groupUniqArray":[[1,512],[]]}"#],
    )
    .await;
    check(
        "AggregateFunction(groupArray, Decimal(9, 2))",
        &[1, 4, 202, 0, 0, 0],
        &[r#"{"groupArray":[2.02]}"#],
    )
    .await;
    let mut inner = vec![7];
    inner.extend(2_u64.to_le_bytes());
    inner.push(0);
    inner.extend(3_u64.to_le_bytes());
    inner.extend(b"Hi\0");
    inner.push(1);
    let mut group = vec![1, inner.len() as u8];
    group.extend(inner);
    let ty = "AggregateFunction(groupArray, Tuple(UInt8, Array(Nullable(String))))";
    check(ty, &group, &[r#"{"groupArray":[[7,["Hi",null]]]}"#]).await;
    for delta in [-1, 1] {
        let mut bad = group.clone();
        bad[1] = bad[1].checked_add_signed(delta).unwrap();
        assert!(response(packet(ty, 1, &bad)).await.is_err());
    }
    check(
        "AggregateFunction(groupUniqArray(3), String)",
        b"\x02\x01a\x01b",
        &[r#"{"groupUniqArray":["a","b"]}"#],
    )
    .await;
}

#[tokio::test]
async fn aggregate_counts_flags_and_declared_parameters_are_bounded() {
    for (spec, payload) in [
        ("uniq, String", &[33, 0][..]),
        ("uniqExact, UInt32", &[0xff, 0xff, 0xff, 0x7f][..]),
        (
            "quantileTDigest(0.4), Float32",
            &[1, 0, 0, 0, 0, 0, 0, 0, 0][..],
        ),
        ("quantileExact(1.1), UInt8", &[0][..]),
        ("groupUniqArray(1), UInt8", &[2, 1, 2][..]),
        (
            "groupArrayLast(1), Int8",
            &[1, 5, 0, 0, 0, 0, 0, 0, 0, 0][..],
        ),
        (
            "groupArray, Array(Int32)",
            &[1, 8, 255, 255, 255, 255, 255, 255, 255, 255][..],
        ),
    ] {
        assert!(
            response(packet(&format!("AggregateFunction({spec})"), 1, payload))
                .await
                .is_err(),
            "{spec}"
        );
    }
}

#[tokio::test]
async fn reservoir_and_sampled_arrays_place_sampling_metadata_on_opposite_sides() {
    let mut reservoir = 2_u64.to_le_bytes().to_vec();
    reservoir.extend(99_u64.to_le_bytes());
    put_text(&mut reservoir, "2 3 5");
    reservoir.extend([7, 11]);
    check(
        "AggregateFunction(quantile(0.5), UInt8)",
        &reservoir,
        &[r#"{"capacity":2,"totalValues":99,"rngState":"2 3 5","samples":[7,11]}"#],
    )
    .await;
    let mut array = vec![1, 42, 0];
    array.extend(4_u64.to_le_bytes());
    put_text(&mut array, "2 3 5");
    check(
        "AggregateFunction(groupArraySample(1, 17), UInt16)",
        &array,
        &[r#"{"groupArraySample":[42],"totalValues":4,"rngState":"2 3 5"}"#],
    )
    .await;
    reservoir.truncate(16);
    put_var(&mut reservoir, 4097);
    assert!(
        response(packet("AggregateFunction(quantile, UInt8)", 1, &reservoir))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn arg_states_pair_the_selected_result_and_comparison_value() {
    check(
        "AggregateFunction(argMin, String, UInt16)",
        &[2, 0, 0, 0, b'x', 0, 1, 0, 1, 255, 255, 255, 255, 0],
        &[
            r#"{"argMin":"x","min":256}"#,
            r#"{"argMin":null,"min":null}"#,
        ],
    )
    .await;
    check(
        "AggregateFunction(argMax, Tuple(String, Array(Nullable(UInt8))), Decimal(9, 2))",
        &[1, 1, b'x', 2, 1, 0, 9, 1, 203, 0, 0, 0],
        &[r#"{"argMax":["x",[null,9]],"max":2.03}"#],
    )
    .await;
    for payload in [&[0, 1, 2][..], &[1, 2, 0], &[1, 2, 2]] {
        let ty = "AggregateFunction(argMax, UInt8, UInt8)";
        assert!(response(packet(ty, 1, payload)).await.is_err());
    }
}

#[tokio::test]
async fn distinct_sketches_use_type_dependent_keys_and_container_sizes() {
    check(
        "AggregateFunction(uniqHLL12, UInt16)",
        &[0, 0, 0, 2, 3, 0, 4, 1],
        &[r#"{"keys":[]}"#, r#"{"keys":[3,260]}"#],
    )
    .await;
    for name in [
        "uniqHLL12, UUID",
        "uniqCombined, String",
        "uniqCombined64(12), UInt32",
    ] {
        let mut key = vec![u8::from(!name.starts_with("uniqHLL12")), 1];
        key.extend(u64::MAX.to_le_bytes());
        check(
            &format!("AggregateFunction({name})"),
            &key,
            &[r#"{"hashes":[18446744073709551615]}"#],
        )
        .await;
    }
    let mut hashes = vec![2, 17];
    for n in 0..17_u32 {
        hashes.extend(n.to_le_bytes());
    }
    check(
        "AggregateFunction(uniqCombined(12), UInt64)",
        &hashes,
        &[r#"{"hashes":[0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]}"#],
    )
    .await;
    hashes[0] = 1;
    let ty = "AggregateFunction(uniqCombined(12), UInt64)";
    assert!(response(packet(ty, 1, &hashes)).await.is_err());
    let mut oversized = vec![2, 129, 1];
    for index in 0..129_u64 {
        oversized.extend(index.to_le_bytes());
    }
    let ty = "AggregateFunction(uniqCombined64(12), UInt64)";
    for bad in [&oversized[..], &[4, 0]] {
        assert!(response(packet(ty, 1, bad)).await.is_err());
    }
}

#[tokio::test]
async fn conditional_and_nullable_adapters_distinguish_predicate_and_data() {
    check(
        "AggregateFunction(countIf, UInt8)",
        &[3, 0],
        &[r#"{"count":3}"#, r#"{"count":0}"#],
    )
    .await;
    check(
        "AggregateFunction(count, Nullable(UInt8))",
        &[0, 2],
        &[r#"{"count":0}"#, r#"{"count":2}"#],
    )
    .await;
    check(
        "AggregateFunction(countIf, Nullable(UInt8))",
        &[1, 0, 1, 2],
        &[r#"{"count":0}"#, r#"{"count":2}"#],
    )
    .await;
    check(
        "AggregateFunction(sumIf, UInt16, Nullable(UInt8))",
        &123_u64.to_le_bytes(),
        &[r#"{"sum":123}"#],
    )
    .await;
    check(
        "AggregateFunction(argMaxIf, Nullable(UInt8), UInt16, UInt8)",
        &[0, 1, 1, 42, 1, 1, 2],
        &[r#"{"empty":true}"#, r#"{"argMax":42,"max":513}"#],
    )
    .await;
    check(
        "AggregateFunction(quantileExactIf(0.75), Nullable(UInt8), Bool)",
        &[1, 2, 19, 34, 0],
        &[r#"{"samples":[19,34]}"#, r#"{"empty":true}"#],
    )
    .await;
    // Array results cannot be NULL, and distinct counts have a default.
    check(
        "AggregateFunction(groupArray, Nullable(UInt8))",
        &[2, 7, 9, 0],
        &[r#"{"groupArray":[7,9]}"#, r#"{"groupArray":[]}"#],
    )
    .await;
    check(
        "AggregateFunction(uniqExact, LowCardinality(Nullable(UInt16)))",
        &[1, 1, 1, 2, 1, 0],
        &[r#"{"uniqExact":[513]}"#, r#"{"uniqExact":[]}"#],
    )
    .await;
    check(
        "AggregateFunction(uniqCombined, Nullable(UInt8))",
        &[0, 1, 1, 1, 1, 2, 3, 0],
        &[r#"{"empty":true}"#, r#"{"hashes":[197121]}"#],
    )
    .await;
}

#[tokio::test]
async fn statistics_use_the_declared_precision_and_three_count_encodings() {
    let raw = [3.0_f32, 3., 5.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect::<Vec<_>>();
    check(
        "AggregateFunction(stddevSamp, Float32)",
        &raw,
        &[r#"{"count":3,"sum":3,"sumSquares":5}"#],
    )
    .await;
    let mixed = [3.0_f64, 3., 6., 10., 5., 20.]
        .into_iter()
        .flat_map(f64::to_le_bytes)
        .collect::<Vec<_>>();
    check(
        "AggregateFunction(corr, Float32, Float64)",
        &mixed,
        &[r#"{"count":3,"sumX":3,"sumY":6,"sumXY":10,"sumXX":5,"sumYY":20}"#],
    )
    .await;
    let mut stable = vec![0xac, 2];
    stable.extend(
        [1.0_f64, 2., 4., 2., 8.]
            .into_iter()
            .flat_map(f64::to_le_bytes),
    );
    check(
        "AggregateFunction(corrStable, UInt64, UInt32)",
        &stable,
        &[r#"{"count":300,"meanX":1,"meanY":2,"coMoment":4,"m2X":2,"m2Y":8}"#],
    )
    .await;
    let mut regression = 3_u64.to_le_bytes().to_vec();
    regression.extend(
        [3.0_f64, 6., 5., 10.]
            .into_iter()
            .flat_map(f64::to_le_bytes),
    );
    check(
        "AggregateFunction(simpleLinearRegression, Int8, UInt16)",
        &regression,
        &[r#"{"count":3,"sumX":3,"sumY":6,"sumXX":5,"sumXY":10}"#],
    )
    .await;
    let kurt = [1_f64, f64::INFINITY, f64::NAN, 1., 2.]
        .into_iter()
        .flat_map(f64::to_le_bytes)
        .collect::<Vec<_>>();
    check(
        "AggregateFunction(kurtPop, Float64)",
        &kurt,
        &[r#"{"count":1,"sum":"inf","sumSquares":"NaN","sumCubes":1,"sumFourth":2}"#],
    )
    .await;
}

#[tokio::test]
async fn weighted_averages_bit_masks_and_majority_counters_preserve_field_widths() {
    let mut unsigned = 17_u64.to_le_bytes().to_vec();
    put_var(&mut unsigned, 300);
    check(
        "AggregateFunction(avgWeighted, UInt8, UInt32)",
        &unsigned,
        &[r#"{"weightedSum":17,"weight":300}"#],
    )
    .await;
    let mut signed = (-14_i64).to_le_bytes().to_vec();
    signed.extend((-7_i64).to_le_bytes());
    check(
        "AggregateFunction(avgWeighted, Int32, Int8)",
        &signed,
        &[r#"{"weightedSum":-14,"weight":-7}"#],
    )
    .await;
    check(
        "AggregateFunction(groupBitOr, UInt16)",
        &[3, 0, 0, 2],
        &[r#"{"bitOr":3}"#, r#"{"bitOr":512}"#],
    )
    .await;
    let mut heavy = vec![1, 42];
    heavy.extend(45_u64.to_le_bytes());
    check(
        "AggregateFunction(anyHeavy, UInt8)",
        &heavy,
        &[r#"{"anyHeavy":42,"counter":45}"#],
    )
    .await;
}

#[tokio::test]
async fn invalid_statistical_and_nullable_states_stop_before_the_next_column() {
    let ty = "AggregateFunction(varSamp, Float32)";
    for count in [-1.0_f32, f32::NAN, 1.5, f32::INFINITY] {
        let raw = [count, 0., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert!(response(packet(ty, 1, &raw)).await.is_err());
    }
    for spec in [
        "uniqExact, Nullable(Int32)",
        "sumIf, UInt8, String",
        "varPop, String",
        "corr, Float32",
        "avgWeighted, UInt32, Decimal(9, 2)",
        "groupBitAnd, Float32",
        "min, Nullable(Nothing)",
    ] {
        assert!(
            response(packet(&format!("AggregateFunction({spec})"), 1, &[0]))
                .await
                .is_err(),
            "{spec}"
        );
    }
}

#[tokio::test]
async fn top_k_preserves_estimation_errors_and_sparse_filter_positions() {
    // Two rows with distinct key widths followed by the ordinary sentinel.
    let mut raw = vec![1, 2, b'x', b'y', 0x81, 1, 3, 8, 0, 0, 0, 5, 0, 0, 0, 2];
    raw.extend([1, 0, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
    check(
        "AggregateFunction(topKWeighted(1, 1, 'counts'), String, UInt32)",
        &raw,
        &[
            r#"{"counters":[{"key":"xy","count":129,"error":3}],"filterSize":8,"filter":[[3,5],[7,2]]}"#,
            r#"{"counters":[{"key":"","count":1,"error":0}],"filterSize":8,"filter":[]}"#,
        ],
    ).await;
    for payload in [
        &[2][..], // more retained counters than k times load factor
        &[1, 7, 1, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0],
        &[0, 0],
        &[0, 0xff, 0xff, 0x7f],
    ] {
        let ty = "AggregateFunction(topK(1, 1), UInt8)";
        assert!(response(packet(ty, 1, payload)).await.is_err());
    }
}

#[tokio::test]
async fn empty_nullable_top_k_states_keep_the_following_column_aligned() {
    let empty = r#"{"counters":[],"filterSize":64,"filter":[]}"#;
    for (ty, marked) in [
        ("topK(2), Nullable(UInt32)", false),
        ("topKWeighted(2), Nullable(UInt64), UInt64", true),
        ("approx_top_sum(2, 10), UInt64, Nullable(UInt64)", true),
        ("topKWeightedIf(2), Nullable(UInt64), UInt64, UInt8", false),
    ] {
        let mut payload = Vec::new();
        if marked {
            payload.push(1);
        }
        payload.extend([0, 64]);
        payload.extend([0; 64]);
        check(&format!("AggregateFunction({ty})"), &payload, &[empty]).await;
    }
}

#[tokio::test]
async fn array_and_for_each_use_different_nested_state_boundaries() {
    check(
        "AggregateFunction(quantileExactInclusiveArrayIf(0.5), Array(UInt16), UInt8)",
        &[2, 1, 0, 0, 1],
        &[r#"{"samples":[1,256]}"#],
    )
    .await;
    let mut data = 2_u64.to_le_bytes().to_vec();
    data.extend(6_u64.to_le_bytes());
    data.extend(10_u64.to_le_bytes());
    data.extend(0_u64.to_le_bytes());
    let ty = "AggregateFunction(sumForEach, Array(UInt8))";
    check(
        ty,
        &data,
        &[r#"{"forEach":[{"sum":6},{"sum":10}]}"#, r#"{"forEach":[]}"#],
    )
    .await;
    assert!(response(packet(ty, 1, &u64::MAX.to_le_bytes()))
        .await
        .is_err());
}

#[tokio::test]
async fn weighted_distributions_keep_key_precision_and_full_width_weights() {
    let mut exact = vec![1];
    exact.extend((-123_i32).to_le_bytes());
    exact.extend(u64::MAX.to_le_bytes());
    check(
        "AggregateFunction(quantileExactWeighted(0.5), Decimal(9, 2), UInt16)",
        &exact,
        &[r#"{"weightedSamples":[[-1.23,18446744073709551615]]}"#],
    )
    .await;
    let mut approx = vec![1, 0xc0, 0x3f];
    approx.extend(4_u64.to_le_bytes());
    check(
        "AggregateFunction(quantileBFloat16(0.5), Float64)",
        &approx,
        &[r#"{"weightedSamples":[[1.5,4]]}"#],
    )
    .await;
    let mut histogram = Vec::new();
    histogram.extend(0_f64.to_le_bytes());
    histogram.extend(3_f64.to_le_bytes());
    histogram.push(1);
    histogram.extend(1.5_f64.to_le_bytes());
    histogram.extend(4_f64.to_le_bytes());
    check(
        "AggregateFunction(histogram(2), Nullable(UInt16))",
        &histogram,
        &[r#"{"lower":0,"upper":3,"points":[[1.5,4]]}"#],
    )
    .await;
}

#[tokio::test]
async fn timing_quantiles_retain_samples_and_sparse_histogram_overflow() {
    let mut data = vec![1, 1, 0, 7, 0, 2];
    data.extend(32_u64.to_le_bytes());
    data.extend([0, 0].repeat(32));
    data.push(3);
    data.extend(40_u64.to_le_bytes());
    for (index, count) in [(42_u16, 8_u64), (1025, 30)] {
        data.extend(index.to_le_bytes());
        data.extend(count.to_le_bytes());
    }
    data.extend(30_000_u16.to_le_bytes());
    let ty = "AggregateFunction(quantilesTiming(0.5, 0.9), UInt16)";
    let medium = format!(r#"{{"samples":[{}]}}"#, vec!["0"; 32].join(","));
    check(
        ty,
        &data,
        &[
            r#"{"samples":[7]}"#,
            &medium,
            r#"{"count":40,"buckets":[[42,8],[1040,30]],"overflow":2}"#,
        ],
    )
    .await;
    for payload in [
        &[1, 32, 0][..],
        &[1, 1, 0, 255, 255],
        &[3, 40, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
    ] {
        assert!(response(packet(ty, 1, payload)).await.is_err());
    }
}
