use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::HostIpcError;

pub const APP_IDENTIFIER: &str = "com.screenlink.desktop";

const MAX_UNIX_SOCKET_PATH_BYTES: usize = 92;

/// Returns the default platform configuration directory matching Tauri's `app_config_dir()`
/// for [`APP_IDENTIFIER`] (`com.screenlink.desktop`).
pub fn default_config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata).join(APP_IDENTIFIER);
            }
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return PathBuf::from(profile)
                    .join("AppData")
                    .join("Roaming")
                    .join(APP_IDENTIFIER);
            }
        }
        std::env::temp_dir().join(APP_IDENTIFIER)
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join(APP_IDENTIFIER);
            }
        }
        std::env::temp_dir().join(APP_IDENTIFIER)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let xdg_path = PathBuf::from(xdg);
            if !xdg_path.as_os_str().is_empty() && xdg_path.is_absolute() {
                return xdg_path.join(APP_IDENTIFIER);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(".config").join(APP_IDENTIFIER);
            }
        }
        std::env::temp_dir().join(APP_IDENTIFIER)
    }

    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join(APP_IDENTIFIER)
    }
}

/// Resolves a relative configuration directory path against the current working directory.
///
/// Already-absolute paths are returned unchanged.
pub fn absolutize_config_dir(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    })
}

fn resolve_config_dir_with_env(override_dir: Option<&Path>, env_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = override_dir {
        if !dir.as_os_str().is_empty() {
            return absolutize_config_dir(dir);
        }
    }
    if let Some(env_dir) = env_dir {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return absolutize_config_dir(Path::new(trimmed));
        }
    }
    default_config_dir()
}

/// Resolves the active configuration directory with precedence:
/// explicit `override_dir` > non-empty `SCREENLINK_CONFIG_DIR` > [`default_config_dir()`].
///
/// Relative explicit overrides and `SCREENLINK_CONFIG_DIR` values are resolved against the
/// invoking process's current working directory via [`absolutize_config_dir`].
pub fn resolve_config_dir(override_dir: Option<&Path>) -> PathBuf {
    let env_dir = std::env::var("SCREENLINK_CONFIG_DIR").ok();
    resolve_config_dir_with_env(override_dir, env_dir.as_deref())
}

pub fn ipc_metadata_path(config_dir: &Path) -> PathBuf {
    config_dir.join("hostd-ipc.json")
}

pub fn hostd_lock_path(config_dir: &Path) -> PathBuf {
    config_dir.join("hostd.lock")
}

/// Compares two filesystem paths for equality, canonicalizing both when they exist on disk
/// and applying Windows verbatim/UNC/slash/case normalization on Windows.
pub fn paths_equal(a: &Path, b: &Path) -> bool {
    let (resolved_a, resolved_b) = match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => (ca, cb),
        _ => (a.to_path_buf(), b.to_path_buf()),
    };

    #[cfg(windows)]
    {
        normalize_windows_path(&resolved_a) == normalize_windows_path(&resolved_b)
    }

    #[cfg(not(windows))]
    {
        resolved_a == resolved_b
    }
}

#[cfg(windows)]
fn normalize_windows_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    let mut normalized = stripped.replace('/', r"\");
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized.to_lowercase()
}

/// Pure helper selecting the Unix domain socket path for `config_dir` and `uid`.
///
/// Uses `<config_dir>/run/hostd.sock` when its encoded byte length fits within 92 bytes
/// (staying safely under macOS/BSD `sun_path` limits), otherwise falls back to
/// `/tmp/sl-<uid>-<sha256(config_dir)[..12]>/hostd.sock`.
pub fn choose_unix_socket_path_for_test(config_dir: &Path, uid: u32) -> PathBuf {
    let primary = config_dir.join("run").join("hostd.sock");
    if primary.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
        return primary;
    }

    let digest = Sha256::digest(config_dir.as_os_str().as_encoded_bytes());
    let hex_digest = hex::encode(digest);
    let short_hash = &hex_digest[..12];
    PathBuf::from(format!("/tmp/sl-{uid}-{short_hash}/hostd.sock"))
}

#[cfg(unix)]
pub fn resolve_unix_socket_path(config_dir: &Path) -> Result<PathBuf, HostIpcError> {
    let abs_config_dir = absolutize_config_dir(config_dir);
    std::fs::create_dir_all(&abs_config_dir)?;
    // SAFETY: `libc::geteuid()` is a thread-safe POSIX syscall with no preconditions.
    let euid = unsafe { libc::geteuid() };
    let sock_path = choose_unix_socket_path_for_test(&abs_config_dir, euid);
    let parent = sock_path.parent().ok_or_else(|| {
        HostIpcError::InvalidPath(format!(
            "Unix socket path has no parent directory: {}",
            sock_path.display()
        ))
    })?;
    ensure_private_unix_dir(parent, euid)?;
    Ok(sock_path)
}

#[cfg(unix)]
fn ensure_private_unix_dir(dir: &Path, euid: u32) -> Result<(), HostIpcError> {
    use std::fs::{DirBuilder, Permissions};
    use std::io::ErrorKind;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {
            std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }

    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(HostIpcError::InvalidPath(format!(
            "IPC socket directory {} is not a real directory",
            dir.display()
        )));
    }
    if meta.uid() != euid {
        return Err(HostIpcError::InvalidPath(format!(
            "IPC socket directory {} is owned by uid {}, expected {}",
            dir.display(),
            meta.uid(),
            euid
        )));
    }
    let mode = meta.mode() & 0o777;
    if mode != 0o700 {
        return Err(HostIpcError::InvalidPath(format!(
            "IPC socket directory {} has insecure mode {:04o}, expected 0700",
            dir.display(),
            mode
        )));
    }
    Ok(())
}

