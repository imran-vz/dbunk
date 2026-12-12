//! The database never supplies a network destination. Rust owns the pinned
//! versioned key URL and the vault grant. JDBC can request only verification
//! of that key's enclave authorization or unwrapping of a signed CEK.
mod azure;
#[cfg(test)]
mod tests;

use super::Endpoint;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{hash_map::Entry, HashMap},
    future::Future,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::ChildStdin,
};
use uuid::Uuid;
use zeroize::Zeroizing;

const DENIED: &str = "Azure Key Vault rejected the column encryption key or its signature. Check the trusted key version and permissions";
const BAD_KEY: &str = "Choose a versioned https://<vault>.vault.azure.net/keys/<key>/<version> key";
const BAD_TENANT: &str = "Enter the Azure Key Vault tenant UUID";
const BAD_HGS: &str = "Use the HTTPS Host Guardian Service URL ending in /Attestation";
const PROTOCOL: &str = "Invalid Always Encrypted key request";
const API_VERSION: &str = "2025-07-01";
const MAX_ENVELOPE: usize = 4096;

type Secret = Zeroizing<Vec<u8>>;
type ResultKey<T> = Result<T, &'static str>;

pub(super) struct Target {
    key: String,
    tenant: Uuid,
    identity: Option<super::managed::Identity>,
    enclave: bool,
}

fn valid_key(url: &str) -> bool {
    // Check the literal components before any URL parser can normalize them.
    let Some((vault, path)) = url
        .strip_prefix("https://")
        .and_then(|s| s.split_once(".vault.azure.net/keys/"))
    else {
        return false;
    };
    let Some((key, version)) = path.split_once('/') else {
        return false;
    };
    let name = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (3..=24).contains(&vault.len())
        && vault.as_bytes()[0].is_ascii_alphabetic()
        && !vault.ends_with('-')
        && !vault.contains("--")
        && name(vault)
        && (1..=127).contains(&key.len())
        && name(key)
        && version.len() == 32
        && version.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_hgs(url: &str) -> bool {
    let Some((authority, path)) = url.strip_prefix("https://").and_then(|s| s.split_once('/'))
    else {
        return false;
    };
    if !path.eq_ignore_ascii_case("Attestation") {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((host, port))
            if port.len() <= 5
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|value| value > 0) =>
        {
            host
        }
        Some(_) => return false,
        None => authority,
    };
    super::auth::fqdn(host) && host.bytes().any(|b| b.is_ascii_alphabetic())
}

pub(super) fn validate(endpoint: &Endpoint) -> Result<Option<Target>, String> {
    if endpoint
        .sql_enclave_hgs
        .as_deref()
        .is_some_and(|url| !valid_hgs(url))
    {
        return Err(BAD_HGS.into());
    }
    let Some(key) = &endpoint.sql_vault_key else {
        return if endpoint.sql_vault_tenant.is_some() || endpoint.sql_vault_identity.is_some() {
            Err(BAD_KEY.into())
        } else {
            Ok(None)
        };
    };
    if endpoint.sql_keystore.is_some()
        || endpoint.sql_key_alias.is_some()
        || endpoint.sql_keystore_sha256.is_some()
        || !endpoint.sql_keystore_password.is_empty()
    {
        return Err(
            "Choose one Always Encrypted key provider and clear other key credentials".into(),
        );
    }
    if !valid_key(key) {
        return Err(BAD_KEY.into());
    }
    let raw = endpoint.sql_vault_tenant.as_deref().ok_or(BAD_TENANT)?;
    let tenant = Uuid::parse_str(raw).map_err(|_| BAD_TENANT)?;
    if tenant.is_nil() || !tenant.to_string().eq_ignore_ascii_case(raw) {
        return Err(BAD_TENANT.into());
    }
    Ok(Some(Target {
        key: key.clone(),
        tenant,
        identity: endpoint
            .sql_vault_identity
            .as_deref()
            .map(super::managed::Identity::parse)
            .transpose()?,
        enclave: endpoint.sql_enclave_hgs.is_some(),
    }))
}

impl Target {
    pub(super) fn key(&self) -> &str {
        &self.key
    }
    pub(super) fn broker<'a>(&'a self, writer: &'a mut ChildStdin) -> Broker<'a> {
        Broker {
            target: self,
            writer,
            client: azure::Client::new(self),
            cache: HashMap::new(),
            calls: 0,
        }
    }
}

/// Cache keys only for the current statement. Drop this state on cancellation,
/// truncation, failure or DONE. Never share it across connection generations.
pub(super) struct Broker<'a> {
    target: &'a Target,
    writer: &'a mut ChildStdin,
    client: azure::Client<'a>,
    cache: HashMap<[u8; 32], Secret>,
    calls: usize,
}

