//! Session-wide CQL budgets and an optional separate profile for generated
//! SELECTs. The driver must never retry or race an arbitrary CQL statement.
use super::{Consistency, SerialConsistency};
use crate::AdapterOptions;
use scylla::client::execution_profile::{ExecutionProfile, ExecutionProfileHandle};
use scylla::client::session_builder::SessionBuilder;
use scylla::client::PoolSize;
use scylla::policies::load_balancing::DefaultPolicy;
use scylla::policies::retry::{DefaultRetryPolicy, FallthroughRetryPolicy};
use scylla::policies::speculative_execution::SimpleSpeculativeExecutionPolicy;
use scylla::statement::unprepared::Statement;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
enum Schema {
    #[default]
    None,
    Basic,
    Full,
}

#[derive(Default)]
enum ReadPolicy {
    #[default]
    None,
    Retry,
    Speculative,
}

#[derive(Default)]
enum Locality {
    #[default]
    Automatic,
    Local,
    Failover,
}

#[derive(Default)]
pub(in crate::backend::remote) struct Settings {
    pool: Option<NonZeroUsize>,
    connect: Option<Duration>,
    request: Option<Duration>,
    agreement: Option<Duration>,
    schema: Schema,
    policy: ReadPolicy,
    locality: Locality,
}

fn duration(value: Option<u32>, max: u32, name: &str) -> Result<Option<Duration>, String> {
    match value {
        Some(ms) if !(100..=max).contains(&ms) => Err(format!(
            "Cassandra {name} must be between 100 and {max} milliseconds"
        )),
        _ => Ok(value.map(|ms| Duration::from_millis(ms.into()))),
    }
}

impl Settings {
    pub(in crate::backend::remote) fn parse(options: &AdapterOptions) -> Result<Self, String> {
        let pool = match options.cassandra_pool_size {
            None => None,
            Some(n @ 1..=16) => NonZeroUsize::new(n as usize),
            _ => return Err("Use 1 to 16 Cassandra connections per host".into()),
        };
        let schema = match options
            .cassandra_schema_metadata
            .as_deref()
            .unwrap_or("none")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "none" => Schema::None,
            "basic" => Schema::Basic,
            "full" => Schema::Full,
            _ => return Err("Use none, basic or full for Cassandra schema metadata".into()),
        };
        let policy = match options
            .cassandra_read_policy
            .as_deref()
            .unwrap_or("none")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "none" => ReadPolicy::None,
            "retry" => ReadPolicy::Retry,
            "speculative" => ReadPolicy::Speculative,
            _ => return Err("Use none, retry or speculative for Cassandra generated reads".into()),
        };
        let locality = match options.cassandra_routing.as_deref().map(str::trim) {
            None => Locality::Automatic,
            Some(mode) if mode.eq_ignore_ascii_case("local") => {
                if options
                    .local_dc
                    .as_deref()
                    .is_none_or(|name| name.trim().is_empty())
                    && options.cassandra_bundle.is_none()
                {
                    return Err("Select a datacenter or an Astra bundle for local routing".into());
                }
                Locality::Local
            }
            Some(mode) if mode.eq_ignore_ascii_case("failover") => {
                if options
                    .local_dc
                    .as_deref()
                    .is_none_or(|name| name.trim().is_empty())
                    || options.cassandra_bundle.is_some()
                {
                    return Err("Datacenter failover needs an explicit local datacenter without an Astra bundle".into());
                }
                // A coordinator in a different DC would silently change
                // which replicas are consulted for LOCAL_* consistency.
                if matches!(
                    super::consistency(options.consistency.as_deref())?,
                    Consistency::LocalOne | Consistency::LocalQuorum | Consistency::LocalSerial
                ) || super::serial_consistency(options.serial_consistency.as_deref())?
                    != SerialConsistency::Serial
                {
                    return Err("Datacenter failover requires non-local consistency and SERIAL for conditional writes".into());
                }
                Locality::Failover
            }
            _ => return Err("Use local or failover for Cassandra routing".into()),
        };
        Ok(Self {
            pool,
            schema,
            policy,
            locality,
            connect: duration(
                options.cassandra_connect_timeout_ms,
                120_000,
                "connection timeout",
            )?,
            request: duration(
                options.cassandra_request_timeout_ms,
                300_000,
                "request timeout",
            )?,
            agreement: duration(
                options.cassandra_schema_agreement_ms,
                120_000,
                "schema agreement timeout",
            )?,
        })
    }

    pub(super) fn local_only(&self) -> bool {
        matches!(self.locality, Locality::Local)
    }

    pub(super) fn configure(&self, mut builder: SessionBuilder) -> SessionBuilder {
        builder = builder
            .pool_size(PoolSize::PerHost(self.pool.unwrap_or(NonZeroUsize::MIN)))
            .fetch_schema_metadata(!matches!(self.schema, Schema::None))
            .fetch_full_schema_metadata(matches!(self.schema, Schema::Full));
        if let Some(timeout) = self.connect {
            builder = builder
                .connection_timeout(timeout)
                .hostname_resolution_timeout(Some(timeout));
        }
        if let Some(timeout) = self.agreement {
            builder = builder
                .schema_agreement_timeout(timeout)
                .schema_agreement_interval((timeout / 2).min(Duration::from_millis(200)));
        }
        builder
    }

    pub(super) fn profiles(
        &self,
        consistency: Consistency,
        serial: SerialConsistency,
    ) -> (ExecutionProfile, GeneratedReads) {
        let base = ExecutionProfile::builder()
            .consistency(consistency)
            .serial_consistency(Some(serial))
            .load_balancing_policy(
                DefaultPolicy::builder()
                    .permit_dc_failover(matches!(self.locality, Locality::Failover))
                    .build(),
            )
            .request_timeout(self.request)
            .retry_policy(Arc::new(FallthroughRetryPolicy))
            .speculative_execution_policy(None)
            .build();
        let profile = match self.policy {
            ReadPolicy::None => None,
            ReadPolicy::Retry => Some(
                base.to_builder()
                    .retry_policy(Arc::new(DefaultRetryPolicy::new()))
                    .build()
                    .into_handle(),
            ),
            ReadPolicy::Speculative => {
                // Race one additional coordinator, without also retrying errors.
                let delay = Duration::from_millis(100);
                let policy = SimpleSpeculativeExecutionPolicy {
                    max_retry_count: 1,
                    retry_interval: self.request.map_or(delay, |limit| delay.min(limit / 2)),
                };
                Some(
                    base.to_builder()
                        .speculative_execution_policy(Some(Arc::new(policy)))
                        .build()
                        .into_handle(),
                )
            }
        };
        (base, GeneratedReads(profile))
    }
}

