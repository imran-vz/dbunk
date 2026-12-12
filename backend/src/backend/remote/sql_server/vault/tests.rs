//! Synthetic provider responses. No process, network or credential lookup.
use super::*;
use std::collections::VecDeque;

const KEY: &str = "https://db-test.vault.azure.net/keys/Orders/abcde12345abcde12345abcde12345ff";

fn profile() -> Endpoint {
    let mut endpoint = super::super::tests::azure_endpoint();
    endpoint.sql_azure_redirect = false;
    endpoint.user = "reader".into();
    endpoint.sql_vault_key = Some(KEY.into());
    endpoint.sql_vault_tenant = Some(Uuid::new_v4().to_string());
    endpoint
}

fn target() -> Target {
    validate(&profile()).unwrap().unwrap()
}

fn wrapped() -> Vec<u8> {
    let path = utf16le(&KEY.to_ascii_lowercase());
    let mut blob = vec![1];
    blob.extend_from_slice(&(path.len() as u16).to_le_bytes());
    blob.extend_from_slice(&256u16.to_le_bytes());
    blob.extend(path);
    blob.extend([0xa5; 256]);
    blob.extend([0xbe; 256]);
    blob
}

#[derive(Default)]
struct Fake {
    calls: Vec<(String, Value)>,
    replies: VecDeque<Value>,
}

impl Transport for Fake {
    async fn post(&mut self, url: String, body: Value) -> ResultKey<Secret> {
        self.calls.push((url, body));
        Ok(Zeroizing::new(
            serde_json::to_vec(&self.replies.pop_front().unwrap()).unwrap(),
        ))
    }
}

#[test]
fn only_one_versioned_key_and_an_explicit_attestation_service_are_permitted() {
    let mut valid = profile();
    super::super::validate(&valid).unwrap();
    valid.sql_enclave_hgs = Some("https://hgs.example.test:8443/Attestation".into());
    super::super::validate(&valid).unwrap();
    for url in [
        KEY.replace("https://", "http://"),
        KEY.replace("db-test", "a.b"),
        KEY.replace("db-test", "admin@db-test"),
        KEY.replace(".net/", ".net:443/"),
        KEY.replace(".net/", ".net.invalid/"),
        KEY.replace("Orders", ".."),
        KEY.replace("Orders", "x%2fy"),
        KEY.rsplit_once('/').unwrap().0.to_owned(),
        format!("{KEY}?redirect=https://example.test"),
        format!("{KEY}#fragment"),
    ] {
        assert!(!valid_key(&url));
    }
    for url in [
        "http://hgs.example.test/Attestation",
        "https://hgs.example.test/Attestation?target=other",
        "https://user@hgs.example.test/Attestation",
        "https://hgs.example.test:0/Attestation",
        "https://127.0.0.1/Attestation",
        "https://hgs.example.test/other/../Attestation",
    ] {
        assert!(!valid_hgs(url));
    }
    let edits: [fn(&mut Endpoint); 7] = [
        |p| p.sql_keystore = Some("/tmp/other.jks".into()),
        |p| p.sql_keystore_password = "unused".into(),
        |p| p.sql_key_alias = Some("other".into()),
        |p| p.sql_vault_tenant = Some("common".into()),
        |p| p.sql_vault_key = None,
        |p| p.sql_azure_cli = true,
        |p| p.verify = false,
    ];
    for edit in edits {
        let mut endpoint = profile();
        edit(&mut endpoint);
        assert!(super::super::validate(&endpoint).is_err());
    }
}

#[tokio::test]
async fn verifies_the_signed_envelope_before_unwrapping_only_the_pinned_version() {
    let mut fake = Fake::default();
    let blob = wrapped();
    fake.replies.push_back(json!({"value":true}));
    fake.replies
        .push_back(json!({"kid":KEY,"value":B64.encode([42;32])}));
    let key = resolve(&target(), &mut fake, b'U', &blob).await.unwrap();
    assert_eq!(key.as_slice(), &[42; 32]);
    assert_eq!(
        fake.calls,
        [
            (
                format!("{KEY}/verify?api-version={API_VERSION}"),
                json!({"alg":"RS256", "digest": B64.encode(Sha256::digest(&blob[..blob.len()-256])), "value":B64.encode([0xbe;256])})
            ),
            (
                format!("{KEY}/unwrapkey?api-version={API_VERSION}"),
                json!({"alg":"RSA-OAEP", "value":B64.encode([0xa5;256])})
            ),
        ]
    );
}

#[tokio::test]
async fn a_malformed_envelope_never_requests_a_token_and_invalid_signatures_never_unwrap() {
    let mut fake = Fake::default();
    let blob = wrapped();
    for index in [0, 1, 3, 5, 12] {
        let mut invalid = blob.clone();
        invalid[index] ^= 1;
        assert!(resolve(&target(), &mut fake, b'U', &invalid).await.is_err());
    }
    assert!(resolve(&target(), &mut fake, b'U', &blob[..blob.len() - 1])
        .await
        .is_err());
    assert!(resolve(&target(), &mut fake, b'M', &[1; 256])
        .await
        .is_err());
    assert!(fake.calls.is_empty());
    fake.replies.push_back(json!({"value":false}));
    assert!(resolve(&target(), &mut fake, b'U', &blob).await.is_err());
    assert_eq!(fake.calls.len(), 1);
    for (id, length) in [(KEY.replace("Orders", "Other"), 32), (KEY.to_owned(), 31)] {
        fake.replies.push_back(json!({"value":true}));
        fake.replies
            .push_back(json!({"kid":id, "value":B64.encode(vec![42; length])}));
        assert!(resolve(&target(), &mut fake, b'U', &blob).await.is_err());
    }
}

#[tokio::test]
async fn enclave_authorization_verifies_the_canonical_cmk_identity_only() {
    let mut target = target();
    target.enclave = true;
    let mut fake = Fake::default();
    fake.replies.push_back(json!({"value":true}));
    let accepted = resolve(&target, &mut fake, b'M', &[7; 384]).await.unwrap();
    assert_eq!(accepted.as_slice(), &[1]);
    assert_eq!(fake.calls.len(), 1);
    let text = format!("AZURE_KEY_VAULT{KEY}True").to_ascii_lowercase();
    assert_eq!(
        fake.calls[0].1["digest"],
        B64.encode(Sha256::digest(utf16le(&text)))
    );
}

#[test]
fn vault_identity_is_explicit_and_cannot_outlive_its_pinned_target() {
    use super::super::managed::Identity;
    let mut config = profile();
    assert!(validate(&config).unwrap().unwrap().identity.is_none());
    config.sql_vault_identity = Some("system".into());
    assert!(matches!(
        validate(&config).unwrap().unwrap().identity,
        Some(Identity::System)
    ));
    let id = Uuid::new_v4();
    config.sql_vault_identity = Some(id.to_string());
    assert!(validate(&config).unwrap().unwrap().identity == Some(Identity::User(id)));
    for bad in [
        "",
        "auto",
        "client_id=other",
        "00000000-0000-0000-0000-000000000000",
    ] {
        config.sql_vault_identity = Some(bad.into());
        assert!(validate(&config).is_err());
    }
    config.sql_vault_key = None;
    config.sql_vault_tenant = None;
    config.sql_vault_identity = Some("system".into());
    assert!(validate(&config).is_err());
}
