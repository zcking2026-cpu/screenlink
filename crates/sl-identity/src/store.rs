use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sl_protocol::{DeviceId, OsKind};

use crate::IdentityError;

const MAX_TEMP_CREATE_ATTEMPTS: usize = 16;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TrustedPeerRecord {
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
    pub trusted_at_unix: i64,
    pub last_connected_at_unix: i64,
    pub last_ip: String,
}

#[derive(Debug, Clone)]
pub struct TrustedPeerStore {
    path: PathBuf,
    peers: BTreeMap<DeviceId, TrustedPeerRecord>,
}

impl TrustedPeerStore {
    pub fn load(path: PathBuf) -> Result<Self, IdentityError> {
        let peers = match std::fs::read(&path) {
            Ok(bytes) => {
                let map: BTreeMap<DeviceId, TrustedPeerRecord> = serde_json::from_slice(&bytes)?;
                for (key, record) in &map {
                    if key != &record.device_id {
                        return Err(IdentityError::InvalidData(format!(
                            "trusted peer map key {key} does not match record device_id {}",
                            record.device_id
                        )));
                    }
                }
                map
            }
            Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };

        Ok(Self { path, peers })
    }

    pub fn is_trusted(&self, id: &DeviceId) -> bool {
        self.peers.contains_key(id)
    }

    pub fn get(&self, id: &DeviceId) -> Option<&TrustedPeerRecord> {
        self.peers.get(id)
    }

    pub fn trust(&mut self, record: TrustedPeerRecord) -> Result<(), IdentityError> {
        let mut next = self.peers.clone();
        next.insert(record.device_id.clone(), record);
        persist_json(&self.path, &next)?;
        self.peers = next;
        Ok(())
    }

    pub fn revoke(&mut self, id: &DeviceId) -> Result<bool, IdentityError> {
        if !self.peers.contains_key(id) {
            return Ok(false);
        }
        let mut next = self.peers.clone();
        next.remove(id);
        persist_json(&self.path, &next)?;
        self.peers = next;
        Ok(true)
    }

    pub fn touch_connected(
        &mut self,
        id: &DeviceId,
        ip: &str,
        now_unix: i64,
    ) -> Result<bool, IdentityError> {
        if !self.peers.contains_key(id) {
            return Ok(false);
        }
        let mut next = self.peers.clone();
        if let Some(rec) = next.get_mut(id) {
            rec.last_ip = ip.to_string();
            rec.last_connected_at_unix = now_unix;
        }
        persist_json(&self.path, &next)?;
        self.peers = next;
        Ok(true)
    }

