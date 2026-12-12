//! Only an explicitly configured public Azure SQL logical server can receive
//! an Azure CLI token. Connection records never specify an executable or URL.
use super::{auth, Endpoint};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const LIMIT: usize = 64 * 1024;
const FAILED: &str =
    "Could not obtain an Azure SQL token. Sign in with the Azure CLI and check the active account";

pub(super) fn validate(
    endpoint: &Endpoint,
    host: &str,
    instance: Option<&str>,
) -> Result<(), String> {
    if !endpoint.sql_azure_cli {
        return Ok(());
    }
    if !endpoint.tls
        || !endpoint.verify
        || endpoint.server_name.is_some()
        || endpoint.ca_path.is_some()
        || endpoint.port != 1433
        || instance.is_some()
        || auth::azure_zone(host) != Some(".database.windows.net")
    {
        return Err("Azure CLI sign-in requires a public Azure SQL logical server on port 1433 with system trust and verified TLS".into());
    }
    if endpoint.sql_kerberos
        || endpoint.aad_token
        || !endpoint.user.is_empty()
        || !endpoint.password.is_empty()
    {
        return Err(
            "Azure CLI sign-in uses the active account. Remove other sign-in methods".into(),
        );
    }
    Ok(())
}

fn parse(bytes: Vec<u8>) -> Result<String, String> {
    if bytes.len() > LIMIT {
        return Err(FAILED.into());
    }
    let mut token = String::from_utf8(bytes).map_err(|_| FAILED)?;
    token.truncate(token.trim_end_matches(['\r', '\n']).len());
    if token.len() < 16 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(FAILED.into());
    }
    Ok(token)
}

pub(super) async fn token() -> Result<String, String> {
    let az = ["/opt/homebrew/bin/az", "/usr/local/bin/az", "/usr/bin/az"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .ok_or("Install the Azure CLI and sign in before using this connection")?;
    let run = async {
        let mut child = Command::new(az)
            .args([
                "account",
                "get-access-token",
                "--resource",
                "https://database.windows.net/",
                "--query",
                "accessToken",
                "--output",
                "tsv",
                "--only-show-errors",
            ])
            .current_dir("/")
            .env_remove("PYTHONPATH")
            .env_remove("PYTHONHOME")
            .env("AZURE_CORE_COLLECT_TELEMETRY", "no")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| FAILED)?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or(FAILED)?
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| FAILED)?;
        if bytes.len() > LIMIT || !child.wait().await.map_err(|_| FAILED)?.success() {
            return Err(FAILED.to_owned());
        }
        parse(bytes)
    };
    tokio::time::timeout(Duration::from_secs(8), run)
        .await
        .map_err(|_| "Azure CLI token request timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn single_token_only_and_no_diagnostics_leak() {
        let token = b"example.not-a-real.token";
        assert_eq!(
            parse([&token[..], b"\r\n"].concat()).unwrap().as_bytes(),
            token
        );
        for bytes in [
            vec![],
            vec![b'a'; LIMIT + 1],
            [&token[..], b"\nadditional diagnostics"].concat(),
        ] {
            assert_eq!(parse(bytes).unwrap_err(), FAILED);
        }
    }
}
