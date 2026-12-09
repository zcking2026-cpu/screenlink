pub mod coords;
pub mod enigo_backend;
pub mod keys;
pub mod mock;
pub mod sequencer;

use sl_protocol::{DisplayInfo, HostCapabilities, MouseButton, OsKind, PhysicalKeyCode, ShortcutId};

pub use coords::{map_normalized_to_target_coords, VirtualDesktopBounds};
pub use enigo_backend::{accumulate_enigo_scroll_steps, EnigoInjector};
pub use keys::PressedKeyTracker;
pub use mock::{InjectedEvent, MockInjector};
pub use sequencer::PointerSequencer;

/// Returns the supported host input capabilities and OS-native shortcuts for `os`.
///
/// Defined as a free function (rather than an inherent `impl` on `sl_protocol::HostCapabilities`)
/// to respect Rust's orphan rules and keep `sl-protocol` dependency-free.
pub fn host_capabilities_for_os(os: OsKind) -> HostCapabilities {
    let supported_shortcuts = match os {
        OsKind::Windows => vec![
            ShortcutId::AltTab,
            ShortcutId::CtrlShiftEsc,
            ShortcutId::WinD,
            ShortcutId::WinTab,
        ],
        OsKind::MacOS => vec![
            ShortcutId::CmdTab,
            ShortcutId::CmdSpace,
            ShortcutId::CtrlUp,
        ],
        OsKind::Linux => vec![ShortcutId::AltTab, ShortcutId::Super],
    };

    HostCapabilities {
        supported_shortcuts,
        supports_cursor_shape: true,
        supports_unicode_text: true,
        supported_hw_codecs: Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("input injection blocked by elevated window (elevation required)")]
    ElevationRequired,
    #[error("unsupported input operation: {0}")]
    Unsupported(String),
    #[error("input backend error: {0}")]
    Backend(String),
}

pub trait InputInjector: Send {
    fn move_mouse(&mut self, display_id: u32, nx: f32, ny: f32) -> Result<(), InputError>;
    fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError>;
    fn mouse_scroll(&mut self, dx: f32, dy: f32) -> Result<(), InputError>;
    fn key_event(&mut self, code: PhysicalKeyCode, pressed: bool) -> Result<(), InputError>;
    fn text_input(&mut self, text: &str) -> Result<(), InputError>;
    fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError>;
    fn release_all_keys(&mut self) -> Result<(), InputError>;
    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}
