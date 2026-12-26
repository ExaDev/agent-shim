//! `rustls` server/client configuration builders using the explicit `ring`
//! crypto provider (no global process state mutation).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};

use crate::error::NetError;
use crate::x509::LeafCert;

/// Shared `ring`-backed `CryptoProvider` for all TLS listeners and clients.
#[must_use]
#[allow(deprecated)] // `aws-lc-rs` is banned by `deny.toml`; `ring` is the mandated provider.
pub fn ring_crypto_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

/// Parses every `CERTIFICATE` block from a PEM string into owned DER certificates.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if the PEM is malformed or contains no certificates.
pub fn parse_cert_chain_pem(pem: &str) -> Result<Vec<CertificateDer<'static>>, NetError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| NetError::Tls(format!("invalid certificate PEM: {err}")))?;
    if certs.is_empty() {
        return Err(NetError::Tls(
            "certificate PEM contains no certificates".to_owned(),
        ));
    }
    Ok(certs)
}

/// Parses the first private key (`PRIVATE KEY`, `RSA PRIVATE KEY`, or `EC PRIVATE KEY`) from PEM.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if no supported private key is present.
pub fn parse_private_key_pem(pem: &str) -> Result<PrivateKeyDer<'static>, NetError> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes())
        .map_err(|err| NetError::Tls(format!("invalid private key PEM: {err}")))
}

fn certified_key_from_leaf(leaf: &LeafCert) -> Result<Arc<CertifiedKey>, NetError> {
    let certs = parse_cert_chain_pem(&leaf.cert_pem)?;
    let key = parse_private_key_pem(&leaf.key_pem)?;
    let provider = ring_crypto_provider();
    let ck = CertifiedKey::from_der(certs, key, &provider)
        .map_err(|err| NetError::Tls(format!("leaf key/cert mismatch: {err}")))?;
    Ok(Arc::new(ck))
}

/// Builds a `rustls::ServerConfig` for a single leaf certificate and optional ALPN protocols.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if the leaf fails parsing or TLS setup fails.
pub fn server_config_for_leaf(
    leaf: &LeafCert,
    alpn_protocols: &[Vec<u8>],
) -> Result<Arc<ServerConfig>, NetError> {
    let certs = parse_cert_chain_pem(&leaf.cert_pem)?;
    let key = parse_private_key_pem(&leaf.key_pem)?;
    let provider = ring_crypto_provider();
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| NetError::Tls(format!("TLS protocol version setup failed: {err}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| NetError::Tls(format!("leaf certificate setup failed: {err}")))?;
    cfg.alpn_protocols = alpn_protocols.to_vec();
    Ok(Arc::new(cfg))
}

#[derive(Debug)]
struct SniCertResolver {
    by_host: BTreeMap<String, Arc<CertifiedKey>>,
    /// Served to a client that named no host at all; `None` refuses it.
    unnamed: Option<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for SniCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let Some(name) = client_hello.server_name() else {
            return self.unnamed.clone();
        };
        let lowered = name.trim_end_matches('.').to_ascii_lowercase();
        self.by_host.get(&lowered).cloned()
    }
}

/// Builds a fail-closed SNI `rustls::ServerConfig`: unserved hosts and clients without
/// SNI receive no certificate and fail during handshake. No ALPN is advertised.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if any leaf fails parsing or TLS setup fails.
pub fn sni_server_config(
    leaves_by_host: BTreeMap<String, LeafCert>,
) -> Result<Arc<ServerConfig>, NetError> {
    resolver_config(leaves_by_host, None)
}

/// Like [`sni_tls_acceptor`], but a client that sends no SNI is served the leaf of `default_host`. A client naming a host outside `leaves_by_host` is still refused.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if any leaf fails parsing, TLS setup fails, or `default_host` has no leaf.
pub fn sni_tls_acceptor_with_default(
    leaves_by_host: BTreeMap<String, LeafCert>,
    default_host: &str,
) -> Result<tokio_rustls::TlsAcceptor, NetError> {
    let leaf = leaves_by_host
        .get(default_host)
        .ok_or_else(|| NetError::Tls(format!("no leaf for the default host {default_host}")))?;
    let unnamed = certified_key_from_leaf(leaf)?;
    Ok(tokio_rustls::TlsAcceptor::from(resolver_config(
        leaves_by_host,
        Some(unnamed),
    )?))
}

fn resolver_config(
    leaves_by_host: BTreeMap<String, LeafCert>,
    unnamed: Option<Arc<CertifiedKey>>,
) -> Result<Arc<ServerConfig>, NetError> {
    let mut by_host = BTreeMap::new();
    for (host, leaf) in leaves_by_host {
        let key = host.trim_end_matches('.').to_ascii_lowercase();
        by_host.insert(key, certified_key_from_leaf(&leaf)?);
    }
    let resolver = Arc::new(SniCertResolver { by_host, unnamed });
    let cfg = ServerConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| NetError::Tls(format!("TLS protocol version setup failed: {err}")))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    Ok(Arc::new(cfg))
}

