use crate::messages::ALPN;
use anyhow::{Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Installs the `ring` crypto provider for rustls 0.23 if none is installed yet.
#[allow(deprecated)]
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub fn cert_fingerprint_sha256(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn normalize_fingerprint(fp: &str) -> String {
    fp.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn load_or_generate_host_cert(
    cert_path: &Path,
    key_path: &Path,
    host_names: &[String],
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>, String)> {
    if cert_path.is_file() && key_path.is_file() {
        let cert_bytes = fs::read(cert_path)
            .with_context(|| format!("read host cert from {}", cert_path.display()))?;
        let key_bytes = fs::read(key_path)
            .with_context(|| format!("read host key from {}", key_path.display()))?;
        let fp = cert_fingerprint_sha256(&cert_bytes);
        let cert = CertificateDer::from(cert_bytes);
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes));
        return Ok((cert, key, fp));
    }

    let mut names = vec!["localhost".to_owned(), "127.0.0.1".to_owned()];
    for name in host_names {
        if !name.is_empty() && !names.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            names.push(name.clone());
        }
    }

    let certified =
        rcgen::generate_simple_self_signed(names).context("generate self-signed host cert")?;
    let cert_bytes = certified.cert.der().to_vec();
    let key_bytes = certified.key_pair.serialize_der();

    if let Some(parent) = cert_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create cert directory {}", parent.display()))?;
    }
    if let Some(parent) = key_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create key directory {}", parent.display()))?;
    }

    fs::write(cert_path, &cert_bytes)
        .with_context(|| format!("write host cert to {}", cert_path.display()))?;
    fs::write(key_path, &key_bytes)
        .with_context(|| format!("write host key to {}", key_path.display()))?;

    let fp = cert_fingerprint_sha256(&cert_bytes);
    let cert = CertificateDer::from(cert_bytes);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes));
    Ok((cert, key, fp))
}

fn default_transport_config() -> Result<Arc<quinn::TransportConfig>> {
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(Duration::from_secs(30)).context("idle timeout")?,
    ));
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    // Keep QUIC UDP datagrams below Tailscale's 1280-byte TUN MTU to avoid WSAEMSGSIZE (10040).
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);
    Ok(Arc::new(transport))
}

pub fn build_server_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<quinn::ServerConfig> {
    install_crypto_provider();
    let mut tls_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .context("configure server TLS certificate")?;
    tls_config.alpn_protocols = vec![ALPN.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls_config)
        .context("build QUIC server crypto config")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_config.transport_config(default_transport_config()?);
    Ok(server_config)
}

pub fn build_client_config(
    expected_fingerprint: Option<String>,
    observed_sink: Option<Arc<Mutex<Option<String>>>>,
) -> Result<quinn::ClientConfig> {
    install_crypto_provider();
    let verifier = Arc::new(PinnedFingerprintVerifier::new(
        expected_fingerprint,
        observed_sink,
    ));
    let mut tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![ALPN.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
        .context("build QUIC client crypto config")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_config.transport_config(default_transport_config()?);
    Ok(client_config)
}

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_normalized: Option<String>,
    observed_sink: Option<Arc<Mutex<Option<String>>>>,
    crypto_provider: CryptoProvider,
}

impl PinnedFingerprintVerifier {
    #[allow(deprecated)]
    fn new(
        expected_fingerprint: Option<String>,
        observed_sink: Option<Arc<Mutex<Option<String>>>>,
    ) -> Self {
        Self {
            expected_normalized: expected_fingerprint.map(|fp| normalize_fingerprint(&fp)),
            observed_sink,
            crypto_provider: rustls::crypto::ring::default_provider(),
        }
    }
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let actual_pretty = cert_fingerprint_sha256(end_entity.as_ref());
        if let Some(sink) = &self.observed_sink
            && let Ok(mut guard) = sink.lock()
        {
            *guard = Some(actual_pretty.clone());
        }
        if let Some(expected) = &self.expected_normalized {
            let actual_norm = normalize_fingerprint(&actual_pretty);
            if &actual_norm != expected {
                return Err(RustlsError::InvalidCertificate(CertificateError::Other(
                    rustls::OtherError(Arc::new(std::io::Error::other(format!(
                        "server cert fingerprint mismatch: expected {expected}, got {actual_pretty}"
                    )))),
                )));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.crypto_provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.crypto_provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto_provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    #[tokio::test]
    async fn quic_tls_pinned_fingerprint_accepts_match_and_rejects_mismatch() {
        install_crypto_provider();
        let tmp = std::env::temp_dir().join(format!("wc_tls_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cert_path = tmp.join("cert.der");
        let key_path = tmp.join("key.der");
        let (cert, key, fp) =
            load_or_generate_host_cert(&cert_path, &key_path, &["jorncomputer".into()])
                .expect("generate cert");

        // Reload from disk and verify deterministic fingerprint.
        let (_, _, fp_reloaded) =
            load_or_generate_host_cert(&cert_path, &key_path, &[]).expect("reload cert");
        assert_eq!(fp, fp_reloaded);

        let server_cfg = build_server_config(cert, key).expect("server config");
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let server_ep = quinn::Endpoint::server(server_cfg, bind_addr).expect("bind server");
        let server_addr = server_ep.local_addr().expect("local addr");

        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                if let Some(incoming) = server_ep.accept().await {
                    let _ = incoming.await;
                }
            }
        });

        // 1. Matching fingerprint succeeds (even without colons and uppercase).
        let compact_fp = fp.replace(':', "").to_uppercase();
        let observed = Arc::new(Mutex::new(None));
        let client_cfg =
            build_client_config(Some(compact_fp), Some(Arc::clone(&observed))).expect("client cfg");
        let mut client_ep = quinn::Endpoint::client(bind_addr).expect("client ep");
        client_ep.set_default_client_config(client_cfg);
        let conn = client_ep
            .connect(server_addr, "localhost")
            .expect("start connect")
            .await
            .expect("pinned fingerprint should succeed");
        assert_eq!(observed.lock().unwrap().as_deref(), Some(fp.as_str()));
        conn.close(0u32.into(), b"done");

        // 2. Wrong fingerprint is rejected.
        let bad_fp = "00".repeat(32);
        let bad_cfg = build_client_config(Some(bad_fp), None).expect("bad client cfg");
        client_ep.set_default_client_config(bad_cfg);
        let err = client_ep
            .connect(server_addr, "localhost")
            .expect("start connect")
            .await
            .expect_err("wrong fingerprint must fail");
        let _ = err;

        server_task.abort();
        let _ = fs::remove_dir_all(&tmp);
    }
}
