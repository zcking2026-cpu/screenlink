use sl_protocol::{MouseButton, PointerDatagram};

use crate::{InputError, InputInjector};

/// Coordinates unordered QUIC datagram pointer moves against reliable control-stream
/// button/scroll events so late datagrams never jump the cursor backwards and reliable
/// clicks arriving after a newer pointer move restore the newer pointer position immediately.
#[derive(Clone, Debug, Default)]
pub struct PointerSequencer {
    last_mouse_seq: Option<u32>,
    last_pos: Option<(u32, f32, f32)>,
}

impl PointerSequencer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_mouse_seq(&self) -> Option<u32> {
        self.last_mouse_seq
    }

    pub fn last_pos(&self) -> Option<(u32, f32, f32)> {
        self.last_pos
    }

    pub fn reset(&mut self) {
        self.last_mouse_seq = None;
        self.last_pos = None;
    }

    /// Applies a pointer-move datagram if `datagram.input_seq` is strictly newer than the last
    /// applied sequence number. Returns `Ok(true)` if injected, `Ok(false)` if stale/duplicate.
    pub fn apply_move(
        &mut self,
        datagram: &PointerDatagram,
        injector: &mut dyn InputInjector,
    ) -> Result<bool, InputError> {
        if let Some(last_seq) = self.last_mouse_seq {
            if datagram.input_seq <= last_seq {
                return Ok(false);
            }
        }

        injector.move_mouse(datagram.display_id, datagram.nx, datagram.ny)?;
        self.last_mouse_seq = Some(datagram.input_seq);
        self.last_pos = Some((datagram.display_id, datagram.nx, datagram.ny));
        Ok(true)
    }

    /// Moves to the exact reliable click coordinate, injects the button event, and restores the
    /// latest pointer position if a newer move datagram already arrived ahead of this click.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_button(
        &mut self,
        display_id: u32,
        nx: f32,
        ny: f32,
        button: MouseButton,
        pressed: bool,
        input_seq: u32,
        injector: &mut dyn InputInjector,
    ) -> Result<(), InputError> {
        injector.move_mouse(display_id, nx, ny)?;
        injector.mouse_button(button, pressed)?;

        match (self.last_mouse_seq, self.last_pos) {
            (Some(last_seq), Some((last_disp, last_nx, last_ny))) if last_seq > input_seq => {
                injector.move_mouse(last_disp, last_nx, last_ny)?;
            }
            _ => {
                self.last_mouse_seq = Some(input_seq);
                self.last_pos = Some((display_id, nx, ny));
            }
        }
        Ok(())
    }

    /// Moves to the exact reliable scroll coordinate, injects the scroll event, and preserves the
    /// same cross-channel ordering invariant as [`Self::apply_button`].
    #[allow(clippy::too_many_arguments)]
    pub fn apply_scroll(
        &mut self,
        display_id: u32,
        nx: f32,
        ny: f32,
        dx: f32,
        dy: f32,
        input_seq: u32,
        injector: &mut dyn InputInjector,
    ) -> Result<(), InputError> {
        injector.move_mouse(display_id, nx, ny)?;
        injector.mouse_scroll(dx, dy)?;

        match (self.last_mouse_seq, self.last_pos) {
            (Some(last_seq), Some((last_disp, last_nx, last_ny))) if last_seq > input_seq => {
                injector.move_mouse(last_disp, last_nx, last_ny)?;
            }
            _ => {
                self.last_mouse_seq = Some(input_seq);
                self.last_pos = Some((display_id, nx, ny));
            }
        }
        Ok(())
    }
}
