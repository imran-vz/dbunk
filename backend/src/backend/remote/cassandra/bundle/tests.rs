use super::*;
use crate::postgres::tls::testdata;
use rustls::server::WebPkiClientVerifier;
use std::io::Write;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use zip::write::SimpleFileOptions;

const NODE: &str = "a69545ed-c35a-4e29-a89e-773ca5c37984";
const OTHER: &str = "f6adc6d1-bd98-4425-a44c-777e90ebf1e5";

fn fixture(config: &[u8], root: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, file) in [
        ("ca.crt", root),
        ("cert", "client.pem"),
        ("key", "client-key.pem"),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(&std::fs::read(testdata(file)).unwrap())
            .unwrap();
    }
    zip.start_file("config.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(config).unwrap();
    zip.finish().unwrap().into_inner()
}

fn pin(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn changed_archives_and_unsafe_metadata_locations_fail_without_echoing_data() {
    let valid = fixture(br#"{"host":"db.example","port":"30443"}"#, "db-example.pem");
    let digest = pin(&valid);
    let bundle = Bundle::open(&valid, &digest, rustls::DEFAULT_VERSIONS).unwrap();
    assert_eq!(
        bundle.metadata_url.as_str(),
        "https://db.example:30443/metadata"
    );
    assert!(
        Bundle::open(b"not the original", &digest, rustls::DEFAULT_VERSIONS)
            .err()
            .unwrap()
            .contains("changed")
    );
    for invalid in [
        fixture(
            br#"{"host":"db.example@SECRET","port":443}"#,
            "db-example.pem",
        ),
        fixture(br#"{"host":"db.example","port":0}"#, "db-example.pem"),
        fixture(&vec![b'a'; MAX_JSON + 1], "db-example.pem"),
    ] {
        let error = Bundle::open(&invalid, &pin(&invalid), rustls::DEFAULT_VERSIONS)
            .err()
            .unwrap();
        assert!(!error.contains("SECRET"));
    }
}

#[test]
fn only_ingress_is_dialed_even_after_topology_changes() {
    let metadata: Metadata = serde_json::from_str(&format!(r#"{{
        "contact_info":{{"local_dc":"dc1","sni_proxy_address":"[::1]:9042","contact_points":["{NODE}","{OTHER}"]}}
    }}"#)).unwrap();
    let contact = metadata.contact_info;
    assert_eq!(contact.proxy().unwrap(), ("::1", 9042));
    let proxy: SocketAddr = "[::1]:9042".parse().unwrap();
    let private: SocketAddr = "192.0.2.9:9191".parse().unwrap();
    let routes = Proxy::new(vec![proxy], &contact.contact_points).unwrap();
    for expected in [NODE, OTHER, NODE] {
        let (address, name) = routes.route(proxy, None).unwrap();
        assert_eq!(address, proxy);
        assert_eq!(name.to_str(), expected);
    }
    let new_peer = Uuid::new_v4();
    let (address, name) = routes.route(private, Some(new_peer)).unwrap();
    assert_eq!(address, proxy);
    assert_eq!(name.to_str(), new_peer.to_string());
    assert!(routes.route(private, None).is_err());
    assert!(routes.route(private, Some(Uuid::nil())).is_err());
    for invalid in [vec![], vec!["other.example".into()], vec![NODE.into(); 2]] {
        assert!(Proxy::new(vec![proxy], &invalid).is_err());
    }
}

async fn handshake(host: &str, root: &str) -> Option<String> {
    let bytes = fixture(
        format!(r#"{{"host":"{host}","port":30443}}"#).as_bytes(),
        root,
    );
    let versions = tls_versions(None, Some(crate::TlsVersion::V12)).unwrap();
    let bundle = Bundle::open(&bytes, &pin(&bytes), versions).unwrap();
    let target = "192.0.2.9:9042".parse().unwrap();
    let proxy = Proxy::new(vec![target], &[NODE.into()]).unwrap();
    let TlsContext::Rustls023Routed(config, route) = bundle.cql(proxy).unwrap() else {
        panic!("missing CQL TLS route");
    };
    let (_, name) = route(target, None).unwrap();
    let connector = TlsConnector::from(config);

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut ca = RootCertStore::empty();
    ca.add(CertificateDer::from_pem_file(testdata("ca.pem")).unwrap())
        .unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(ca), provider.clone())
        .build()
        .unwrap();
    let server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from_pem_file(testdata("db-example.pem")).unwrap()],
            PrivateKeyDer::from_pem_file(testdata("client-key.pem")).unwrap(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let (client, server) = tokio::io::duplex(65536);
    let (connected, accepted) =
        tokio::join!(connector.connect(name, client), acceptor.accept(server));
    assert_eq!(
        connected.ok()?.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_2)
    );
    accepted.ok()?.get_ref().1.server_name().map(str::to_owned)
}

#[tokio::test]
async fn cql_sends_node_id_but_authenticates_the_bundle_host_with_mutual_tls() {
    assert_eq!(
        handshake("db.example", "db-example.pem").await.as_deref(),
        Some(NODE)
    );
    assert!(handshake("wrong.example", "db-example.pem").await.is_none());
    assert!(handshake("db.example", "ca.pem").await.is_none());
}