/// Locates a sibling binary (e.g. `screenlink-hostd` or `screenlink-desktop`) beside the
/// currently executing binary, automatically appending the platform executable suffix.
pub fn find_companion_binary(base_name: &str) -> Option<PathBuf> {
    if base_name.is_empty() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?;
    let suffix = std::env::consts::EXE_SUFFIX;
    let file_name = if !suffix.is_empty() && !base_name.ends_with(suffix) {
        format!("{base_name}{suffix}")
    } else {
        base_name.to_string()
    };
    let candidate = parent.join(file_name);
    if !std::fs::metadata(&candidate)
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        return None;
    }

    #[cfg(unix)]
    {
        Some(std::fs::canonicalize(&candidate).unwrap_or(candidate))
    }
    #[cfg(not(unix))]
    {
        Some(std::path::absolute(&candidate).unwrap_or(candidate))
    }
}

/// Acquires an exclusive non-blocking advisory lock on `<config_dir>/hostd.lock`.
///
/// The lock remains held for the lifetime of the returned [`File`] handle.
pub fn acquire_hostd_lock(config_dir: &Path) -> Result<File, HostIpcError> {
    std::fs::create_dir_all(config_dir)?;
    let lock_path = hostd_lock_path(config_dir);

    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let file = opts.open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }

    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(HostIpcError::AlreadyRunning),
        Err(TryLockError::Error(err)) => Err(HostIpcError::Io(err)),
    }
}

/// Probes whether `<config_dir>/hostd.lock` is currently exclusively held.
///
/// Opens the lock file without creating it, returning `Ok(false)` when it does not exist or is
/// unlocked, `Ok(true)` when another handle holds the lock, and `Err` on unexpected I/O errors.
pub fn is_hostd_lock_held(config_dir: &Path) -> Result<bool, HostIpcError> {
    let lock_path = hostd_lock_path(config_dir);
    let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(HostIpcError::Io(err)),
    };

    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(HostIpcError::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_dir_ends_with_app_identifier() {
        let dir = default_config_dir();
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some(APP_IDENTIFIER)
        );
    }

    #[test]
    fn resolve_config_dir_prefers_explicit_override() {
        let cwd = std::env::current_dir().expect("current_dir");
        let custom = PathBuf::from("custom-screenlink-config");
        let resolved = resolve_config_dir(Some(&custom));
        assert!(resolved.is_absolute());
        assert_eq!(resolved, cwd.join(&custom));
    }

    #[test]
    fn absolutize_config_dir_resolves_relative_and_preserves_absolute() {
        let cwd = std::env::current_dir().expect("current_dir");

        let rel = PathBuf::from("relative-screenlink-config");
        let abs = absolutize_config_dir(&rel);
        assert!(abs.is_absolute());
        assert_eq!(abs, cwd.join(&rel));

        let dotted = Path::new(".").join("nested").join("screenlink-config");
        let abs_dotted = absolutize_config_dir(&dotted);
        assert!(abs_dotted.is_absolute());
        assert_eq!(abs_dotted, cwd.join("nested").join("screenlink-config"));

        let already_abs = cwd.join("already-absolute-config");
        assert_eq!(absolutize_config_dir(&already_abs), already_abs);
    }

    #[test]
    fn resolve_config_dir_absolutizes_relative_env_override() {
        let cwd = std::env::current_dir().expect("current_dir");

        let from_env = resolve_config_dir_with_env(None, Some("  relative-env-config  "));
        assert!(from_env.is_absolute());
        assert_eq!(from_env, cwd.join("relative-env-config"));

        let empty_override =
            resolve_config_dir_with_env(Some(Path::new("")), Some("relative-env-config"));
        assert_eq!(empty_override, cwd.join("relative-env-config"));

        let explicit_wins = resolve_config_dir_with_env(
            Some(Path::new("explicit-rel-config")),
            Some("relative-env-config"),
        );
        assert_eq!(explicit_wins, cwd.join("explicit-rel-config"));
    }

    #[test]
    fn is_hostd_lock_held_reports_missing_held_and_released_states() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = hostd_lock_path(dir.path());

        assert!(
            !is_hostd_lock_held(dir.path()).expect("missing lock should return Ok(false)")
        );
        assert!(
            !lock_path.exists(),
            "is_hostd_lock_held must not create hostd.lock when absent"
        );

        let lock = acquire_hostd_lock(dir.path()).expect("acquire hostd.lock");
        assert!(lock_path.exists());
        assert!(
            is_hostd_lock_held(dir.path()).expect("held lock should return Ok(true)")
        );

        drop(lock);
        assert!(lock_path.exists());
        assert!(
            !is_hostd_lock_held(dir.path()).expect("released lock should return Ok(false)")
        );
    }

    #[test]
    fn find_companion_binary_finds_current_exe_stem() {
        let current = std::env::current_exe().expect("current_exe");
        let stem = current
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("exe stem");
        let found = find_companion_binary(stem).expect("should find current test exe");
        assert!(found.is_absolute());
        assert!(found.is_file());
        assert!(find_companion_binary("definitely-nonexistent-screenlink-bin-xyz").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn paths_equal_normalizes_unc_verbatim_slashes_and_unicode_case() {
        assert!(paths_equal(
            Path::new(r"\\?\UNC\Server\Share\ÄÖÜ\Config\"),
            Path::new(r"//server/share/äöü/config"),
        ));
        assert!(paths_equal(
            Path::new(r"\\?\D:\Project\屏幕互联\Config\"),
            Path::new("d:/project/屏幕互联/config"),
        ));
        assert!(!paths_equal(
            Path::new(r"\\?\UNC\Server\ShareA\Config"),
            Path::new(r"\\server\shareb\config"),
        ));
    }
}
