//! Only an explicitly selected Azure CLI tenant can authorize this provider.
//! The token never travels to SQL Server or the JDBC helper.
use super::{ResultKey, Secret, Transport, Uuid, Value, Zeroizing, DENIED};
use serde::Deserialize;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const AUTH: &str = "Sign in to the selected Key Vault tenant using Azure CLI";
const MAX_RESPONSE: usize = 65536;

fn parse_token(raw: &[u8], tenant: Uuid) -> ResultKey<Zeroizing<String>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Grant<'a> {
        tenant: &'a str,
        token_type: &'a str,
        access_token: &'a str,
    }
    let grant: Grant<'_> = serde_json::from_slice(raw).map_err(|_| AUTH)?;
    if !tenant.to_string().eq_ignore_ascii_case(grant.tenant)
        || !grant.token_type.eq_ignore_ascii_case("Bearer")
        || !(16..=MAX_RESPONSE).contains(&grant.access_token.len())
        || !grant
            .access_token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+-/=".contains(&b))
    {
        return Err(AUTH);
    }
    Ok(Zeroizing::new(grant.access_token.to_owned()))
}

async fn token(tenant: Uuid) -> ResultKey<Zeroizing<String>> {
    let az = ["/opt/homebrew/bin/az", "/usr/local/bin/az", "/usr/bin/az"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or(AUTH)?;
    let obtain = async {
        let mut child = Command::new(az)
            .args([
                "account",
                "get-access-token",
                "--tenant",
                &tenant.to_string(),
                "--resource",
                "https://vault.azure.net",
                "--output",
                "json",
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
            .map_err(|_| AUTH)?;
        let mut raw = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE + 1));
        child
            .stdout
            .take()
            .ok_or(AUTH)?
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut raw)
            .await
            .map_err(|_| AUTH)?;
        if raw.len() > MAX_RESPONSE || !child.wait().await.map_err(|_| AUTH)?.success() {
            return Err(AUTH);
        }
        parse_token(&raw, tenant)
    };
    tokio::time::timeout(Duration::from_secs(8), obtain)
        .await
        .map_err(|_| AUTH)?
}

pub(super) struct Client {
    tenant: Uuid,
    grant: Option<(reqwest::Client, Zeroizing<String>)>,
}

impl Client {
    pub(super) fn new(tenant: Uuid) -> Self {
        Self {
            tenant,
            grant: None,
        }
    }
}

impl Transport for Client {
    async fn post(&mut self, url: String, body: Value) -> ResultKey<Secret> {
        if self.grant.is_none() {
            let client = reqwest::Client::builder()
                .https_only(true)
                .use_rustls_tls()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
                .map_err(|_| DENIED)?;
            self.grant = Some((client, token(self.tenant).await?));
        }
        let (http, grant) = self.grant.as_ref().ok_or(AUTH)?;
        let mut response = http
            .post(url)
            .bearer_auth(grant.as_str())
            .json(&body)
            .send()
            .await
            .map_err(|_| DENIED)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(DENIED);
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE));
        while let Some(chunk) = response.chunk().await.map_err(|_| DENIED)? {
            if chunk.len() > MAX_RESPONSE - bytes.len() {
                return Err(DENIED);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cli_grant_must_match_the_requested_tenant_and_bearer_scheme() {
        let tenant = Uuid::new_v4();
        let grant = |id: Uuid, kind: &str| {
            format!(
                r#"{{"accessToken":"fake.local.grant.000","tenant":"{id}","tokenType":"{kind}"}}"#
            )
        };
        assert!(parse_token(grant(tenant, "Bearer").as_bytes(), tenant).is_ok());
        assert!(parse_token(grant(Uuid::new_v4(), "Bearer").as_bytes(), tenant).is_err());
        assert!(parse_token(grant(tenant, "Basic").as_bytes(), tenant).is_err());
    }
}
