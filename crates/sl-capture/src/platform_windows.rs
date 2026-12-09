use std::ffi::c_void;
use std::mem::size_of;
use std::process::Command;

use sl_protocol::{DisplayInfo, OsKind, PermissionReport, ResolutionPreset};
use tracing::{debug, warn};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, E_ACCESSDENIED, ERROR_ACCESS_DENIED, GetLastError, HMODULE, HWND, LPARAM, RECT, TRUE,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, EnumDisplaySettingsW, GetDC, GetDIBits, GetMonitorInfoW, GetObjectW,
    ReleaseDC, SelectObject, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DEVMODEW,
    DIB_RGB_COLORS, ENUM_CURRENT_SETTINGS, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
    MONITORINFOEXW, SRCCOPY,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS, UOI_NAME,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, ICONINFO, MONITORINFOF_PRIMARY,
};

use crate::{
    bgra_to_rgba_and_downscale, compute_cursor_shape_hash, compute_target_dimensions,
    downscale_rgba_bilinear, evaluate_permission_report, CaptureError, CapturedFrame,
    CursorCapturer, CursorSprite, ScreenCapturer,
};

const DESKTOP_READOBJECTS_FLAG: u32 = 0x0001;

pub fn check_permissions() -> PermissionReport {
    evaluate_permission_report(OsKind::Windows, true, true, None)
}

pub fn open_permission_settings() -> Result<(), CaptureError> {
    Command::new("cmd")
        .args(["/C", "start", "", "ms-settings:privacy"])
        .spawn()
        .map_err(|e| CaptureError::Backend(format!("failed to open Windows settings: {e}")))?;
    Ok(())
}

/// Returns `true` when Windows is currently presenting a secure desktop (UAC prompt, lock screen,
/// Ctrl+Alt+Del) where standard user-session capture APIs are paused.
pub fn is_secure_desktop_active() -> bool {
    unsafe {
        let hdesk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS_FLAG),
        );
        match hdesk {
            Ok(desk) => {
                let mut name_buf = [0u16; 128];
                let mut needed = 0u32;
                let got_name = GetUserObjectInformationW(
                    windows::Win32::Foundation::HANDLE(desk.0),
                    UOI_NAME,
                    Some(name_buf.as_mut_ptr() as *mut c_void),
                    (name_buf.len() * size_of::<u16>()) as u32,
                    Some(&mut needed),
                )
                .is_ok();
                let _ = CloseDesktop(desk);
                if got_name {
                    let len = name_buf
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(name_buf.len());
                    let name = String::from_utf16_lossy(&name_buf[..len]);
                    name.eq_ignore_ascii_case("Winlogon")
                        || name.eq_ignore_ascii_case("Screen-saver")
                } else {
                    false
                }
            }
            Err(err) => {
                err.code() == E_ACCESSDENIED || GetLastError() == ERROR_ACCESS_DENIED
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WinMonitorEntry {
    pub(crate) device_name: String,
    pub(crate) info: DisplayInfo,
    pub(crate) rect: RECT,
}

unsafe extern "system" fn enum_monitor_callback(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let entries = &mut *(lparam.0 as *mut Vec<WinMonitorEntry>);
    let mut mi = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };

    if !GetMonitorInfoW(hmonitor, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
        return TRUE;
    }

    let name_len = mi
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(mi.szDevice.len());
    let device_name = String::from_utf16_lossy(&mi.szDevice[..name_len]);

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

    let (x, y, width_px, height_px) = if has_mode && devmode.dmPelsWidth > 0 && devmode.dmPelsHeight > 0 {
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

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let scale_factor = if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
        && dpi_x >= 48
    {
        dpi_x as f32 / 96.0
    } else {
        1.0
    };

    let logical_width = ((width_px as f32) / scale_factor).round().max(1.0) as u32;
    let logical_height = ((height_px as f32) / scale_factor).round().max(1.0) as u32;
    let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

    let rect = RECT {
        left: x,
        top: y,
        right: x + width_px as i32,
        bottom: y + height_px as i32,
    };

    let refresh_hz = (has_mode && devmode.dmDisplayFrequency > 0).then_some(devmode.dmDisplayFrequency);

    entries.push(WinMonitorEntry {
        device_name: device_name.clone(),
        info: DisplayInfo {
            id: 0,
            name: device_name,
            width_px,
            height_px,
            logical_width,
            logical_height,
            scale_factor,
            x,
            y,
            is_primary,
            refresh_hz,
        },
        rect,
    });

    TRUE
}

pub(crate) fn enumerate_win_monitors() -> Result<Vec<WinMonitorEntry>, CaptureError> {
    let mut entries: Vec<WinMonitorEntry> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_monitor_callback),
            LPARAM(&mut entries as *mut Vec<WinMonitorEntry> as isize),
        )
        .as_bool()
    };
    if !ok && entries.is_empty() {
        return Err(CaptureError::Backend(
            "EnumDisplayMonitors returned no displays".into(),
        ));
    }

    entries.sort_by(|a, b| {
        b.info
            .is_primary
            .cmp(&a.info.is_primary)
            .then_with(|| a.info.x.cmp(&b.info.x))
            .then_with(|| a.info.y.cmp(&b.info.y))
            .then_with(|| a.device_name.cmp(&b.device_name))
    });

    for (idx, entry) in entries.iter_mut().enumerate() {
        entry.info.id = idx as u32;
    }

    Ok(entries)
}

