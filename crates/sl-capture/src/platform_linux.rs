use std::env;
use std::process::Command;

use sl_protocol::{DisplayInfo, OsKind, PermissionReport, ResolutionPreset};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xfixes::ConnectionExt as XfixesExt;
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, ImageFormat};
use x11rb::rust_connection::RustConnection;

use crate::{
    compute_cursor_shape_hash, compute_target_dimensions, downscale_rgba_bilinear,
    evaluate_permission_report, CaptureError, CapturedFrame, CursorCapturer, CursorSprite,
    ScreenCapturer,
};

fn is_wayland_session() -> bool {
    env::var("XDG_SESSION_TYPE")
        .map(|v| v.trim().eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
}

pub fn check_permissions() -> PermissionReport {
    let xdg = env::var("XDG_SESSION_TYPE").ok();
    let has_x11 = !is_wayland_session() && RustConnection::connect(None).is_ok();
    evaluate_permission_report(OsKind::Linux, has_x11, has_x11, xdg.as_deref())
}

pub fn open_permission_settings() -> Result<(), CaptureError> {
    Command::new("xdg-open")
        .arg("settings://")
        .spawn()
        .map_err(|e| CaptureError::Backend(format!("failed to open Linux settings: {e}")))?;
    Ok(())
}

pub struct LinuxX11ScreenCapturer {
    conn: RustConnection,
    screen_num: usize,
    displays: Vec<DisplayInfo>,
}

impl LinuxX11ScreenCapturer {
    pub fn new() -> Result<Self, CaptureError> {
        if is_wayland_session() {
            return Err(CaptureError::WaylandHostUnsupported);
        }
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| CaptureError::Backend(format!("X11 connection failed: {e}")))?;
        let mut capturer = Self {
            conn,
            screen_num,
            displays: Vec::new(),
        };
        capturer.refresh_displays()?;
        Ok(capturer)
    }

    fn refresh_displays(&mut self) -> Result<(), CaptureError> {
        let screen = &self.conn.setup().roots[self.screen_num];
        let root = screen.root;
        let mut found = Vec::new();

        if let Ok(res_cookie) = self.conn.randr_get_screen_resources_current(root) {
            if let Ok(resources) = res_cookie.reply() {
                let primary_output = self
                    .conn
                    .randr_get_output_primary(root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.output)
                    .unwrap_or(0);

                for (idx, &output) in resources.outputs.iter().enumerate() {
                    let Some(out_info) = self
                        .conn
                        .randr_get_output_info(output, resources.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if out_info.crtc == 0 {
                        continue;
                    }
                    let Some(crtc) = self
                        .conn
                        .randr_get_crtc_info(out_info.crtc, resources.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if crtc.width == 0 || crtc.height == 0 {
                        continue;
                    }
                    let name = String::from_utf8_lossy(&out_info.name).to_string();
                    let refresh_hz = resources.modes.iter().find(|m| m.id == crtc.mode).and_then(|m| {
                        let denom = u64::from(m.htotal).saturating_mul(u64::from(m.vtotal));
                        if denom > 0 && m.dot_clock > 0 {
                            let hz = (f64::from(m.dot_clock) / (denom as f64)).round() as u32;
                            (hz > 0).then_some(hz)
                        } else {
                            None
                        }
                    });
                    found.push(DisplayInfo {
                        id: idx as u32,
                        name: if name.is_empty() {
                            format!("X11 Display {}", idx + 1)
                        } else {
                            name
                        },
                        width_px: crtc.width as u32,
                        height_px: crtc.height as u32,
                        logical_width: crtc.width as u32,
                        logical_height: crtc.height as u32,
                        scale_factor: 1.0,
                        x: crtc.x as i32,
                        y: crtc.y as i32,
                        is_primary: output == primary_output,
                        refresh_hz,
                    });
                }
            }
        }

        if found.is_empty() {
            found.push(DisplayInfo {
                id: 0,
                name: "X11 Root".into(),
                width_px: screen.width_in_pixels as u32,
                height_px: screen.height_in_pixels as u32,
                logical_width: screen.width_in_pixels as u32,
                logical_height: screen.height_in_pixels as u32,
                scale_factor: 1.0,
                x: 0,
                y: 0,
                is_primary: true,
                refresh_hz: None,
            });
        } else if !found.iter().any(|d| d.is_primary) {
            found[0].is_primary = true;
        }

        self.displays = found;
        Ok(())
    }
}

impl ScreenCapturer for LinuxX11ScreenCapturer {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError> {
        self.refresh_displays()?;
        Ok(self.displays.clone())
    }

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError> {
        let display = self
            .displays
            .iter()
            .find(|d| d.id == display_id)
            .cloned()
            .ok_or(CaptureError::DisplayNotFound(display_id))?;

        let root = self.conn.setup().roots[self.screen_num].root;
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                root,
                display.x as i16,
                display.y as i16,
                display.width_px as u16,
                display.height_px as u16,
                !0u32,
            )
            .map_err(|e| CaptureError::Backend(format!("X11 GetImage send failed: {e}")))?
            .reply()
            .map_err(|e| CaptureError::Backend(format!("X11 GetImage reply failed: {e}")))?;

        let pixel_count = (display.width_px as usize) * (display.height_px as usize);
        if reply.data.len() < pixel_count * 4 {
            return Err(CaptureError::Backend(format!(
                "unexpected X11 ZPixmap byte count: {} < {}",
                reply.data.len(),
                pixel_count * 4
            )));
        }

        let mut rgba = vec![0u8; pixel_count * 4];
        for (src_px, dst_px) in reply.data[..pixel_count * 4]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgba.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // R
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // B
            dst_px[3] = 255; // A
        }

        let (dst_w, dst_h) = compute_target_dimensions(
            display.width_px,
            display.height_px,
            display.scale_factor,
            preset,
            controller_max_texture_size,
        );
        let scaled = if display.width_px == dst_w as u32 && display.height_px == dst_h as u32 {
            rgba
        } else {
            downscale_rgba_bilinear(&rgba, display.width_px, display.height_px, dst_w, dst_h)
        };

        Ok(CapturedFrame {
            display_id,
            width: dst_w,
            height: dst_h,
            rgba: scaled,
        })
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        if is_wayland_session() {
            return Err(CaptureError::WaylandHostUnsupported);
        }
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| CaptureError::Backend(format!("X11 reconnect failed: {e}")))?;
        self.conn = conn;
        self.screen_num = screen_num;
        self.refresh_displays()
    }
}

