//! Bounded operational views. Avoid logging or displaying SQL literals from
//! other queries and never include connection strings from engine definitions.
use super::{
    bounded, ClickHouseError, ClickHouseRows, ClickHouseSession, Limits, Running, STRUCTURE_TIMEOUT,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagementView {
    Processes,
    Merges,
    Mutations,
    Replicas,
    Parts,
    DistributionQueue,
    Clusters,
    QueryLog,
    Settings,
    QueryPerformance,
    Metrics,
    AsyncMetrics,
    Events,
    Errors,
    TableSpace,
    Disks,
    StoragePolicies,
    ReplicationQueue,
    AsyncInserts,
    Backups,
    Dictionaries,
    SkippingIndexes,
    Projections,
}

impl ManagementView {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Processes => "SELECT query_id, user, elapsed, read_rows, read_bytes, written_rows, memory_usage FROM system.processes ORDER BY elapsed DESC LIMIT 1000",
            Self::Merges => "SELECT database, table, elapsed, progress, num_parts, result_part_name, total_size_bytes_compressed FROM system.merges ORDER BY elapsed DESC LIMIT 1000",
            Self::Mutations => "SELECT database, table, mutation_id, create_time, parts_to_do, is_done, latest_failed_part FROM system.mutations ORDER BY create_time DESC LIMIT 1000",
            Self::Replicas => "SELECT database, table, replica_name, is_leader, is_readonly, queue_size, absolute_delay, active_replicas, total_replicas FROM system.replicas ORDER BY absolute_delay DESC LIMIT 1000",
            Self::Parts => "SELECT database, table, partition, name, active, rows, bytes_on_disk, modification_time FROM system.parts ORDER BY modification_time DESC LIMIT 1000",
            Self::DistributionQueue => "SELECT database, table, is_blocked, error_count, data_files, data_compressed_bytes FROM system.distribution_queue ORDER BY error_count DESC LIMIT 1000",
            Self::Clusters => "SELECT cluster, shard_num, replica_num, host_name, port, is_local, errors_count FROM system.clusters ORDER BY cluster, shard_num, replica_num LIMIT 1000",
            Self::QueryLog => "SELECT event_time, query_id, user, toString(type) AS event_type, query_duration_ms, read_rows, written_rows, memory_usage, exception_code FROM system.query_log WHERE event_date >= today() - 1 AND type != 'QueryStart' ORDER BY event_time DESC LIMIT 1000",
            Self::Settings => "SELECT name, if(match(name, '(?i)(password|credential|secret|token|access_key|private_key|http_headers)'), '[redacted]', value) AS setting_value, type, changed, readonly FROM system.settings ORDER BY changed DESC, name LIMIT 5000",
            Self::QueryPerformance => "SELECT normalized_query_hash, count() AS executions,
       round(avg(query_duration_ms), 2) AS avg_ms, max(query_duration_ms) AS longest_ms,
       sum(read_bytes) AS bytes_read, max(memory_usage) AS peak_memory_bytes
FROM (
    SELECT normalized_query_hash, query_duration_ms, read_bytes, memory_usage
    FROM system.query_log
    WHERE event_date >= today() - 1 AND event_time >= now() - INTERVAL 1 HOUR
      AND is_initial_query = 1 AND type = 'QueryFinish'
    ORDER BY event_time DESC
    LIMIT 10000
)
GROUP BY normalized_query_hash
ORDER BY longest_ms DESC LIMIT 200",
            Self::Metrics => "SELECT metric, value, description FROM system.metrics ORDER BY metric LIMIT 1000",
            Self::AsyncMetrics => "SELECT metric, value FROM system.asynchronous_metrics ORDER BY metric LIMIT 2000",
            Self::Events => "SELECT event, value, description FROM system.events WHERE value > 0 ORDER BY event LIMIT 2000",
            Self::Errors => "SELECT code, name, value, last_error_time, remote FROM system.errors ORDER BY last_error_time DESC LIMIT 500",
            Self::TableSpace => "SELECT database, name, engine, storage_policy, total_rows, total_bytes, metadata_modification_time
FROM system.tables WHERE is_temporary = 0
ORDER BY total_bytes DESC NULLS LAST LIMIT 1000",
            Self::Disks => "SELECT name, type, total_space, free_space, unreserved_space,
       keep_free_space, is_encrypted, is_read_only, is_remote
FROM system.disks ORDER BY free_space LIMIT 500",
            Self::StoragePolicies => "SELECT policy_name, volume_name, volume_priority, toString(volume_type) AS storage_type,
       arrayStringConcat(disks, ', ') AS disk_names, max_data_part_size, move_factor
FROM system.storage_policies ORDER BY policy_name, volume_priority LIMIT 500",
            Self::ReplicationQueue => "SELECT database, table, replica_name, type, create_time, is_currently_executing,
       num_tries, last_attempt_time, num_postponed, last_exception_time
FROM system.replication_queue ORDER BY create_time LIMIT 1000",
            Self::AsyncInserts => "SELECT database, table, format, first_update, total_bytes
FROM system.asynchronous_inserts ORDER BY first_update LIMIT 500",
            Self::Backups => "SELECT id, toString(status) AS backup_status, start_time, end_time,
       num_files, total_size, compressed_size, files_read, bytes_read
FROM system.backups ORDER BY start_time DESC LIMIT 200",
            Self::Dictionaries => "SELECT database, name, toString(status) AS dictionary_status, type,
       bytes_allocated, element_count, query_count, hit_rate, last_successful_update_time, error_count
FROM system.dictionaries ORDER BY bytes_allocated DESC LIMIT 1000",
            Self::SkippingIndexes => "SELECT database, table, name, type, granularity,
       data_compressed_bytes, data_uncompressed_bytes, marks_bytes
FROM system.data_skipping_indices ORDER BY data_compressed_bytes DESC LIMIT 1000",
            Self::Projections => "SELECT database, table, name, toString(type) AS projection_type
FROM system.projections ORDER BY database, table, name LIMIT 1000",
        }
    }
}

impl ClickHouseSession {
    pub async fn management(
        &self,
        view: ManagementView,
        query_id: &str,
    ) -> Result<ClickHouseRows, ClickHouseError> {
        let driver = self.admit()?;
        let running = Running::new(&self.0, query_id)?;
        let wire = running.wire.clone();
        running
            .wait(bounded::run(
                driver,
                view.sql(),
                Some(&wire),
                Limits {
                    max_rows: 5000,
                    max_bytes: 8 * 1024 * 1024,
                    timeout: driver.browse_timeout(STRUCTURE_TIMEOUT),
                },
            ))
            .await
    }
}