pub(crate) fn find_win_monitor(display_id: u32) -> Result<WinMonitorEntry, CaptureError> {
    let monitors = enumerate_win_monitors()?;
    monitors
        .into_iter()
        .find(|m| m.info.id == display_id)
        .ok_or(CaptureError::DisplayNotFound(display_id))
}

struct DxgiDuplicator {
    display_id: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
}

// Safety: `DxgiDuplicator` COM interfaces are owned exclusively by `WindowsScreenCapturer`
// and accessed sequentially under `&mut self` without cross-thread aliasing.
unsafe impl Send for DxgiDuplicator {}

impl DxgiDuplicator {
    fn create_for_monitor(entry: &WinMonitorEntry) -> Result<Self, CaptureError> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| CaptureError::Backend(format!("CreateDXGIFactory1 failed: {e}")))?;

            let mut adapter_idx = 0u32;
            loop {
                let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => {
                        return Err(CaptureError::Backend(format!(
                            "EnumAdapters1({adapter_idx}) failed: {e}"
                        )));
                    }
                };
                adapter_idx += 1;

                let mut output_idx = 0u32;
                loop {
                    let output: IDXGIOutput = match adapter.EnumOutputs(output_idx) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => {
                            return Err(CaptureError::Backend(format!(
                                "EnumOutputs({output_idx}) failed: {e}"
                            )));
                        }
                    };
                    output_idx += 1;

                    let desc: DXGI_OUTPUT_DESC = match output.GetDesc() {
                        Ok(d) => d,
                        Err(_) => continue,
                    };

                    let out_name_len = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    let out_name = String::from_utf16_lossy(&desc.DeviceName[..out_name_len]);
                    let rects_match = desc.DesktopCoordinates.left == entry.rect.left
                        && desc.DesktopCoordinates.top == entry.rect.top;
                    if out_name != entry.device_name && !rects_match {
                        continue;
                    }

                    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&feature_levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .map_err(|e| {
                        CaptureError::Backend(format!("D3D11CreateDevice failed: {e}"))
                    })?;

                    let device = device.ok_or_else(|| {
                        CaptureError::Backend("D3D11CreateDevice returned null device".into())
                    })?;
                    let context = context.ok_or_else(|| {
                        CaptureError::Backend("D3D11CreateDevice returned null context".into())
                    })?;

                    let output1: IDXGIOutput1 = output.cast().map_err(|e| {
                        CaptureError::Backend(format!("IDXGIOutput1 cast failed: {e}"))
                    })?;

                    let duplication = output1.DuplicateOutput(&device).map_err(|e| {
                        if (e.code() == E_ACCESSDENIED || e.code() == DXGI_ERROR_ACCESS_LOST)
                            && is_secure_desktop_active()
                        {
                            return CaptureError::SecureDesktopPaused;
                        }
                        CaptureError::Backend(format!("DuplicateOutput failed: {e}"))
                    })?;

                    return Ok(Self {
                        display_id: entry.info.id,
                        device,
                        context,
                        duplication,
                        staging: None,
                        staging_w: 0,
                        staging_h: 0,
                    });
                }
            }
        }

        Err(CaptureError::Backend(format!(
            "no DXGI output matched monitor '{}'",
            entry.device_name
        )))
    }

    fn acquire_rgba(
        &mut self,
        scale_factor: f32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<Option<(u16, u16, Vec<u8>)>, CaptureError> {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            match self
                .duplication
                .AcquireNextFrame(8, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e)
                    if e.code() == DXGI_ERROR_ACCESS_LOST
                        || e.code() == E_ACCESSDENIED =>
                {
                    if is_secure_desktop_active() {
                        return Err(CaptureError::SecureDesktopPaused);
                    }
                    return Err(CaptureError::DisplayChanged);
                }
                Err(e)
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED
                        || e.code() == DXGI_ERROR_DEVICE_RESET
                        || e.code() == DXGI_ERROR_SESSION_DISCONNECTED =>
                {
                    return Err(CaptureError::DisplayChanged);
                }
                Err(e) => {
                    return Err(CaptureError::Backend(format!(
                        "AcquireNextFrame failed: {e}"
                    )));
                }
            }

            let copy_result = (|| -> Result<(u16, u16, Vec<u8>), CaptureError> {
                let res = resource.ok_or_else(|| {
                    CaptureError::Backend("AcquireNextFrame returned null resource".into())
                })?;
                let tex: ID3D11Texture2D = res.cast().map_err(|e| {
                    CaptureError::Backend(format!("ID3D11Texture2D cast failed: {e}"))
                })?;

                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                    return Err(CaptureError::Backend(format!(
                        "unsupported DXGI surface format {:?}",
                        desc.Format
                    )));
                }

                if self.staging.is_none()
                    || self.staging_w != desc.Width
                    || self.staging_h != desc.Height
                {
                    let staging_desc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width,
                        Height: desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging_tex: Option<ID3D11Texture2D> = None;
                    self.device
                        .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                        .map_err(|e| {
                            CaptureError::Backend(format!(
                                "CreateTexture2D staging failed: {e}"
                            ))
                        })?;
                    self.staging = staging_tex;
                    self.staging_w = desc.Width;
                    self.staging_h = desc.Height;
                }

                let staging = self.staging.as_ref().ok_or_else(|| {
                    CaptureError::Backend("staging texture missing".into())
                })?;
                self.context.CopyResource(staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| CaptureError::Backend(format!("ID3D11DeviceContext::Map failed: {e}")))?;

                let w = desc.Width as usize;
                let h = desc.Height as usize;
                let pitch = mapped.RowPitch as usize;
                if pitch < w * 4 || h == 0 {
                    self.context.Unmap(staging, 0);
                    return Err(CaptureError::Backend(format!(
                        "DXGI mapped row pitch {pitch} smaller than row width {}",
                        w * 4
                    )));
                }
                let (dst_w, dst_h) = compute_target_dimensions(
                    desc.Width,
                    desc.Height,
                    scale_factor,
                    preset,
                    controller_max_texture_size,
                );
                let src_len = (h - 1).saturating_mul(pitch).saturating_add(w * 4);
                let src_slice = std::slice::from_raw_parts(mapped.pData as *const u8, src_len);
                let rgba =
                    bgra_to_rgba_and_downscale(src_slice, pitch, desc.Width, desc.Height, dst_w, dst_h);

                self.context.Unmap(staging, 0);
                Ok((dst_w, dst_h, rgba))
            })();

            let _ = self.duplication.ReleaseFrame();
            copy_result.map(Some)
        }
    }
}

