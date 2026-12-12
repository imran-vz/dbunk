use crate::{
    client::{config::Config, TrustConfig},
    Error,
};
use futures_util::io::{AsyncRead, AsyncWrite};
use std::{
    fs, io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio_rustls::{
    rustls::{
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::{ring, verify_tls12_signature, verify_tls13_signature},
        pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime},
        ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
    },
    TlsConnector,
};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

const TDS8: &[u8] = b"tds/8.0";

impl From<RustlsError> for Error {
    fn from(e: RustlsError) -> Self {
        Error::Tls(e.to_string())
    }
}

pub(crate) struct TlsStream<S: AsyncRead + AsyncWrite + Unpin + Send>(
    Compat<tokio_rustls::client::TlsStream<Compat<S>>>,
);

/// Explicit trust-server-certificate is limited to TDS 7.x. Even here
/// the peer must prove it holds the key used for the TLS handshake.
#[derive(Debug)]
struct NoCertVerifier;

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        let algorithms = ring::default_provider().signature_verification_algorithms;
        verify_tls12_signature(message, cert, signature, &algorithms).or_else(|error| {
            // SQL Server can generate a legacy v1 certificate. Only the
            // explicit trust-server-certificate route accepts it. Check the
            // signature using its SPKI and the same rustls algorithm mapping.
            use x509_cert::{
                certificate::Version,
                der::{Decode, Encode},
            };
            let Ok(x509) = x509_cert::Certificate::from_der(cert.as_ref()) else {
                return Err(error);
            };
            if x509.tbs_certificate.version != Version::V1 {
                return Err(error);
            }
            let Ok(spki) = x509.tbs_certificate.subject_public_key_info.to_der() else {
                return Err(error);
            };
            let der = tokio_rustls::rustls::pki_types::SubjectPublicKeyInfoDer::from(spki);
            let Ok(key) = webpki::RawPublicKeyEntity::try_from(&der) else {
                return Err(error);
            };
            let valid = algorithms.mapping.iter().any(|(scheme, candidates)| {
                *scheme == signature.scheme
                    && candidates.iter().any(|candidate| {
                        key.verify_signature(*candidate, message, signature.signature())
                            .is_ok()
                    })
            });
            if valid {
                Ok(HandshakeSignatureValid::assertion())
            } else {
                Err(error)
            }
        })
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            signature,
            &ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn roots(trust: &TrustConfig) -> crate::Result<Arc<RootCertStore>> {
    let mut store = RootCertStore::empty();
    match trust {
        TrustConfig::Roots(roots) => return Ok(Arc::clone(roots)),
        TrustConfig::Default => {
            let native = rustls_native_certs::load_native_certs()
                .map_err(|_| Error::Tls("Could not load system certificates".into()))?;
            store.add_parsable_certificates(native);
        }
        TrustConfig::CaCertificateLocation(path) => {
            let data = fs::read(path)?;
            if data.first() == Some(&0x30) {
                store.add(CertificateDer::from(data))?;
            } else {
                for cert in CertificateDer::pem_slice_iter(&data) {
                    store.add(cert.map_err(|_| Error::Tls("Invalid PEM certificate".into()))?)?;
                }
            }
        }
        TrustConfig::TrustAll => return Err(Error::Tls("Unverified TLS is not permitted".into())),
    }
    Ok(Arc::new(store))
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TlsStream<S> {
    pub(super) async fn new(config: &Config, stream: S) -> crate::Result<Self> {
        let builder = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_protocol_versions(config.tls_versions)?;
        let mut client_config = match &config.trust {
            TrustConfig::TrustAll if !config.strict => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoCertVerifier))
                .with_no_client_auth(),
            trust => {
                let roots = roots(trust)?;
                if roots.is_empty() {
                    return Err(Error::Tls("No trusted root certificates".into()));
                }
                builder.with_root_certificates(roots).with_no_client_auth()
            }
        };
        if config.strict {
            client_config.alpn_protocols.push(TDS8.to_vec());
        }
        let name = ServerName::try_from(config.get_host().to_owned())
            .map_err(|_| Error::Tls("Invalid SQL Server TLS name".into()))?;
        let connector = TlsConnector::from(Arc::new(client_config));
        let tls_stream = connector
            .connect(name, stream.compat())
            .await
            .map_err(|e| Error::Tls(e.to_string()))?;
        // Some SQL Server versions do not echo ALPN. MS-TDS 1.7
        // specifies TDS 8.0 for TLS-first without ALPN. In either case
        // require a TDS 8.0 LOGINACK before accepting the session.
        if config.strict
            && tls_stream
                .get_ref()
                .1
                .alpn_protocol()
                .is_some_and(|p| p != TDS8)
        {
            return Err(Error::Tls("Unexpected TDS protocol negotiated".into()));
        }
        Ok(TlsStream(tls_stream.compat()))
    }

    pub(crate) fn get_mut(&mut self) -> &mut S {
        self.0.get_mut().get_mut().0.get_mut()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> AsyncRead for TlsStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let inner = Pin::get_mut(self);
        Pin::new(&mut inner.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> AsyncWrite for TlsStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let inner = Pin::get_mut(self);
        Pin::new(&mut inner.0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let inner = Pin::get_mut(self);
        Pin::new(&mut inner.0).poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let inner = Pin::get_mut(self);
        Pin::new(&mut inner.0).poll_close(cx)
    }
}
