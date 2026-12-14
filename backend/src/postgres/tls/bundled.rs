//! Root certificates of hosted providers that sign with their own authority.
//!
//! A bundled root is trusted only while verifying a server name under that
//! provider's own domain, and only when the connection names no root
//! certificate of its own. It joins the platform roots; it never replaces
//! them. Sources and the refresh procedure are in `roots/README.md`.
use super::*;
use std::sync::Mutex;

pub(crate) struct Bundled {
    pem: &'static str,
    material: OnceLock<Material>,
    /// Path-only consumers read the same PEM from a private temporary file.
    file: Mutex<Option<tempfile::NamedTempFile>>,
}

struct Material {
    certificates: Vec<CertificateDer<'static>>,
    /// Platform roots plus this provider's roots.
    store: Arc<RootCertStore>,
}

static SUPABASE: Bundled = Bundled::new(include_str!("roots/supabase-root-2021.pem"));
static AWS_RDS: Bundled = Bundled::new(include_str!("roots/aws-rds-global-bundle.pem"));

/// AWS partitions whose RDS certificates the commercial bundle does not sign.
const OTHER_AWS_PARTITIONS: &[&str] = &["us-gov-", "us-iso", "eusc-", "cn-"];

/// The bundled roots for a server name, matched on DNS label boundaries.
pub(crate) fn for_name(server_name: &str) -> Option<&'static Bundled> {
    let name = server_name
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if name.ends_with(".supabase.co") || name.ends_with(".supabase.com") {
        return Some(&SUPABASE);
    }
    let region = name
        .strip_suffix(".rds.amazonaws.com")?
        .rsplit('.')
        .next()?;
    (!region.is_empty()
        && !OTHER_AWS_PARTITIONS
            .iter()
            .any(|prefix| region.starts_with(prefix)))
    .then_some(&AWS_RDS)
}

impl Bundled {
    const fn new(pem: &'static str) -> Self {
        Self {
            pem,
            material: OnceLock::new(),
            file: Mutex::new(None),
        }
    }

    fn material(&self) -> &Material {
        self.material.get_or_init(|| {
            let mut store = RootCertStore::clone(&native_roots().store);
            let mut certificates = Vec::new();
            for certificate in CertificateDer::pem_slice_iter(self.pem.as_bytes()) {
                match certificate {
                    Ok(certificate) => match store.add(certificate.clone()) {
                        Ok(()) => certificates.push(certificate),
                        Err(error) => log::warn!("skipping a bundled root certificate: {error}"),
                    },
                    Err(error) => log::warn!("skipping a bundled root certificate: {error}"),
                }
            }
            Material {
                certificates,
                store: Arc::new(store),
            }
        })
    }