struct ScreenDcGuard(HDC);
impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

struct MemDcGuard(HDC);
impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);
impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 .0));
            }
        }
    }
}

/// GDI `BitBlt` fallback capture for normal desktops where DXGI Desktop Duplication is
/// unavailable (e.g. RDP, basic display adapter, or first-frame timeout).
fn capture_display_gdi(entry: &WinMonitorEntry) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let w = entry.info.width_px;
    let h = entry.info.height_px;
    if w == 0 || h == 0 {
        return Err(CaptureError::Backend("display has zero dimensions".into()));
    }

    unsafe {
        let screen_dc = ScreenDcGuard(GetDC(HWND::default()));
        if screen_dc.0.is_invalid() {
            return Err(CaptureError::Backend("GetDC(NULL) failed".into()));
        }

        let mem_dc = MemDcGuard(CreateCompatibleDC(screen_dc.0));
        if mem_dc.0.is_invalid() {
            return Err(CaptureError::Backend("CreateCompatibleDC failed".into()));
        }

        let bitmap = BitmapGuard(CreateCompatibleBitmap(screen_dc.0, w as i32, h as i32));
        if bitmap.0.is_invalid() {
            return Err(CaptureError::Backend(
                "CreateCompatibleBitmap failed".into(),
            ));
        }

        let prev = SelectObject(mem_dc.0, HGDIOBJ(bitmap.0 .0));
        let blt_res = BitBlt(
            mem_dc.0,
            0,
            0,
            w as i32,
            h as i32,
            screen_dc.0,
            entry.info.x,
            entry.info.y,
            SRCCOPY | CAPTUREBLT,
        );
        if blt_res.is_err() {
            let _ = SelectObject(mem_dc.0, prev);
            if is_secure_desktop_active() {
                return Err(CaptureError::SecureDesktopPaused);
            }
            return Err(CaptureError::Backend("BitBlt failed".into()));
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc.0,
            bitmap.0,
            0,
            h,
            Some(bgra.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = SelectObject(mem_dc.0, prev);

        if lines == 0 {
            return Err(CaptureError::Backend("GetDIBits failed".into()));
        }

        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2); // BGRA -> RGBA
            px[3] = 255;
        }

        Ok((w, h, bgra))
    }
}

