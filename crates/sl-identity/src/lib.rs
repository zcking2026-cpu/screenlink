pub mod cert;
pub mod store;

pub use cert::{spki_fingerprint_from_cert_der, DeviceIdentity};
pub use store::{
    DiscoveryPinResolution, HostIdentityVerdict, HostSelection, KnownHostRecord, KnownHostStore,
    TrustedPeerRecord, TrustedPeerStore,
};

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("certificate generation error: {0}")]
    CertGen(String),
    #[error("certificate parse error: {0}")]
    CertParse(String),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid identity data: {0}")]
    InvalidData(String),
}
