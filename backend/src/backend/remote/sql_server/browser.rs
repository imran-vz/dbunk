//! SQL Server Browser (MC-SQLR). Only an explicit host\instance triggers
//! a unicast CLNT_UCAST_INST lookup. A reply supplies a TCP port only.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::{lookup_host, UdpSocket};

const BROWSER_PORT: u16 = 1434;
const MAX_DATA: usize = 1024;

pub(super) fn target(host: &str, port: u16) -> Result<(&str, Option<&str>), String> {
    let (host, instance) = match host.split_once('\\') {
        None => (host, None),
        Some((host, instance)) => {
            if port != 1433 {
                return Err("Specify either a TCP port or a named SQL Server instance".into());
            }
            if instance.is_empty()
                || instance.len() > 32
                || instance
                    .bytes()
                    .any(|b| !b.is_ascii_graphic() || matches!(b, b'\\' | b';' | b',' | b':'))
            {
                return Err("Use a SQL Server instance name of 1 to 32 ASCII characters".into());
            }
            (host, Some(instance))
        }
    };
    let host = host
        .strip_prefix('[')
        .and_then(|name| name.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() || host == "." || host.chars().any(char::is_whitespace) {
        return Err("Enter the SQL Server hostname or IP address".into());
    }
    Ok((host, instance))
}

pub(super) async fn resolve(host: &str, instance: &str) -> Result<SocketAddr, String> {
    resolve_at(host, instance, BROWSER_PORT).await
}

pub(super) async fn resolve_at(
    host: &str,
    instance: &str,
    browser_port: u16,
) -> Result<SocketAddr, String> {
    let addresses = lookup_host((host, browser_port))
        .await
        .map_err(|_| "Could not resolve SQL Server host")?;
    let mut request = Vec::with_capacity(instance.len() + 2);
    request.push(0x04);
    request.extend_from_slice(instance.as_bytes());
    request.push(0);
    for mut addr in addresses.take(4) {
        let ip = addr.ip();
        if ip.is_multicast() || ip.is_unspecified() || ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
            continue;
        }
        let response =
            tokio::time::timeout(Duration::from_secs(1), lookup(addr, &request, instance)).await;
        if let Ok(Ok(Some(port))) = response {
            // Keep the exact IP that answered, including IPv6 scope. Never
            // trust a replacement hostname or address from the UDP payload.
            addr.set_port(port);
            return Ok(addr);
        }
    }
    Err("SQL Server Browser could not resolve the instance. Check UDP 1434 or enter a host and TCP port".into())
}

async fn lookup(addr: SocketAddr, request: &[u8], instance: &str) -> std::io::Result<Option<u16>> {
    let local = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(local).await?;
    // A connected datagram socket filters replies to this address and port.
    socket.connect(addr).await?;
    socket.send(request).await?;
    let mut packet = [0; MAX_DATA + 4]; // 3 header bytes + 1 byte to detect oversize
    let size = socket.recv(&mut packet).await?;
    Ok(tcp_port(&packet[..size], instance))
}

fn tcp_port(packet: &[u8], expected: &str) -> Option<u16> {
    let [0x05, lo, hi, data @ ..] = packet else {
        return None;
    };
    if data.len() > MAX_DATA || data.len() != usize::from(u16::from_le_bytes([*lo, *hi])) {
        return None;
    }
    let mut fields = data.strip_suffix(b";;")?.split(|b| *b == b';');
    let mut found = false;
    let mut port = None;
    while let Some(key) = fields.next() {
        let value = fields.next()?;
        if key.is_empty() || value.len() > 255 {
            return None;
        }
        if key.eq_ignore_ascii_case(b"InstanceName") {
            if found || !value.eq_ignore_ascii_case(expected.as_bytes()) {
                return None;
            }
            found = true;
        } else if key.eq_ignore_ascii_case(b"tcp") {
            if port.is_some() || !value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let parsed = std::str::from_utf8(value)
                .ok()?
                .parse::<std::num::NonZeroU16>()
                .ok()?;
            port = Some(parsed.get());
        }
    }
    port.filter(|_| found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(data: &str) -> Vec<u8> {
        let mut packet = vec![0x05];
        packet.extend((data.len() as u16).to_le_bytes());
        packet.extend(data.as_bytes());
        packet
    }

    #[test]
    fn browser_requires_one_matching_instance_and_one_valid_tcp_port() {
        let mut packet = reply(
            r"ServerName;DB;InstanceName;SQLEXPRESS;IsClustered;No;Version;16.0.1;tcp;50123;np;\\db\pipe\sql\query;;",
        );
        assert_eq!(tcp_port(&packet, "sqlexpress"), Some(50123));
        assert_eq!(tcp_port(&packet, "other"), None);
        for end in 0..packet.len() {
            assert_eq!(tcp_port(&packet[..end], "SQLEXPRESS"), None);
        }
        packet[0] = 0x04;
        assert_eq!(tcp_port(&packet, "SQLEXPRESS"), None);
        for invalid in [
            "InstanceName;db;tcp;0;;",
            "InstanceName;db;tcp;65536;;",
            "InstanceName;db;tcp;1433;tcp;1434;;",
            "InstanceName;db;np;pipe;;InstanceName;other;tcp;1433;;",
            "InstanceName;db;np;tcp;1433;;",
            "ServerName;db;tcp;1433;;",
        ] {
            assert_eq!(tcp_port(&reply(invalid), "db"), None, "{invalid}");
        }
    }

    #[test]
    fn only_a_named_instance_triggers_discovery() {
        assert_eq!(target("db", 50321).unwrap(), ("db", None));
        assert_eq!(
            target(r"[::1]\sqlexpress", 1433).unwrap(),
            ("::1", Some("sqlexpress"))
        );
        assert!(target(r"db\instance", 50321).is_err());
        assert!(target(r"db\instance\extra", 1433).is_err());
        assert!(target(r"db\", 1433).is_err());
    }
}
