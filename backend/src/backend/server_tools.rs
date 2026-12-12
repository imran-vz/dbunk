//! Read-only server queries shared by the workspace and disposable driver checks.
use super::clickhouse::ManagementView;

pub fn server_tools(engine: &str) -> Vec<(&'static str, &'static str)> {
    match engine {
        "ClickHouse" => [
            ("Processes", ManagementView::Processes),
            ("Merges", ManagementView::Merges),
            ("Mutations", ManagementView::Mutations),
            ("Replicas", ManagementView::Replicas),
            ("Parts", ManagementView::Parts),
            ("Clusters", ManagementView::Clusters),
            ("Distribution queue", ManagementView::DistributionQueue),
            ("Query log", ManagementView::QueryLog),
            ("Settings", ManagementView::Settings),
        ]
        .into_iter()
        .map(|(name, view)| (name, view.sql()))
        .collect(),
        "SQL Server" => vec![
            (
                "Sessions",
                "SELECT TOP (1000) session_id, login_name, status, database_id, open_transaction_count, cpu_time, memory_usage FROM sys.dm_exec_sessions WHERE is_user_process = 1 ORDER BY session_id",
            ),
            (
                "Requests",
                "SELECT TOP (1000) session_id, status, command, blocking_session_id, wait_type, wait_time, cpu_time, total_elapsed_time FROM sys.dm_exec_requests ORDER BY total_elapsed_time DESC",
            ),
            (
                "Locks",
                "SELECT TOP (2000) request_session_id, resource_database_id, resource_type, request_mode, request_status FROM sys.dm_tran_locks ORDER BY request_session_id",
            ),
            (
                "Databases",
                "SELECT name, compatibility_level, collation_name, state_desc, recovery_model_desc, is_read_only FROM sys.databases ORDER BY name",
            ),
            (
                "Files",
                "SELECT name, type_desc, size, max_size, growth, is_percent_growth FROM sys.database_files ORDER BY name",
            ),
            (
                "Routines",
                "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE, DATA_TYPE, ROUTINE_DEFINITION FROM INFORMATION_SCHEMA.ROUTINES ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME",
            ),
            ("Indexes", "SELECT TOP (2000) OBJECT_SCHEMA_NAME(object_id) AS schema_name, OBJECT_NAME(object_id) AS object_name, name, type_desc, is_unique, is_primary_key, is_disabled FROM sys.indexes WHERE index_id > 0 ORDER BY schema_name, object_name, name"),
            ("Foreign keys", "SELECT TOP (2000) name, OBJECT_SCHEMA_NAME(parent_object_id) AS schema_name, OBJECT_NAME(parent_object_id) AS source_table, OBJECT_NAME(referenced_object_id) AS target_table, delete_referential_action_desc, update_referential_action_desc, is_disabled FROM sys.foreign_keys ORDER BY name"),
            ("Triggers", "SELECT TOP (2000) name, parent_class_desc, OBJECT_NAME(parent_id) AS parent_name, is_disabled, is_instead_of_trigger, modify_date FROM sys.triggers ORDER BY name"),
            ("Roles","SELECT USER_NAME(role_principal_id) AS role_name, USER_NAME(member_principal_id) AS member_name FROM sys.database_role_members ORDER BY role_name, member_name"),
            (
                "Principals",
                "SELECT name, type_desc, default_schema_name, authentication_type_desc FROM sys.database_principals ORDER BY name",
            ),
            (
                "Permissions",
                "SELECT USER_NAME(grantee_principal_id) AS grantee, class_desc, permission_name, state_desc FROM sys.database_permissions ORDER BY grantee",
            ),
            (
                "Settings",
                "SELECT name, CONVERT(nvarchar(512), value) AS value, CONVERT(nvarchar(512), value_in_use) AS value_in_use, description FROM sys.configurations ORDER BY name",
            ),
        ],
        "Cassandra" => vec![
            (
                "Local node",
                "SELECT cluster_name, data_center, rack, host_id, release_version, schema_version, partitioner FROM system.local",
            ),
            (
                "Peers",
                "SELECT peer, data_center, rack, host_id, release_version, schema_version FROM system.peers",
            ),
            (
                "Keyspaces",
                "SELECT keyspace_name, durable_writes, replication FROM system_schema.keyspaces",
            ),
            (
                "Tables",
                "SELECT keyspace_name, table_name, compaction, compression, caching, default_time_to_live, gc_grace_seconds FROM system_schema.tables",
            ),
            (
                "Views",
                "SELECT keyspace_name, view_name, base_table_name, where_clause FROM system_schema.views",
            ),
            (
                "Types",
                "SELECT keyspace_name, type_name, field_names, field_types FROM system_schema.types",
            ),
            (
                "Indexes",
                "SELECT keyspace_name, table_name, index_name, kind, options FROM system_schema.indexes",
            ),
            (
                "Functions",
                "SELECT keyspace_name, function_name, argument_types, return_type, language FROM system_schema.functions",
            ),
            ("Aggregates","SELECT keyspace_name, aggregate_name, argument_types, return_type, state_func, state_type, final_func FROM system_schema.aggregates"),
            ("Triggers","SELECT keyspace_name, table_name, trigger_name, options FROM system_schema.triggers"),
            ("Schema changes","SELECT keyspace_name, table_name, column_name, dropped_time, type FROM system_schema.dropped_columns"),
            (
                "Compactions",
                "SELECT keyspace_name, columnfamily_name, compacted_at, bytes_in, bytes_out FROM system.compaction_history LIMIT 500",
            ),
        ],
        _ => Vec::new(),
    }
}
