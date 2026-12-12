//! Virtual tables describe the node that serves the request. Never select
//! client options, log messages, prepared statements or credentials caches.
use super::Tool;

pub(super) const TOOLS: &[Tool] = &[
    ("Local node", "SELECT cluster_name, data_center, rack, host_id, release_version,
       schema_version, partitioner
FROM system.local LIMIT 1"),
    ("Peers", "SELECT peer, peer_port, native_address, native_port, data_center,
       rack, host_id, release_version, schema_version
FROM system.peers_v2 LIMIT 1000"),
    ("Gossip", "SELECT address, port, generation, heartbeat
FROM system_views.gossip_info LIMIT 1000"),
    ("Clients", "SELECT address, port, username, keyspace_name, connection_stage,
       protocol_version, driver_name, driver_version, request_count, ssl_enabled,
       ssl_protocol, ssl_cipher_suite
FROM system_views.clients LIMIT 1000"),
    ("Thread pools", "SELECT name, active_tasks, active_tasks_limit, pending_tasks,
       completed_tasks, blocked_tasks, blocked_tasks_all_time
FROM system_views.thread_pools LIMIT 500"),
    ("Caches", "SELECT name, capacity_bytes, size_bytes, entry_count, request_count,
       hit_count, hit_ratio, recent_request_rate_per_second, recent_hit_rate_per_second
FROM system_views.caches LIMIT 100"),
    ("CQL metrics", "SELECT name, value FROM system_views.cql_metrics LIMIT 100"),
    ("Batch metrics", "SELECT name, p50th, p99th, p999th, max
FROM system_views.batch_metrics LIMIT 100"),
    ("Pending hints", "SELECT host_id, address, port, dc, rack, status, files, oldest, newest
FROM system_views.pending_hints LIMIT 1000"),
    ("Inbound traffic", "SELECT address, port, dc, rack, received_count, received_bytes,
       processed_count, processed_bytes, error_count, expired_count, throttled_count
FROM system_views.internode_inbound LIMIT 1000"),
    ("Outbound traffic", "SELECT address, port, dc, rack, active_connections,
       pending_count, pending_bytes, sent_count, sent_bytes, error_count, expired_count, overload_count
FROM system_views.internode_outbound LIMIT 1000"),
    ("SSTable tasks", "SELECT keyspace_name, table_name, task_id, kind, sstables, progress,
       total, unit, completion_ratio
FROM system_views.sstable_tasks LIMIT 500"),
    ("Compactions", "SELECT keyspace_name, columnfamily_name, compacted_at, bytes_in, bytes_out
FROM system.compaction_history LIMIT 500"),
    ("Snapshots", "SELECT name, keyspace_name, table_name, created_at, expires_at,
       ephemeral, size_on_disk, true_size
FROM system_views.snapshots LIMIT 500"),
    ("Partition estimates", "SELECT keyspace_name, table_name, range_start, range_end,
       mean_partition_size, partitions_count
FROM system.size_estimates LIMIT 1000"),
    ("Keyspaces", "SELECT keyspace_name, durable_writes, replication
FROM system_schema.keyspaces LIMIT 1000"),
    ("Tables", "SELECT keyspace_name, table_name, compaction, compression, caching,
       default_time_to_live, gc_grace_seconds
FROM system_schema.tables LIMIT 1000"),
    ("Columns", "SELECT keyspace_name, table_name, column_name, kind,
       position, clustering_order, type
FROM system_schema.columns LIMIT 2000"),
    ("Views", "SELECT keyspace_name, view_name, base_table_name, where_clause
FROM system_schema.views LIMIT 1000"),
    ("Types", "SELECT keyspace_name, type_name, field_names, field_types
FROM system_schema.types LIMIT 1000"),
    ("Indexes", "SELECT keyspace_name, table_name, index_name, kind, options
FROM system_schema.indexes LIMIT 1000"),
    ("Functions", "SELECT keyspace_name, function_name, argument_types, return_type, language
FROM system_schema.functions LIMIT 1000"),
    ("Aggregates", "SELECT keyspace_name, aggregate_name, argument_types, return_type,
       state_func, state_type, final_func
FROM system_schema.aggregates LIMIT 1000"),
    ("Triggers", "SELECT keyspace_name, table_name, trigger_name, options
FROM system_schema.triggers LIMIT 1000"),
    ("Schema changes", "SELECT keyspace_name, table_name, column_name, dropped_time, type
FROM system_schema.dropped_columns LIMIT 1000"),
];
