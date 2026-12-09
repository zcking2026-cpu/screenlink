use sl_protocol::{
    DisplayInfo, MouseButton, OsKind, PhysicalKeyCode, ShortcutId, MAX_TEXT_INPUT_BYTES,
};

use crate::{
    coords::{map_normalized_to_target_coords, VirtualDesktopBounds},
    host_capabilities_for_os, InputError, InputInjector, PressedKeyTracker,
};

const MAX_SCROLL_DELTA_PER_EVENT: f32 = 10_000.0;

fn accumulate_axis(acc: &mut f32, delta: f32) -> i32 {
    if !acc.is_finite() {
        *acc = 0.0;
    }
    if !delta.is_finite() {
        *acc = 0.0;
        return 0;
    }
    let clamped = delta.clamp(-MAX_SCROLL_DELTA_PER_EVENT, MAX_SCROLL_DELTA_PER_EVENT);
    let total = *acc + clamped;
    if !total.is_finite() {
        *acc = 0.0;
        return 0;
    }
    let steps = total.trunc();
    let rem = total - steps;
    *acc = if rem.is_finite() { rem } else { 0.0 };
    steps as i32
}

/// Converts wire-protocol scroll deltas (`+dy` = scroll UP, `+dx` = scroll RIGHT) into integer
/// Enigo scroll steps (`+Axis::Vertical` = scroll DOWN, `+Axis::Horizontal` = scroll RIGHT).
///
/// Accumulates fractional sub-notch deltas across events so trackpad / smooth-scroll inputs with
/// `|delta| < 0.5` are preserved instead of rounded away, and resets non-finite inputs safely.
pub fn accumulate_enigo_scroll_steps(
    acc_x: &mut f32,
    acc_y: &mut f32,
    dx: f32,
    dy: f32,
) -> (i32, i32) {
    let steps_x = accumulate_axis(acc_x, dx);
    let steps_y = accumulate_axis(acc_y, -dy);
    (steps_x, steps_y)
}

#[cfg(target_os = "windows")]
mod platform {
    use std::mem::size_of;

