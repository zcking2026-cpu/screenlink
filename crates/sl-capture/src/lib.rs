pub mod hw_video;
pub mod mock;
pub mod scale;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub mod hw_stub;
#[cfg(any(target_os = "windows", target_os = "macos"))]
#[allow(dead_code)]
pub mod hw_stub;

#[cfg(target_os = "macos")]
pub mod hw_macos;
#[cfg(target_os = "windows")]
pub mod hw_windows;

#[cfg(target_os = "linux")]
pub mod platform_linux;
#[cfg(target_os = "macos")]
pub mod platform_macos;
#[cfg(target_os = "windows")]
pub mod platform_windows;

use sha2::{Digest, Sha256};
use sl_protocol::{DisplayInfo, OsKind, PermissionReport, ResolutionPreset, VideoCodecKind};

pub use hw_video::{
    build_avcc_record, build_synthetic_avcc, build_synthetic_avcc_frame, build_synthetic_sps_nal,
    ensure_avcc_zero_reorder_vui, ensure_sps_zero_reorder_vui, mode_fits_caps,
    normalize_avcc_length_size_to_4, parse_avcc_sps_info, parse_sps_rbsp, profile_matches_accepted,
    split_annex_b_nals, sps_has_zero_reorder_guarantee, strip_emulation_prevention_bytes,
    validate_avcc_payload, AvccNormalizer, DiscontinuityGate, HwEncodedFrame, HwVideoConfig,
    HwVideoEncoderSession, HwVideoError, MockHwAction, MockHwVideoEncoder, MockHwVideoHandle,
    SpsInfo,
};
pub use mock::{MockCapturer, MockCursorCapturer};
pub use scale::{bgra_to_rgba_and_downscale, compute_target_dimensions, downscale_rgba_bilinear};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedFrame {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorSprite {
    pub shape_hash: [u8; 32],
    pub visible: bool,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("screen capture paused on secure desktop")]
    SecureDesktopPaused,
    #[error("display topology or mode changed")]
    DisplayChanged,
    #[error("screen capture permission denied: {0}")]
    PermissionDenied(String),
    #[error("Wayland host capture is unsupported in v1; use an X11 session to host")]
    WaylandHostUnsupported,
    #[error("display not found: {0}")]
    DisplayNotFound(u32),
    #[error("capture backend error: {0}")]
    Backend(String),
}

pub trait ScreenCapturer: Send {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError>;

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError>;

    fn recreate(&mut self) -> Result<(), CaptureError>;

    /// Releases exclusive OS capture handles (such as Windows `IDXGIOutputDuplication`) before a
    /// native hardware encoder session acquires the same display output.
    fn release_capture_resources(&mut self) {}
}

pub trait CursorCapturer: Send {
    fn poll_cursor(&mut self) -> Option<CursorSprite>;
}

pub fn compute_cursor_shape_hash(
    visible: bool,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update([u8::from(visible)]);
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update(hotspot_x.to_le_bytes());
    hasher.update(hotspot_y.to_le_bytes());
    hasher.update(rgba);
    hasher.finalize().into()
}

