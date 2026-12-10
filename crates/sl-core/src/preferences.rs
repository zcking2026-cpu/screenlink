use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sl_protocol::{
    QualityMode, ResolutionPreset, TargetFps, DEFAULT_DISCOVERY_PORT, DEFAULT_QUIC_PORT,
};

use crate::CoreError;

const MAX_TEMP_ATTEMPTS: usize = 16;

fn default_accepting_connections() -> bool {
    true
}

fn default_scale_mode() -> String {
    "fit".to_string()
}

fn deserialize_scale_mode<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(normalize_scale_mode(&raw).to_string())
}

fn serialize_scale_mode<S: serde::Serializer>(raw: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(normalize_scale_mode(raw))
}

/// Normalizes persisted remote viewport scale mode to `"fit"` or `"actual"`.
pub fn normalize_scale_mode(raw: &str) -> &'static str {
    if raw.eq_ignore_ascii_case("actual") {
        "actual"
    } else {
        "fit"
    }
}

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
    #[serde(default = "default_accepting_connections")]
    pub accepting_connections: bool,
    #[serde(
        default = "default_scale_mode",
        deserialize_with = "deserialize_scale_mode",
        serialize_with = "serialize_scale_mode"
    )]
    pub default_scale_mode: String,
    #[serde(default)]
    pub hud_pinned: bool,
}

