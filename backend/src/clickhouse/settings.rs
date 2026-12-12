//! Only named non-secret query settings may be stored. Never pass a raw
//! query string through to the HTTP endpoint or concatenate it into SQL.
//! The driver owns the wire format, session, auth and dedicated query limits.
use crate::ClickHouseStoredConnection;
use values::{decimal, number};

#[cfg(test)]
mod tests;
mod values;

pub(super) fn parse(input: Option<&str>) -> Result<Vec<(&str, &str)>, String> {
    let Some(mut input) = input else {
        return Ok(Vec::new());
    };
    if input.is_empty() || input.len() > 4096 || input.chars().any(char::is_control) {
        return Err("Enter up to 4096 bytes of comma-separated ClickHouse settings".into());
    }
    let mut entries = Vec::new();
    loop {
        let (key, value, next) = values::pair(input)?;
        if entries.iter().any(|(known, _)| *known == key) {
            return Err("Duplicate ClickHouse setting".into());
        }
        let value = check(key, value)?;
        entries.push((key, value));
        let Some(rest) = next else { break };
        input = rest;
    }
    values::check_pairs(&entries)?;
    Ok(entries)
}

// Both transports send the same settings as strings. Never normalize a
// numeric, enum or path as if it were a boolean.
fn check<'a>(key: &str, mut value: &'a str) -> Result<&'a str, String> {
    // Preserve existing profiles with zero-valued server defaults. These
    // settings never change the driver's own response and time limits.
    let valid = match key {
        "max_rows_to_read" | "max_bytes_to_read" | "max_rows_to_group_by"
        | "max_rows_to_sort" | "max_bytes_to_sort" | "max_bytes_before_external_group_by"
        | "max_bytes_before_external_sort" | "max_rows_in_join" | "max_bytes_in_join"
        | "max_rows_in_set" | "max_bytes_in_set" | "max_result_rows" | "max_result_bytes"
        | "max_rows_in_distinct" | "max_bytes_in_distinct" => number(value, 0, i64::MAX as u64),
        "max_rows_to_read_leaf" | "max_bytes_to_read_leaf" | "max_rows_to_transfer"
        | "max_bytes_to_transfer" | "max_network_bandwidth" | "max_network_bytes"
        | "min_execution_speed" | "max_execution_speed" | "min_execution_speed_bytes"
        | "max_execution_speed_bytes" | "max_temporary_data_on_disk_size_for_query"
        | "group_by_two_level_threshold" | "group_by_two_level_threshold_bytes"
        | "parallel_replicas_min_number_of_rows_per_replica" | "max_rows_in_set_to_optimize_join"
        | "cross_join_min_rows_to_compress" | "cross_join_min_bytes_to_compress"
        | "partial_merge_join_left_table_buffer_bytes" => number(value, 1, i64::MAX as u64),
        "max_bytes_ratio_before_external_sort" | "max_bytes_ratio_before_external_group_by"
        | "totals_auto_threshold" => decimal(value, 1),
        "max_block_size" | "max_insert_block_size" => number(value, 0, 1 << 24),
        "max_joined_block_size_rows"
        | "min_joined_block_size_rows" | "partial_merge_join_rows_in_right_blocks"
        | "input_format_max_rows_to_read_for_schema_inference" => number(value, 1, 1 << 24),
        "preferred_block_size_bytes" => number(value, 0, 1 << 30),
        "aggregation_in_order_max_block_bytes"
        | "max_joined_block_size_bytes" | "min_joined_block_size_bytes"
        | "input_format_max_bytes_to_read_for_schema_inference" => number(value, 1, 1 << 30),
        "max_insert_threads" | "max_download_threads" | "max_final_threads"
        | "max_distributed_connections" | "max_parallel_replicas" => number(value, 0, 1024),
        "max_parser_depth" => number(value, 0, 4096),
        "max_ast_depth" | "max_subquery_depth"
        | "max_recursive_cte_evaluation_depth" => number(value, 1, 4096),
        "max_ast_elements" | "max_expanded_ast_elements" | "optimize_skip_unused_shards_limit"
        | "max_parser_backtracks" => number(value, 1, 10_000_000),
        "max_columns_to_read" | "max_temporary_columns" | "max_temporary_non_const_columns"
        | "grace_hash_join_initial_buckets"
        | "grace_hash_join_max_buckets" => number(value, 1, 65_536),
        "max_query_size" => number(value, 0, 64 << 20),
        "max_partitions_per_insert_block" => number(value, 0, 65_536),
        "join_on_disk_max_files_to_merge" | "max_external_merge_fan_in" => number(value, 2, 1024),
        "priority" | "load_balancing_first_offset" => number(value, 0, 65_535),
        "max_distributed_depth" | "optimize_skip_unused_shards_nesting"
        | "force_optimize_skip_unused_shards_nesting" => number(value, 1, 128),
        "connect_timeout" | "send_timeout" | "receive_timeout" | "max_replica_delay_for_distributed_queries" => number(value, 0, 86_400),
        "distributed_ddl_task_timeout" | "query_cache_ttl"
        | "timeout_before_checking_execution_speed" => number(value, 1, 86_400),
        "max_execution_time_leaf" => number(value, 0, 86_400) || decimal(value, 86_400),
        "max_estimated_execution_time" => decimal(value, 86_400),
        "insert_quorum_timeout" => number(value, 0, 86_400_000),
        "hedged_connection_timeout_ms" | "receive_data_timeout_ms" => number(value, 1, 86_400_000),

        // Per-query IO and aggregation. Do not alter account-wide quotas.
        "max_bytes_before_remerge_sort" | "min_insert_block_size_bytes"
        | "min_insert_block_size_bytes_for_materialized_views" | "preferred_max_column_in_block_size_bytes"
        | "prefer_external_sort_block_bytes" => number(value, 0, 1 << 30),
        "min_insert_block_size_rows" | "min_insert_block_size_rows_for_materialized_views"
        | "read_in_order_two_level_merge_threshold" | "join_output_by_rowlist_perkey_rows_threshold"
        => number(value, 0, 1 << 24),
        "aggregation_memory_efficient_merge_threads" => number(value, 0, 1024),
        "max_remote_read_network_bandwidth" | "max_remote_write_network_bandwidth"
        | "max_local_read_bandwidth" | "max_local_write_bandwidth"
        | "read_backoff_max_throughput" => number(value, 1, i64::MAX as u64),
        "read_backoff_min_latency_ms" | "read_backoff_min_interval_between_events_ms"
        | "query_cache_min_query_duration" => number(value, 0, 86_400_000),
        "read_backoff_min_events" | "query_cache_min_query_runs" | "query_cache_max_entries" =>
            number(value, 1, 1_000_000),
        "query_cache_max_size_in_bytes" => number(value, 1, 1 << 40),
        "query_cache_nondeterministic_function_handling" | "query_cache_system_table_handling" =>
            matches!(value, "throw" | "ignore"),

        // Async insertion is opt-in and must report the final server result.
        "async_insert" | "async_insert_use_adaptive_busy_timeout"
        | "async_insert_deduplicate" | "optimize_on_insert" | "parallel_view_processing"
        | "throw_if_no_data_to_insert" => values::boolean(&mut value),
        "wait_for_async_insert" => values::boolean(&mut value) && value == "1",
        "wait_for_async_insert_timeout" => number(value, 1, 86_400),
        "async_insert_busy_timeout_ms" | "async_insert_busy_timeout_min_ms"
        | "async_insert_busy_timeout_max_ms" | "async_insert_poll_timeout_ms" => number(value, 1, 86_400_000),
        "async_insert_max_data_size" => number(value, 1, 1 << 30),
        "async_insert_max_query_number" => number(value, 1, 1_000_000),

        // Never opt a connection into silently incomplete results.
        "read_overflow_mode" | "read_overflow_mode_leaf" | "result_overflow_mode"
        | "timeout_overflow_mode" | "timeout_overflow_mode_leaf" | "group_by_overflow_mode"
        | "sort_overflow_mode" | "join_overflow_mode" | "set_overflow_mode"
        | "transfer_overflow_mode" | "distinct_overflow_mode"
        | "date_time_overflow_behavior" => value == "throw",
        "input_format_allow_errors_num" | "input_format_allow_errors_ratio" => value == "0",
        "skip_unavailable_shards" | "materialized_views_ignore_errors"
        | "distributed_insert_skip_read_only_replicas" | "partial_result_on_first_cancel"
        | "insert_null_as_default" => values::boolean(&mut value) && value == "0",

        "use_uncompressed_cache" | "use_query_cache" | "use_query_condition_cache"
        | "use_skip_indexes" | "optimize_read_in_order" | "optimize_move_to_prewhere"
        | "optimize_aggregation_in_order" | "optimize_respect_aliases"
        | "enable_positional_arguments" | "allow_experimental_analyzer" | "enable_analyzer"
        | "group_by_use_nulls" | "final" | "extremes" | "log_queries" | "log_query_threads"
        | "log_profile_events" | "cast_keep_nullable" | "aggregate_functions_null_for_empty"
        | "allow_suspicious_low_cardinality_types" | "allow_experimental_object_type" => values::boolean(&mut value),
        "totals_mode" => matches!(value, "before_having" | "after_having_exclusive" | "after_having_inclusive" | "after_having_auto"),

        "enable_reads_from_query_cache" | "enable_writes_to_query_cache"
        | "query_cache_compress_entries" | "query_cache_squash_partial_results"
        | "prefer_column_name_to_alias" | "enable_global_with_statement" | "enable_order_by_all"
        | "asterisk_include_alias_columns" | "asterisk_include_materialized_columns"
        | "joined_subquery_requires_alias" | "single_join_prefer_left_table"
        | "multiple_joins_try_to_keep_original_names" | "allow_experimental_json_type"
        | "allow_experimental_dynamic_type" | "allow_experimental_variant_type"
        | "transform_null_in" | "least_greatest_legacy_null_behavior"
        | "function_json_value_return_type_allow_nullable" | "function_json_value_return_type_allow_complex"
        | "empty_result_for_aggregation_by_empty_set" | "empty_result_for_aggregation_by_constant_keys_on_empty_set"
        | "normalize_function_names" | "short_circuit_function_evaluation_for_nulls"
        | "enable_early_constant_folding" | "enable_multiple_prewhere_read_steps"
        | "enable_optimize_predicate_expression" | "enable_optimize_predicate_expression_to_final_subquery"
        | "read_in_order_use_buffering" | "read_in_order_use_virtual_row"
        | "optimize_move_to_prewhere_if_final" | "optimize_use_projections"
        | "optimize_use_implicit_projections" | "optimize_use_projection_filtering"
        | "optimize_trivial_count_query" | "optimize_functions_to_subcolumns"
        | "optimize_read_in_window_order" | "optimize_distinct_in_order"
        | "optimize_sorting_by_input_stream_properties" | "optimize_rewrite_sum_if_to_count_if"
        | "optimize_rewrite_array_exists_to_has" | "optimize_rewrite_regexp_functions"
        | "optimize_rewrite_aggregate_function_with_if" | "optimize_uniq_to_count"
        | "count_distinct_optimization" | "optimize_count_from_files"
        | "enable_software_prefetch_in_aggregation" | "allow_aggregate_partitions_independently"
        | "compile_aggregate_expressions" | "compile_expressions" | "compile_sort_description"
        | "allow_simdjson" | "apply_mutations_on_fly" => values::boolean(&mut value),
        "short_circuit_function_evaluation" => matches!(value, "enable" | "disable" | "force_enable"),
        "short_circuit_function_evaluation_for_nulls_threshold" => decimal(value, 1),
        "union_default_mode" | "intersect_default_mode" | "except_default_mode" => matches!(value, "ALL" | "DISTINCT"),
        "count_distinct_implementation" => matches!(value, "uniqExact" | "uniq" | "uniqCombined" | "uniqCombined64" | "uniqHLL12"),

        // Use the TCP decoder's timezone database for both transports.
        "session_timezone" => value.len() <= 128 && value.parse::<klickhouse::Tz>().is_ok(),
        "date_time_input_format" => matches!(value, "basic" | "best_effort" | "best_effort_us"),
        "date_time_output_format" => matches!(value, "simple" | "iso" | "unix_timestamp"),
        "enable_time_time64_type" | "enable_extended_results_for_datetime_functions"
        | "to_start_of_interval_preserves_argument_type" | "formatdatetime_f_prints_single_zero"
        | "formatdatetime_f_prints_scale_number_of_digits" | "formatdatetime_parsedatetime_m_is_month_name"
        | "parsedatetime_parse_without_leading_zeros" | "parsedatetime_e_requires_space_padding"
        | "formatdatetime_format_without_leading_zeros" => values::boolean(&mut value),

        "mutations_sync" | "alter_sync" | "force_optimize_skip_unused_shards"
        | "cross_to_inner_join_rewrite" => matches!(value, "0" | "1" | "2"),
        "insert_quorum" => value == "auto" || number(value, 1, 1024),
        "insert_quorum_parallel" | "insert_deduplicate" | "distributed_foreground_insert"
        | "prefer_localhost_replica" | "fallback_to_stale_replicas_for_distributed_queries"
        | "select_sequential_consistency" | "update_sequential_consistency"
        | "use_hedged_requests" | "allow_changing_replica_until_first_data_packet"
        | "distributed_aggregation_memory_efficient" | "optimize_distributed_group_by_sharding_key"
        | "optimize_skip_unused_shards" | "optimize_skip_unused_shards_rewrite_in"
        | "parallel_replicas_prefer_local_join" | "prefer_global_in_and_join" => values::boolean(&mut value),
        "load_balancing" => matches!(value, "random" | "nearest_hostname" | "hostname_levenshtein_distance" | "in_order" | "first_or_random" | "round_robin"),
        "distributed_product_mode" => matches!(value, "deny" | "local" | "global" | "allow"),
        "join_algorithm" => values::join_algorithms(value),
        "join_default_strictness" => matches!(value, "ALL" | "ANY"),
        "join_use_nulls" | "join_any_take_last_row" | "any_join_distinct_right_table_keys"
        | "joined_block_split_single_row" | "parallel_non_joined_rows_processing" => values::boolean(&mut value),

        // Optional compatibility mode for JSON paths with exotic shared values.
        "output_format_native_write_json_as_string" => matches!(value, "0" | "1"),
        "format_csv_delimiter" => matches!(value, "," | ";" | "|" | ":" | "^" | "~"),
        "format_csv_allow_double_quotes" | "format_csv_allow_single_quotes"
        | "input_format_csv_trim_whitespaces" | "input_format_csv_detect_header"
        | "input_format_tsv_detect_header" | "input_format_csv_empty_as_default"
        | "input_format_tsv_empty_as_default" | "input_format_csv_use_best_effort_in_schema_inference"
        | "input_format_tsv_use_best_effort_in_schema_inference" | "input_format_json_read_numbers_as_strings"
        | "input_format_json_read_bools_as_strings" | "input_format_json_read_objects_as_strings"
        | "input_format_json_read_arrays_as_strings" | "input_format_import_nested_json"
        | "input_format_json_named_tuples_as_objects" | "input_format_json_validate_types_from_metadata"
        | "input_format_parallel_parsing" | "input_format_parquet_filter_push_down"
        | "input_format_parquet_preserve_order" | "input_format_values_accurate_types_of_literals"
        | "input_format_values_deduce_templates_of_expressions" | "precise_float_parsing"
        | "input_format_try_infer_dates" | "input_format_try_infer_datetimes"
        | "input_format_skip_unknown_fields" | "input_format_defaults_for_omitted_fields" => values::boolean(&mut value),
        _ => return Err("Unsupported ClickHouse setting. Use a supported query setting without credentials or HTTP parameters".into()),
    };
    if !valid {
        return Err(format!("Invalid value for ClickHouse setting {key}"));
    }
    Ok(value)
}

