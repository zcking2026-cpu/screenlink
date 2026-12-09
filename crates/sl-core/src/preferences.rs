use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sl_protocol::{
    QualityMode, ResolutionPreset, TargetFps, DEFAULT_DISCOVERY_PORT, DEFAULT_QUIC_PORT,
};

use crate::CoreError;

const MAX_TEMP_ATTEMPTS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPreferences {
    pub display_name: String,
    pub quic_port: u16,
    pub discovery_port: u16,
    pub target_fps: TargetFps,
    pub default_quality: QualityMode,
    pub default_resolution: ResolutionPreset,
    pub clipboard_enabled: bool,
    pub map_cmd_to_ctrl: bool,
    pub receive_dir: PathBuf,
    pub allowed_roots: Vec<PathBuf>,
    pub theme: String,
}

impl Default for AppPreferences {
    fn default() -> Self {
        let home = default_home_dir();
        let receive_dir = home.join("Downloads").join("ScreenLink");
        let mut allowed_roots = vec![home];
        if !allowed_roots.contains(&receive_dir) {
            allowed_roots.push(receive_dir.clone());
        }
        Self {
            display_name: default_display_name(),
            quic_port: DEFAULT_QUIC_PORT,
            discovery_port: DEFAULT_DISCOVERY_PORT,
            target_fps: TargetFps::Fps60,
            default_quality: QualityMode::Auto,
            default_resolution: ResolutionPreset::Logical1x,
            clipboard_enabled: true,
            map_cmd_to_ctrl: true,
            receive_dir,
            allowed_roots,
            theme: "system".to_string(),
        }
    }
}

impl AppPreferences {
    /// Deterministic test-friendly preferences rooted under `base_dir` with ephemeral ports.
    pub fn for_test(base_dir: &Path) -> Self {
        let receive_dir = base_dir.join("received");
        Self {
            display_name: "ScreenLink Test".to_string(),
            quic_port: 0,
            discovery_port: 0,
            target_fps: TargetFps::Fps60,
            default_quality: QualityMode::Auto,
            default_resolution: ResolutionPreset::Logical1x,
            clipboard_enabled: true,
            map_cmd_to_ctrl: true,
            receive_dir: receive_dir.clone(),
            allowed_roots: vec![base_dir.to_path_buf(), receive_dir],
            theme: "system".to_string(),
        }
    }

    pub fn load_or_default(path: &Path) -> Result<Self, CoreError> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        let bytes = serde_json::to_vec_pretty(self)?;
        atomic_write_json(path, &bytes)
    }
}

fn default_home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
    }
    if let Some(p) = std::env::var_os("HOME") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    std::env::temp_dir()
}

fn default_display_name() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "ScreenLink Device".to_string()
}

fn atomic_write_json(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }
    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("preferences.json");
    let pid = std::process::id();

    let (mut file, tmp_path) = {
        let mut created = None;
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let suffix = hex::encode(rand::random::<[u8; 8]>());
            let name = format!(".{base}.{pid}.{suffix}.tmp");
            let candidate = match parent {
                Some(dir) => dir.join(name),
                None => PathBuf::from(name),
            };
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(f) => {
                    created = Some((f, candidate));
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        created.ok_or_else(|| {
            CoreError::Io(std::io::Error::new(
                ErrorKind::AlreadyExists,
                "failed to allocate unique temp preferences file",
            ))
        })?
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}