    pub(crate) fn pem(&self) -> &'static str {
        self.pem
    }

    pub(crate) fn certificates(&self) -> &[CertificateDer<'static>] {
        &self.material().certificates
    }

    pub(crate) fn store(&self) -> Arc<RootCertStore> {
        Arc::clone(&self.material().store)
    }

    /// The PEM as a file, for drivers that accept only a path. The file is
    /// written again if it was removed or no longer matches.
    pub(crate) fn path(&self) -> Result<PathBuf, TlsMaterialError> {
        use std::io::Write as _;

        let failed = |error: std::io::Error| TlsMaterialError::Unreadable {
            path: "temporary provider root certificates".into(),
            detail: error.to_string(),
        };
        let mut file = self.file.lock().unwrap_or_else(|lock| lock.into_inner());
        if let Some(current) = file.as_ref() {
            if std::fs::read(current.path()).is_ok_and(|bytes| bytes == self.pem.as_bytes()) {
                return Ok(current.path().to_path_buf());
            }
        }
        let mut written = tempfile::NamedTempFile::new().map_err(failed)?;
        written.write_all(self.pem.as_bytes()).map_err(failed)?;
        written.flush().map_err(failed)?;
        let path = written.path().to_path_buf();
        *file = Some(written);
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn only(bundled: &Bundled) -> Arc<RootCertStore> {
        let mut store = RootCertStore::empty();
        for certificate in bundled.certificates() {
            store.add(certificate.clone()).unwrap();
        }
        Arc::new(store)
    }

    #[test]
    fn names_match_only_inside_the_providers_own_domain() {
        for name in [
            "aws-0-us-east-1.pooler.supabase.com",
            "db.abcdefghijklmnopqrst.supabase.co",
            "DB.Abcdefghijklmnopqrst.Supabase.CO.",
        ] {
            assert!(std::ptr::eq(for_name(name).unwrap(), &SUPABASE), "{name}");
        }
        for name in [
            "mydb.c9akciq32.us-east-1.rds.amazonaws.com",
            "app.cluster-ro-c9akciq32.eu-west-1.rds.amazonaws.com",
            "app.proxy-c9akciq32.ap-south-1.rds.amazonaws.com",
        ] {
            assert!(std::ptr::eq(for_name(name).unwrap(), &AWS_RDS), "{name}");
        }
        for name in [
            "supabase.co",
            "evilsupabase.co",
            "db.supabase.co.attacker.example",
            "rds.amazonaws.com",
            "mydb.c9akciq32.us-gov-west-1.rds.amazonaws.com",
            "mydb.c9akciq32.eusc-de-east-1.rds.amazonaws.com",
            "mydb.c9akciq32.rds.cn-north-1.amazonaws.com.cn",
            "mydb.c9akciq32.us-east-1.rds.amazonaws.com.attacker.example",
            "cache.c9akciq32.use1.cache.amazonaws.com",
            "127.0.0.1",
            "",
        ] {
            assert!(for_name(name).is_none(), "{name}");
        }
    }

    #[test]
    fn every_bundled_certificate_is_accepted_and_the_supabase_root_is_pinned() {
        for bundled in [&SUPABASE, &AWS_RDS] {
            assert_eq!(
                bundled.certificates().len(),
                bundled.pem().matches("-----BEGIN CERTIFICATE-----").count()
            );
        }
        assert_eq!(SUPABASE.certificates().len(), 1);
        let digest = Sha256::digest(SUPABASE.certificates()[0].as_ref());
        assert_eq!(
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "807025ad50d4ed219d2c9c7d299c004f824eb00cf7f65afef607d07b72e6cafa"
        );
    }

    /// A chain captured from a public Supabase pooler on 2026-12-15, checked
    /// at that instant so the test does not depend on the clock.
    #[test]
    fn a_captured_supabase_pooler_chain_verifies_only_against_its_own_root() {
        let chain: Vec<_> = CertificateDer::pem_slice_iter(
            &std::fs::read(testdata("supabase-pooler-chain.pem")).unwrap(),
        )
        .collect::<Result<_, _>>()
        .unwrap();
        let (leaf, intermediates) = chain.split_first().unwrap();
        let now = UnixTime::since_unix_epoch(std::time::Duration::from_secs(1_797_279_255));
        let verify = |roots: Arc<RootCertStore>, name: &'static str| {
            WebPkiServerVerifier::builder_with_provider(roots, ring_provider())
                .build()
                .unwrap()
                .verify_server_cert(
                    leaf,
                    intermediates,
                    &ServerName::try_from(name).unwrap(),
                    &[],
                    now,
                )
        };
        let name = "aws-0-us-east-1.pooler.supabase.com";
        assert!(verify(only(&SUPABASE), name).is_ok());
        assert!(verify(only(&SUPABASE), "db.example.com").is_err());
        assert!(verify(only(&AWS_RDS), name).is_err());
    }

    #[test]
    fn bundled_roots_apply_only_to_verifying_modes_without_a_configured_root() {
        let name = "aws-0-us-east-1.pooler.supabase.com";
        let mut tls = ResolvedTls::with_mode(name, PgTlsMode::VerifyFull);
        assert!(tls.bundled().is_some());
        assert!(client_config(&tls).unwrap().is_some());
        assert!(native::client_config(&tls).unwrap().is_some());

        let path = SUPABASE.path().unwrap();
        assert_eq!(
            dsn_query(&tls, name, str::to_owned).unwrap(),
            format!("sslmode=verify-full&sslrootcert={}", path.display())
        );
        std::fs::remove_file(&path).unwrap();
        let again = SUPABASE.path().unwrap();
        assert_eq!(std::fs::read(again).unwrap(), SUPABASE.pem().as_bytes());

        tls.root_cert_path = Some(testdata("ca.pem"));
        assert!(tls.bundled().is_none());
        tls.root_cert_path = None;
        tls.mode = PgTlsMode::Require;
        assert!(tls.bundled().is_none());
        assert_eq!(
            dsn_query(&tls, name, str::to_owned).unwrap(),
            "sslmode=require"
        );
        assert!(ResolvedTls::with_mode("db.internal", PgTlsMode::VerifyFull)
            .bundled()
            .is_none());
    }

    #[test]
    fn libpq_receives_the_provider_roots_beside_the_platform_roots() {
        let tls = ResolvedTls::with_mode(
            "mydb.c9akciq32.us-east-1.rds.amazonaws.com",
            PgTlsMode::VerifyFull,
        );
        let bundle = libpq_root_bundle(&tls).unwrap();
        let written = std::fs::read_to_string(bundle.path()).unwrap();
        assert!(written.ends_with(AWS_RDS.pem()));
        assert!(written.starts_with(&native_roots().pem));
    }
}