pub(super) fn limits(ch: &ClickHouseStoredConnection) -> impl Iterator<Item = (&'static str, u64)> {
    [
        ("max_threads", ch.options.max_threads.map(u64::from)),
        (
            "max_execution_time",
            ch.options.max_execution_time.map(u64::from),
        ),
        ("max_memory_usage", ch.options.max_memory_usage),
    ]
    .into_iter()
    .filter_map(|(key, n)| n.map(|value| (key, value)))
}

// Validate an individual URI parameter before encoding a settings list.
// The combined list must subsequently pass all cross-setting checks.
#[cfg(feature = "isolated-profile")]
pub(crate) fn import_pair(key: &str, value: &str) -> Result<String, String> {
    let value = check(key, value)?;
    if value.contains(['\'', '"']) {
        return Err("Invalid ClickHouse setting value".into());
    }
    if value.contains(',') {
        Ok(format!("{key}='{value}'"))
    } else {
        Ok(format!("{key}={value}"))
    }
}

pub(super) fn compression(ch: &ClickHouseStoredConnection) -> &'static str {
    match ch.options.clickhouse_compression.as_deref() {
        None => "none",
        Some(s) if s.eq_ignore_ascii_case("none") => "none",
        Some(s) if s.eq_ignore_ascii_case("gzip") && !ch.options.clickhouse_native => "gzip",
        Some(s) if s.eq_ignore_ascii_case("lz4") && ch.options.clickhouse_native => "lz4",
        Some(s) if s.eq_ignore_ascii_case("zstd") && ch.options.clickhouse_native => "zstd",
        _ => "unsupported",
    }
}

pub(super) fn validate(ch: &ClickHouseStoredConnection) -> Result<(), String> {
    if !matches!(
        ch.options.clickhouse_aggregate_output.as_deref(),
        None | Some("state" | "final" | "hex")
    ) {
        return Err("Choose state, final or hex for ClickHouse aggregate output".into());
    }
    if compression(ch) == "unsupported" {
        return Err("Use gzip for ClickHouse HTTP, lz4 or zstd for native TCP, or none".into());
    }
    parse(ch.options.clickhouse_settings.as_deref())?;
    crate::dispatch::transport::validate_material(&ch.options, ch.use_https, true)?;
    if ch.options.clickhouse_native {
        if ch.options.clickhouse_session {
            return Err("ClickHouse TCP connections already have session state".into());
        }
        if !ch.url_path.is_empty()
            || ch.host.contains(['/', '?', '@', '#', '\\'])
            || ch.host.chars().any(char::is_whitespace)
        {
            return Err("ClickHouse TCP needs a host and port without a URL or proxy path".into());
        }
    }
    if ch.user.is_empty() && !ch.password.is_empty() {
        return Err("A ClickHouse password requires a user".into());
    }
    Ok(())
}
