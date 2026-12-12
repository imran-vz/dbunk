//! Inspectable, single-statement reads shared by the native tool menu and
//! disposable driver checks. All queries use the active connection's rights.
mod cassandra;
mod mysql;
mod sql_server;
mod sqlite;

use super::clickhouse::ManagementView;

type Tool = (&'static str, &'static str);

pub fn server_tools(engine: &str) -> Vec<(&'static str, &'static str)> {
    match engine {
        "ClickHouse" => [
            ("Processes", ManagementView::Processes),
            ("Query log", ManagementView::QueryLog),
            ("Query performance", ManagementView::QueryPerformance),
            ("Merges", ManagementView::Merges),
            ("Mutations", ManagementView::Mutations),
            ("Async inserts", ManagementView::AsyncInserts),
            ("Replicas", ManagementView::Replicas),
            ("Replication queue", ManagementView::ReplicationQueue),
            ("Distribution queue", ManagementView::DistributionQueue),
            ("Clusters", ManagementView::Clusters),
            ("Parts", ManagementView::Parts),
            ("Table space", ManagementView::TableSpace),
            ("Disks", ManagementView::Disks),
            ("Storage policies", ManagementView::StoragePolicies),
            ("Backups", ManagementView::Backups),
            ("Dictionaries", ManagementView::Dictionaries),
            ("Skipping indexes", ManagementView::SkippingIndexes),
            ("Projections", ManagementView::Projections),
            ("Metrics", ManagementView::Metrics),
            ("Async metrics", ManagementView::AsyncMetrics),
            ("Events", ManagementView::Events),
            ("Errors", ManagementView::Errors),
            ("Settings", ManagementView::Settings),
        ]
        .into_iter()
        .map(|(name, view)| (name, view.sql()))
        .collect(),
        "SQL Server" => sql_server::TOOLS.to_vec(),
        "Cassandra" => cassandra::TOOLS.to_vec(),
        "MySQL" => mysql::TOOLS.to_vec(),
        "SQLite" => sqlite::TOOLS.to_vec(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::sql_class::{classify_script_dialect, SqlDialect, StatementClass};

    #[test]
    fn tools_are_bounded_single_reads_under_the_editor_dialects() {
        for engine in ["ClickHouse", "SQL Server", "Cassandra", "MySQL", "SQLite"] {
            let mut names = std::collections::HashSet::new();
            for (name, sql) in server_tools(engine) {
                assert!(names.insert(name), "Duplicate {engine} button {name}");
                let limit = if engine == "SQL Server" {
                    sql.strip_prefix("SELECT TOP (")
                        .and_then(|rest| rest.split_once(')').map(|p| p.0))
                } else {
                    sql.rsplit_once("LIMIT ").map(|p| p.1)
                };
                assert!(
                    matches!(limit.and_then(|n| n.parse::<u32>().ok()), Some(1..=5000)),
                    "{engine} {name}"
                );
                let classes = match engine {
                    "MySQL" => classify_script_dialect(sql, SqlDialect::MySql),
                    "SQLite" => classify_script_dialect(sql, SqlDialect::Sqlite),
                    "ClickHouse" => crate::backend::clickhouse::classify(sql),
                    _ => {
                        assert!(
                            crate::backend::remote::single_editor_statement(sql, engine),
                            "{engine} {name}"
                        );
                        assert!(sql.starts_with("SELECT "));
                        continue;
                    }
                };
                assert_eq!(classes, [StatementClass::Read], "{engine} {name}");
            }
        }
    }

    #[test]
    fn key_metadata_excludes_key_material_even_during_rotation() {
        for (name, sql) in sql_server::TOOLS {
            let sql = sql.to_ascii_lowercase();
            if sql.contains("sys.column_") {
                for sensitive in ["*", "encrypted_value", "key_path", "signature"] {
                    assert!(!sql.contains(sensitive), "{name} exposes {sensitive}");
                }
            }
        }
    }

    #[tokio::test]
    async fn sqlite_tools_run_in_query_only_mode_and_disambiguate_attached_schemas() {
        use sqlx::{Connection, Row, SqliteConnection};
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE sample (id INTEGER PRIMARY KEY);
             ATTACH DATABASE ':memory:' AS extra;
             CREATE TABLE extra.sample (code TEXT UNIQUE, parent TEXT REFERENCES sample(code));
             PRAGMA query_only = ON;",
        )
        .execute(&mut db)
        .await
        .unwrap();
        for (tool, sql) in server_tools("SQLite") {
            let rows = sqlx::query(sql)
                .fetch_all(&mut db)
                .await
                .unwrap_or_else(|err| panic!("{tool}: {err}"));
            if tool == "Foreign keys" {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].get::<String, _>("schema"), "extra");
                assert_eq!(rows[0].get::<String, _>("source_column"), "parent");
            }
        }
    }
}
