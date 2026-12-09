use std::fmt;
use std::path::Path;

use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, PKCS_ED25519,
};
use sha2::{Digest, Sha256};
use sl_protocol::DeviceId;
use time::{Duration, OffsetDateTime};

use crate::store::atomic_write_file;
use crate::IdentityError;

const CERT_COMMON_NAME: &str = "ScreenLink Device";
const CERT_SAN_DNS: &str = "screenlink.local";
const CERT_FILE_NAME: &str = "identity.crt";
const KEY_FILE_NAME: &str = "identity.key";
const LOCK_FILE_NAME: &str = ".identity.lock";
const CERT_VALIDITY_DAYS: i64 = 365 * 20 + 5;
const CLOCK_SKEW_GRACE_HOURS: i64 = 1;

#[derive(Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub device_id: DeviceId,
    pub cert_der: Vec<u8>,
    pub key_pkcs8_der: Vec<u8>,
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("cert_der_len", &self.cert_der.len())
            .field("key_pkcs8_der", &"<redacted>")
            .finish()
    }
}

impl DeviceIdentity {
    pub fn load_or_generate(dir: &Path) -> Result<Self, IdentityError> {
        std::fs::create_dir_all(dir)?;
        let lock_path = dir.join(LOCK_FILE_NAME);
        let mut lock_opts = std::fs::OpenOptions::new();
        lock_opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o600);
        }
        let lock_file = lock_opts.open(&lock_path)?;
        lock_file.lock()?;

        let cert_path = dir.join(CERT_FILE_NAME);
        let key_path = dir.join(KEY_FILE_NAME);

        let cert_exists = cert_path.try_exists()?;
        let key_exists = key_path.try_exists()?;

        match (cert_exists, key_exists) {
            (true, true) => {
                let cert_der = std::fs::read(&cert_path)?;
                let key_pkcs8_der = std::fs::read(&key_path)?;
                let device_id = spki_fingerprint_from_cert_der(&cert_der)?;
                validate_key_matches_device_id(&key_pkcs8_der, &device_id)?;
                Ok(Self {
                    device_id,
                    cert_der,
                    key_pkcs8_der,
                })
            }
            (false, false) => {
                let generated = generate_ed25519_identity()?;

                atomic_write_file(&key_path, &generated.key_pkcs8_der, true)?;
                if let Err(err) = atomic_write_file(&cert_path, &generated.cert_der, false) {
                    let _ = std::fs::remove_file(&key_path);
                    return Err(err);
                }

                Ok(generated)
            }
            (true, false) => Err(IdentityError::InvalidData(format!(
                "incomplete identity in {}: found {CERT_FILE_NAME} without {KEY_FILE_NAME}",
                dir.display()
            ))),
            (false, true) => Err(IdentityError::InvalidData(format!(
                "incomplete identity in {}: found {KEY_FILE_NAME} without {CERT_FILE_NAME}",
                dir.display()
            ))),
        }
    }
}

pub fn spki_fingerprint_from_cert_der(cert_der: &[u8]) -> Result<DeviceId, IdentityError> {
    let (rem, cert) = x509_parser::parse_x509_certificate(cert_der)
        .map_err(|e| IdentityError::CertParse(e.to_string()))?;
    if !rem.is_empty() {
        return Err(IdentityError::CertParse(format!(
            "unexpected {} trailing bytes after X.509 certificate",
            rem.len()
        )));
    }

    let spki_raw = cert.tbs_certificate.subject_pki.raw;
    let digest: [u8; 32] = Sha256::digest(spki_raw).into();
    Ok(DeviceId::from_bytes(digest))
}

fn generate_ed25519_identity() -> Result<DeviceIdentity, IdentityError> {
    let key_pair = KeyPair::generate_for(&PKCS_ED25519)
        .map_err(|e| IdentityError::CertGen(e.to_string()))?;

    let mut params = CertificateParams::new(vec![CERT_SAN_DNS.to_string()])
        .map_err(|e| IdentityError::CertGen(e.to_string()))?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, CERT_COMMON_NAME);
    params.distinguished_name = dn;

    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::hours(CLOCK_SKEW_GRACE_HOURS);
    params.not_after = now + Duration::days(CERT_VALIDITY_DAYS);
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];

    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| IdentityError::CertGen(e.to_string()))?;

    let cert_der = cert.der().to_vec();
    let key_pkcs8_der = key_pair.serialize_der();
    let device_id = spki_fingerprint_from_cert_der(&cert_der)?;

    Ok(DeviceIdentity {
        device_id,
        cert_der,
        key_pkcs8_der,
    })
}

fn validate_key_matches_device_id(
    key_pkcs8_der: &[u8],
    expected_device_id: &DeviceId,
) -> Result<(), IdentityError> {
    let key_pair = KeyPair::try_from(key_pkcs8_der)
        .map_err(|e| IdentityError::InvalidData(format!("invalid PKCS#8 private key: {e}")))?;
    let key_spki_der = key_pair.public_key_der();
    let key_digest: [u8; 32] = Sha256::digest(&key_spki_der).into();
    let key_device_id = DeviceId::from_bytes(key_digest);

    if &key_device_id != expected_device_id {
        return Err(IdentityError::InvalidData(
            "identity.key public key does not match identity.crt SPKI".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_load_or_generate_produces_single_valid_identity() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = dir.path().to_path_buf();
                let b = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    b.wait();
                    DeviceIdentity::load_or_generate(&p).expect("load_or_generate")
                })
            })
            .collect();
        let ids: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap().device_id)
            .collect();
        assert!(ids.iter().all(|id| id == &ids[0]));
    }
}
