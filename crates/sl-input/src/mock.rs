use std::sync::{Arc, Mutex};

use sl_protocol::{DisplayInfo, MouseButton, OsKind, PhysicalKeyCode, ShortcutId};

use crate::{map_normalized_to_target_coords, InputError, InputInjector, VirtualDesktopBounds};

#[derive(Clone, Debug, PartialEq)]
pub enum InjectedEvent {
    MoveMouse {
        display_id: u32,
        nx: f32,
        ny: f32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseScroll {
        dx: f32,
        dy: f32,
    },
    Key {
        code: PhysicalKeyCode,
        pressed: bool,
    },
    TextInput(String),
    Shortcut(ShortcutId),
    ReleaseAllKeys,
}

#[derive(Clone, Debug, Default)]
pub struct MockInjector {
    events: Vec<InjectedEvent>,
    displays: Vec<DisplayInfo>,
    mapped_moves: Vec<(u32, i32, i32)>,
    pub simulate_elevation_error: bool,
}

impl MockInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_simulate_elevation_error(&mut self, value: bool) {
        self.simulate_elevation_error = value;
    }

    pub fn events(&self) -> &[InjectedEvent] {
        &self.events
    }

    pub fn displays(&self) -> &[DisplayInfo] {
        &self.displays
    }

    pub fn mapped_moves(&self) -> &[(u32, i32, i32)] {
        &self.mapped_moves
    }

    pub fn clear(&mut self) {
        self.events.clear();
        self.mapped_moves.clear();
    }

    fn check_elevation(&self) -> Result<(), InputError> {
        if self.simulate_elevation_error {
            Err(InputError::ElevationRequired)
        } else {
            Ok(())
        }
    }
}

impl InputInjector for MockInjector {
    fn move_mouse(&mut self, display_id: u32, nx: f32, ny: f32) -> Result<(), InputError> {
        self.check_elevation()?;
        if let Some(display) = self.displays.iter().find(|d| d.id == display_id) {
            let vdesk = VirtualDesktopBounds::from_displays(&self.displays, OsKind::current());
            let (tx, ty) =
                map_normalized_to_target_coords(OsKind::current(), display, vdesk, nx, ny);
            self.mapped_moves.push((display_id, tx, ty));
        }
        self.events
            .push(InjectedEvent::MoveMouse { display_id, nx, ny });
        Ok(())
    }

    fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        self.check_elevation()?;
        self.events
            .push(InjectedEvent::MouseButton { button, pressed });
        Ok(())
    }

    fn mouse_scroll(&mut self, dx: f32, dy: f32) -> Result<(), InputError> {
        self.check_elevation()?;
        self.events.push(InjectedEvent::MouseScroll { dx, dy });
        Ok(())
    }

    fn key_event(&mut self, code: PhysicalKeyCode, pressed: bool) -> Result<(), InputError> {
        self.check_elevation()?;
        self.events.push(InjectedEvent::Key { code, pressed });
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<(), InputError> {
        self.check_elevation()?;
        self.events.push(InjectedEvent::TextInput(text.to_string()));
        Ok(())
    }

    fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError> {
        self.check_elevation()?;
        self.events.push(InjectedEvent::Shortcut(shortcut));
        Ok(())
    }

    fn release_all_keys(&mut self) -> Result<(), InputError> {
        self.events.push(InjectedEvent::ReleaseAllKeys);
        Ok(())
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.displays = displays;
    }
}

impl InputInjector for Arc<Mutex<MockInjector>> {
    fn move_mouse(&mut self, display_id: u32, nx: f32, ny: f32) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .move_mouse(display_id, nx, ny)
    }

    fn mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .mouse_button(button, pressed)
    }

    fn mouse_scroll(&mut self, dx: f32, dy: f32) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .mouse_scroll(dx, dy)
    }

    fn key_event(&mut self, code: PhysicalKeyCode, pressed: bool) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .key_event(code, pressed)
    }

    fn text_input(&mut self, text: &str) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .text_input(text)
    }

    fn send_shortcut(&mut self, shortcut: ShortcutId) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .send_shortcut(shortcut)
    }

    fn release_all_keys(&mut self) -> Result<(), InputError> {
        self.lock()
            .map_err(|e| InputError::Backend(e.to_string()))?
            .release_all_keys()
    }

    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        if let Ok(mut guard) = self.lock() {
            guard.update_displays(displays);
        }
    }
}