    pub fn list(&self) -> Vec<TrustedPeerRecord> {
        self.peers.values().cloned().collect()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct KnownHostRecord {
    pub host_device_id: DeviceId,
    pub display_name: String,
    pub last_ip: String,
    pub quic_port: u16,
    pub first_seen_at_unix: i64,
    pub last_connected_at_unix: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HostSelection {
    pub expected_device_id: Option<DeviceId>,
    pub discovery_prefix: Option<[u8; 8]>,
    pub addr: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryPinResolution {
    UniqueKnown(KnownHostRecord),
    Unknown,
    Ambiguous(Vec<KnownHostRecord>),
    EndpointConflict {
        by_prefix: KnownHostRecord,
        by_addr: KnownHostRecord,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum HostIdentityVerdict {
    KnownMatch(KnownHostRecord),
    FirstUse {
        actual: DeviceId,
    },
    KeyMismatch {
        expected: DeviceId,
        actual: DeviceId,
        last_display_name: String,
    },
    AmbiguousPin {
        candidates: Vec<KnownHostRecord>,
        actual: DeviceId,
    },
    EndpointConflict {
        by_prefix: KnownHostRecord,
        by_addr: KnownHostRecord,
        actual: DeviceId,
    },
}

#[derive(Serialize, Deserialize, Default)]
struct KnownHostStoreFile {
    hosts: BTreeMap<DeviceId, KnownHostRecord>,
    #[serde(default)]
    addr_index: BTreeMap<String, DeviceId>,
}

#[derive(Debug, Clone)]
pub struct KnownHostStore {
    path: PathBuf,
    hosts: BTreeMap<DeviceId, KnownHostRecord>,
    addr_index: BTreeMap<String, DeviceId>,
}

impl KnownHostStore {
    pub fn load(path: PathBuf) -> Result<Self, IdentityError> {
        let file_data = match std::fs::read(&path) {
            Ok(bytes) => {
                let parsed: KnownHostStoreFile = serde_json::from_slice(&bytes)?;
                for (key, record) in &parsed.hosts {
                    if key != &record.host_device_id {
                        return Err(IdentityError::InvalidData(format!(
                            "known host map key {key} does not match record host_device_id {}",
                            record.host_device_id
                        )));
                    }
                }
                let mut normalized_index = BTreeMap::new();
                for (addr, host_id) in parsed.addr_index {
                    if !parsed.hosts.contains_key(&host_id) {
                        return Err(IdentityError::InvalidData(format!(
                            "addr_index entry '{addr}' references unknown host {host_id}"
                        )));
                    }
                    normalized_index.insert(normalize_addr(&addr), host_id);
                }
                KnownHostStoreFile {
                    hosts: parsed.hosts,
                    addr_index: normalized_index,
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => KnownHostStoreFile::default(),
            Err(err) => return Err(err.into()),
        };

        Ok(Self {
            path,
            hosts: file_data.hosts,
            addr_index: file_data.addr_index,
        })
    }

    pub fn get(&self, id: &DeviceId) -> Option<&KnownHostRecord> {
        self.hosts.get(id)
    }

    pub fn resolve_discovery_pin(&self, prefix: [u8; 8], addr: &str) -> DiscoveryPinResolution {
        let mut prefix_matches: Vec<KnownHostRecord> = self
            .hosts
            .values()
            .filter(|rec| rec.host_device_id.prefix8() == prefix)
            .cloned()
            .collect();

        let addr_match = self.lookup_by_addr(addr).cloned();

        if prefix_matches.len() > 1 {
            return DiscoveryPinResolution::Ambiguous(prefix_matches);
        }

        if prefix_matches.len() == 1 {
            let by_prefix = prefix_matches.remove(0);
            if let Some(by_addr) = addr_match {
                if by_prefix.host_device_id != by_addr.host_device_id {
                    return DiscoveryPinResolution::EndpointConflict { by_prefix, by_addr };
                }
            }
            return DiscoveryPinResolution::UniqueKnown(by_prefix);
        }

        if let Some(by_addr) = addr_match {
            return DiscoveryPinResolution::UniqueKnown(by_addr);
        }

        DiscoveryPinResolution::Unknown
    }

    pub fn verify_host(&self, selection: &HostSelection, actual: &DeviceId) -> HostIdentityVerdict {
        if let Some(expected) = &selection.expected_device_id {
            if expected != actual {
                let last_display_name = self
                    .hosts
                    .get(expected)
                    .map(|rec| rec.display_name.clone())
                    .unwrap_or_default();
                return HostIdentityVerdict::KeyMismatch {
                    expected: expected.clone(),
                    actual: actual.clone(),
                    last_display_name,
                };
            }

            if let Some(by_addr) = self.lookup_by_addr(&selection.addr) {
                if &by_addr.host_device_id != expected {
                    if let Some(by_prefix) = self.hosts.get(expected) {
                        return HostIdentityVerdict::EndpointConflict {
                            by_prefix: by_prefix.clone(),
                            by_addr: by_addr.clone(),
                            actual: actual.clone(),
                        };
                    }
                    return HostIdentityVerdict::KeyMismatch {
                        expected: by_addr.host_device_id.clone(),
                        actual: actual.clone(),
                        last_display_name: by_addr.display_name.clone(),
                    };
                }
            }

            return match self.hosts.get(expected) {
                Some(rec) => HostIdentityVerdict::KnownMatch(rec.clone()),
                None => HostIdentityVerdict::FirstUse {
                    actual: actual.clone(),
                },
            };
        }

        if let Some(prefix) = selection.discovery_prefix {
            return match self.resolve_discovery_pin(prefix, &selection.addr) {
                DiscoveryPinResolution::Ambiguous(candidates) => {
                    HostIdentityVerdict::AmbiguousPin {
                        candidates,
                        actual: actual.clone(),
                    }
                }
                DiscoveryPinResolution::EndpointConflict { by_prefix, by_addr } => {
                    HostIdentityVerdict::EndpointConflict {
                        by_prefix,
                        by_addr,
                        actual: actual.clone(),
                    }
                }
                DiscoveryPinResolution::UniqueKnown(expected) => {
                    if &expected.host_device_id == actual {
                        HostIdentityVerdict::KnownMatch(expected)
                    } else {
                        HostIdentityVerdict::KeyMismatch {
                            expected: expected.host_device_id,
                            actual: actual.clone(),
                            last_display_name: expected.display_name,
                        }
                    }
                }
                DiscoveryPinResolution::Unknown => HostIdentityVerdict::FirstUse {
                    actual: actual.clone(),
                },
            };
        }

        // Manual IP connection path: check address pin first, then known host key if address is unpinned.
        if let Some(expected) = self.lookup_by_addr(&selection.addr) {
            return if &expected.host_device_id == actual {
                HostIdentityVerdict::KnownMatch(expected.clone())
            } else {
                HostIdentityVerdict::KeyMismatch {
                    expected: expected.host_device_id.clone(),
                    actual: actual.clone(),
                    last_display_name: expected.display_name.clone(),
                }
            };
        }

        if let Some(known) = self.hosts.get(actual) {
            return HostIdentityVerdict::KnownMatch(known.clone());
        }

        HostIdentityVerdict::FirstUse {
            actual: actual.clone(),
        }
    }

    pub fn record_or_update(&mut self, record: KnownHostRecord) -> Result<(), IdentityError> {
        let mut next_hosts = self.hosts.clone();
        let mut next_addr_index = self.addr_index.clone();

        let new_addr = format_endpoint(&record.last_ip, record.quic_port);
        let host_id = record.host_device_id.clone();

        next_addr_index.retain(|_, indexed_id| indexed_id != &host_id);
        next_addr_index.insert(new_addr, host_id.clone());
        next_hosts.insert(host_id, record);

        let payload = KnownHostStoreFile {
            hosts: next_hosts,
            addr_index: next_addr_index,
        };
        persist_json(&self.path, &payload)?;

        self.hosts = payload.hosts;
        self.addr_index = payload.addr_index;
        Ok(())
    }

    pub fn replace_pin_for_addr(
        &mut self,
        old_addr: &str,
        new_record: KnownHostRecord,
    ) -> Result<(), IdentityError> {
        let old_key = normalize_addr(old_addr);
        let new_key = format_endpoint(&new_record.last_ip, new_record.quic_port);
        let new_id = new_record.host_device_id.clone();

        if old_key != new_key {
            let old_id_if_any = self.addr_index.get(&old_key);
            if let Some(other_id) = self.addr_index.get(&new_key) {
                if other_id != &new_id && Some(other_id) != old_id_if_any {
                    return Err(IdentityError::InvalidData(format!(
                        "cannot replace pin for {old_key} with {new_key}: target endpoint is already pinned to {other_id}"
                    )));
                }
            }
        }

        let mut next_hosts = self.hosts.clone();
        let mut next_addr_index = self.addr_index.clone();

        let mut replaced_ids = Vec::new();
        if let Some(prev_id) = next_addr_index.remove(&old_key) {
            if prev_id != new_id {
                replaced_ids.push(prev_id);
            }
        }
        if let Some(prev_new_id) = next_addr_index.get(&new_key).cloned() {
            if prev_new_id != new_id && !replaced_ids.contains(&prev_new_id) {
                replaced_ids.push(prev_new_id);
            }
        }

        for old_id in &replaced_ids {
            next_hosts.remove(old_id);
        }

        next_addr_index
            .retain(|_, indexed_id| indexed_id != &new_id && !replaced_ids.contains(indexed_id));
        next_addr_index.insert(new_key, new_id.clone());
        next_hosts.insert(new_id, new_record);

        let payload = KnownHostStoreFile {
            hosts: next_hosts,
            addr_index: next_addr_index,
        };
        persist_json(&self.path, &payload)?;

        self.hosts = payload.hosts;
        self.addr_index = payload.addr_index;
        Ok(())
    }

    pub fn list(&self) -> Vec<KnownHostRecord> {
        self.hosts.values().cloned().collect()
    }

    fn lookup_by_addr(&self, addr: &str) -> Option<&KnownHostRecord> {
        let key = normalize_addr(addr);
        let host_id = self.addr_index.get(&key)?;
        self.hosts.get(host_id)
    }
}

fn format_endpoint(ip: &str, port: u16) -> String {
    let trimmed = ip.trim();
    if let Ok(ip_addr) = trimmed.parse::<IpAddr>() {
        return SocketAddr::new(ip_addr, port).to_string();
    }
    let candidate = if trimmed.starts_with('[') || !trimmed.contains(':') {
        format!("{trimmed}:{port}")
    } else {
        format!("[{trimmed}]:{port}")
    };
    normalize_addr(&candidate)
}

fn normalize_addr(addr: &str) -> String {
    let trimmed = addr.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        sock.to_string()
    } else {
        trimmed.to_string()
    }
}

fn persist_json<T: Serialize>(path: &Path, value: &T) -> Result<(), IdentityError> {
    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write_file(path, &bytes, false)
}

pub(crate) fn atomic_write_file(
    path: &Path,
    bytes: &[u8],
    restricted_mode: bool,
) -> Result<(), IdentityError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }

    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("screenlink");
    let pid = std::process::id();

    let (mut tmp_file, tmp_path) = {
        let mut created = None;
        for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
            let suffix = hex::encode(rand::random::<[u8; 8]>());
            let tmp_name = format!(".{base_name}.{pid}.{suffix}.tmp");
            let candidate = match parent {
                Some(dir) => dir.join(tmp_name),
                None => PathBuf::from(tmp_name),
            };

            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(if restricted_mode { 0o600 } else { 0o644 });
            }

            match opts.open(&candidate) {
                Ok(file) => {
                    created = Some((file, candidate));
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        created.ok_or_else(|| {
            IdentityError::Io(std::io::Error::new(
                ErrorKind::AlreadyExists,
                "failed to allocate unique sibling temporary file",
            ))
        })?
    };

    #[cfg(not(unix))]
    let _ = restricted_mode;

    let write_result = (|| -> Result<(), IdentityError> {
        #[cfg(unix)]
        if restricted_mode {
            use std::os::unix::fs::PermissionsExt;
            tmp_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }

        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    // Explicitly close handle before atomic replace (required on Windows for MoveFileExW).
    drop(tmp_file);

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = atomic_replace(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    #[cfg(unix)]
    if let Some(dir) = parent {
        if let Ok(dir_handle) = std::fs::File::open(dir) {
            let _ = dir_handle.sync_all();
        }
    }

    Ok(())
}

#[cfg(unix)]
fn atomic_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}

#[cfg(windows)]
fn atomic_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src_w: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: Both buffers are valid NUL-terminated UTF-16 strings alive across the Win32 call.
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(src, dst)
}
