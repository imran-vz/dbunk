//! Azure VM managed identity. No credential chain, discovery, proxy, or
//! configurable metadata URL. SQL and Key Vault grants use distinct audiences.
//! https://learn.microsoft.com/entra/identity/managed-identities-azure-resources/how-to-use-vm-token
mod key_vault;
pub(super) use key_vault::{vault_token, Identity};

use super::{azure, browser, Endpoint};
use reqwest::{header::HeaderValue, Method, Request, StatusCode, Url};
use serde::Deserialize;
use std::{future::Future, time::Duration};
use uuid::Uuid;
use zeroize::Zeroizing;

const IMDS: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
const RESOURCE: &str = "https://database.windows.net/";
pub(super) const VAULT: &str = "https://vault.azure.net";
const LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(4);
const UNAVAILABLE: &str =
    "Azure VM metadata is unavailable. Check the VM's managed identity and network settings";
const INVALID: &str = "Azure VM metadata did not provide a valid Azure SQL access token";
const INVALID_ID: &str =
    "Enter a managed identity client ID as a UUID, or leave it blank for the system identity";

pub(super) fn client_id(value: &str) -> Result<Option<Uuid>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    let id = Uuid::parse_str(value).map_err(|_| INVALID_ID)?;
    if value.len() != 36 || id.is_nil() {
        return Err(INVALID_ID.into());
    }
    Ok(Some(id))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Timestamp {
    Seconds(u64),
    Text(String),
}

impl Timestamp {
    fn seconds(&self) -> Result<u64, &'static str> {
        match self {
            Self::Seconds(n) => Ok(*n),
            Self::Text(text) => text.parse().map_err(|_| INVALID),
        }
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    token_type: String,
    resource: String,
    expires_on: Timestamp,
    not_before: Option<Timestamp>,
    client_id: Option<String>,
}

fn decode(bytes: &[u8], id: Option<Uuid>, now: u64, resource: &str) -> Result<String, String> {
    if bytes.len() > LIMIT {
        return Err(INVALID.into());
    }
    let token: Token = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if !token.token_type.eq_ignore_ascii_case("Bearer")
        || token.resource != resource
        || token.expires_on.seconds()? <= now.saturating_add(30)
        || token
            .not_before
            .as_ref()
            .map(Timestamp::seconds)
            .transpose()?
            .is_some_and(|start| start > now)
        || token.access_token.len() < 16
        || !token
            .access_token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return Err(INVALID.into());
    }
    if let (Some(expected), Some(actual)) = (id, token.client_id) {
        if Uuid::parse_str(&actual).ok() != Some(expected) {
            return Err(INVALID.into());
        }
    }
    Ok(token.access_token)
}

// Keep the request constructor independent of I/O so the address, opt-in,
// auth restrictions and response validation can be tested entirely in memory.
async fn acquire<F>(endpoint: &Endpoint, send: impl FnOnce(Request) -> F) -> Result<String, String>
where
    F: Future<Output = Result<(StatusCode, Vec<u8>), ()>>,
{
    if !endpoint.sql_managed_identity {
        return Err("Managed identity is disabled".into());
    }
    let (host, instance) = browser::target(&endpoint.host, endpoint.port)?;
    azure::validate(endpoint, host, instance)?;
    let id = client_id(&endpoint.user)?;
    acquire_for(RESOURCE, id, send).await
}

fn token_request(resource: &'static str, id: Option<Uuid>) -> Result<Request, String> {
    let mut url = Url::parse(IMDS).map_err(|_| UNAVAILABLE)?;
    url.query_pairs_mut()
        .append_pair("api-version", "2018-02-01")
        .append_pair("resource", resource);
    if let Some(id) = id {
        url.query_pairs_mut()
            .append_pair("client_id", &id.to_string());
    }
    Ok(metadata_request(url))
}

fn metadata_request(url: Url) -> Request {
    let mut request = Request::new(Method::GET, url);
    request
        .headers_mut()
        .insert("metadata", HeaderValue::from_static("true"));
    request
        .headers_mut()
        .insert("accept", HeaderValue::from_static("application/json"));
    request
}

async fn acquire_for<F>(
    resource: &'static str,
    id: Option<Uuid>,
    send: impl FnOnce(Request) -> F,
) -> Result<String, String>
where
    F: Future<Output = Result<(StatusCode, Vec<u8>), ()>>,
{
    let request = token_request(resource, id)?;
    let (status, bytes) = tokio::time::timeout(TIMEOUT, send(request))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)?;
    if status != StatusCode::OK {
        return Err("Azure VM metadata refused the token request. Check the assigned identity and client ID".into());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| INVALID)?
        .as_secs();
    decode(&Zeroizing::new(bytes), id, now, resource)
}