    use sl_protocol::{DisplayInfo, MouseButton, OsKind, PhysicalKeyCode, ShortcutId};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, ERROR_ACCESS_DENIED, GetLastError, LPARAM, RECT, TRUE};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW,
        ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
        MOUSEINPUT, VIRTUAL_KEY, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_TAB,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WHEEL_DELTA, XBUTTON1, XBUTTON2,
    };

    use crate::{
        coords::{map_normalized_to_target_coords, VirtualDesktopBounds},
        keys::hid_to_win_scancode,
        InputError,
    };

    pub struct NativeHandle;

    impl NativeHandle {
        pub fn new() -> Result<Self, InputError> {
            Ok(Self)
        }

        fn send_inputs(&self, inputs: &[INPUT]) -> Result<(), InputError> {
            if inputs.is_empty() {
                return Ok(());
            }
            let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
            if sent == inputs.len() as u32 {
                return Ok(());
            }
            let last_err = unsafe { GetLastError() };
            if sent == 0 || last_err == ERROR_ACCESS_DENIED {
                return Err(InputError::ElevationRequired);
            }
            Err(InputError::Backend(format!(
                "SendInput sent {sent}/{} events (last error: {:?})",
                inputs.len(),
                last_err
            )))
        }

        pub fn query_vdesk_bounds(displays: &[DisplayInfo]) -> VirtualDesktopBounds {
            if !displays.is_empty() {
                return VirtualDesktopBounds::from_displays(displays, OsKind::Windows);
            }
            let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
            let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
            let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
            let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
            if w > 0 && h > 0 {
                VirtualDesktopBounds {
                    x,
                    y,
                    width: w as u32,
                    height: h as u32,
                }
            } else {
                VirtualDesktopBounds::from_displays(displays, OsKind::Windows)
            }
        }

        pub fn fallback_displays() -> Vec<DisplayInfo> {
            unsafe extern "system" fn cb(
                hmonitor: HMONITOR,
                _hdc: HDC,
                _rect: *mut RECT,
                lparam: LPARAM,
            ) -> BOOL {
                let list = &mut *(lparam.0 as *mut Vec<DisplayInfo>);
                let mut mi = MONITORINFOEXW {
                    monitorInfo: MONITORINFO {
                        cbSize: size_of::<MONITORINFOEXW>() as u32,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if GetMonitorInfoW(hmonitor, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
                    .as_bool()
                {
                    let mut devmode = DEVMODEW {
                        dmSize: size_of::<DEVMODEW>() as u16,
                        ..Default::default()
                    };
                    let has_mode = EnumDisplaySettingsW(
                        PCWSTR(mi.szDevice.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut devmode,
                    )
                    .as_bool();
                    let (x, y, w, h) = if has_mode
                        && devmode.dmPelsWidth > 0
                        && devmode.dmPelsHeight > 0
                    {
                        let pos = devmode.Anonymous1.Anonymous2.dmPosition;
                        (pos.x, pos.y, devmode.dmPelsWidth, devmode.dmPelsHeight)
                    } else {
                        let r = mi.monitorInfo.rcMonitor;
                        (
                            r.left,
                            r.top,
                            (r.right - r.left).max(1) as u32,
                            (r.bottom - r.top).max(1) as u32,
                        )
                    };
                    list.push(DisplayInfo {
                        id: 0,
                        name: format!("Display {}", list.len() + 1),
                        width_px: w,
                        height_px: h,
                        logical_width: w,
                        logical_height: h,
                        scale_factor: 1.0,
                        x,
                        y,
                        is_primary: (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                        refresh_hz: None,
                    });
                }
                TRUE
            }

            let mut list: Vec<DisplayInfo> = Vec::new();
            unsafe {
                let _ = EnumDisplayMonitors(
                    HDC::default(),
                    None,
                    Some(cb),
                    LPARAM(&mut list as *mut Vec<DisplayInfo> as isize),
                );
            }
            list.sort_by(|a, b| {
                b.is_primary
                    .cmp(&a.is_primary)
                    .then_with(|| a.x.cmp(&b.x))
                    .then_with(|| a.y.cmp(&b.y))
            });
            for (idx, d) in list.iter_mut().enumerate() {
                d.id = idx as u32;
            }
            list
        }

        pub fn move_mouse(
            &mut self,
            display: &DisplayInfo,
            vdesk: VirtualDesktopBounds,
            nx: f32,
            ny: f32,
        ) -> Result<(), InputError> {
            let (abs_x, abs_y) =
                map_normalized_to_target_coords(OsKind::Windows, display, vdesk, nx, ny);
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: abs_x,
                        dy: abs_y,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            self.send_inputs(&[input])
        }

        pub fn mouse_button(
            &mut self,
            button: MouseButton,
            pressed: bool,
        ) -> Result<(), InputError> {
            let (flags, data) = match (button, pressed) {
                (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0u32),
                (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0u32),
                (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0u32),
                (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0u32),
                (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0u32),
                (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0u32),
                (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as u32),
                (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as u32),
                (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as u32),
                (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as u32),
            };
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: data,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            self.send_inputs(&[input])
        }

        pub fn mouse_scroll(&mut self, dx: f32, dy: f32) -> Result<(), InputError> {
            let mut batch = Vec::with_capacity(2);
            if dy.is_finite() && dy.abs() > f32::EPSILON {
                let delta = (dy * WHEEL_DELTA as f32).round() as i32;
                if delta != 0 {
                    batch.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: delta as u32,
                                dwFlags: MOUSEEVENTF_WHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
            }
            if dx.is_finite() && dx.abs() > f32::EPSILON {
                let delta = (dx * WHEEL_DELTA as f32).round() as i32;
                if delta != 0 {
                    batch.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: delta as u32,
                                dwFlags: MOUSEEVENTF_HWHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
            }
            self.send_inputs(&batch)
        }

        pub fn key_event(
            &mut self,
            code: PhysicalKeyCode,
            pressed: bool,
        ) -> Result<(), InputError> {
            let (scancode, extended) = hid_to_win_scancode(code).ok_or_else(|| {
                InputError::Unsupported(format!("unmapped physical key code 0x{:04x}", code.0))
            })?;
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: scancode,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            self.send_inputs(&[input])
        }

        pub fn text_input(&mut self, text: &str) -> Result<(), InputError> {
            let mut batch = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            self.send_inputs(&batch)
        }

        fn vk_input(vk: VIRTUAL_KEY, pressed: bool) -> INPUT {
            let flags = if pressed {
                Default::default()
            } else {
                KEYEVENTF_KEYUP
            };
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        }

        pub fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError> {
            let vk_d = VIRTUAL_KEY(0x44); // 'D'
            let seq: Vec<INPUT> = match shortcut {
                ShortcutId::AltTab => vec![
                    Self::vk_input(VK_LMENU, true),
                    Self::vk_input(VK_TAB, true),
                    Self::vk_input(VK_TAB, false),
                    Self::vk_input(VK_LMENU, false),
                ],
                ShortcutId::CtrlShiftEsc => vec![
                    Self::vk_input(VK_LCONTROL, true),
                    Self::vk_input(VK_LSHIFT, true),
                    Self::vk_input(VK_ESCAPE, true),
                    Self::vk_input(VK_ESCAPE, false),
                    Self::vk_input(VK_LSHIFT, false),
                    Self::vk_input(VK_LCONTROL, false),
                ],
                ShortcutId::WinD => vec![
                    Self::vk_input(VK_LWIN, true),
                    Self::vk_input(vk_d, true),
                    Self::vk_input(vk_d, false),
                    Self::vk_input(VK_LWIN, false),
                ],
                ShortcutId::WinTab => vec![
                    Self::vk_input(VK_LWIN, true),
                    Self::vk_input(VK_TAB, true),
                    Self::vk_input(VK_TAB, false),
                    Self::vk_input(VK_LWIN, false),
                ],
                other => {
                    return Err(InputError::Unsupported(format!(
                        "shortcut {other:?} is unsupported on Windows"
                    )));
                }
            };
            self.send_inputs(&seq)
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod platform {
    use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
    use sl_protocol::{DisplayInfo, MouseButton, OsKind, PhysicalKeyCode, ShortcutId};

    use crate::{
        coords::{map_normalized_to_target_coords, VirtualDesktopBounds},
        keys::hid_to_enigo_key,
        InputError,
    };

    pub struct NativeHandle {
        enigo: Enigo,
    }

    impl NativeHandle {
        pub fn new() -> Result<Self, InputError> {
            let enigo = Enigo::new(&Settings::default())
                .map_err(|e| InputError::Backend(format!("Enigo init failed: {e}")))?;
            Ok(Self { enigo })
        }

        pub fn query_vdesk_bounds(displays: &[DisplayInfo]) -> VirtualDesktopBounds {
            VirtualDesktopBounds::from_displays(displays, OsKind::current())
        }

        pub fn fallback_displays() -> Vec<DisplayInfo> {
            Vec::new()
        }

        pub fn move_mouse(
            &mut self,
            display: &DisplayInfo,
            vdesk: VirtualDesktopBounds,
            nx: f32,
            ny: f32,
        ) -> Result<(), InputError> {
            let (x, y) =
                map_normalized_to_target_coords(OsKind::current(), display, vdesk, nx, ny);
            self.enigo
                .move_mouse(x, y, Coordinate::Abs)
                .map_err(|e| InputError::Backend(format!("move_mouse failed: {e}")))
        }

        pub fn mouse_button(
            &mut self,
            button: MouseButton,
            pressed: bool,
        ) -> Result<(), InputError> {
            let btn = match button {
                MouseButton::Left => Button::Left,
                MouseButton::Right => Button::Right,
                MouseButton::Middle => Button::Middle,
                MouseButton::Back => Button::Back,
                MouseButton::Forward => Button::Forward,
            };
            let dir = if pressed {
                Direction::Press
            } else {
                Direction::Release
            };
            self.enigo
                .button(btn, dir)
                .map_err(|e| InputError::Backend(format!("mouse_button failed: {e}")))
        }

        pub fn mouse_scroll_steps(&mut self, steps_x: i32, steps_y: i32) -> Result<(), InputError> {
            if steps_y != 0 {
                self.enigo
                    .scroll(steps_y, Axis::Vertical)
                    .map_err(|e| InputError::Backend(format!("vertical scroll failed: {e}")))?;
            }
            if steps_x != 0 {
                self.enigo
                    .scroll(steps_x, Axis::Horizontal)
                    .map_err(|e| InputError::Backend(format!("horizontal scroll failed: {e}")))?;
            }
            Ok(())
        }

        pub fn key_event(
            &mut self,
            code: PhysicalKeyCode,
            pressed: bool,
        ) -> Result<(), InputError> {
            let key = hid_to_enigo_key(code).ok_or_else(|| {
                InputError::Unsupported(format!("unmapped physical key code 0x{:04x}", code.0))
            })?;
            let dir = if pressed {
                Direction::Press
            } else {
                Direction::Release
            };
            self.enigo
                .key(key, dir)
                .map_err(|e| InputError::Backend(format!("key_event failed: {e}")))
        }

        pub fn text_input(&mut self, text: &str) -> Result<(), InputError> {
            self.enigo
                .text(text)
                .map_err(|e| InputError::Backend(format!("text_input failed: {e}")))
        }

        fn send_combo(&mut self, modifiers: &[Key], key: Option<Key>) -> Result<(), InputError> {
            for &m in modifiers {
                self.enigo
                    .key(m, Direction::Press)
                    .map_err(|e| InputError::Backend(format!("shortcut press failed: {e}")))?;
            }
            if let Some(k) = key {
                self.enigo
                    .key(k, Direction::Click)
                    .map_err(|e| InputError::Backend(format!("shortcut click failed: {e}")))?;
            }
            for &m in modifiers.iter().rev() {
                self.enigo
                    .key(m, Direction::Release)
                    .map_err(|e| InputError::Backend(format!("shortcut release failed: {e}")))?;
            }
            Ok(())
        }

        pub fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError> {
            match (OsKind::current(), shortcut) {
                (OsKind::MacOS, ShortcutId::CmdTab) => self.send_combo(&[Key::Meta], Some(Key::Tab)),
                (OsKind::MacOS, ShortcutId::CmdSpace) => {
                    self.send_combo(&[Key::Meta], Some(Key::Space))
                }
                (OsKind::MacOS, ShortcutId::CtrlUp) => {
                    self.send_combo(&[Key::Control], Some(Key::UpArrow))
                }
                (OsKind::Linux, ShortcutId::AltTab) => self.send_combo(&[Key::Alt], Some(Key::Tab)),
                (OsKind::Linux, ShortcutId::Super) => self.send_combo(&[], Some(Key::Meta)),
                (_, other) => Err(InputError::Unsupported(format!(
                    "shortcut {other:?} is unsupported on {:?}",
                    OsKind::current()
                ))),
            }
        }
    }
}

/// Cross-platform native OS input injector:
/// - Windows: Win32 `SendInput` (`MOUSEEVENTF_VIRTUALDESK`, scan codes, `KEYEVENTF_UNICODE`, UIPI detection).
/// - macOS / Linux (X11-only via `x11rb`): `enigo`.
pub struct EnigoInjector {
    native: platform::NativeHandle,
    displays: Vec<DisplayInfo>,
    tracker: PressedKeyTracker,
    #[cfg(not(target_os = "windows"))]
    scroll_acc_x: f32,
    #[cfg(not(target_os = "windows"))]
    scroll_acc_y: f32,
}

impl EnigoInjector {
    pub fn new() -> Result<Self, InputError> {
        let displays = platform::NativeHandle::fallback_displays();
        Self::with_displays(displays)
    }

    pub fn with_displays(displays: Vec<DisplayInfo>) -> Result<Self, InputError> {
        Ok(Self {
            native: platform::NativeHandle::new()?,
            displays,
            tracker: PressedKeyTracker::new(),
            #[cfg(not(target_os = "windows"))]
            scroll_acc_x: 0.0,
            #[cfg(not(target_os = "windows"))]
            scroll_acc_y: 0.0,
        })
    }

    pub fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.displays = displays;
    }

    fn resolve_display(&mut self, display_id: u32) -> Result<DisplayInfo, InputError> {
        if let Some(d) = self.displays.iter().find(|d| d.id == display_id) {
            return Ok(d.clone());
        }
        let refreshed = platform::NativeHandle::fallback_displays();
        if !refreshed.is_empty() {
            self.displays = refreshed;
            if let Some(d) = self.displays.iter().find(|d| d.id == display_id) {
                return Ok(d.clone());
            }
        }
        self.displays
            .first()
            .cloned()
            .ok_or_else(|| InputError::Backend(format!("unknown display id {display_id}")))
    }

    /// Exposed helper for computing target coordinates against currently cached displays.
    pub fn target_coords_for(&self, display_id: u32, nx: f32, ny: f32) -> Option<(i32, i32)> {
        let display = self.displays.iter().find(|d| d.id == display_id)?;
        let vdesk = VirtualDesktopBounds::from_displays(&self.displays, OsKind::current());
        Some(map_normalized_to_target_coords(
            OsKind::current(),
            display,
            vdesk,
            nx,
            ny,
        ))
    }
}

impl InputInjector for EnigoInjector {
    fn move_mouse(&mut self, display_id: u32, nx: f32, ny: f32) -> Result<(), InputError> {
        let display = self.resolve_display(display_id)?;
        let vdesk = platform::NativeHandle::query_vdesk_bounds(&self.displays);
        self.native.move_mouse(&display, vdesk, nx, ny)
    }

    fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        self.native.mouse_button(button, pressed)?;
        self.tracker.on_button(button, pressed);
        Ok(())
    }

    fn mouse_scroll(&mut self, dx: f32, dy: f32) -> Result<(), InputError> {
        #[cfg(target_os = "windows")]
        {
            self.native.mouse_scroll(dx, dy)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let (steps_x, steps_y) = accumulate_enigo_scroll_steps(
                &mut self.scroll_acc_x,
                &mut self.scroll_acc_y,
                dx,
                dy,
            );
            self.native.mouse_scroll_steps(steps_x, steps_y)
        }
    }

    fn key_event(&mut self, code: PhysicalKeyCode, pressed: bool) -> Result<(), InputError> {
        self.native.key_event(code, pressed)?;
        self.tracker.on_key(code, pressed);
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<(), InputError> {
        if text.len() > MAX_TEXT_INPUT_BYTES {
            return Err(InputError::Unsupported(format!(
                "text input length {} exceeds limit {}",
                text.len(),
                MAX_TEXT_INPUT_BYTES
            )));
        }
        self.native.text_input(text)
    }

    fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError> {
        let caps = host_capabilities_for_os(OsKind::current());
        if !caps.supported_shortcuts.contains(&shortcut) {
            return Err(InputError::Unsupported(format!(
                "shortcut {shortcut:?} is not supported on {:?}",
                OsKind::current()
            )));
        }
        self.native.send_shortcut(shortcut)
    }

    fn release_all_keys(&mut self) -> Result<(), InputError> {
        let buttons: Vec<MouseButton> = self.tracker.pressed_buttons().to_vec();
        let keys: Vec<PhysicalKeyCode> = self.tracker.pressed_keys().to_vec();
        self.tracker.clear();

        let mut first_err: Option<InputError> = None;
        for button in buttons.into_iter().rev() {
            if let Err(err) = self.native.mouse_button(button, false) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        for code in keys.into_iter().rev() {
            if let Err(err) = self.native.key_event(code, false) {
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

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        EnigoInjector::update_displays(self, displays);
    }
}
