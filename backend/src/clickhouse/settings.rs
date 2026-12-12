//! Only named non-secret query settings may be stored. Never pass a raw
//! query string through to the HTTP endpoint or concatenate it into SQL.
use crate::ClickHouseStoredConnection;

pub(super) fn parse(input: Option<&str>) -> Result<Vec<(&str, &str)>, String> {
    let Some(input) = input else {
        return Ok(Vec::new());
    };
    if input.is_empty() || input.len() > 4096 || input.chars().any(char::is_control) {
        return Err("Enter up to 4096 bytes of comma-separated ClickHouse settings".into());
    }
    let mut entries = Vec::new();
    for pair in input.split(',') {
        let (key, value) = pair
            .split_once('=')
            .ok_or("Use ClickHouse settings like max_block_size=8192, join_use_nulls=1")?;
        let (key, value) = (key.trim(), value.trim());
        if entries.iter().any(|(known, _)| *known == key) {
            return Err("Duplicate ClickHouse setting".into());
        }
        let valid = match key {
            "max_block_size" | "max_insert_block_size"
            | "max_insert_threads" | "max_download_threads" | "max_rows_to_read"
            | "max_bytes_to_read" | "max_rows_to_group_by" | "max_rows_to_sort"
            | "max_bytes_to_sort" | "max_bytes_before_external_group_by"
            | "max_bytes_before_external_sort" | "max_partitions_per_insert_block"
            | "max_rows_in_join" | "max_bytes_in_join" | "max_rows_in_set"
            | "max_bytes_in_set" | "max_distributed_connections"
            | "max_parallel_replicas" | "connect_timeout" | "send_timeout"
            | "receive_timeout" | "max_query_size" | "max_parser_depth"
            | "max_result_rows" | "max_result_bytes" | "preferred_block_size_bytes"
            | "insert_quorum_timeout"
            | "max_rows_in_distinct" | "max_bytes_in_distinct" | "priority"
            | "max_final_threads" | "max_replica_delay_for_distributed_queries"
            | "max_execution_time_leaf" => value.bytes().all(|b| b.is_ascii_digit()) && value.parse::<u64>().is_ok(),
            "use_uncompressed_cache" | "use_query_cache" | "use_skip_indexes"
            | "optimize_read_in_order" | "optimize_move_to_prewhere" | "optimize_aggregation_in_order"
            | "allow_experimental_analyzer" | "enable_analyzer" | "join_use_nulls" | "group_by_use_nulls"
            | "final" | "extremes" | "log_queries" | "log_query_threads" | "log_profile_events"
            | "insert_deduplicate" | "distributed_foreground_insert" | "prefer_localhost_replica"
            | "fallback_to_stale_replicas_for_distributed_queries" | "input_format_skip_unknown_fields"
            | "input_format_defaults_for_omitted_fields" | "select_sequential_consistency"
            | "cast_keep_nullable" | "aggregate_functions_null_for_empty" | "allow_suspicious_low_cardinality_types"
            | "output_format_native_write_json_as_string" | "enable_time_time64_type"
            | "allow_experimental_object_type" | "use_hedged_requests" => matches!(value, "0" | "1"),
            "mutations_sync" | "alter_sync" => matches!(value, "0" | "1" | "2"),
            "date_time_input_format" => matches!(value, "basic" | "best_effort" | "best_effort_us"),
            "date_time_output_format" => matches!(value, "simple" | "iso" | "unix_timestamp"),
            "join_algorithm" => matches!(value, "auto" | "hash" | "parallel_hash" | "grace_hash" | "partial_merge" | "full_sorting_merge" | "direct" | "prefer_partial_merge"),
            "join_default_strictness" => matches!(value, "ALL" | "ANY"),
            "load_balancing" => matches!(value, "random" | "nearest_hostname" | "hostname_levenshtein_distance" | "in_order" | "first_or_random" | "round_robin"),
            "distributed_product_mode" => matches!(value, "deny" | "local" | "global" | "allow"),
            "session_timezone" => !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b)),
            _ => return Err("Unsupported ClickHouse setting. Use a supported query setting without credentials or HTTP parameters".into()),
        };
        if !valid {
            return Err(format!("Invalid value for ClickHouse setting {key}"));
        }
        entries.push((key, value));
    }
    Ok(entries)
}

pub(super) fn validate(ch: &ClickHouseStoredConnection) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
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
}
