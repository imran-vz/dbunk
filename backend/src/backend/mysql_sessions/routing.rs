//! Select once, before applying session settings. A failed TCP dial or an
//! authenticated, complete negative role check can advance to another peer.
//! No SQLx failure, malformed result or user statement can trigger failover.
use super::{bridge, connect_options, Prepared};
use crate::dispatch::transport::{mysql_hosts, mysql_selects_peer, mysql_target, MySqlTarget};
use crate::MySqlStoredConnection;
use futures_util::TryStreamExt;
use rand::seq::SliceRandom;
use sqlx::{mysql::MySqlConnection, ConnectOptions, Connection, Either, Executor, Row};
use std::{future::Future, time::Duration};
use tokio::{net::TcpStream, time::timeout};

const PROBE: &str = "SELECT CAST(@@GLOBAL.read_only AS CHAR CHARACTER SET utf8mb4)";
const PROBE_ERROR: &str = "Could not verify the MySQL server's global read_only setting";
const NO_MATCH: &str = "No MySQL endpoint matched the requested global read_only setting";
const MAX_ADDRESSES: usize = 32;
const MAX_DIAL_TIME: Duration = Duration::from_secs(6);

/// Newer MariaDB also exposes stricter named read-only modes. An unknown
/// value is not evidence of a role mismatch and must not cause a retry.
fn accepts(target: MySqlTarget, value: &str) -> Result<bool, String> {
    let read_only = match value {
        "0" | "OFF" => false,
        "1" | "ON" | "NO_LOCK" | "NO_LOCK_NO_ADMIN" => true,
        _ => return Err(PROBE_ERROR.into()),
    };
    Ok(match target {
        MySqlTarget::Any => true,
        MySqlTarget::ReadOnly => read_only,
        MySqlTarget::ReadWrite => !read_only,
    })
}

async fn matches_target(client: &mut MySqlConnection, target: MySqlTarget) -> Result<bool, String> {
    if target == MySqlTarget::Any {
        return Ok(true);
    }
    let mut stream = client.fetch_many(PROBE);
    let Ok(Some(Either::Right(row))) = stream.try_next().await else {
        return Err(PROBE_ERROR.into());
    };
    if row.len() != 1 {
        return Err(PROBE_ERROR.into());
    }
    let accepted = accepts(target, row.try_get::<&str, _>(0).map_err(|_| PROBE_ERROR)?)?;
    if !matches!(stream.try_next().await, Ok(Some(Either::Left(_))))
        || !matches!(stream.try_next().await, Ok(None))
    {
        return Err(PROBE_ERROR.into());
    }
    Ok(accepted)
}

pub(super) async fn open(
    connection: &MySqlStoredConnection,
    budget: Duration,
) -> Result<(Prepared, MySqlConnection), String> {
    open_pinned(connection, budget, None).await
}

/// A seed execution may authenticate only to its reviewed address. Resolve
/// the configured names again to ensure the peer is still a valid candidate.
pub(in crate::backend) async fn open_pinned(
    connection: &MySqlStoredConnection,
    budget: Duration,
    required: Option<std::net::SocketAddr>,
) -> Result<(Prepared, MySqlConnection), String> {
    let target = mysql_target(&connection.options)?;
    select(connection, budget, required, |prepared| async move {
        // SQLx initializes the negotiated character encoding during login.
        // Defer the user's time zone until this peer is selected.
        let deferred_zone = prepared
            .resolved
            .options
            .mysql_time_zone
            .as_deref()
            .filter(|_| target != MySqlTarget::Any);
        let adjusted = deferred_zone.map(|_| prepared.options.clone().timezone(None));
        let login = adjusted.as_ref().unwrap_or(&prepared.options);
        let mut client = login.connect().await.map_err(|error| {
            crate::dispatch::friendly_sqlx_error(error, login.get_host(), login.get_port())
        })?;
        if !matches_target(&mut client, target).await? {
            let _ = client.close().await;
            return Ok(None);
        }
        if let Some(zone) = deferred_zone {
            sqlx::query("SET SESSION time_zone = ?")
                .bind(zone)
                .execute(&mut client)
                .await
                .map_err(|_| "Could not set the MySQL session time zone")?;
        }
        Ok(Some((prepared, client)))
    })
    .await
}

fn shuffle<T>(values: &mut [T], enabled: bool, rng: &mut impl rand::Rng) {
    if enabled {
        values.shuffle(rng);
    }
}