pub struct WindowsScreenCapturer {
    monitors: Vec<WinMonitorEntry>,
    duplicator: Option<DxgiDuplicator>,
    dxgi_unavailable: bool,
    // (display_id, preset, max_tex, dst_w, dst_h, rgba)
    last_frame: Option<(u32, ResolutionPreset, u32, u16, u16, Vec<u8>)>,
}

impl WindowsScreenCapturer {
    pub fn new() -> Result<Self, CaptureError> {
        let monitors = enumerate_win_monitors()?;
        Ok(Self {
            monitors,
            duplicator: None,
            dxgi_unavailable: false,
            last_frame: None,
        })
    }

    fn find_monitor(&self, display_id: u32) -> Result<WinMonitorEntry, CaptureError> {
        self.monitors
            .iter()
            .find(|m| m.info.id == display_id)
            .cloned()
            .ok_or(CaptureError::DisplayNotFound(display_id))
    }
}

impl ScreenCapturer for WindowsScreenCapturer {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError> {
        self.monitors = enumerate_win_monitors()?;
        Ok(self.monitors.iter().map(|m| m.info.clone()).collect())
    }

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError> {
        if is_secure_desktop_active() {
            self.duplicator = None;
            return Err(CaptureError::SecureDesktopPaused);
        }

        let monitor = self.find_monitor(display_id)?;

        if !self.dxgi_unavailable {
            let needs_init = self
                .duplicator
                .as_ref()
                .map(|d| d.display_id != display_id)
                .unwrap_or(true);
            if needs_init {
                self.duplicator = None;
                match DxgiDuplicator::create_for_monitor(&monitor) {
                    Ok(dup) => self.duplicator = Some(dup),
                    Err(CaptureError::SecureDesktopPaused) => {
                        return Err(CaptureError::SecureDesktopPaused);
                    }
                    Err(err) => {
                        warn!(
                            "DXGI Desktop Duplication unavailable ({err}); falling back to GDI BitBlt"
                        );
                        self.dxgi_unavailable = true;
                    }
                }
            }
        }

        let (dst_w, dst_h, rgba) = if let Some(dup) = self.duplicator.as_mut() {
            match dup.acquire_rgba(
                monitor.info.scale_factor,
                preset,
                controller_max_texture_size,
            ) {
                Ok(Some((dw, dh, rgba))) => {
                    self.last_frame = Some((
                        display_id,
                        preset,
                        controller_max_texture_size,
                        dw,
                        dh,
                        rgba.clone(),
                    ));
                    (dw, dh, rgba)
                }
                Ok(None) => {
                    if let Some((cached_id, cached_preset, cached_max, dw, dh, ref rgba)) =
                        self.last_frame
                    {
                        if cached_id == display_id
                            && cached_preset == preset
                            && cached_max == controller_max_texture_size
                        {
                            (dw, dh, rgba.clone())
                        } else {
                            let (src_w, src_h, src_rgba) = capture_display_gdi(&monitor)?;
                            let (dw, dh) = compute_target_dimensions(
                                src_w,
                                src_h,
                                monitor.info.scale_factor,
                                preset,
                                controller_max_texture_size,
                            );
                            let scaled = if src_w == dw as u32 && src_h == dh as u32 {
                                src_rgba
                            } else {
                                downscale_rgba_bilinear(&src_rgba, src_w, src_h, dw, dh)
                            };
                            self.last_frame = Some((
                                display_id,
                                preset,
                                controller_max_texture_size,
                                dw,
                                dh,
                                scaled.clone(),
                            ));
                            (dw, dh, scaled)
                        }
                    } else {
                        let (src_w, src_h, src_rgba) = capture_display_gdi(&monitor)?;
                        let (dw, dh) = compute_target_dimensions(
                            src_w,
                            src_h,
                            monitor.info.scale_factor,
                            preset,
                            controller_max_texture_size,
                        );
                        let scaled = if src_w == dw as u32 && src_h == dh as u32 {
                            src_rgba
                        } else {
                            downscale_rgba_bilinear(&src_rgba, src_w, src_h, dw, dh)
                        };
                        self.last_frame = Some((
                            display_id,
                            preset,
                            controller_max_texture_size,
                            dw,
                            dh,
                            scaled.clone(),
                        ));
                        (dw, dh, scaled)
                    }
                }
                Err(CaptureError::SecureDesktopPaused) => {
                    self.duplicator = None;
                    return Err(CaptureError::SecureDesktopPaused);
                }
                Err(CaptureError::DisplayChanged) => {
                    self.duplicator = None;
                    return Err(CaptureError::DisplayChanged);
                }
                Err(err) => {
                    debug!("DXGI capture failed ({err}), using GDI fallback");
                    self.duplicator = None;
                    self.dxgi_unavailable = true;
                    let (src_w, src_h, src_rgba) = capture_display_gdi(&monitor)?;
                    let (dw, dh) = compute_target_dimensions(
                        src_w,
                        src_h,
                        monitor.info.scale_factor,
                        preset,
                        controller_max_texture_size,
                    );
                    let scaled = if src_w == dw as u32 && src_h == dh as u32 {
                        src_rgba
                    } else {
                        downscale_rgba_bilinear(&src_rgba, src_w, src_h, dw, dh)
                    };
                    (dw, dh, scaled)
                }
            }
        } else {
            let (src_w, src_h, src_rgba) = capture_display_gdi(&monitor)?;
            let (dw, dh) = compute_target_dimensions(
                src_w,
                src_h,
                monitor.info.scale_factor,
                preset,
                controller_max_texture_size,
            );
            let scaled = if src_w == dw as u32 && src_h == dh as u32 {
                src_rgba
            } else {
                downscale_rgba_bilinear(&src_rgba, src_w, src_h, dw, dh)
            };
            (dw, dh, scaled)
        };

        Ok(CapturedFrame {
            display_id,
            width: dst_w,
            height: dst_h,
            rgba,
        })
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        self.duplicator = None;
        self.last_frame = None;
        self.dxgi_unavailable = false;
        if is_secure_desktop_active() {
            return Err(CaptureError::SecureDesktopPaused);
        }
        self.monitors = enumerate_win_monitors()?;
        Ok(())
    }

