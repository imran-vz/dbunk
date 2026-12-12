use super::*;

#[test]
fn settings_reject_duplicate_keys_control_parameters_and_untyped_values() {
    assert_eq!(
        parse(Some("join_use_nulls=1, session_timezone=Asia/Kolkata")).unwrap(),
        [
            ("join_use_nulls", "1"),
            ("session_timezone", "Asia/Kolkata")
        ]
    );
    for text in [
        "password=secret",
        "query=1",
        "session_id=1",
        "max_block_size=1&user=x",
        "join_use_nulls=2",
        "output_format_native_write_json_as_string=true",
        "max_result_rows=1,max_result_rows=0",
        "log_queries=1;SELECT 1",
    ] {
        assert!(parse(Some(text)).is_err(), "{text}");
    }
}

#[test]
fn read_settings_preserve_wire_values_and_unquote_lists() {
    assert_eq!(
        parse(Some(concat!(
            "join_algorithm='direct,hash', format_csv_delimiter=\",\",",
            "session_timezone=Etc/GMT+5, date_time_input_format=best_effort_us, ",
            "input_format_csv_detect_header=1",
        )))
        .unwrap(),
        [
            ("join_algorithm", "direct,hash"),
            ("format_csv_delimiter", ","),
            ("session_timezone", "Etc/GMT+5"),
            ("date_time_input_format", "best_effort_us"),
            ("input_format_csv_detect_header", "1"),
        ]
    );
    assert!(parse(Some(concat!(
        "insert_quorum=auto,insert_quorum_parallel=0,select_sequential_consistency=1,",
        "distributed_aggregation_memory_efficient=1,max_execution_time_leaf=0.125,",
        "max_bytes_ratio_before_external_group_by=0.50",
    )))
    .is_ok());
    assert!(parse(Some(concat!(
        "max_result_rows=0,max_insert_threads=0,",
        "max_bytes_before_external_sort=0,max_execution_time_leaf=0",
    )))
    .is_ok());
}

#[test]
fn ambiguous_and_conflicting_values_fail_closed() {
    for input in [
        "join_algorithm='hash,hash'",
        "join_algorithm='hash,unknown'",
        "join_algorithm='hash,parallel_hash",
        "join_algorithm='hash'junk",
        "join_algorithm='hash,password=x'",
        "join_algorithm=hash,",
        "format_csv_delimiter='||'",
        "session_timezone=Unknown/Zone",
        "max_bytes_ratio_before_external_sort=NaN",
        "max_bytes_ratio_before_external_sort=1.000001",
        "max_execution_time_leaf=0.0000001",
        "max_execution_time_leaf=1e9",
        "max_bytes_to_read_leaf=0",
        "max_network_bandwidth=18446744073709551616",
        "insert_quorum=-1",
        "insert_quorum_parallel=1,select_sequential_consistency=1",
        "enable_analyzer=1,allow_experimental_analyzer=0",
        "grace_hash_join_initial_buckets=32,grace_hash_join_max_buckets=16",
        "min_execution_speed=20,max_execution_speed=10",
    ] {
        assert!(parse(Some(input)).is_err(), "{input}");
    }
}

#[test]
fn settings_cannot_override_driver_or_enable_partial_results() {
    for input in [
        "user=private",
        "password=private",
        "session_timezone='UTC&password=private'",
        "readonly=0",
        "max_threads=5",
        "max_memory_usage=0",
        "max_execution_time=0",
        "query_cache_share_between_users=1",
        "default_format=CSV",
        "output_format_json_quote_64bit_integers=0",
        "output_format_native_use_flattened_dynamic_and_json_serialization=1",
        "send_progress_in_http_headers=1",
        "skip_unavailable_shards=1",
        "input_format_allow_errors_num=1",
        "read_overflow_mode=break",
        "group_by_overflow_mode=any",
        "result_overflow_mode=break",
        "join_use_nulls=1\n",
    ] {
        let error = parse(Some(input)).unwrap_err();
        assert!(!error.contains("private"));
    }
    assert!(parse(Some(&"x".repeat(4097))).is_err());
}

#[test]
fn cache_optimizer_and_insert_settings_preserve_acknowledgement_and_limits() {
    let parsed = parse(Some(concat!(
        "enable_reads_from_query_cache=false,optimize_functions_to_subcolumns=TRUE,",
        "async_insert=true,wait_for_async_insert=1,",
        "async_insert_busy_timeout_min_ms=50,async_insert_busy_timeout_max_ms=500,",
        "short_circuit_function_evaluation=force_enable,union_default_mode=DISTINCT,",
        "count_distinct_implementation=uniqExact,max_bytes_before_remerge_sort=65536",
    )))
    .unwrap();
    assert_eq!(
        &parsed[0..3],
        &[
            ("enable_reads_from_query_cache", "0"),
            ("optimize_functions_to_subcolumns", "1"),
            ("async_insert", "1")
        ]
    );
    for invalid in [
        "async_insert=1",
        "wait_for_async_insert=0",
        "async_insert=1,wait_for_async_insert=false",
        "async_insert_busy_timeout_ms=5,async_insert_busy_timeout_max_ms=20",
        "async_insert_busy_timeout_min_ms=6,async_insert_busy_timeout_ms=5",
        "async_insert_max_data_size=1073741825",
        "query_cache_tag=secret",
        "query_cache_share_between_users=true",
        "query_cache_system_table_handling=save",
        "materialized_views_ignore_errors=true",
        "partial_result_on_first_cancel=1",
        "skip_unavailable_shards=true",
        "max_bytes_before_remerge_sort=true",
        "prefer_column_name_to_alias=yes",
        "short_circuit_function_evaluation=unexpected",
        "count_distinct_implementation=uniqExact()",
    ] {
        assert!(parse(Some(invalid)).is_err(), "{invalid}");
    }
}