pub struct LinuxX11CursorCapturer {
    conn: Option<RustConnection>,
    last_emitted: Option<(bool, [u8; 32])>,
}

impl Default for LinuxX11CursorCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxX11CursorCapturer {
    pub fn new() -> Self {
        let conn = if is_wayland_session() {
            None
        } else {
            RustConnection::connect(None).ok().and_then(|(c, _)| {
                let _ = c.xfixes_query_version(4, 0).ok()?.reply().ok()?;
                Some(c)
            })
        };
        Self {
            conn,
            last_emitted: None,
        }
    }
}

impl CursorCapturer for LinuxX11CursorCapturer {
    fn poll_cursor(&mut self) -> Option<CursorSprite> {
        let conn = self.conn.as_ref()?;
        let reply = conn.xfixes_get_cursor_image().ok()?.reply().ok()?;
        let width = reply.width;
        let height = reply.height;
        let visible = width > 0 && height > 0 && !reply.cursor_image.is_empty();
        let mut rgba = Vec::with_capacity(reply.cursor_image.len() * 4);
        for pixel in &reply.cursor_image {
            let a = ((pixel >> 24) & 0xFF) as u8;
            let r = ((pixel >> 16) & 0xFF) as u8;
            let g = ((pixel >> 8) & 0xFF) as u8;
            let b = (pixel & 0xFF) as u8;
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        let hotspot_x = reply.xhot.min(width.saturating_sub(1));
        let hotspot_y = reply.yhot.min(height.saturating_sub(1));
        let shape_hash =
            compute_cursor_shape_hash(visible, width, height, hotspot_x, hotspot_y, &rgba);
        let key = (visible, shape_hash);
        if self.last_emitted == Some(key) {
            return None;
        }
        self.last_emitted = Some(key);

        Some(CursorSprite {
            shape_hash,
            visible,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
        })
    }
}
