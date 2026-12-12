//! SQLx owns the socket, so a target-specific request cannot safely use
//! a cached pool. Check the actual login before any user settings or SQL.
//! The GPUI driver supports additional negotiation modes using its own socket.
use super::{apply_driver_options_raw, build_connect_options};
use crate::postgres::{
    connect_spec::{self, ResolvedPostgresConnectSpec as Spec, Routes, Target, Verdict},
    dedicated,
};
use futures_util::TryStreamExt;
use sqlx::{ConnectOptions, Executor, PgConnection, Row};
use std::io::ErrorKind;
use tokio::time::timeout;

async fn check(target: Target, conn: &mut PgConnection) -> Result<Verdict, &'static str> {
    let Some(sql) = target.probe() else {
        return Ok(Verdict::Accept);
    };
    // An unprepared &str uses the simple protocol, matching Target::check's
    // text values and avoiding named statements through transaction poolers.
    let mut rows = conn.fetch(sql);
    let mut result = None;
    while let Some(row) = rows
        .try_next()
        .await
        .map_err(|_| connect_spec::PROBE_FAILED)?
    {
        if result.is_some() || row.len() != 1 {
            return Err(connect_spec::PROBE_FAILED);
        }
        let value = row
            .try_get_unchecked::<&str, _>(0)
            .map_err(|_| connect_spec::PROBE_FAILED)?;
        result = Some(
            target
                .verdict(value)
                .map_err(|_| connect_spec::PROBE_FAILED)?,
        );
    }
    result.ok_or(connect_spec::PROBE_FAILED)
}

async fn select(spec: &Spec) -> Result<PgConnection, String> {
    let mut routes = Routes::new(spec)?;
    let mut reserved = None;
    while let Some(mut peer) = routes.next_sqlx() {
        // DNS errors during SQLx startup are indistinguishable from other
        // I/O errors. Only advance when no login has been sent.
        if !peer.host.starts_with('/') && peer.host.parse::<std::net::IpAddr>().is_err() {
            let Ok(addrs) = tokio::net::lookup_host((peer.host.as_str(), peer.port)).await else {
                continue;
            };
            if !(1..=32).contains(&addrs.take(33).count()) {
                continue;
            }
        }
        routes.bind_passfile(&mut peer).await?;
        let transaction_pooler = dedicated::known_pooling(&peer)
            .is_some_and(crate::ConnectionPooling::pools_transactions);
        if transaction_pooler && spec.has_target() {
            return Err(connect_spec::UNSTABLE_TARGET.into());
        }
        let mut options = build_connect_options(&peer);
        if transaction_pooler {
            options = options.statement_cache_capacity(0);
        }
        let mut conn = match options.connect().await {
            Ok(conn) => conn,
            Err(sqlx::Error::Io(ref err)) if err.kind() == ErrorKind::ConnectionRefused => continue,
            Err(_) if peer.driver_options.passfile.is_some() => {
                return Err(
                    "PostgreSQL rejected the connection using the selected password file".into(),
                )
            }
            Err(err) => {
                return Err(crate::dispatch::friendly_sqlx_error(
                    err, &peer.host, peer.port,
                ))
            }
        };
        match check(routes.target, &mut conn).await? {
            Verdict::Reject => continue,
            Verdict::Reserve => {
                reserved.get_or_insert(conn);
            }
            Verdict::Accept if transaction_pooler => return Ok(conn),
            Verdict::Accept => return configure(spec, conn).await,
        }
    }
    match reserved {
        Some(conn) => configure(spec, conn).await,
        None => Err(connect_spec::NO_MATCH.into()),
    }
}

async fn configure(spec: &Spec, mut conn: PgConnection) -> Result<PgConnection, String> {
    apply_driver_options_raw(
        &mut conn,
        &spec.driver_options,
        spec.safety_policy.read_only,
    )
    .await
    .map_err(|_| "Could not apply session settings to the selected PostgreSQL host")?;
    Ok(conn)
}

pub(super) async fn checkout(spec: &Spec) -> Result<PgConnection, String> {
    let deadline = spec
        .connect_timeout
        .unwrap_or(connect_spec::DEFAULT_CONNECT_TIMEOUT);
    timeout(deadline, select(spec))
        .await
        .map_err(|_| "PostgreSQL server selection timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::dedicated::routing_tests::{endpoint, profile};

    #[tokio::test]
    async fn sqlx_rechecks_target_each_time_and_never_reconnects_to_a_reserved_primary() {
        for (target, a, b) in [
            ("read-write", "on", "off"),
            ("standby", "f", "t"),
            ("prefer-standby", "f", "f"),
        ] {
            let (one, first) = endpoint(a).await;
            let (two, second) = endpoint(b).await;
            let mut pg = profile(one, two, target);
            pg.driver_options.as_mut().unwrap().default_role = None;
            pg.read_only = false;
            assert!(connect_spec::validate_pool(&pg).is_ok());
            assert!(connect_spec::validate_sqlx(&pg).is_err());
            let session = super::super::connect(&crate::StoredConnection::PostgreSQL(pg))
                .await
                .unwrap();
            assert!(matches!(session, super::super::Checkout::Routed(_)));
            drop(session);
            first.await.unwrap();
            second.await.unwrap();
        }
    }

    #[tokio::test]
    async fn sqlx_authentication_error_and_invalid_probe_are_terminal() {
        for reply in ["auth-error", "unknown"] {
            let (one, server) = endpoint(reply).await;
            let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            second.set_nonblocking(true).unwrap();
            let pg = profile(one, second.local_addr().unwrap().port(), "primary");
            assert!(checkout(&Spec::from_postgres(&pg)).await.is_err());
            assert_eq!(second.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            server.await.unwrap();
        }
    }
}
