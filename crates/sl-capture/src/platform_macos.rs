use std::process::Command;

use core_graphics::display::CGDisplay;
use sl_protocol::{DisplayInfo, OsKind, PermissionReport, ResolutionPreset};

use crate::{
    bgra_to_rgba_and_downscale, compute_target_dimensions, evaluate_permission_report,
    CaptureError, CapturedFrame, CursorCapturer, CursorSprite, ScreenCapturer,
};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

pub fn check_permissions() -> PermissionReport {
    let screen_recording = unsafe { CGPreflightScreenCaptureAccess() };
    let accessibility = unsafe { AXIsProcessTrusted() };
    evaluate_permission_report(OsKind::MacOS, screen_recording, accessibility, None)
}

pub fn open_permission_settings() -> Result<(), CaptureError> {
    Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn()
        .map_err(|e| CaptureError::Backend(format!("failed to open macOS System Settings: {e}")))?;
    Ok(())
}

pub struct MacosScreenCapturer {
    displays: Vec<DisplayInfo>,
}

impl MacosScreenCapturer {
    pub fn new() -> Result<Self, CaptureError> {
        let mut capturer = Self {
            displays: Vec::new(),
        };
        capturer.refresh_displays()?;
        Ok(capturer)
    }

    fn refresh_displays(&mut self) -> Result<(), CaptureError> {
        let ids = CGDisplay::active_displays()
            .map_err(|code| CaptureError::Backend(format!("CGGetActiveDisplayList failed: {code}")))?;
        let mut out = Vec::with_capacity(ids.len());
        for (idx, cg_id) in ids.into_iter().enumerate() {
            let disp = CGDisplay::new(cg_id);
            let bounds = disp.bounds();
            let logical_width = bounds.size.width.round().max(1.0) as u32;
            let logical_height = bounds.size.height.round().max(1.0) as u32;
            let mode = disp.display_mode();
            let refresh_hz = mode
                .as_ref()
                .map(|m| m.refresh_rate())
                .filter(|&r| r > 0.5)
                .map(|r| r.round() as u32);
            let (width_px, height_px) = match mode {
                Some(mode) if mode.pixel_width() > 0 && mode.pixel_height() > 0 => (
                    (mode.pixel_width() as u32).max(logical_width),
                    (mode.pixel_height() as u32).max(logical_height),
                ),
                _ => (
                    (disp.pixels_wide() as u32).max(logical_width),
                    (disp.pixels_high() as u32).max(logical_height),
                ),
            };
            let scale_factor = (width_px as f32 / logical_width as f32).max(1.0);
            out.push(DisplayInfo {
                id: cg_id,
                name: format!("Display {}", idx + 1),
                width_px,
                height_px,
                logical_width,
                logical_height,
                scale_factor,
                x: bounds.origin.x.round() as i32,
                y: bounds.origin.y.round() as i32,
                is_primary: disp.is_main(),
                refresh_hz,
            });
        }
        self.displays = out;
        Ok(())
    }
}

impl ScreenCapturer for MacosScreenCapturer {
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
        if !unsafe { CGPreflightScreenCaptureAccess() } {
            return Err(CaptureError::PermissionDenied(
                "macOS Screen Recording permission is not granted".into(),
            ));
        }

        let display = self
            .displays
            .iter()
            .find(|d| d.id == display_id)
            .cloned()
            .ok_or(CaptureError::DisplayNotFound(display_id))?;

        let cg_display = CGDisplay::new(display_id);
        let image = cg_display.image().ok_or_else(|| {
            CaptureError::Backend(format!("CGDisplayCreateImage returned None for display {display_id}"))
        })?;

        let src_w = image.width() as u32;
        let src_h = image.height() as u32;
        let bytes_per_row = image.bytes_per_row();
        let data = image.data();
        let raw = data.bytes();

        let row_bytes = (src_w as usize).saturating_mul(4);
        if bytes_per_row < row_bytes
            || raw.len() < (src_h as usize).saturating_mul(bytes_per_row)
        {
            return Err(CaptureError::Backend(format!(
                "unexpected CGImage buffer geometry: {}x{}, bpr={bytes_per_row}, len={}",
                src_w,
                src_h,
                raw.len()
            )));
        }

        let effective_scale = (src_w as f32 / display.logical_width.max(1) as f32)
            .max(display.scale_factor)
            .max(1.0);
        let (dst_w, dst_h) = compute_target_dimensions(
            src_w,
            src_h,
            effective_scale,
            preset,
            controller_max_texture_size,
        );
        let scaled = bgra_to_rgba_and_downscale(raw, bytes_per_row, src_w, src_h, dst_w, dst_h);

        Ok(CapturedFrame {
            display_id,
            width: dst_w,
            height: dst_h,
            rgba: scaled,
        })
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        self.refresh_displays()
    }
}

#[derive(Default)]
pub struct MacosCursorCapturer;

impl MacosCursorCapturer {
    pub fn new() -> Self {
        Self
    }
}

impl CursorCapturer for MacosCursorCapturer {
    fn poll_cursor(&mut self) -> Option<CursorSprite> {
        // CoreGraphics does not expose a pure-C public cursor RGBA bitmap API without
        // private CGS symbols or AppKit main-thread NSCursor access; return None safely.
        None
    }
}