/// Client TLS configuration options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlsClientOptions {
    /// Additional CA PEM bundles trusted on top of (or instead of) system WebPKI roots.
    pub extra_ca_pems: Vec<String>,
    /// When `true`, trust ONLY `extra_ca_pems` and omit default `webpki_roots` (for local frontdoor verification).
    pub ca_only: bool,
    /// ALPN protocols offered in ClientHello.
    pub alpn_protocols: Vec<Vec<u8>>,
    /// When `true`, disables server certificate chain/hostname verification (parity with `rejectUnauthorized: false` test hooks).
    pub danger_accept_invalid_certs: bool,
}

#[derive(Debug)]
struct NoVerifyServerCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoVerifyServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a `rustls::ClientConfig` backed by `ring`.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if any provided CA PEM fails parsing or TLS setup fails.
pub fn client_config(opts: &TlsClientOptions) -> Result<Arc<ClientConfig>, NetError> {
    let provider = ring_crypto_provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|err| NetError::Tls(format!("TLS protocol version setup failed: {err}")))?;

    let mut cfg = if opts.danger_accept_invalid_certs {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifyServerCertVerifier { provider }))
            .with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        if !opts.ca_only {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        for ca_pem in &opts.extra_ca_pems {
            for cert in parse_cert_chain_pem(ca_pem)? {
                roots
                    .add(cert)
                    .map_err(|err| NetError::Tls(format!("failed to add CA root cert: {err}")))?;
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    cfg.alpn_protocols = opts.alpn_protocols.clone();
    Ok(Arc::new(cfg))
}

/// Builds a `tokio_rustls::TlsAcceptor` for a single leaf certificate and optional ALPN list.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if the leaf fails parsing or TLS setup fails.
pub fn tls_acceptor_for_leaf(
    leaf: &LeafCert,
    alpn_protocols: &[Vec<u8>],
) -> Result<tokio_rustls::TlsAcceptor, NetError> {
    Ok(tokio_rustls::TlsAcceptor::from(server_config_for_leaf(
        leaf,
        alpn_protocols,
    )?))
}

/// Builds a fail-closed SNI `tokio_rustls::TlsAcceptor` from pre-minted leaf certificates.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if any leaf fails parsing or TLS setup fails.
pub fn sni_tls_acceptor(
    leaves_by_host: BTreeMap<String, LeafCert>,
) -> Result<tokio_rustls::TlsAcceptor, NetError> {
    Ok(tokio_rustls::TlsAcceptor::from(sni_server_config(
        leaves_by_host,
    )?))
}

/// Builds a `tokio_rustls::TlsConnector` from [`TlsClientOptions`].
///
/// # Errors
///
/// Returns [`NetError::Tls`] if CA parsing or TLS setup fails.
pub fn tls_connector(opts: &TlsClientOptions) -> Result<tokio_rustls::TlsConnector, NetError> {
    Ok(tokio_rustls::TlsConnector::from(client_config(opts)?))
}

/// Performs a client-side TLS handshake over an already-connected `stream` (e.g. after HTTP
/// `CONNECT`) using `server_name` for SNI and certificate verification.
///
/// # Errors
///
/// Returns [`NetError::Tls`] if `server_name`, CA parsing, or the TLS handshake fails.
pub async fn handshake_tls_client<S>(
    stream: S,
    server_name: &str,
    opts: &TlsClientOptions,
) -> Result<crate::http_client::BoxedStream, NetError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let connector = tls_connector(opts)?;
    let sni = ServerName::try_from(server_name.to_owned())
        .map_err(|err| NetError::Tls(format!("invalid TLS server name: {err}")))?;
    let tls = connector
        .connect(sni, stream)
        .await
        .map_err(|err| NetError::Tls(format!("TLS handshake failed: {err}")))?;
    Ok(Box::pin(tls))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x509::{CaMaterial, ca_parses, generate_ca, mint_leaf};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    // Synthetic test-only legacy RSA-2048 CA matching `src/frontdoor/x509.ts` format.
    const LEGACY_RSA_CA_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIDCDCCAfCgAwIBAgIEQQECAzANBgkqhkiG9w0BAQsFADAjMSEwHwYDVQQDDBhh
Z2VudC1zaGltIGZyb250IGRvb3IgQ0EwIBcNMjAwMTAxMDAwMDAwWhgPMjA5OTAx
MDEwMDAwMDBaMCMxITAfBgNVBAMMGGFnZW50LXNoaW0gZnJvbnQgZG9vciBDQTCC
ASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBALczx4kx2GVR8c86ntU66IRd
hAuTNZO8JJEJlqf+6sPoL23Jyv2qcc/rIeYZqRLyce1HHT6LmQb2lxQvqApr0UUu
3OJRqX03XNLkHdJ3JajqRE21ZoZg/sZe0mW8faq9hj/AJ4LqnOCoG2l17o79XAKi
Dl5HRIw9EnfCyLJXLSUkNXeaHzGaKPaU08SB64HvJX+7PymC/wr8n4jpdFMKLdYt
LNJ9uJ+NUwiiuXM3pUJVFYJqiRKLbn6uSmk8usQ1gMhNs4zu1F+xqP2KCbWcoU7e
cnSPjP9NPneWilCqn/Zd3PWqrKSm2RLaRLabeQ2c9nkr7V1BwtfWf4mSjVsU5pUC
AwEAAaNCMEAwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwHQYDVR0O
BBYEFB4dA0tT24fnHoOv/Sp6KGa3CNMcMA0GCSqGSIb3DQEBCwUAA4IBAQBQi5Ay
J8UJXJEp4ng0sj/xTNp/DFObPcYIIuOicP/H9S8j82GzeWQEhNgUy6BKnFO5c/F8
DI8WYH3r3rlt8VX/eyfLiLqknfqvQPnhQUCETpgtMTsu34iNnoT3wAaskYqTX8+b
Oi8fhJ9d+xYEK3FK+Z0EFHstUsh6z7KMSLGX0wAaKG9DaRNjG9ONYpl3UcWNNJhT
pEV8epOG2L516zLfJVIjhnB1I6ENLcOdTDdnYFoLek6Mvv65IBV69kDgIElXGA78
BLKgTiNSrxfv84+ICSX12QVPlRluNwvS6Nox1rgvOfurmgnA10c3xv9WdCAkrCmi
Yscv1bSyjoOJ0Lv5
-----END CERTIFICATE-----
";

    const LEGACY_RSA_CA_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQC3M8eJMdhlUfHP
Op7VOuiEXYQLkzWTvCSRCZan/urD6C9tycr9qnHP6yHmGakS8nHtRx0+i5kG9pcU
L6gKa9FFLtziUal9N1zS5B3SdyWo6kRNtWaGYP7GXtJlvH2qvYY/wCeC6pzgqBtp
de6O/VwCog5eR0SMPRJ3wsiyVy0lJDV3mh8xmij2lNPEgeuB7yV/uz8pgv8K/J+I
6XRTCi3WLSzSfbifjVMIorlzN6VCVRWCaokSi25+rkppPLrENYDITbOM7tRfsaj9
igm1nKFO3nJ0j4z/TT53lopQqp/2Xdz1qqykptkS2kS2m3kNnPZ5K+1dQcLX1n+J
ko1bFOaVAgMBAAECggEAT6O9PolCGk2EkkLX8DbTBFOIxuVgGZBkzv39lZst4CsL
jyz1Rs90+V8sVdRa2Oc3GmBbOKjDxbClnXtYD+utxebo06OPS+Uov261/huYbfUk
6ykL4CfDKWXoDZzifjo0ZXs5UeJ+fvTlMbO4GEXQXT6og1h01ofoAtLUnx5hfC6k
hnoJEqTUO9tk7/T8/6qyLNHJSFJBvTqkhecAHeQsRYWB/R8yKyzf5TdnOmOS1Oi+
R9Ogflz29BNzLVdMrj09vEMUl/4OXGYYN1Tt6my005decJUxDcSbwfjjbmZ46dcS
60YAOjpohoLqP94D5JnNN5/KOnUTjWeTBOsb+nUxQwKBgQDfJfHdq5fPqVpkxkma
iMbOvhOPr8jB/azJ9Jjl9e3F/qTDpHRfmj5+v6Cbrc/VCMDrwjajkaYmccQ1xBG7
S4DpfUnuYicevsaBGe98k1FuTWqNpq9RXdICFSeUzv9oWJ/ZnwXMRPKMJlFiGEKo
6XJ0jwjjOfhwKFVMTGxLKzVHLwKBgQDSLFfjBeZlLLiZnk1Vm8jjlfP93cnD7bEn
AgonB0NJG936TH36+hNIz9GsrZl5yVdkAUBjaYKzQ4WRbYvYqWCmksNjcjzyttgg
nsjwJ2fSNnr/KhUJXDsqyQAKIXj5mkPN5aBUZDo3s0cm6Y4vqK+20IFBtmvOR8x/
P+FFcHK9ewKBgQCiGtWWnAX/tF5XYPitS3lpTQm20xM7YcY5O/gq7joaIH+fJIPp
w4ps11acYWrerqo/WmoI71DNEs5f5Jyg/BudAwhHJYSXwC1CMg4Y6Ig6YgDrAFDS
Ah8Cpk2Hu8wtCFyvYed7Wgb9KwTqBwe930DnTdU+BKnnCFXWxJnTDYN5vwKBgQCp
FSuPZIu6EYRhcc1ddfrjvRuRvQA5M9w1OZrZUyp6goTOfQNNCirBhQ92ECNMqwI3
Xhpi39taRJQML0k2gO1UlPXD53/I8/hkJdoZ+lm38ER7S2upIB4piZMSk2MzyzuJ
RZb6zbdYYE55q6PMC7VxKcUTDKMmTPTj2oxsxM5KSQKBgQDantXuY4lUNmPYpGYr
LnXiec+n/VSbMSoReZ099ynEKsoz9prL53916sXoBntCdEGppSxO8ar1MiGHhCKM
HNilz6dx0l/im/013R8MbPElCUaCzKbQF6VEOrLgvn9dTzx5tfQzSg3civkF9Myd
kSnksCVJQFm5tUji/iM4qh3crg==
-----END PRIVATE KEY-----
";

    async fn handshake_roundtrip(
        server_cfg: Arc<ServerConfig>,
        client_cfg: Arc<ClientConfig>,
        server_name: &str,
    ) -> Result<(), String> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let acceptor = TlsAcceptor::from(server_cfg);
        let connector = TlsConnector::from(client_cfg);
        let sni = ServerName::try_from(server_name.to_owned()).map_err(|e| e.to_string())?;

        let srv = tokio::spawn(async move {
            let mut stream = acceptor
                .accept(server_io)
                .await
                .map_err(|e| e.to_string())?;
            let mut buf = [0u8; 4];
            stream
                .read_exact(&mut buf)
                .await
                .map_err(|e| e.to_string())?;
            stream.write_all(b"pong").await.map_err(|e| e.to_string())?;
            stream.shutdown().await.map_err(|e| e.to_string())?;
            Ok::<_, String>(buf)
        });

        let mut client_stream = connector
            .connect(sni, client_io)
            .await
            .map_err(|e| e.to_string())?;
        client_stream
            .write_all(b"ping")
            .await
            .map_err(|e| e.to_string())?;
        client_stream.flush().await.map_err(|e| e.to_string())?;
        let mut resp = [0u8; 4];
        client_stream
            .read_exact(&mut resp)
            .await
            .map_err(|e| e.to_string())?;
        let sent = srv.await.map_err(|e| e.to_string())??;
        assert_eq!(&sent, b"ping");
        assert_eq!(&resp, b"pong");
        Ok(())
    }

    #[tokio::test]
    async fn ecdsa_ca_and_leaf_handshake_succeeds_and_rejects_foreign_ca() {
        let now = crate::x509::now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let other_ca = generate_ca(now).unwrap();
        let leaf = mint_leaf(&ca, &["api.anthropic.com", "127.0.0.1", "::1"], now).unwrap();

        let srv = server_config_for_leaf(&leaf, &[]).unwrap();
        let cli_ok = client_config(&TlsClientOptions {
            extra_ca_pems: vec![ca.cert_pem],
            ca_only: true,
            ..Default::default()
        })
        .unwrap();
        handshake_roundtrip(srv.clone(), cli_ok.clone(), "api.anthropic.com")
            .await
            .unwrap();
        handshake_roundtrip(srv.clone(), cli_ok.clone(), "127.0.0.1")
            .await
            .unwrap();
        handshake_roundtrip(srv.clone(), cli_ok, "::1")
            .await
            .unwrap();

        let cli_wrong = client_config(&TlsClientOptions {
            extra_ca_pems: vec![other_ca.cert_pem],
            ca_only: true,
            ..Default::default()
        })
        .unwrap();
        assert!(
            handshake_roundtrip(srv, cli_wrong, "api.anthropic.com")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn legacy_rsa_2048_ca_mints_leaf_that_completes_real_tls_handshake() {
        let ca = CaMaterial {
            cert_pem: LEGACY_RSA_CA_CERT_PEM.to_owned(),
            key_pem: LEGACY_RSA_CA_KEY_PEM.to_owned(),
        };
        let now = crate::x509::now_unix_secs();
        let leaf = mint_leaf(&ca, &["127.0.0.1", "localhost"], now)
            .expect("legacy RSA-2048 CA must parse and mint leaf");
        assert!(ca_parses(&ca));
        let srv = server_config_for_leaf(&leaf, &[]).unwrap();
        let cli = client_config(&TlsClientOptions {
            extra_ca_pems: vec![ca.cert_pem],
            ca_only: true,
            ..Default::default()
        })
        .unwrap();
        handshake_roundtrip(srv.clone(), cli.clone(), "127.0.0.1")
            .await
            .unwrap();
        handshake_roundtrip(srv, cli, "localhost").await.unwrap();
    }

    #[tokio::test]
    async fn sni_server_config_accepts_served_host_and_fails_closed_for_unknown() {
        let now = crate::x509::now_unix_secs();
        let ca = generate_ca(now).unwrap();
        let mut map = BTreeMap::new();
        map.insert(
            "api.anthropic.com".to_owned(),
            mint_leaf(&ca, &["api.anthropic.com"], now).unwrap(),
        );
        let srv = sni_server_config(map).unwrap();
        let cli = client_config(&TlsClientOptions {
            extra_ca_pems: vec![ca.cert_pem],
            ca_only: true,
            ..Default::default()
        })
        .unwrap();

        handshake_roundtrip(srv.clone(), cli.clone(), "api.anthropic.com")
            .await
            .unwrap();
        assert!(
            handshake_roundtrip(srv, cli, "unserved.example")
                .await
                .is_err()
        );
    }
}