impl Broker<'_> {
    pub(super) async fn respond(&mut self, input: &mut (impl AsyncRead + Unpin)) -> ResultKey<()> {
        self.calls += 1;
        if self.calls > 4096 {
            return Err(PROTOCOL);
        }
        let op = input.read_u8().await.map_err(|_| PROTOCOL)?;
        let len = input.read_u32().await.map_err(|_| PROTOCOL)? as usize;
        if !(1..=MAX_ENVELOPE).contains(&len) {
            return Err(PROTOCOL);
        }
        let mut bytes = vec![0; len];
        input.read_exact(&mut bytes).await.map_err(|_| PROTOCOL)?;
        let hash: [u8; 32] = Sha256::new()
            .chain_update([op])
            .chain_update(&bytes)
            .finalize()
            .into();
        let full = self.cache.len() >= 32;
        let reply = match self.cache.entry(hash) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(_) if full => {
                return Err(
                    "Always Encrypted supports up to 32 distinct key requests per statement",
                );
            }
            Entry::Vacant(entry) => {
                entry.insert(resolve(self.target, &mut self.client, op, &bytes).await?)
            }
        };
        self.writer
            .write_u32(reply.len() as u32)
            .await
            .map_err(|_| PROTOCOL)?;
        self.writer
            .write_all(reply.as_slice())
            .await
            .map_err(|_| PROTOCOL)?;
        self.writer.flush().await.map_err(|_| PROTOCOL)
    }
}

trait Transport {
    fn post(&mut self, url: String, body: Value) -> impl Future<Output = ResultKey<Secret>> + Send;
}

fn utf16le(value: &str) -> Vec<u8> {
    value.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn rsa_len(size: usize) -> bool {
    matches!(size, 256 | 384 | 512)
}

struct Envelope<'a> {
    message: &'a [u8],
    signature: &'a [u8],
    ciphertext: &'a [u8],
}

fn envelope<'a>(target: &Target, bytes: &'a [u8]) -> ResultKey<Envelope<'a>> {
    // Microsoft AE v1 signs version, little-endian lengths, UTF-16LE
    // key identifier and RSA-OAEP ciphertext together. Require the embedded
    // identity to match the saved version as well as the JDBC metadata.
    if !(5..=MAX_ENVELOPE).contains(&bytes.len()) || bytes[0] != 1 {
        return Err(DENIED);
    }
    let path_size = u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
    let size = u16::from_le_bytes([bytes[3], bytes[4]]) as usize;
    let start = 5 + path_size;
    if !rsa_len(size)
        || bytes.len() != start + 2 * size
        || bytes[5..start] != utf16le(&target.key.to_ascii_lowercase())
    {
        return Err(DENIED);
    }
    let (message, signature) = bytes.split_at(start + size);
    Ok(Envelope {
        message,
        signature,
        ciphertext: &message[start..],
    })
}

async fn resolve(
    target: &Target,
    client: &mut impl Transport,
    op: u8,
    bytes: &[u8],
) -> ResultKey<Secret> {
    let metadata;
    let (message, signature, ciphertext) = match op {
        b'U' => {
            let wrapped = envelope(target, bytes)?;
            (wrapped.message, wrapped.signature, Some(wrapped.ciphertext))
        }
        b'M' if target.enclave && rsa_len(bytes.len()) => {
            metadata = utf16le(&format!(
                "azure_key_vault{}true",
                target.key.to_ascii_lowercase()
            ));
            (metadata.as_slice(), bytes, None)
        }
        _ => return Err(PROTOCOL),
    };
    let verify = json!({"alg":"RS256","digest":B64.encode(Sha256::digest(message)), "value":B64.encode(signature)});
    let response = client
        .post(
            format!("{}/verify?api-version={API_VERSION}", target.key),
            verify,
        )
        .await?;
    #[derive(Deserialize)]
    struct Verification {
        value: bool,
    }
    if !serde_json::from_slice::<Verification>(&response)
        .map_err(|_| DENIED)?
        .value
    {
        return Err(DENIED);
    }
    let Some(ciphertext) = ciphertext else {
        return Ok(Zeroizing::new(vec![1]));
    };
    // Unwrap only after successful signature verification. The cloud API
    // operation and algorithm are constants, never taken from the server.
    let unwrap = json!({"alg":"RSA-OAEP", "value":B64.encode(ciphertext)});
    let response = client
        .post(
            format!("{}/unwrapkey?api-version={API_VERSION}", target.key),
            unwrap,
        )
        .await?;
    #[derive(Deserialize)]
    struct Key<'a> {
        kid: &'a str,
        value: &'a str,
    }
    let key: Key<'_> = serde_json::from_slice(&response).map_err(|_| DENIED)?;
    if !key.kid.eq_ignore_ascii_case(&target.key) || key.value.len() != 43 {
        return Err(DENIED);
    }
    let mut plain = Zeroizing::new(vec![0u8; 32]);
    if B64
        .decode_slice(key.value, plain.as_mut_slice())
        .map_err(|_| DENIED)?
        != 32
    {
        return Err(DENIED);
    }
    Ok(plain)
}