pub(super) struct GeneratedReads(Option<ExecutionProfileHandle>);

impl GeneratedReads {
    /// Only fixed catalog queries and generated table reads reach this path.
    /// Never use a user query's text to infer that replay is safe.
    pub(super) fn statement(&self, sql: &str) -> Statement {
        let mut statement = Statement::new(sql);
        if let Some(profile) = &self.0 {
            statement.set_is_idempotent(true);
            statement.set_execution_profile_handle(Some(profile.clone()));
        }
        statement
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_reads_cannot_enable_replays_on_the_session_profile() {
        for mode in ["none", "retry", "speculative"] {
            let settings = Settings::parse(&AdapterOptions {
                cassandra_read_policy: Some(mode.into()),
                cassandra_request_timeout_ms: Some(450),
                ..Default::default()
            })
            .unwrap();
            let (base, reads) = settings.profiles(Consistency::All, SerialConsistency::Serial);
            let select = reads.statement("SELECT * FROM ks.t");
            assert_eq!(select.get_is_idempotent(), mode != "none");
            let active = select
                .get_execution_profile_handle()
                .map(|h| h.to_profile())
                .unwrap_or_else(|| base.clone());
            for profile in [&base, &active] {
                assert_eq!(profile.get_consistency(), Consistency::All);
                assert_eq!(
                    profile.get_serial_consistency(),
                    Some(SerialConsistency::Serial)
                );
                assert_eq!(
                    profile.get_request_timeout(),
                    Some(Duration::from_millis(450))
                );
            }
            assert!(base
                .get_retry_policy()
                .as_any()
                .unwrap()
                .is::<FallthroughRetryPolicy>());
            assert!(base.get_speculative_execution_policy().is_none());
            assert_eq!(
                active
                    .get_retry_policy()
                    .as_any()
                    .unwrap()
                    .is::<DefaultRetryPolicy>(),
                mode == "retry"
            );
            let speculative = active.get_speculative_execution_policy();
            assert_eq!(speculative.is_some(), mode == "speculative");
            if let Some(policy) = speculative {
                let policy = policy
                    .as_any()
                    .unwrap()
                    .downcast_ref::<SimpleSpeculativeExecutionPolicy>()
                    .unwrap();
                assert_eq!(policy.max_retry_count, 1);
            }
        }
    }

    #[test]
    fn datacenter_failover_does_not_reinterpret_local_consistency() {
        let mut options = AdapterOptions {
            cassandra_routing: Some("failover".into()),
            local_dc: Some("west".into()),
            ..Default::default()
        };
        assert!(Settings::parse(&options).is_err());
        options.consistency = Some("QUORUM".into());
        assert!(Settings::parse(&options).is_err());
        options.serial_consistency = Some("SERIAL".into());
        assert!(matches!(
            Settings::parse(&options).unwrap().locality,
            Locality::Failover
        ));
        options.cassandra_bundle = Some("bundle.zip".into());
        assert!(Settings::parse(&options).is_err());
        options.cassandra_bundle = None;
        options.local_dc = None;
        assert!(Settings::parse(&options).is_err());
        options.cassandra_routing = Some("local".into());
        assert!(Settings::parse(&options).is_err());
        options.local_dc = Some("east".into());
        assert!(Settings::parse(&options).unwrap().local_only());
    }

    #[test]
    fn invalid_cassandra_settings_are_rejected_before_discovery() {
        let edits: [fn(&mut AdapterOptions); 7] = [
            |o| o.cassandra_pool_size = Some(0),
            |o| o.cassandra_pool_size = Some(17),
            |o| o.cassandra_schema_agreement_ms = Some(99),
            |o| o.cassandra_connect_timeout_ms = Some(120001),
            |o| o.cassandra_request_timeout_ms = Some(300001),
            |o| o.cassandra_schema_metadata = Some("custom".into()),
            |o| o.cassandra_read_policy = Some("downgrade".into()),
        ];
        for edit in edits {
            let mut options = AdapterOptions::default();
            edit(&mut options);
            assert!(Settings::parse(&options).is_err());
        }
    }
}
