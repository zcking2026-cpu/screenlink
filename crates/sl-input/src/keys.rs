use sl_protocol::{MouseButton, PhysicalKeyCode};

use crate::{InputError, InputInjector};

/// Tracks currently pressed physical keys and mouse buttons so session teardown,
/// focus loss, or replacement can cleanly release every stuck key/button.
#[derive(Clone, Debug, Default)]
pub struct PressedKeyTracker {
    keys: Vec<PhysicalKeyCode>,
    buttons: Vec<MouseButton>,
}

impl PressedKeyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_key(&mut self, code: PhysicalKeyCode, pressed: bool) {
        if pressed {
            if !self.keys.contains(&code) {
                self.keys.push(code);
            }
        } else if let Some(pos) = self.keys.iter().position(|&k| k == code) {
            self.keys.remove(pos);
        }
    }

    pub fn on_button(&mut self, button: MouseButton, pressed: bool) {
        if pressed {
            if !self.buttons.contains(&button) {
                self.buttons.push(button);
            }
        } else if let Some(pos) = self.buttons.iter().position(|&b| b == button) {
            self.buttons.remove(pos);
        }
    }

    pub fn pressed_keys(&self) -> &[PhysicalKeyCode] {
        &self.keys
    }

    pub fn pressed_buttons(&self) -> &[MouseButton] {
        &self.buttons
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }

    /// Releases every currently tracked mouse button and physical key in reverse press order.
    /// Always drains internal state even if one injection call fails.
    pub fn release_all(&mut self, injector: &mut dyn InputInjector) -> Result<(), InputError> {
        let buttons = std::mem::take(&mut self.buttons);
        let keys = std::mem::take(&mut self.keys);

        let mut first_err: Option<InputError> = None;
        for button in buttons.into_iter().rev() {
            if let Err(err) = injector.mouse_button(button, false) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        for code in keys.into_iter().rev() {
            if let Err(err) = injector.key_event(code, false) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Maps USB HID Usage Page 0x07 physical key codes (`PhysicalKeyCode(u16)`) to Windows Set 1
/// hardware scan codes `(scancode, is_extended)`.
pub fn hid_to_win_scancode(code: PhysicalKeyCode) -> Option<(u16, bool)> {
    let pair = match code.0 {
        // Letters A..Z (USB HID 0x04..=0x1D)
        0x04 => (0x1E, false), // A
        0x05 => (0x30, false), // B
        0x06 => (0x2E, false), // C
        0x07 => (0x20, false), // D
        0x08 => (0x12, false), // E
        0x09 => (0x21, false), // F
        0x0A => (0x22, false), // G
        0x0B => (0x23, false), // H
        0x0C => (0x17, false), // I
        0x0D => (0x24, false), // J
        0x0E => (0x25, false), // K
        0x0F => (0x26, false), // L
        0x10 => (0x32, false), // M
        0x11 => (0x31, false), // N
        0x12 => (0x18, false), // O
        0x13 => (0x19, false), // P
        0x14 => (0x10, false), // Q
        0x15 => (0x13, false), // R
        0x16 => (0x1F, false), // S
        0x17 => (0x14, false), // T
        0x18 => (0x16, false), // U
        0x19 => (0x2F, false), // V
        0x1A => (0x11, false), // W
        0x1B => (0x2D, false), // X
        0x1C => (0x15, false), // Y
        0x1D => (0x2C, false), // Z

        // Digits 1..0 (USB HID 0x1E..=0x27)
        0x1E => (0x02, false), // 1
        0x1F => (0x03, false), // 2
        0x20 => (0x04, false), // 3
        0x21 => (0x05, false), // 4
        0x22 => (0x06, false), // 5
        0x23 => (0x07, false), // 6
        0x24 => (0x08, false), // 7
        0x25 => (0x09, false), // 8
        0x26 => (0x0A, false), // 9
        0x27 => (0x0B, false), // 0

        // Control & punctuation
        0x28 => (0x1C, false), // Enter
        0x29 => (0x01, false), // Escape
        0x2A => (0x0E, false), // Backspace
        0x2B => (0x0F, false), // Tab
        0x2C => (0x39, false), // Space
        0x2D => (0x0C, false), // Minus
        0x2E => (0x0D, false), // Equal
        0x2F => (0x1A, false), // BracketLeft
        0x30 => (0x1B, false), // BracketRight
        0x31 => (0x2B, false), // Backslash
        0x33 => (0x27, false), // Semicolon
        0x34 => (0x28, false), // Quote
        0x35 => (0x29, false), // Backquote
        0x36 => (0x33, false), // Comma
        0x37 => (0x34, false), // Period
        0x38 => (0x35, false), // Slash
        0x39 => (0x3A, false), // CapsLock

        // Function keys F1..F12
        0x3A => (0x3B, false), // F1
        0x3B => (0x3C, false), // F2
        0x3C => (0x3D, false), // F3
        0x3D => (0x3E, false), // F4
        0x3E => (0x3F, false), // F5
        0x3F => (0x40, false), // F6
        0x40 => (0x41, false), // F7
        0x41 => (0x42, false), // F8
        0x42 => (0x43, false), // F9
        0x43 => (0x44, false), // F10
        0x44 => (0x57, false), // F11
        0x45 => (0x58, false), // F12

        // Navigation cluster
        0x49 => (0x52, true), // Insert
        0x4A => (0x47, true), // Home
        0x4B => (0x49, true), // PageUp
        0x4C => (0x53, true), // Delete
        0x4D => (0x4F, true), // End
        0x4E => (0x51, true), // PageDown
        0x4F => (0x4D, true), // ArrowRight
        0x50 => (0x4B, true), // ArrowLeft
        0x51 => (0x50, true), // ArrowDown
        0x52 => (0x48, true), // ArrowUp

        // Modifiers (USB HID 0xE0..=0xE7)
        0xE0 => (0x1D, false), // LeftControl
        0xE1 => (0x2A, false), // LeftShift
        0xE2 => (0x38, false), // LeftAlt
        0xE3 => (0x5B, true),  // LeftMeta / LWin
        0xE4 => (0x1D, true),  // RightControl
        0xE5 => (0x36, false), // RightShift
        0xE6 => (0x38, true),  // RightAlt
        0xE7 => (0x5C, true),  // RightMeta / RWin
        _ => return None,
    };
    Some(pair)
}

/// Maps USB HID Usage Page 0x07 physical key codes to `enigo::Key` on macOS & Linux.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn hid_to_enigo_key(code: PhysicalKeyCode) -> Option<enigo::Key> {
    use enigo::Key;
    let key = match code.0 {
        0x04..=0x1D => Key::Unicode((b'a' + (code.0 - 0x04) as u8) as char),
        0x1E..=0x26 => Key::Unicode((b'1' + (code.0 - 0x1E) as u8) as char),
        0x27 => Key::Unicode('0'),
        0x28 => Key::Return,
        0x29 => Key::Escape,
        0x2A => Key::Backspace,
        0x2B => Key::Tab,
        0x2C => Key::Space,
        0x2D => Key::Unicode('-'),
        0x2E => Key::Unicode('='),
        0x2F => Key::Unicode('['),
        0x30 => Key::Unicode(']'),
        0x31 => Key::Unicode('\\'),
        0x33 => Key::Unicode(';'),
        0x34 => Key::Unicode('\''),
        0x35 => Key::Unicode('`'),
        0x36 => Key::Unicode(','),
        0x37 => Key::Unicode('.'),
        0x38 => Key::Unicode('/'),
        0x39 => Key::CapsLock,
        0x3A => Key::F1,
        0x3B => Key::F2,
        0x3C => Key::F3,
        0x3D => Key::F4,
        0x3E => Key::F5,
        0x3F => Key::F6,
        0x40 => Key::F7,
        0x41 => Key::F8,
        0x42 => Key::F9,
        0x43 => Key::F10,
        0x44 => Key::F11,
        0x45 => Key::F12,
        0x4A => Key::Home,
        0x4B => Key::PageUp,
        0x4C => Key::Delete,
        0x4D => Key::End,
        0x4E => Key::PageDown,
        0x4F => Key::RightArrow,
        0x50 => Key::LeftArrow,
        0x51 => Key::DownArrow,
        0x52 => Key::UpArrow,
        0xE0 => Key::LControl,
        0xE1 => Key::LShift,
        0xE2 => Key::Alt,
        0xE3 => Key::Meta,
        0xE4 => Key::RControl,
        0xE5 => Key::RShift,
        0xE6 => Key::Alt,
        0xE7 => Key::Meta,
        _ => return None,
    };
    Some(key)
}