    fn release_capture_resources(&mut self) {
        self.duplicator = None;
        self.last_frame = None;
    }
}

pub struct WindowsCursorCapturer {
    last_emitted: Option<(bool, [u8; 32])>,
}

impl Default for WindowsCursorCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsCursorCapturer {
    pub fn new() -> Self {
        Self { last_emitted: None }
    }
}

fn read_bitmap_32bpp(dc: HDC, bmp: HBITMAP, width: u32, height: u32) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    let rows = unsafe {
        GetDIBits(
            dc,
            bmp,
            0,
            height,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if rows == 0 {
        None
    } else {
        Some(buf)
    }
}

impl CursorCapturer for WindowsCursorCapturer {
    fn poll_cursor(&mut self) -> Option<CursorSprite> {
        unsafe {
            let mut info = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut info).is_err() {
                return None;
            }

            let visible = (info.flags.0 & CURSOR_SHOWING.0) != 0 && !info.hCursor.is_invalid();
            if !visible {
                let hash = compute_cursor_shape_hash(false, 0, 0, 0, 0, &[]);
                let key = (false, hash);
                if self.last_emitted == Some(key) {
                    return None;
                }
                self.last_emitted = Some(key);
                return Some(CursorSprite {
                    shape_hash: hash,
                    visible: false,
                    width: 0,
                    height: 0,
                    hotspot_x: 0,
                    hotspot_y: 0,
                    rgba: Vec::new(),
                });
            }

            let mut icon_info = ICONINFO::default();
            if GetIconInfo(info.hCursor, &mut icon_info).is_err() {
                return None;
            }
            let color_guard = BitmapGuard(icon_info.hbmColor);
            let mask_guard = BitmapGuard(icon_info.hbmMask);

            let screen_dc = ScreenDcGuard(GetDC(HWND::default()));
            if screen_dc.0.is_invalid() {
                return None;
            }

            let (width, height, rgba) = if !color_guard.0.is_invalid() {
                let mut bm = BITMAP::default();
                if GetObjectW(
                    HGDIOBJ(color_guard.0 .0),
                    size_of::<BITMAP>() as i32,
                    Some(&mut bm as *mut BITMAP as *mut c_void),
                ) == 0
                {
                    return None;
                }
                let w = bm.bmWidth.max(1) as u32;
                let h = bm.bmHeight.unsigned_abs().max(1);
                if w > 512 || h > 512 {
                    return None;
                }
                let mut color = read_bitmap_32bpp(screen_dc.0, color_guard.0, w, h)?;
                let has_alpha = color.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
                if !has_alpha && !mask_guard.0.is_invalid() {
                    if let Some(mask) = read_bitmap_32bpp(screen_dc.0, mask_guard.0, w, h) {
                        for (c_px, m_px) in color
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(mask.as_chunks::<4>().0.iter())
                        {
                            c_px[3] = if m_px[0] == 0 { 255 } else { 0 };
                        }
                    }
                }
                for px in color.as_chunks_mut::<4>().0 {
                    px.swap(0, 2); // BGRA -> RGBA
                }
                (w as u16, h as u16, color)
            } else if !mask_guard.0.is_invalid() {
                // Monochrome cursor (e.g. I-beam): hbmMask has double height (AND top, XOR bottom)
                let mut bm = BITMAP::default();
                if GetObjectW(
                    HGDIOBJ(mask_guard.0 .0),
                    size_of::<BITMAP>() as i32,
                    Some(&mut bm as *mut BITMAP as *mut c_void),
                ) == 0
                {
                    return None;
                }
                let w = bm.bmWidth.max(1) as u32;
                let full_h = bm.bmHeight.unsigned_abs().max(2);
                let h = (full_h / 2).max(1);
                if w > 512 || h > 512 {
                    return None;
                }
                let mask = read_bitmap_32bpp(screen_dc.0, mask_guard.0, w, h * 2)?;
                let plane_bytes = (w as usize) * (h as usize) * 4;
                let and_plane = &mask[..plane_bytes];
                let xor_plane = &mask[plane_bytes..plane_bytes * 2];
                let mut rgba = vec![0u8; plane_bytes];
                for i in 0..(w as usize * h as usize) {
                    let off = i * 4;
                    let and_on = and_plane[off] != 0;
                    let xor_on = xor_plane[off] != 0;
                    match (and_on, xor_on) {
                        (false, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 255]),
                        (false, true) => rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]),
                        (true, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 0]),
                        // Inverted pixels rendered as high-contrast dark stroke
                        (true, true) => rgba[off..off + 4].copy_from_slice(&[32, 32, 32, 255]),
                    }
                }
                (w as u16, h as u16, rgba)
            } else {
                return None;
            };

            let hotspot_x = (icon_info.xHotspot as u16).min(width.saturating_sub(1));
            let hotspot_y = (icon_info.yHotspot as u16).min(height.saturating_sub(1));
            let shape_hash =
                compute_cursor_shape_hash(true, width, height, hotspot_x, hotspot_y, &rgba);
            let key = (true, shape_hash);
            if self.last_emitted == Some(key) {
                return None;
            }
            self.last_emitted = Some(key);

            Some(CursorSprite {
                shape_hash,
                visible: true,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            })
        }
    }
}