/// Partial field-scoped preference patch so individual clients or UI controls merge only the
/// fields they intentionally modified onto authoritative daemon/disk preferences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreferencesPatch {
    pub display_name: Option<String>,
    pub quic_port: Option<u16>,
    pub discovery_port: Option<u16>,
    pub target_fps: Option<TargetFps>,
    pub default_quality: Option<QualityMode>,
    pub default_resolution: Option<ResolutionPreset>,
    pub clipboard_enabled: Option<bool>,
    pub map_cmd_to_ctrl: Option<bool>,
    pub receive_dir: Option<PathBuf>,
    pub allowed_roots: Option<Vec<PathBuf>>,
    pub theme: Option<String>,
    pub accepting_connections: Option<bool>,
    pub default_scale_mode: Option<String>,
    pub hud_pinned: Option<bool>,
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
            accepting_connections: default_accepting_connections(),
            default_scale_mode: default_scale_mode(),
            hud_pinned: false,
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
            accepting_connections: default_accepting_connections(),
            default_scale_mode: default_scale_mode(),
            hud_pinned: false,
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

    /// Applies only `Some(...)` fields from `patch`, normalizing `default_scale_mode`.
    pub fn apply_patch(&mut self, patch: PreferencesPatch) {
        if let Some(display_name) = patch.display_name {
            self.display_name = display_name;
        }
        if let Some(quic_port) = patch.quic_port {
            self.quic_port = quic_port;
        }
        if let Some(discovery_port) = patch.discovery_port {
            self.discovery_port = discovery_port;
        }
        if let Some(target_fps) = patch.target_fps {
            self.target_fps = target_fps;
        }
        if let Some(default_quality) = patch.default_quality {
            self.default_quality = default_quality;
        }
        if let Some(default_resolution) = patch.default_resolution {
            self.default_resolution = default_resolution;
        }
        if let Some(clipboard_enabled) = patch.clipboard_enabled {
            self.clipboard_enabled = clipboard_enabled;
        }
        if let Some(map_cmd_to_ctrl) = patch.map_cmd_to_ctrl {
            self.map_cmd_to_ctrl = map_cmd_to_ctrl;
        }
        if let Some(receive_dir) = patch.receive_dir {
            self.receive_dir = receive_dir;
        }
        if let Some(allowed_roots) = patch.allowed_roots {
            self.allowed_roots = allowed_roots;
        }
        if let Some(theme) = patch.theme {
            self.theme = theme;
        }
        if let Some(accepting_connections) = patch.accepting_connections {
            self.accepting_connections = accepting_connections;
        }
        if let Some(default_scale_mode) = patch.default_scale_mode {
            self.default_scale_mode = normalize_scale_mode(&default_scale_mode).to_string();
        }
        if let Some(hud_pinned) = patch.hud_pinned {
            self.hud_pinned = hud_pinned;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_preferences_json_defaults_new_fields_and_roundtrips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("preferences.json");

        // Legacy payload missing `accepting_connections`, `default_scale_mode`, and `hud_pinned`.
        let legacy_json = serde_json::json!({
            "display_name": "Legacy Mac",
            "quic_port": 27890,
            "discovery_port": 27891,
            "target_fps": "Fps120",
            "default_quality": "Smooth",
            "default_resolution": "Native",
            "clipboard_enabled": false,
            "map_cmd_to_ctrl": false,
            "receive_dir": dir.path().join("rx"),
            "allowed_roots": [dir.path()],
            "theme": "dark"
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&legacy_json).unwrap()).unwrap();

        let loaded = AppPreferences::load_or_default(&path).expect("load legacy prefs");
        assert_eq!(loaded.display_name, "Legacy Mac");
        assert_eq!(loaded.target_fps, TargetFps::Fps120);
        assert_eq!(loaded.default_quality, QualityMode::Smooth);
        assert_eq!(loaded.default_resolution, ResolutionPreset::Native);
        assert!(!loaded.clipboard_enabled);
        assert!(!loaded.map_cmd_to_ctrl);
        assert_eq!(loaded.theme, "dark");
        assert!(loaded.accepting_connections);
        assert_eq!(loaded.default_scale_mode, "fit");
        assert!(!loaded.hud_pinned);

        let mut updated = loaded;
        updated.accepting_connections = false;
        updated.default_scale_mode = normalize_scale_mode("ACTUAL").to_string();
        updated.hud_pinned = true;
        updated.save(&path).expect("save updated prefs");

        let reloaded = AppPreferences::load_or_default(&path).expect("reload updated prefs");
        assert!(!reloaded.accepting_connections);
        assert_eq!(reloaded.default_scale_mode, "actual");
        assert!(reloaded.hud_pinned);
        assert_eq!(normalize_scale_mode("unexpected"), "fit");
    }

    #[test]
    fn load_or_default_normalizes_scale_mode_from_raw_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("preferences.json");

        let actual_json = serde_json::json!({
            "display_name": "Raw Scale Actual",
            "quic_port": 27890,
            "discovery_port": 27891,
            "target_fps": "Fps60",
            "default_quality": "Auto",
            "default_resolution": "Logical1x",
            "clipboard_enabled": true,
            "map_cmd_to_ctrl": true,
            "receive_dir": dir.path().join("rx"),
            "allowed_roots": [dir.path()],
            "theme": "system",
            "default_scale_mode": "ACTUAL"
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&actual_json).unwrap()).unwrap();
        let loaded_actual = AppPreferences::load_or_default(&path).expect("load ACTUAL scale mode");
        assert_eq!(loaded_actual.default_scale_mode, "actual");

        let bogus_json = serde_json::json!({
            "display_name": "Raw Scale Bogus",
            "quic_port": 27890,
            "discovery_port": 27891,
            "target_fps": "Fps60",
            "default_quality": "Auto",
            "default_resolution": "Logical1x",
            "clipboard_enabled": true,
            "map_cmd_to_ctrl": true,
            "receive_dir": dir.path().join("rx"),
            "allowed_roots": [dir.path()],
            "theme": "system",
            "default_scale_mode": "bogus"
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&bogus_json).unwrap()).unwrap();
        let loaded_bogus = AppPreferences::load_or_default(&path).expect("load bogus scale mode");
        assert_eq!(loaded_bogus.default_scale_mode, "fit");
    }

    #[test]
    fn apply_patch_updates_only_present_fields_and_normalizes_scale_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut prefs = AppPreferences::for_test(dir.path());
        prefs.display_name = "Original".to_string();
        prefs.accepting_connections = false;
        prefs.hud_pinned = false;

        let patch: PreferencesPatch = serde_json::from_value(serde_json::json!({
            "hud_pinned": true,
            "default_scale_mode": "ACTUAL",
            "target_fps": "Fps120"
        }))
        .expect("deserialize partial patch");

        prefs.apply_patch(patch);
        assert_eq!(prefs.display_name, "Original");
        assert!(!prefs.accepting_connections);
        assert!(prefs.hud_pinned);
        assert_eq!(prefs.default_scale_mode, "actual");
        assert_eq!(prefs.target_fps, TargetFps::Fps120);

        prefs.apply_patch(PreferencesPatch {
            default_scale_mode: Some("invalid-mode".to_string()),
            ..Default::default()
        });
        assert_eq!(prefs.default_scale_mode, "fit");
    }

    #[test]
    fn save_normalizes_scale_mode_in_raw_json_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("preferences.json");
        let mut prefs = AppPreferences::for_test(dir.path());

        prefs.default_scale_mode = "ACTUAL".to_string();
        prefs.save(&path).expect("save ACTUAL scale mode");
        let raw_actual: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read raw json"))
                .expect("parse raw json");
        assert_eq!(raw_actual["default_scale_mode"], "actual");

        prefs.default_scale_mode = "bogus".to_string();
        prefs.save(&path).expect("save bogus scale mode");
        let raw_bogus: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read raw json"))
                .expect("parse raw json");
        assert_eq!(raw_bogus["default_scale_mode"], "fit");
    }
}
