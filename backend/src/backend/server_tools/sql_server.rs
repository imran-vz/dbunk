//! Server-wide DMVs respect the current login's visibility. Only request
//! counters, names and IDs. Query text, plans, backup destinations, key
//! paths, key bytes and signatures do not belong in automatic previews.
use super::Tool;

pub(super) const TOOLS: &[Tool] = &[
    ("Sessions", "SELECT TOP (1000) session_id, login_name, status, database_id,
       open_transaction_count, cpu_time AS cpu_ms, memory_usage AS memory_pages
FROM sys.dm_exec_sessions
WHERE is_user_process = 1
ORDER BY session_id"),
    ("Requests", "SELECT TOP (1000) session_id, status, command, blocking_session_id,
       wait_type, wait_time AS wait_ms, cpu_time AS cpu_ms, total_elapsed_time AS elapsed_ms
FROM sys.dm_exec_requests
ORDER BY total_elapsed_time DESC"),
    ("Blocking", "SELECT TOP (500) r.session_id AS waiting_session, r.blocking_session_id,
       DB_NAME(r.database_id) AS database_name, r.wait_type, r.wait_time AS wait_ms,
       s.status AS blocker_status, s.open_transaction_count AS blocker_open_transactions,
       s.last_request_end_time AS blocker_last_request_end
FROM sys.dm_exec_requests AS r
LEFT JOIN sys.dm_exec_sessions AS s ON s.session_id = r.blocking_session_id
WHERE r.blocking_session_id <> 0
ORDER BY r.wait_time DESC, r.session_id"),
    ("Locks", "SELECT TOP (2000) request_session_id, resource_database_id,
       resource_type, resource_associated_entity_id, request_mode, request_status
FROM sys.dm_tran_locks
ORDER BY request_session_id"),
    ("Transactions", "SELECT TOP (500) st.session_id, dt.transaction_id,
       DB_NAME(dt.database_id) AS database_name, dt.database_transaction_begin_time,
       dt.database_transaction_log_record_count, dt.database_transaction_log_bytes_used,
       dt.database_transaction_log_bytes_reserved
FROM sys.dm_tran_database_transactions AS dt
LEFT JOIN sys.dm_tran_session_transactions AS st ON st.transaction_id = dt.transaction_id
WHERE dt.database_transaction_begin_time IS NOT NULL
ORDER BY dt.database_transaction_begin_time"),
    ("Query performance", "SELECT TOP (200) query_hash, query_plan_hash, execution_count,
       total_worker_time AS cpu_us, total_elapsed_time AS elapsed_us,
       total_logical_reads, total_logical_writes, max_elapsed_time AS longest_us,
       last_execution_time, creation_time AS cached_since
FROM sys.dm_exec_query_stats
ORDER BY total_worker_time DESC, total_logical_reads DESC"),
    ("Wait statistics", "SELECT TOP (200) wait_type, waiting_tasks_count, wait_time_ms,
       signal_wait_time_ms, max_wait_time_ms
FROM sys.dm_os_wait_stats
WHERE waiting_tasks_count > 0
ORDER BY wait_time_ms DESC"),
    ("Connections", "SELECT TOP (1000) session_id, connect_time, net_transport, protocol_type,
       protocol_version, encrypt_option, auth_scheme, num_reads, num_writes, last_read, last_write
FROM sys.dm_exec_connections
ORDER BY connect_time DESC"),
    ("Databases", "SELECT TOP (1000) name, compatibility_level, collation_name,
       state_desc, recovery_model_desc, is_read_only, log_reuse_wait_desc
FROM sys.databases
ORDER BY name"),
    ("Files", "SELECT TOP (1000) name, type_desc, size AS size_pages,
       FILEPROPERTY(name, 'SpaceUsed') AS used_pages, max_size, growth, is_percent_growth
FROM sys.database_files
ORDER BY name"),
    ("File I/O", "SELECT TOP (1000) f.name, f.type_desc, io.size_on_disk_bytes,
       io.num_of_reads, io.num_of_bytes_read, io.io_stall_read_ms,
       io.num_of_writes, io.num_of_bytes_written, io.io_stall_write_ms
FROM sys.dm_io_virtual_file_stats(DB_ID(), NULL) AS io
JOIN sys.database_files AS f ON f.file_id = io.file_id
ORDER BY io.io_stall_read_ms + io.io_stall_write_ms DESC"),
    ("Log space", "SELECT TOP (1) DB_NAME(database_id) AS database_name,
       total_log_size_in_bytes, used_log_space_in_bytes, used_log_space_in_percent,
       log_space_in_bytes_since_last_backup
FROM sys.dm_db_log_space_usage"),
    ("Table space", "SELECT TOP (1000) s.name AS schema_name, t.name AS table_name,
       SUM(CASE WHEN p.index_id IN (0, 1) THEN p.row_count ELSE 0 END) AS estimated_rows,
       SUM(p.reserved_page_count) * 8 AS reserved_kib,
       SUM(p.used_page_count) * 8 AS used_kib, SUM(p.lob_used_page_count) * 8 AS lob_kib
FROM sys.dm_db_partition_stats AS p
JOIN sys.tables AS t ON t.object_id = p.object_id
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
GROUP BY s.name, t.name
ORDER BY reserved_kib DESC"),
    ("Backup history", "SELECT TOP (200) database_name, type AS backup_type,
       backup_start_date, backup_finish_date, backup_size, compressed_backup_size,
       is_copy_only, has_backup_checksums, is_damaged
FROM msdb.dbo.backupset
ORDER BY backup_finish_date DESC, backup_set_id DESC"),
    ("Column master keys", "SELECT TOP (1000) column_master_key_id, name, key_store_provider_name,
       allow_enclave_computations, create_date, modify_date
FROM sys.column_master_keys
ORDER BY name"),
    // Rotation can associate one CEK with more than one master key.
    ("Column encryption keys", "SELECT TOP (1000) k.column_encryption_key_id, k.name AS encryption_key,
       m.name AS master_key, v.encryption_algorithm_name, k.create_date, k.modify_date
FROM sys.column_encryption_keys AS k
LEFT JOIN sys.column_encryption_key_values AS v ON v.column_encryption_key_id = k.column_encryption_key_id
LEFT JOIN sys.column_master_keys AS m ON m.column_master_key_id = v.column_master_key_id
ORDER BY k.name, m.name"),
    ("Encrypted columns", "SELECT TOP (2000) s.name AS schema_name, t.name AS table_name,
       c.name AS column_name, TYPE_NAME(c.user_type_id) AS data_type, c.is_nullable,
       c.encryption_type_desc, c.encryption_algorithm_name,
       COALESCE(c.column_encryption_key_database_name, DB_NAME()) AS key_database,
       c.column_encryption_key_id, k.name AS local_key_name
FROM sys.columns AS c
JOIN sys.tables AS t ON t.object_id = c.object_id
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
LEFT JOIN sys.column_encryption_keys AS k
    ON c.column_encryption_key_database_name IS NULL
   AND k.column_encryption_key_id = c.column_encryption_key_id
WHERE c.encryption_type IS NOT NULL
ORDER BY s.name, t.name, c.column_id"),
    ("Routines", "SELECT TOP (2000) ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE, DATA_TYPE,
       CREATED, LAST_ALTERED
FROM INFORMATION_SCHEMA.ROUTINES
ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME"),
    ("Indexes", "SELECT TOP (2000) OBJECT_SCHEMA_NAME(object_id) AS schema_name,
       OBJECT_NAME(object_id) AS object_name, name, type_desc, is_unique, is_primary_key, is_disabled
FROM sys.indexes
WHERE index_id > 0
ORDER BY schema_name, object_name, name"),
    ("Index usage", "SELECT TOP (1000) OBJECT_SCHEMA_NAME(i.object_id) AS schema_name,
       OBJECT_NAME(i.object_id) AS table_name, i.name AS index_name,
       u.user_seeks, u.user_scans, u.user_lookups, u.user_updates,
       u.last_user_seek, u.last_user_scan, u.last_user_update
FROM sys.indexes AS i
JOIN sys.tables AS t ON t.object_id = i.object_id
LEFT JOIN sys.dm_db_index_usage_stats AS u
    ON u.database_id = DB_ID() AND u.object_id = i.object_id AND u.index_id = i.index_id
WHERE i.index_id > 0
ORDER BY u.user_updates DESC, i.name"),
    ("Foreign keys", "SELECT TOP (2000) name, OBJECT_SCHEMA_NAME(parent_object_id) AS schema_name,
       OBJECT_NAME(parent_object_id) AS source_table, OBJECT_NAME(referenced_object_id) AS target_table,
       delete_referential_action_desc, update_referential_action_desc, is_disabled, is_not_trusted
FROM sys.foreign_keys
ORDER BY name"),
    ("Triggers", "SELECT TOP (2000) name, parent_class_desc, OBJECT_NAME(parent_id) AS parent_name,
       is_disabled, is_instead_of_trigger, modify_date
FROM sys.triggers
ORDER BY name"),
    ("Roles", "SELECT TOP (2000) USER_NAME(role_principal_id) AS role_name,
       USER_NAME(member_principal_id) AS member_name
FROM sys.database_role_members
ORDER BY role_name, member_name"),
    ("Principals", "SELECT TOP (2000) name, type_desc, default_schema_name, authentication_type_desc
FROM sys.database_principals
ORDER BY name"),
    ("Permissions", "SELECT TOP (2000) USER_NAME(grantee_principal_id) AS grantee,
       class_desc, major_id, minor_id, permission_name, state_desc
FROM sys.database_permissions
ORDER BY grantee, class_desc, major_id"),
    ("Settings", "SELECT TOP (1000) name, CONVERT(nvarchar(512), value) AS value,
       CONVERT(nvarchar(512), value_in_use) AS value_in_use, description
FROM sys.configurations
ORDER BY name"),
];
