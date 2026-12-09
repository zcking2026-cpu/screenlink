use sl_protocol::{DisplayInfo, OsKind};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl VirtualDesktopBounds {
    pub fn from_displays(displays: &[DisplayInfo], os: OsKind) -> Self {
        if displays.is_empty() {
            return Self {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            };
        }

        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;

        for d in displays {
            let (w, h) = match os {
                OsKind::MacOS => (d.logical_width.max(1) as i32, d.logical_height.max(1) as i32),
                OsKind::Windows | OsKind::Linux => {
                    (d.width_px.max(1) as i32, d.height_px.max(1) as i32)
                }
            };
            min_x = min_x.min(d.x);
            min_y = min_y.min(d.y);
            max_x = max_x.max(d.x.saturating_add(w));
            max_y = max_y.max(d.y.saturating_add(h));
        }

        Self {
            x: min_x,
            y: min_y,
            width: max_x.saturating_sub(min_x).max(1) as u32,
            height: max_y.saturating_sub(min_y).max(1) as u32,
        }
    }
}

/// Maps normalized display coordinates `(nx, ny)` in `[0.0, 1.0]` to OS-native target coordinates:
/// - **Windows**: `[0..65535]` virtual-desktop coordinates for `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
/// - **macOS**: logical display point coordinates `(display.x + round(nx*(logical_width-1)), ...)`.
/// - **Linux**: physical X11 root coordinates `(display.x + round(nx*(width_px-1)), ...)`.
pub fn map_normalized_to_target_coords(
    os: OsKind,
    display: &DisplayInfo,
    vdesk: VirtualDesktopBounds,
    nx: f32,
    ny: f32,
) -> (i32, i32) {
    let nx = if nx.is_finite() {
        nx.clamp(0.0, 1.0) as f64
    } else {
        0.0
    };
    let ny = if ny.is_finite() {
        ny.clamp(0.0, 1.0) as f64
    } else {
        0.0
    };

    match os {
        OsKind::Windows => {
            let px = display.x as f64 + nx * (display.width_px.saturating_sub(1) as f64);
            let py = display.y as f64 + ny * (display.height_px.saturating_sub(1) as f64);

            let vw = vdesk.width.saturating_sub(1) as f64;
            let vh = vdesk.height.saturating_sub(1) as f64;

            let abs_x = if vw > 0.0 {
                (((px - vdesk.x as f64) / vw) * 65535.0)
                    .round()
                    .clamp(0.0, 65535.0) as i32
            } else {
                0
            };
            let abs_y = if vh > 0.0 {
                (((py - vdesk.y as f64) / vh) * 65535.0)
                    .round()
                    .clamp(0.0, 65535.0) as i32
            } else {
                0
            };
            (abs_x, abs_y)
        }
        OsKind::MacOS => {
            let x = display
                .x
                .saturating_add((nx * (display.logical_width.saturating_sub(1) as f64)).round() as i32);
            let y = display
                .y
                .saturating_add((ny * (display.logical_height.saturating_sub(1) as f64)).round() as i32);
            (x, y)
        }
        OsKind::Linux => {
            let x = display
                .x
                .saturating_add((nx * (display.width_px.saturating_sub(1) as f64)).round() as i32);
            let y = display
                .y
                .saturating_add((ny * (display.height_px.saturating_sub(1) as f64)).round() as i32);
            (x, y)
        }
    }
}