pub(super) async fn token(endpoint: &Endpoint) -> Result<String, String> {
    acquire(endpoint, send).await
}

async fn send(request: Request) -> Result<(StatusCode, Vec<u8>), ()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .http1_only()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .connect_timeout(Duration::from_secs(2))
        .timeout(TIMEOUT)
        .build()
        .map_err(|_| ())?;
    let mut response = client.execute(request).await.map_err(|_| ())?;
    let status = response.status();
    if status != StatusCode::OK {
        return Ok((status, Vec::new()));
    }
    if response.content_length().is_some_and(|n| n > LIMIT as u64) {
        return Err(());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "f7fe38f0-7787-4f5e-93d1-36fdc15ce734";
    const FAKE: &str = "example.not-a-real.token";

    fn reply() -> serde_json::Value {
        serde_json::json!({"token_type":"Bearer","access_token":FAKE,"resource":RESOURCE,"expires_on":"4102444800","not_before":100,"client_id":ID})
    }

    #[tokio::test]
    async fn metadata_is_fixed_and_the_client_id_is_optional() {
        for user in ["", ID] {
            let mut endpoint = super::super::tests::azure_endpoint();
            endpoint.sql_managed_identity = true;
            endpoint.user = user.into();
            let token = acquire(&endpoint, |request| async move {
                assert_eq!(request.method(), Method::GET);
                assert!(request.body().is_none());
                assert_eq!(request.headers()["metadata"], "true");
                assert!(!request.headers().contains_key("authorization"));
                let mut url = request.url().clone();
                let pairs = url
                    .query_pairs()
                    .into_owned()
                    .collect::<std::collections::HashMap<_, _>>();
                url.set_query(None);
                assert_eq!(url.as_str(), IMDS);
                assert_eq!(pairs["resource"], RESOURCE);
                assert_eq!(pairs["api-version"], "2018-02-01");
                assert_eq!(
                    pairs.get("client_id").map(String::as_str),
                    (!user.is_empty()).then_some(ID)
                );
                assert_eq!(pairs.len(), if user.is_empty() { 2 } else { 3 });
                Ok((StatusCode::OK, reply().to_string().into_bytes()))
            })
            .await
            .unwrap();
            assert_eq!(token, FAKE);
        }
    }

    #[tokio::test]
    async fn no_metadata_request_before_explicit_consent_and_target_validation() {
        let mut endpoint = super::super::tests::azure_endpoint();
        fn never(_: Request) -> std::future::Ready<Result<(StatusCode, Vec<u8>), ()>> {
            panic!("An invalid endpoint must not request a token")
        }
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.sql_managed_identity = true;
        for user in [
            "not-an-id",
            "00000000-0000-0000-0000-000000000000",
            "a&resource=other",
        ] {
            endpoint.user = user.into();
            assert!(acquire(&endpoint, never).await.is_err());
        }
        endpoint.user.clear();
        endpoint.sql_azure_cli = true;
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.sql_azure_cli = false;
        endpoint.aad_token = true;
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.aad_token = false;
        endpoint.sql_kerberos = true;
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.sql_kerberos = false;
        endpoint.server_name = Some("app.database.windows.net".into());
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.server_name = None;
        endpoint.port = 1434;
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.port = 1433;
        endpoint.host = "untrusted.database.windows.net.example".into();
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.host = "app.database.windows.net".into();
        endpoint.verify = false;
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.verify = true;
        endpoint.ca_path = Some("other".into());
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.ca_path = None;
        endpoint.password = "secret".into();
        assert!(acquire(&endpoint, never).await.is_err());
        endpoint.password.clear();
        let error = acquire(&endpoint, |_| async {
            Ok((StatusCode::FOUND, reply().to_string().into_bytes()))
        })
        .await
        .unwrap_err();
        assert!(!error.contains(FAKE));
    }

    #[test]
    fn rejects_invalid_mismatched_expired_and_oversized_tokens_without_leaks() {
        for (key, value) in [
            ("client_id", "invalid"),
            ("token_type", "other"),
            ("access_token", "bad\nsecret"),
            ("resource", "other"),
            ("expires_on", "100"),
            ("not_before", "200"),
        ] {
            let mut body = reply();
            body[key] = value.into();
            let error = decode(
                body.to_string().as_bytes(),
                client_id(ID).unwrap(),
                100,
                RESOURCE,
            )
            .unwrap_err();
            assert_eq!(error, INVALID);
        }
        assert_eq!(
            decode(&vec![b'a'; LIMIT + 1], None, 100, RESOURCE).unwrap_err(),
            INVALID
        );
    }
}