pub(super) async fn select<T, F, Attempt>(
    connection: &MySqlStoredConnection,
    budget: Duration,
    required: Option<std::net::SocketAddr>,
    mut inspect: F,
) -> Result<T, String>
where
    F: FnMut(Prepared) -> Attempt,
    Attempt: Future<Output = Result<Option<T>, String>>,
{
    // Load one immutable credential and TLS snapshot for the entire search.
    let options = connect_options(connection).await?;
    let mut resolved = connection.clone();
    let balance = connection.options.mysql_balance_hosts;
    let routing =
        mysql_selects_peer(&connection.options)? || connection.options.mysql_hosts.is_some();
    resolved.options.mysql_hosts = None;
    resolved.options.mysql_balance_hosts = false;
    resolved.options.mysql_target = None;
    let name = resolved
        .options
        .server_name
        .take()
        .or(resolved.options.tunnel_server_name.take())
        .filter(|_| !matches!(options.get_ssl_mode(), sqlx::mysql::MySqlSslMode::Disabled));
    let separate_name = name.as_deref().is_some_and(|name| name != connection.host);
    if required.is_some() && !routing {
        return Err("The reviewed MySQL route is no longer configured".into());
    }
    if !routing && (!separate_name || connection.options.mysql_socket.is_some()) {
        if let Some(name) = name {
            resolved.host = name;
        }
        return inspect(Prepared {
            options: options.host(&resolved.host),
            resolved,
            selected_peer: None,
            bridge: None,
        })
        .await?
        .ok_or_else(|| NO_MATCH.into());
    }
    if !cfg!(unix) {
        return Err(
            "MySQL host selection and TLS name overrides require Unix socket support".into(),
        );
    }
    let mut hosts = mysql_hosts(connection)?;
    shuffle(&mut hosts, balance, &mut rand::thread_rng());
    let dial = if connection.options.mysql_connect_timeout_ms.is_some() {
        budget
    } else {
        budget.min(MAX_DIAL_TIME)
    };
    let per_host = dial / hosts.len() as u32;
    let mut mismatch = false;
    for (host, port) in hosts {
        let started = tokio::time::Instant::now();
        let mut addresses = match timeout(per_host, tokio::net::lookup_host((host, port))).await {
            Ok(Ok(ips)) => ips.take(MAX_ADDRESSES + 1).collect::<Vec<_>>(),
            _ => continue,
        };
        if addresses.len() > MAX_ADDRESSES {
            return Err("A MySQL host resolved to more than 32 addresses".into());
        }
        if let Some(peer) = required {
            addresses.retain(|address| *address == peer);
        }
        if addresses.is_empty() {
            continue;
        }
        let mut unique = std::collections::HashSet::new();
        addresses.retain(|addr| unique.insert(*addr));
        shuffle(&mut addresses, balance, &mut rand::thread_rng());
        let per_address = per_host.saturating_sub(started.elapsed()) / addresses.len() as u32;
        for address in addresses {
            let Ok(Ok(first)) = timeout(per_address, TcpStream::connect(address)).await else {
                continue;
            };
            let peer = first
                .peer_addr()
                .map_err(|_| "Could not identify the MySQL peer")?;
            let forward = bridge::Bridge::start(first, peer).await?;
            let path = forward.path()?;
            // The actual dial uses the selected IP. SNI and certificate
            // verification use this host's name or the explicit profile name.
            let mut selected = resolved.clone();
            selected.host = name.as_deref().unwrap_or(host).to_owned();
            selected.port = peer.port();
            selected.options.mysql_socket = Some(path.clone());
            selected.ssh_tunnel = crate::SshTunnelConfig::default();
            let prepared = Prepared {
                options: options
                    .clone()
                    .host(&selected.host)
                    .port(peer.port())
                    .socket(path),
                resolved: selected,
                selected_peer: routing.then_some(peer),
                bridge: Some(forward),
            };
            if let Some(accepted) = inspect(prepared).await? {
                return Ok(accepted);
            }
            mismatch = true;
        }
    }
    Err(if mismatch {
        NO_MATCH
    } else {
        "Could not connect to any configured MySQL host"
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_accepts_only_recognized_global_modes() {
        for input in ["1", "ON", "NO_LOCK", "NO_LOCK_NO_ADMIN"] {
            assert!(accepts(MySqlTarget::ReadOnly, input).unwrap());
            assert!(!accepts(MySqlTarget::ReadWrite, input).unwrap());
        }
        for input in ["0", "OFF"] {
            assert!(accepts(MySqlTarget::ReadWrite, input).unwrap());
            assert!(!accepts(MySqlTarget::ReadOnly, input).unwrap());
        }
        for input in ["", "NULL", "2", "NO", "OFF ", "unknown"] {
            assert!(accepts(MySqlTarget::ReadOnly, input).is_err());
        }
    }

    #[test]
    fn shuffling_is_opt_in_and_preserves_endpoint_pairs() {
        use rand::{rngs::StdRng, SeedableRng};
        let original = [("a", 3306), ("b", 4407), ("c", 5508)];
        let mut candidates = original;
        let mut rng = StdRng::seed_from_u64(42);
        shuffle(&mut candidates, false, &mut rng);
        assert_eq!(candidates, original);
        let mut orders = std::collections::HashSet::new();
        for _ in 0..16 {
            shuffle(&mut candidates, true, &mut rng);
            orders.insert(candidates);
            let mut sorted = candidates;
            sorted.sort_unstable();
            assert_eq!(sorted, original);
        }
        assert!(orders.len() > 1);
    }
}