pub fn evaluate_permission_report(
    os: OsKind,
    screen_recording: bool,
    accessibility: bool,
    xdg_session_type: Option<&str>,
) -> PermissionReport {
    match os {
        OsKind::MacOS => {
            let guidance = match (screen_recording, accessibility) {
                (true, true) => None,
                (false, false) => Some(
                    "Grant Screen Recording and Accessibility permissions in System Settings > Privacy & Security, then recheck permissions."
                        .to_string(),
                ),
                (false, true) => Some(
                    "Grant Screen Recording permission in System Settings > Privacy & Security > Screen Recording, then recheck permissions."
                        .to_string(),
                ),
                (true, false) => Some(
                    "Grant Accessibility permission in System Settings > Privacy & Security > Accessibility to allow remote keyboard and mouse control."
                        .to_string(),
                ),
            };
            PermissionReport {
                screen_recording_granted: screen_recording,
                accessibility_granted: accessibility,
                wayland_host_blocked: false,
                guidance,
            }
        }
        OsKind::Linux => {
            let wayland_host_blocked = xdg_session_type
                .map(|v| v.trim().eq_ignore_ascii_case("wayland"))
                .unwrap_or(false);
            if wayland_host_blocked {
                PermissionReport {
                    screen_recording_granted: false,
                    accessibility_granted: false,
                    wayland_host_blocked: true,
                    guidance: Some(
                        "Linux Wayland host sessions are unsupported in v1; log in with an X11/Xorg session to host this screen. Controller mode remains available."
                            .to_string(),
                    ),
                }
            } else {
                let guidance = if !screen_recording || !accessibility {
                    Some(
                        "X11 display capture or input access is unavailable; verify DISPLAY and X11 session permissions."
                            .to_string(),
                    )
                } else {
                    None
                };
                PermissionReport {
                    screen_recording_granted: screen_recording,
                    accessibility_granted: accessibility,
                    wayland_host_blocked: false,
                    guidance,
                }
            }
        }
        OsKind::Windows => {
            let guidance = if !screen_recording || !accessibility {
                Some(
                    "Desktop capture or input injection is currently restricted on this Windows session."
                        .to_string(),
                )
            } else {
                None
            };
            PermissionReport {
                screen_recording_granted: screen_recording,
                accessibility_granted: accessibility,
                wayland_host_blocked: false,
                guidance,
            }
        }
    }
}

pub fn check_platform_permissions() -> PermissionReport {
    #[cfg(target_os = "windows")]
    {
        platform_windows::check_permissions()
    }
    #[cfg(target_os = "macos")]
    {
        platform_macos::check_permissions()
    }
    #[cfg(target_os = "linux")]
    {
        platform_linux::check_permissions()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        evaluate_permission_report(OsKind::current(), false, false, None)
    }
}

pub fn open_os_permission_settings() -> Result<(), CaptureError> {
    #[cfg(target_os = "windows")]
    {
        platform_windows::open_permission_settings()
    }
    #[cfg(target_os = "macos")]
    {
        platform_macos::open_permission_settings()
    }
    #[cfg(target_os = "linux")]
    {
        platform_linux::open_permission_settings()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err(CaptureError::Backend(
            "opening OS permission settings is unsupported on this platform".into(),
        ))
    }
}

pub fn default_platform_capturer() -> Result<Box<dyn ScreenCapturer>, CaptureError> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(platform_windows::WindowsScreenCapturer::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(platform_macos::MacosScreenCapturer::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(platform_linux::LinuxX11ScreenCapturer::new()?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err(CaptureError::Backend(
            "unsupported platform for screen capture".into(),
        ))
    }
}

pub fn default_platform_cursor_capturer() -> Box<dyn CursorCapturer> {
    #[cfg(target_os = "windows")]
    {
        Box::new(platform_windows::WindowsCursorCapturer::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(platform_macos::MacosCursorCapturer::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(platform_linux::LinuxX11CursorCapturer::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Box::new(MockCursorCapturer::new())
    }
}

pub fn probe_supported_hw_codecs() -> Vec<VideoCodecKind> {
    #[cfg(target_os = "windows")]
    {
        hw_windows::probe_supported_hw_codecs()
    }
    #[cfg(target_os = "macos")]
    {
        hw_macos::probe_supported_hw_codecs()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        hw_stub::probe_supported_hw_codecs()
    }
}

pub fn create_hw_video_encoder(
    config: HwVideoConfig,
) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> {
    #[cfg(target_os = "windows")]
    {
        hw_windows::create_hw_video_encoder(config)
    }
    #[cfg(target_os = "macos")]
    {
        hw_macos::create_hw_video_encoder(config)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        hw_stub::create_hw_video_encoder(config)
    }
}
