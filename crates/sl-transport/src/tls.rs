use std::sync::Arc;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sl_identity::{spki_fingerprint_from_cert_der, DeviceIdentity};
use sl_protocol::DeviceId;

use crate::{TransportError, ALPN_PROTOCOL};

pub const TLS_SERVER_NAME: &str = "screenlink.local";

/// Constructs the `ring`-backed `rustls` crypto provider.
///
/// ScreenLink intentionally pins `rustls` to `ring` (never `aws-lc-rs`) to keep
/// cross-platform Windows/macOS/Linux builds free of NASM/CMake/OpenSSL toolchains.
#[allow(deprecated)]
fn ring_crypto_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Idempotently installs the `ring` crypto provider as the process-wide rustls default.
pub fn install_ring_crypto_provider() {
    let _ = ring_crypto_provider().install_default();
}

#[derive(Debug)]
struct SpkiServerCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl SpkiServerCertVerifier {
    fn new(provider: Arc<CryptoProvider>) -> Self {
        Self { provider }
    }
}

impl ServerCertVerifier for SpkiServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        spki_fingerprint_from_cert_der(end_entity.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "TLS 1.2 is not permitted for ScreenLink QUIC transport".into(),
        ))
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

#[derive(Debug)]
struct SpkiClientCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl SpkiClientCertVerifier {
    fn new(provider: Arc<CryptoProvider>) -> Self {
        Self { provider }
    }
}

impl ClientCertVerifier for SpkiClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        spki_fingerprint_from_cert_der(end_entity.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "TLS 1.2 is not permitted for ScreenLink QUIC transport".into(),
        ))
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

pub fn build_server_config(
    identity: &DeviceIdentity,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ServerConfig, TransportError> {
    install_ring_crypto_provider();
    let provider = Arc::new(ring_crypto_provider());

    let cert_der = CertificateDer::from(identity.cert_der.clone());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8_der.clone()));

    let mut server_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .with_client_cert_verifier(Arc::new(SpkiClientCertVerifier::new(provider)))
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    server_tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
    server_tls.max_early_data_size = 0;

    let quic_crypto = QuicServerConfig::try_from(server_tls)
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    server_config.transport_config(transport_config);
    Ok(server_config)
}

pub fn build_client_config(
    identity: &DeviceIdentity,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig, TransportError> {
    install_ring_crypto_provider();
    let provider = Arc::new(ring_crypto_provider());

    let cert_der = CertificateDer::from(identity.cert_der.clone());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8_der.clone()));

    let mut client_tls = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| TransportError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SpkiServerCertVerifier::new(provider)))
        .with_client_auth_cert(vec![cert_der], key_der)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    client_tls.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];

    let quic_crypto = QuicClientConfig::try_from(client_tls)
        .map_err(|e| TransportError::Tls(e.to_string()))?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_config.transport_config(transport_config);
    Ok(client_config)
}

pub fn extract_peer_device_id(conn: &quinn::Connection) -> Result<DeviceId, TransportError> {
    let identity = conn
        .peer_identity()
        .ok_or(TransportError::MissingPeerIdentity)?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| TransportError::MissingPeerIdentity)?;
    let leaf = certs.first().ok_or(TransportError::MissingPeerIdentity)?;
    Ok(spki_fingerprint_from_cert_der(leaf.as_ref())?)
}
