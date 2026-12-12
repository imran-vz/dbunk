//! The configured CLI tenant or explicitly selected VM identity authorizes this provider.
//! The token never travels to SQL Server or the JDBC helper.
use super::{
    super::managed, ResultKey, Secret, Target, Transport, Uuid, Value, Zeroizing, API_VERSION,
    DENIED,
};
use reqwest::{
    header::{HeaderMap, WWW_AUTHENTICATE},
    StatusCode,
};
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
                managed::VAULT,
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

const CHALLENGE: &str = "Could not confirm the pinned Key Vault tenant and resource";

// Check the challenge against local constants and the selected UUID. Never
// follow a server-supplied login URL or request its suggested resource.
fn check_challenge(status: StatusCode, headers: &HeaderMap, tenant: Uuid) -> ResultKey<()> {
    if status != StatusCode::UNAUTHORIZED {
        return Err(CHALLENGE);
    }
    let mut challenges = headers.get_all(WWW_AUTHENTICATE).iter();
    let raw = challenges
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(CHALLENGE)?;
    let (scheme, params) = raw.split_once(' ').ok_or(CHALLENGE)?;
    if raw.len() > 4096 || !scheme.eq_ignore_ascii_case("Bearer") || challenges.next().is_some() {
        return Err(CHALLENGE);
    }
    let mut authority = None;
    let mut resource = None;
    for param in params.split(',') {
        let (name, value) = param.trim().split_once('=').ok_or(CHALLENGE)?;
        let value = value
            .trim()
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .ok_or(CHALLENGE)?;
        match name.trim().to_ascii_lowercase().as_str() {
            "authorization" | "authorization_uri" if authority.is_none() => authority = Some(value),
            "resource" if resource.is_none() => resource = Some(value),
            _ => return Err(CHALLENGE),
        }
    }
    let authority = authority.ok_or(CHALLENGE)?;
    let issuer = authority.strip_suffix('/').unwrap_or(authority);
    if resource != Some(managed::VAULT)
        || !["login.windows.net", "login.microsoftonline.com"]
            .iter()
            .any(|host| issuer.eq_ignore_ascii_case(&format!("https://{host}/{tenant}")))
    {
        return Err(CHALLENGE);
    }
    Ok(())
}

async fn grant(http: &reqwest::Client, target: &Target) -> ResultKey<Zeroizing<String>> {
    let Some(identity) = target.identity else {
        return token(target.tenant).await;
    };
    // Key Vault returns its tenant in the unauthenticated 401 response.
    let response = http
        .get(format!("{}?api-version={API_VERSION}", target.key))
        .send()
        .await
        .map_err(|_| CHALLENGE)?;
    check_challenge(response.status(), response.headers(), target.tenant)?;
    managed::vault_token(identity, target.tenant).await
}

pub(super) struct Client<'a> {
    target: &'a Target,
    grant: Option<(reqwest::Client, Zeroizing<String>)>,
}

impl<'a> Client<'a> {
    pub(super) fn new(target: &'a Target) -> Self {
        Self {
            target,
            grant: None,
        }
    }
}

impl Transport for Client<'_> {
    async fn post(&mut self, url: String, body: Value) -> ResultKey<Secret> {
        if !["verify", "unwrapkey"]
            .iter()
            .any(|op| url == format!("{}/{op}?api-version={API_VERSION}", self.target.key))
        {
            return Err(DENIED);
        }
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
            let token = grant(&client, self.target).await?;
            self.grant = Some((client, token));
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
    #[test]
    fn only_a_single_vault_challenge_for_the_pinned_tenant_is_accepted() {
        let tenant = Uuid::new_v4();
        let valid = format!(
            r#"Bearer authorization="https://login.windows.net/{tenant}", resource="https://vault.azure.net""#
        );
        let mut headers = HeaderMap::new();
        headers.insert(WWW_AUTHENTICATE, valid.parse().unwrap());
        check_challenge(StatusCode::UNAUTHORIZED, &headers, tenant).unwrap();
        assert!(check_challenge(StatusCode::FOUND, &headers, tenant).is_err());
        assert!(check_challenge(StatusCode::UNAUTHORIZED, &headers, Uuid::new_v4()).is_err());
        headers.append(WWW_AUTHENTICATE, valid.parse().unwrap());
        assert!(check_challenge(StatusCode::UNAUTHORIZED, &headers, tenant).is_err());
        for bad in [
            valid.replace("login.windows.net", "login.windows.net.evil.test"),
            valid.replace("vault.azure.net", "vault.azure.net.evil.test"),
            valid.replace("https", "http"),
            valid.replace("Bearer", "Basic"),
            format!("{valid}, resource=\"https://vault.azure.net\""),
        ] {
            headers.insert(WWW_AUTHENTICATE, bad.parse().unwrap());
            assert!(check_challenge(StatusCode::UNAUTHORIZED, &headers, tenant).is_err());
        }
    }
}
