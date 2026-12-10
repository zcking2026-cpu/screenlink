use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sl_core::{
    AppPreferences, CoreEvent, HostApprovalDecision, HostDaemonSnapshot, PreferencesPatch,
    RawDiscoveredPeer, TrustedPeerInfo,
};
use sl_protocol::{DeviceId, PermissionReport};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::HostIpcError;

pub const IPC_PROTOCOL_VERSION: u32 = 2;
pub const MAX_IPC_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const IPC_AUTH_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_TEMP_CREATE_ATTEMPTS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcEndpoint {
    Unix(PathBuf),
    Tcp(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcMetadata {
    pub protocol_version: u32,
    pub pid: u32,
    pub started_at_unix_ms: u64,
    pub endpoint: IpcEndpoint,
    pub auth_token: String,
    pub device_id: DeviceId,
    pub binary_version: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcClientKind {
    DesktopGui,
    Cli,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcClientFrame {
    Auth {
        protocol_version: u32,
        auth_token: String,
        client_kind: IpcClientKind,
        subscribe_events: bool,
    },
    Request {
        req_id: u64,
        request: IpcRequest,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcRequest {
    GetSnapshot,
    ListDiscoveredPeers,
    ListTrustedPeers,
    RevokeTrustedPeer {
        device_id: DeviceId,
    },
    SubmitApproval {
        request_id: u64,
        decision: HostApprovalDecision,
    },
    DisconnectActiveSession,
    SetAcceptingConnections {
        accepting: bool,
    },
    RecheckPermissions,
    OpenPermissionSettings,
    GetPreferences,
    UpdatePreferences {
        prefs: AppPreferences,
    },
    PatchPreferences {
        patch: PreferencesPatch,
    },
    ShutdownDaemon,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcResponsePayload {
    Snapshot(HostDaemonSnapshot),
    DiscoveredPeers(Vec<RawDiscoveredPeer>),
    TrustedPeers(Vec<TrustedPeerInfo>),
    Revoked(bool),
    Permissions(PermissionReport),
    Preferences(AppPreferences),
    PreferencesState {
        prefs: AppPreferences,
        daemon_instance_id: u64,
        revision: u64,
    },
    Ack,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HostIpcEvent {
    Core(Box<CoreEvent>),
    HostStateChanged(Box<HostDaemonSnapshot>),
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum IpcServerFrame {
    AuthOk {
        daemon_pid: u32,
        binary_version: String,
        snapshot: Box<HostDaemonSnapshot>,
    },
    AuthErr {
        reason: String,
    },
    Response {
        req_id: u64,
        result: Result<IpcResponsePayload, String>,
    },
    Event(HostIpcEvent),
    ResyncRequired(Box<HostDaemonSnapshot>),
}

/// Constant-time byte slice equality check for comparing IPC authentication tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Atomically writes `hostd-ipc.json`, setting mode `0o600` on Unix before renaming into place.
pub fn write_ipc_metadata_atomic(path: &Path, meta: &IpcMetadata) -> Result<(), HostIpcError> {
    let bytes = serde_json::to_vec_pretty(meta)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }

    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("hostd-ipc.json");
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
                opts.mode(0o600);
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
            HostIpcError::Io(std::io::Error::new(
                ErrorKind::AlreadyExists,
                "failed to allocate unique temporary IPC metadata file",
            ))
        })?
    };

    let write_res = (|| -> Result<(), HostIpcError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        tmp_file.write_all(&bytes)?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    // Close handle before atomic replace (required on Windows).
    drop(tmp_file);

    if let Err(err) = write_res {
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

/// Reads and deserializes `hostd-ipc.json`, mapping missing files to [`HostIpcError::NotRunning`].
pub fn read_ipc_metadata(path: &Path) -> Result<IpcMetadata, HostIpcError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == ErrorKind::NotFound => Err(HostIpcError::NotRunning),
        Err(err) => Err(err.into()),
    }
}

/// Writes a 4-byte big-endian length-prefixed JSON IPC frame.
pub async fn write_ipc_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), HostIpcError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(HostIpcError::FrameTooLarge(payload.len()));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| HostIpcError::FrameTooLarge(payload.len()))?;

    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(&payload);

    writer.write_all(&buf).await.map_err(map_stream_io_err)?;
    writer.flush().await.map_err(map_stream_io_err)?;
    Ok(())
}

/// Reads a 4-byte big-endian length-prefixed JSON IPC frame, enforcing [`MAX_IPC_FRAME_BYTES`]
/// before allocating the payload buffer.
pub async fn read_ipc_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T, HostIpcError> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(map_stream_io_err)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(HostIpcError::FrameTooLarge(len));
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(map_stream_io_err)?;
    Ok(serde_json::from_slice(&payload)?)
}

fn map_stream_io_err(err: std::io::Error) -> HostIpcError {
    match err.kind() {
        ErrorKind::UnexpectedEof
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe => HostIpcError::Disconnected,
        _ => HostIpcError::Io(err),
    }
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

    // SAFETY: Both buffers are valid NUL-terminated UTF-16 strings alive across MoveFileExW.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_checks_exact_equality() {
        assert!(constant_time_eq(b"abcdef012345", b"abcdef012345"));
        assert!(!constant_time_eq(b"abcdef012345", b"abcdef012346"));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn read_ipc_frame_rejects_oversized_length_before_allocating() {
        let oversized = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        let mut cursor = std::io::Cursor::new(oversized.to_vec());
        let err = read_ipc_frame::<_, IpcClientFrame>(&mut cursor)
            .await
            .expect_err("oversized frame must be rejected");
        assert!(matches!(
            err,
            HostIpcError::FrameTooLarge(sz) if sz == MAX_IPC_FRAME_BYTES + 1
        ));
    }

    #[test]
    fn read_ipc_metadata_missing_returns_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_ipc_metadata(&dir.path().join("hostd-ipc.json"))
            .expect_err("missing metadata should fail");
        assert!(matches!(err, HostIpcError::NotRunning));
    }

    #[test]
    fn map_stream_io_err_maps_connection_aborted_to_disconnected() {
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
        ] {
            let mapped = map_stream_io_err(std::io::Error::new(kind, "peer gone"));
            assert!(
                matches!(mapped, HostIpcError::Disconnected),
                "expected Disconnected for {kind:?}, got {mapped:?}"
            );
        }
        let other = map_stream_io_err(std::io::Error::new(ErrorKind::PermissionDenied, "denied"));
        assert!(matches!(other, HostIpcError::Io(_)));
    }
}
