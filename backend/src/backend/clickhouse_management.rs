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
            Self::Settings => "SELECT name, value, type, changed, readonly FROM system.settings ORDER BY changed DESC, name LIMIT 5000",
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
        running
            .wait(bounded::run(
                driver,
                view.sql(),
                Some(query_id),
                Limits {
                    max_rows: 5000,
                    max_bytes: 8 * 1024 * 1024,
                    timeout: STRUCTURE_TIMEOUT,
                },
            ))
            .await
    }
}
