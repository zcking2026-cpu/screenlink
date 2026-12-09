use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sl_protocol::{AvcProfileSpec, VideoCodecKind};
use tracing::{debug, trace, warn};
use windows::core::{implement, HRESULT, IUnknown, Interface, PWSTR, VARIANT};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, E_NOTIMPL, HANDLE, HMODULE, RECT, RPC_E_CHANGED_MODE, S_FALSE,
    S_OK,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTPUT_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_ConstrainedBase, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main, ICodecAPI, IMFActivate, IMFAsyncCallback, IMFAsyncCallback_Impl,
    IMFAsyncResult, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTrackedSample, IMFTransform, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateVideoSampleFromSurface, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MFASYNC_CALLBACK_QUEUE_MULTITHREADED, MFASYNC_FAST_IO_PROCESSING_CALLBACK,
    MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT,
    MF_EVENT_TYPE, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimerEx, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

use crate::hw_video::{
    AvccNormalizer, DiscontinuityGate, HwEncodedFrame, HwVideoConfig, HwVideoEncoderSession,
    HwVideoError,
};
use crate::platform_windows::{find_win_monitor, is_secure_desktop_active, WinMonitorEntry};

/// Number of GPU NV12 surfaces in the lease-tracked encoder input pool.
pub const NV12_POOL_SLOTS: usize = 6;

const OUTPUT_CHANNEL_CAPACITY: usize = 10;

/// Per-thread high-resolution Windows waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// preventing Windows' default 15.625 ms timer quantization from capping 60–165 Hz frame pacing
/// and async MFT event polling without globally altering OS power policy.
struct HighResWaitableTimer {
    handle: Option<HANDLE>,
}

impl HighResWaitableTimer {
    fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
        };
        Self { handle }
    }

    fn sleep(&self, dur: Duration) {
        if dur.is_zero() {
            return;
        }
        if let Some(h) = self.handle {
            // Negative relative time in 100-nanosecond intervals.
            let hns = (dur.as_nanos() / 100).max(1).min(i64::MAX as u128) as i64;
            let due_time = -hns;
            let armed = unsafe { SetWaitableTimerEx(h, &due_time, 0, None, None, None, 0).is_ok() };
            if armed {
                unsafe {
                    let _ = WaitForSingleObject(h, INFINITE);
                }
                return;
            }
        }
        thread::sleep(dur);
    }
}

impl Drop for HighResWaitableTimer {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Classifies DXGI capture/duplication HRESULTs strictly per ScreenLink's Windows contract:
/// - When `secure_desktop_active == true`, `E_ACCESSDENIED` and `DXGI_ERROR_ACCESS_LOST` map to
///   `HwVideoError::SecureDesktopPaused`.
/// - When `secure_desktop_active == false`, BOTH `E_ACCESSDENIED` and `DXGI_ERROR_ACCESS_LOST`
///   (alongside device removal/reset and session disconnect) map to `HwVideoError::DisplayChanged`.
pub fn classify_dxgi_error(code: HRESULT, secure_desktop_active: bool) -> HwVideoError {
    if code == E_ACCESSDENIED || code == DXGI_ERROR_ACCESS_LOST {
        if secure_desktop_active {
            return HwVideoError::SecureDesktopPaused;
        }
        return HwVideoError::DisplayChanged;
    }
    if code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_SESSION_DISCONNECTED
    {
        return HwVideoError::DisplayChanged;
    }
    HwVideoError::EncoderFailed(format!("DXGI error 0x{:08X}", code.0 as u32))
}

/// Scoped RAII guard pairing `CoInitializeEx(COINIT_MULTITHREADED)` + `MFStartup` with
/// symmetric `MFShutdown` + `CoUninitialize` in reverse order on drop.
///
/// Must always be declared *after* any COM/MF objects in owning structs so COM references are
/// released strictly before `MFShutdown` and `CoUninitialize`.
pub struct ComMfGuard {
    mf_started: bool,
    com_uninit: bool,
}

impl ComMfGuard {
    pub fn init() -> Result<Self, HwVideoError> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_uninit = if hr == S_OK || hr == S_FALSE {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(HwVideoError::EncoderFailed(format!(
                    "CoInitializeEx failed: 0x{:08X}",
                    hr.0 as u32
                )));
            };

            if let Err(err) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                if com_uninit {
                    CoUninitialize();
                }
                return Err(HwVideoError::EncoderFailed(format!(
                    "MFStartup failed: {err}"
                )));
            }

            Ok(Self {
                mf_started: true,
                com_uninit,
            })
        }
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_started {
                let _ = MFShutdown();
                self.mf_started = false;
            }
            if self.com_uninit {
                CoUninitialize();
                self.com_uninit = false;
            }
        }
    }
}

struct MftActivateList {
    ptr: *mut Option<IMFActivate>,
    count: usize,
}

impl MftActivateList {
    fn enumerate_hw_h264() -> Result<Self, HwVideoError> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input_info),
                Some(&output_info),
                &mut raw_ptr,
                &mut count,
            )
            .map_err(|e| HwVideoError::EncoderFailed(format!("MFTEnumEx failed: {e}")))?;
        }

        Ok(Self {
            ptr: raw_ptr,
            count: count as usize,
        })
    }

    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.count) }
        }
    }
}

impl Drop for MftActivateList {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.ptr.add(i));
                }
                CoTaskMemFree(Some(self.ptr as *const c_void));
            }
            self.ptr = std::ptr::null_mut();
            self.count = 0;
        }
    }
}

fn read_activate_friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut pwstr = PWSTR::null();
        let mut len = 0u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let slice = std::slice::from_raw_parts(pwstr.0, len as usize);
            let name = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            name
        } else {
            "Unknown Hardware H.264 MFT".to_string()
        }
    }
}

/// Probes whether this Windows host exposes an activatable hardware H.264 Media Foundation
/// encoder MFT (e.g. NVIDIA NVENC, AMD AMF, or Intel QSV).
pub fn probe_supported_hw_codecs() -> Vec<VideoCodecKind> {
    let _guard = match ComMfGuard::init() {
        Ok(g) => g,
        Err(err) => {
            debug!("probe_supported_hw_codecs: COM/MF init failed: {err}");
            return Vec::new();
        }
    };

    let activates = match MftActivateList::enumerate_hw_h264() {
        Ok(list) => list,
        Err(err) => {
            debug!("probe_supported_hw_codecs: {err}");
            return Vec::new();
        }
    };

    for activate in activates.as_slice().iter().flatten() {
        let name = read_activate_friendly_name(activate);
        match unsafe { activate.ActivateObject::<IMFTransform>() } {
            Ok(mft) => {
                debug!("probe_supported_hw_codecs: activated hardware MFT '{name}'");
                drop(mft);
                unsafe {
                    let _ = activate.ShutdownObject();
                }
                drop(activates);
                return vec![VideoCodecKind::H264];
            }
            Err(err) => {
                debug!("probe_supported_hw_codecs: candidate '{name}' failed to activate: {err}");
            }
        }
    }

    Vec::new()
}

struct SlotPoolState {
    free_slots: VecDeque<usize>,
    leased: Vec<bool>,
}

/// Lease-tracked free-list governing the 6 GPU NV12 input textures submitted to the MFT.
///
/// A leased slot returns to the free list exclusively when Media Foundation invokes
/// `SlotReleaseCallback::Invoke` (or via explicit synchronous drain fallback if a driver
/// rejects `IMFTrackedSample::SetAllocator`), ensuring an in-flight GPU surface is never
/// overwritten while the encoder still holds a reference.
pub struct SlotLeasePool {
    state: Mutex<SlotPoolState>,
    capacity: usize,
    tracked_releases: AtomicU64,
    sync_fallback_releases: AtomicU64,
    skipped_frames: AtomicU64,
}

impl SlotLeasePool {
    pub fn new(slot_count: usize) -> Arc<Self> {
        let free_slots = (0..slot_count).collect();
        let leased = vec![false; slot_count];
        Arc::new(Self {
            state: Mutex::new(SlotPoolState { free_slots, leased }),
            capacity: slot_count,
            tracked_releases: AtomicU64::new(0),
            sync_fallback_releases: AtomicU64::new(0),
            skipped_frames: AtomicU64::new(0),
        })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn try_lease(&self) -> Option<usize> {
        let mut guard = self.state.lock().unwrap();
        if let Some(slot) = guard.free_slots.pop_front() {
            guard.leased[slot] = true;
            Some(slot)
        } else {
            self.skipped_frames.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    fn release_inner(&self, slot: usize) -> bool {
        let mut guard = self.state.lock().unwrap();
        if slot < guard.leased.len() && guard.leased[slot] {
            guard.leased[slot] = false;
            guard.free_slots.push_back(slot);
            true
        } else {
            false
        }
    }

    pub(crate) fn release_tracked(&self, slot: usize) {
        if self.release_inner(slot) {
            self.tracked_releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn release_sync_fallback(&self, slot: usize) {
        if self.release_inner(slot) {
            self.sync_fallback_releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn release_unsubmitted(&self, slot: usize) {
        let _ = self.release_inner(slot);
    }

    pub fn available_count(&self) -> usize {
        self.state.lock().unwrap().free_slots.len()
    }

    pub fn leased_count(&self) -> usize {
        self.capacity.saturating_sub(self.available_count())
    }

    pub fn tracked_release_count(&self) -> u64 {
        self.tracked_releases.load(Ordering::SeqCst)
    }

    pub fn sync_fallback_release_count(&self) -> u64 {
        self.sync_fallback_releases.load(Ordering::SeqCst)
    }

    pub fn skipped_frame_count(&self) -> u64 {
        self.skipped_frames.load(Ordering::SeqCst)
    }
}

#[implement(IMFAsyncCallback)]
struct SlotReleaseCallback {
    pool: Arc<SlotLeasePool>,
    slot: usize,
    armed: Arc<AtomicBool>,
    count_as_tracked: Arc<AtomicBool>,
    invoked: AtomicBool,
}

impl Drop for SlotReleaseCallback {
    fn drop(&mut self) {
        // Safety net: if MF drops an armed callback without invoking it during abnormal teardown,
        // return the slot without counting a tracked release. Unarmed callbacks (e.g. when
        // IMFTrackedSample::SetAllocator failed) must never release the lease.
        if self.armed.load(Ordering::SeqCst) && !self.invoked.swap(true, Ordering::SeqCst) {
            self.pool.release_unsubmitted(self.slot);
        }
    }
}

impl IMFAsyncCallback_Impl for SlotReleaseCallback_Impl {
    fn GetParameters(
        &self,
        pdwflags: *mut u32,
        pdwqueue: *mut u32,
    ) -> windows::core::Result<()> {
        unsafe {
            if !pdwflags.is_null() {
                *pdwflags = MFASYNC_FAST_IO_PROCESSING_CALLBACK;
            }
            if !pdwqueue.is_null() {
                *pdwqueue = MFASYNC_CALLBACK_QUEUE_MULTITHREADED;
            }
        }
        Ok(())
    }

    fn Invoke(&self, _pasyncresult: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
        if self.armed.load(Ordering::SeqCst) && !self.invoked.swap(true, Ordering::SeqCst) {
            if self.count_as_tracked.load(Ordering::SeqCst) {
                self.pool.release_tracked(self.slot);
            } else {
                self.pool.release_unsubmitted(self.slot);
            }
        }
        Ok(())
    }
}

struct TrackedSampleBundle {
    sample: IMFSample,
    is_tracked: bool,
    count_as_tracked: Arc<AtomicBool>,
}

fn create_dxgi_sample_for_slot(
    texture: &ID3D11Texture2D,
    pool: Arc<SlotLeasePool>,
    slot: usize,
    pts_100ns: i64,
    duration_100ns: i64,
    allow_tracked: bool,
) -> Result<TrackedSampleBundle, HwVideoError> {
    unsafe {
        let buffer =
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false).map_err(|e| {
                HwVideoError::EncoderFailed(format!("MFCreateDXGISurfaceBuffer failed: {e}"))
            })?;
        if let Ok(max_len) = buffer.GetMaxLength() {
            if max_len > 0 {
                let _ = buffer.SetCurrentLength(max_len);
            }
        }

        let count_as_tracked = Arc::new(AtomicBool::new(true));

        if allow_tracked {
            // `MFCreateVideoSampleFromSurface(None)` yields a Media Foundation tracked sample
            // implementing `IMFTrackedSample`, whereas plain `MFCreateSample()` does not.
            if let Ok(sample) = MFCreateVideoSampleFromSurface(None::<&IUnknown>) {
                sample.AddBuffer(&buffer).map_err(|e| {
                    HwVideoError::EncoderFailed(format!("IMFSample::AddBuffer failed: {e}"))
                })?;
                sample.SetSampleTime(pts_100ns).map_err(|e| {
                    HwVideoError::EncoderFailed(format!("IMFSample::SetSampleTime failed: {e}"))
                })?;
                sample.SetSampleDuration(duration_100ns).map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "IMFSample::SetSampleDuration failed: {e}"
                    ))
                })?;

                if let Ok(tracked) = sample.cast::<IMFTrackedSample>() {
                    let armed = Arc::new(AtomicBool::new(false));
                    let callback: IMFAsyncCallback = SlotReleaseCallback {
                        pool: pool.clone(),
                        slot,
                        armed: armed.clone(),
                        count_as_tracked: count_as_tracked.clone(),
                        invoked: AtomicBool::new(false),
                    }
                    .into();
                    if tracked.SetAllocator(&callback, None).is_ok() {
                        // Arm only after SetAllocator succeeds while `sample` and `tracked` still
                        // hold references so the sample cannot be released before arming.
                        armed.store(true, Ordering::SeqCst);
                        // Drop `tracked` immediately so only `sample` (and then the MFT) holds refs.
                        drop(tracked);
                        return Ok(TrackedSampleBundle {
                            sample,
                            is_tracked: true,
                            count_as_tracked,
                        });
                    }
                    // `SetAllocator` failed: `armed` remains false so dropping `callback` will
                    // never prematurely return `slot` to `SlotLeasePool`.
                }
                // `MFCreateVideoSampleFromSurface` worked, but tracked allocator was declined.
                return Ok(TrackedSampleBundle {
                    sample,
                    is_tracked: false,
                    count_as_tracked,
                });
            }
        }

        let sample = MFCreateSample()
            .map_err(|e| HwVideoError::EncoderFailed(format!("MFCreateSample failed: {e}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| HwVideoError::EncoderFailed(format!("IMFSample::AddBuffer failed: {e}")))?;
        sample.SetSampleTime(pts_100ns).map_err(|e| {
            HwVideoError::EncoderFailed(format!("IMFSample::SetSampleTime failed: {e}"))
        })?;
        sample.SetSampleDuration(duration_100ns).map_err(|e| {
            HwVideoError::EncoderFailed(format!("IMFSample::SetSampleDuration failed: {e}"))
        })?;

        Ok(TrackedSampleBundle {
            sample,
            is_tracked: false,
            count_as_tracked,
        })
    }
}

fn enable_d3d11_multithread(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    unsafe {
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
            return;
        }
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
}

fn create_d3d11_device_on_adapter(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), HwVideoError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let res = unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    if res.is_err() {
        let fallback_levels = [D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&fallback_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| HwVideoError::EncoderFailed(format!("D3D11CreateDevice failed: {e}")))?;
        }
    }

    let device = device
        .ok_or_else(|| HwVideoError::EncoderFailed("D3D11CreateDevice returned null device".into()))?;
    let context = context.ok_or_else(|| {
        HwVideoError::EncoderFailed("D3D11CreateDevice returned null context".into())
    })?;
    enable_d3d11_multithread(&device, &context);
    Ok((device, context))
}

/// Creates a multithread-protected D3D11 device with `BGRA_SUPPORT | VIDEO_SUPPORT` on the
/// first hardware GPU adapter supporting `ID3D11VideoDevice`.
pub fn create_d3d11_video_device() -> Result<(ID3D11Device, ID3D11DeviceContext), HwVideoError> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|e| HwVideoError::EncoderFailed(format!("CreateDXGIFactory1 failed: {e}")))?;

        let mut adapter_idx = 0u32;
        let mut last_err: Option<HwVideoError> = None;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_idx) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    return Err(HwVideoError::EncoderFailed(format!(
                        "EnumAdapters1({adapter_idx}) failed: {e}"
                    )));
                }
            };
            adapter_idx += 1;

            if let Ok(desc) = adapter.GetDesc1() {
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
            }

            match create_d3d11_device_on_adapter(&adapter) {
                Ok((device, context)) => {
                    if device.cast::<ID3D11VideoDevice>().is_ok() {
                        return Ok((device, context));
                    }
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or(HwVideoError::Unsupported))
    }
}

struct GpuVideoProcessor {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dst_w: u32,
    dst_h: u32,
    target_fps: u32,
    cached_src_dims: Option<(u32, u32)>,
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    retained_output_view: Option<ID3D11VideoProcessorOutputView>,
    pool_output_views: Vec<ID3D11VideoProcessorOutputView>,
    bgra_copy_fallback: Option<(u32, u32, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
}

impl GpuVideoProcessor {
    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        dst_w: u32,
        dst_h: u32,
        target_fps: u32,
    ) -> Result<Self, HwVideoError> {
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| {
            HwVideoError::EncoderFailed(format!("ID3D11VideoDevice cast failed: {e}"))
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| {
            HwVideoError::EncoderFailed(format!("ID3D11VideoContext cast failed: {e}"))
        })?;

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            dst_w,
            dst_h,
            target_fps: target_fps.max(1),
            cached_src_dims: None,
            enumerator: None,
            processor: None,
            retained_output_view: None,
            pool_output_views: Vec::new(),
            bgra_copy_fallback: None,
        })
    }

    fn create_output_view(
        video_device: &ID3D11VideoDevice,
        enumerator: &ID3D11VideoProcessorEnumerator,
        nv12_tex: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView, HwVideoError> {
        unsafe {
            let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let resource: ID3D11Resource = nv12_tex.cast().map_err(|e| {
                HwVideoError::EncoderFailed(format!("NV12 ID3D11Resource cast failed: {e}"))
            })?;
            let mut vpov: Option<ID3D11VideoProcessorOutputView> = None;
            video_device
                .CreateVideoProcessorOutputView(&resource, enumerator, &vpov_desc, Some(&mut vpov))
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "CreateVideoProcessorOutputView failed: {e}"
                    ))
                })?;
            vpov.ok_or_else(|| {
                HwVideoError::EncoderFailed(
                    "CreateVideoProcessorOutputView returned null view".into(),
                )
            })
        }
    }

    fn ensure_pipeline(
        &mut self,
        src_w: u32,
        src_h: u32,
        retained_nv12: &ID3D11Texture2D,
        pool_textures: &[ID3D11Texture2D],
    ) -> Result<(), HwVideoError> {
        if self.cached_src_dims == Some((src_w, src_h))
            && self.processor.is_some()
            && self.retained_output_view.is_some()
            && self.pool_output_views.len() == pool_textures.len()
        {
            return Ok(());
        }

        unsafe {
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: self.target_fps,
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: self.target_fps,
                    Denominator: 1,
                },
                OutputWidth: self.dst_w,
                OutputHeight: self.dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };

            let enumerator = self
                .video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "CreateVideoProcessorEnumerator({src_w}x{src_h} -> {}x{}) failed: {e}",
                        self.dst_w, self.dst_h
                    ))
                })?;

            let processor = self
                .video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!("CreateVideoProcessor failed: {e}"))
                })?;

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: self.dst_w as i32,
                bottom: self.dst_h as i32,
            };
            self.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));

            if let Ok(vc1) = self.video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // Fallback D3D11.0 color space: full-range RGB -> BT.709 limited-range YCbCr.
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    // Bit 2 = YCbCr_Matrix (1 = BT.709), Bit 3 = YCbCr_xvYCC (0), Bit 4..5 = Nominal_Range (1 = 16..235)
                    _bitfield: (1 << 2) | (1 << 4),
                };
                self.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }

            let output_view =
                Self::create_output_view(&self.video_device, &enumerator, retained_nv12)?;
            let mut pool_views = Vec::with_capacity(pool_textures.len());
            for tex in pool_textures {
                pool_views.push(Self::create_output_view(
                    &self.video_device,
                    &enumerator,
                    tex,
                )?);
            }

            self.enumerator = Some(enumerator);
            self.processor = Some(processor);
            self.retained_output_view = Some(output_view);
            self.pool_output_views = pool_views;
            // Invalidate any cached fallback input view built against the previous enumerator.
            self.bgra_copy_fallback = None;
            self.cached_src_dims = Some((src_w, src_h));
            Ok(())
        }
    }

    fn convert_bgra_to_nv12(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        retained_nv12: &ID3D11Texture2D,
        pool_textures: &[ID3D11Texture2D],
        target_slot: Option<usize>,
        frame_index: u32,
    ) -> Result<(), HwVideoError> {
        unsafe {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            src_bgra.GetDesc(&mut src_desc);
            if src_desc.Width == 0 || src_desc.Height == 0 {
                return Err(HwVideoError::EncoderFailed(
                    "source BGRA texture has zero dimensions".into(),
                ));
            }
            if src_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return Err(HwVideoError::EncoderFailed(format!(
                    "expected DXGI_FORMAT_B8G8R8A8_UNORM input, got {:?}",
                    src_desc.Format
                )));
            }

            self.ensure_pipeline(src_desc.Width, src_desc.Height, retained_nv12, pool_textures)?;
            let enumerator = self.enumerator.as_ref().unwrap();
            let processor = self.processor.as_ref().unwrap();
            let output_view = match target_slot {
                Some(slot) => &self.pool_output_views[slot],
                None => self.retained_output_view.as_ref().unwrap(),
            };

            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };

            let src_res: ID3D11Resource = src_bgra.cast().map_err(|e| {
                HwVideoError::EncoderFailed(format!("BGRA ID3D11Resource cast failed: {e}"))
            })?;
            let mut direct_vpiv: Option<ID3D11VideoProcessorInputView> = None;
            let input_view: ID3D11VideoProcessorInputView = if self
                .video_device
                .CreateVideoProcessorInputView(
                    &src_res,
                    enumerator,
                    &vpiv_desc,
                    Some(&mut direct_vpiv),
                )
                .is_ok()
                && direct_vpiv.is_some()
            {
                direct_vpiv.unwrap()
            } else {
                // Some DXGI surfaces cannot bind directly as VPIV; copy to a cached DEFAULT BGRA
                // texture with a persistently cached VPIV so we avoid per-frame COM allocations.
                let needs_alloc = match self.bgra_copy_fallback {
                    Some((w, h, _, _)) => w != src_desc.Width || h != src_desc.Height,
                    None => true,
                };
                if needs_alloc {
                    let copy_desc = D3D11_TEXTURE2D_DESC {
                        Width: src_desc.Width,
                        Height: src_desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: 0,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut copy_tex: Option<ID3D11Texture2D> = None;
                    self.device
                        .CreateTexture2D(&copy_desc, None, Some(&mut copy_tex))
                        .map_err(|e| {
                            HwVideoError::EncoderFailed(format!(
                                "CreateTexture2D BGRA fallback failed: {e}"
                            ))
                        })?;
                    let copy_tex = copy_tex.ok_or_else(|| {
                        HwVideoError::EncoderFailed("BGRA fallback texture was null".into())
                    })?;
                    let fallback_res: ID3D11Resource = copy_tex.cast().map_err(|e| {
                        HwVideoError::EncoderFailed(format!(
                            "BGRA fallback ID3D11Resource cast failed: {e}"
                        ))
                    })?;
                    let mut fb_vpiv: Option<ID3D11VideoProcessorInputView> = None;
                    self.video_device
                        .CreateVideoProcessorInputView(
                            &fallback_res,
                            enumerator,
                            &vpiv_desc,
                            Some(&mut fb_vpiv),
                        )
                        .map_err(|e| {
                            HwVideoError::EncoderFailed(format!(
                                "CreateVideoProcessorInputView failed: {e}"
                            ))
                        })?;
                    let fb_vpiv = fb_vpiv.ok_or_else(|| {
                        HwVideoError::EncoderFailed(
                            "CreateVideoProcessorInputView returned null view".into(),
                        )
                    })?;
                    self.bgra_copy_fallback =
                        Some((src_desc.Width, src_desc.Height, copy_tex, fb_vpiv));
                }
                let (_, _, ref fallback_tex, ref fallback_vpiv) =
                    *self.bgra_copy_fallback.as_ref().unwrap();
                self.context.CopyResource(fallback_tex, src_bgra);
                fallback_vpiv.clone()
            };

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: frame_index,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(input_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            }];

            let blt_res = self.video_context.VideoProcessorBlt(
                processor,
                output_view,
                frame_index,
                &streams,
            );

            // Explicitly release ManuallyDrop COM views so we never leak an input view ref.
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            ManuallyDrop::drop(&mut streams[0].pInputSurfaceRight);

            blt_res.map_err(|e| {
                HwVideoError::EncoderFailed(format!("VideoProcessorBlt failed: {e}"))
            })?;
            Ok(())
        }
    }
}

fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, HwVideoError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(|e| {
                HwVideoError::EncoderFailed(format!(
                    "CreateTexture2D NV12 ({width}x{height}) failed: {e}"
                ))
            })?;
    }
    tex.ok_or_else(|| HwVideoError::EncoderFailed("CreateTexture2D NV12 returned null".into()))
}

fn candidate_h264_profiles(target: AvcProfileSpec) -> Vec<u32> {
    match target.profile_idc {
        0x64 => vec![eAVEncH264VProfile_High.0 as u32],
        0x4D => vec![eAVEncH264VProfile_Main.0 as u32],
        0x42 => {
            if (target.constraint_flags & 0x40) != 0 {
                vec![
                    eAVEncH264VProfile_ConstrainedBase.0 as u32,
                    eAVEncH264VProfile_Base.0 as u32,
                ]
            } else {
                vec![eAVEncH264VProfile_Base.0 as u32]
            }
        }
        other => vec![u32::from(other), eAVEncH264VProfile_Main.0 as u32],
    }
}

/// Configures low-latency, zero-B-frame, and rate-control properties on the H.264 MFT.
/// Returns `(low_latency_confirmed, zero_b_frames_confirmed)` so the caller only advertises
/// zero DPB frame reordering when the encoder actually accepted both constraints.
fn configure_codec_api(codec_api: &ICodecAPI, config: &HwVideoConfig) -> (bool, bool) {
    unsafe {
        let low_latency = VARIANT::from(true);
        let low_latency_ok = match codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &low_latency) {
            Ok(()) => true,
            Err(e) => {
                debug!("ICodecAPI CODECAPI_AVLowLatencyMode skipped: {e}");
                false
            }
        };

        let b_frames = VARIANT::from(0u32);
        let zero_b_frames_ok =
            match codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &b_frames) {
                Ok(()) => true,
                Err(e) => {
                    debug!("ICodecAPI CODECAPI_AVEncMPVDefaultBPictureCount skipped: {e}");
                    false
                }
            };

        // Maximize encoding speed for 2.5K/4K 60–165 Hz real-time low-latency remote desktop.
        let speed_preset = VARIANT::from(0u32);
        if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &speed_preset) {
            debug!("ICodecAPI CODECAPI_AVEncCommonQualityVsSpeed skipped: {e}");
        }

        // Prefer LowDelayVBR so static/semi-static high-res desktops avoid CBR filler bloat
        // while keeping low-latency VBV bounds during motion; fall back to CBR if unsupported.
        let ldvbr = VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
        if codec_api
            .SetValue(&CODECAPI_AVEncCommonRateControlMode, &ldvbr)
            .is_err()
        {
            let cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
            if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &cbr) {
                debug!("ICodecAPI CODECAPI_AVEncCommonRateControlMode skipped: {e}");
            }
        }

        let bitrate = VARIANT::from(config.bitrate_bps.max(100_000));
        if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate) {
            debug!("ICodecAPI CODECAPI_AVEncCommonMeanBitRate skipped: {e}");
        }

        let gop = VARIANT::from(config.target_fps.clamp(1, 240).saturating_mul(3));
        if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop) {
            debug!("ICodecAPI CODECAPI_AVEncMPVGOPSize skipped: {e}");
        }

        let cabac = VARIANT::from(config.target_profile.profile_idc != 0x42);
        if let Err(e) = codec_api.SetValue(&CODECAPI_AVEncH264CABACEnable, &cabac) {
            debug!("ICodecAPI CODECAPI_AVEncH264CABACEnable skipped: {e}");
        }

        (low_latency_ok, zero_b_frames_ok)
    }
}

fn configure_h264_output_type(
    mft: &IMFTransform,
    out_stream_id: u32,
    dst_w: u16,
    dst_h: u16,
    config: &HwVideoConfig,
) -> Result<(), HwVideoError> {
    let fps = config.target_fps.max(1);
    let profiles = candidate_h264_profiles(config.target_profile);
    let level_attempts: Vec<Option<u32>> = if config.target_profile.max_level_idc > 0 {
        vec![Some(u32::from(config.target_profile.max_level_idc)), None]
    } else {
        vec![None]
    };

    let mut last_err = None;
    for &profile in &profiles {
        for &level_opt in &level_attempts {
            unsafe {
                let out_type: IMFMediaType = MFCreateMediaType().map_err(|e| {
                    HwVideoError::EncoderFailed(format!("MFCreateMediaType failed: {e}"))
                })?;
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetGUID major failed: {e}")))?;
                out_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetGUID subtype failed: {e}")))?;
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps.max(100_000))
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT32 bitrate failed: {e}")))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(u32::from(dst_w), u32::from(dst_h)))
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 frame size failed: {e}")))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 frame rate failed: {e}")))?;
                out_type
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT32 interlace failed: {e}")))?;
                out_type
                    .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 PAR failed: {e}")))?;
                out_type
                    .SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                    .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT32 profile failed: {e}")))?;
                if let Some(level) = level_opt {
                    out_type
                        .SetUINT32(&MF_MT_MPEG2_LEVEL, level)
                        .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT32 level failed: {e}")))?;
                }

                match mft.SetOutputType(out_stream_id, &out_type, 0) {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        debug!(
                            "SetOutputType(profile={profile}, level={level_opt:?}) rejected: {err}"
                        );
                        last_err = Some(err);
                    }
                }
            }
        }
    }

    Err(HwVideoError::EncoderFailed(format!(
        "IMFTransform::SetOutputType(H.264 {}x{}@{}fps) failed: {:?}",
        dst_w, dst_h, fps, last_err
    )))
}

fn configure_nv12_input_type(
    mft: &IMFTransform,
    in_stream_id: u32,
    dst_w: u16,
    dst_h: u16,
    fps: u32,
) -> Result<(), HwVideoError> {
    unsafe {
        let in_type: IMFMediaType = MFCreateMediaType()
            .map_err(|e| HwVideoError::EncoderFailed(format!("MFCreateMediaType failed: {e}")))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetGUID major failed: {e}")))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetGUID subtype failed: {e}")))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(u32::from(dst_w), u32::from(dst_h)))
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 frame size failed: {e}")))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1))
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 frame rate failed: {e}")))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT32 interlace failed: {e}")))?;
        in_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| HwVideoError::EncoderFailed(format!("SetUINT64 PAR failed: {e}")))?;

        if mft.SetInputType(in_stream_id, &in_type, 0).is_ok() {
            return Ok(());
        }

        // Fallback: enumerate available NV12 input types offered by the MFT and configure dimensions.
        let mut idx = 0u32;
        while let Ok(avail) = mft.GetInputAvailableType(in_stream_id, idx) {
            idx += 1;
            if avail.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                let _ = avail.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u64(u32::from(dst_w), u32::from(dst_h)),
                );
                let _ = avail.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps.max(1), 1));
                let _ = avail.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_Progressive.0 as u32,
                );
                if mft.SetInputType(in_stream_id, &avail, 0).is_ok() {
                    return Ok(());
                }
            }
        }
    }

    Err(HwVideoError::EncoderFailed(format!(
        "IMFTransform::SetInputType(NV12 {}x{}@{}fps) failed",
        dst_w, dst_h, fps
    )))
}

enum OutputPoll {
    Frame(HwEncodedFrame),
    Continue,
    NeedMoreInput,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Submitted,
    SkippedPoolExhausted,
    SkippedBackpressure,
    NoRetainedFrame,
}

/// Reusable GPU-accelerated Media Foundation Hardware H.264 MFT encoder combining:
/// - Shared multithread-protected D3D11 device bound to `IMFDXGIDeviceManager`
/// - GPU `ID3D11VideoProcessor` (`BGRA -> NV12` + resize)
/// - Lease-tracked 6-slot NV12 pool (`SlotLeasePool` + `IMFTrackedSample` / `SlotReleaseCallback`)
/// - Separate dedicated `retained_nv12` surface for instant static-desktop forced IDRs
/// - Async & Sync Hardware H.264 MFT event/sample driver + persistent `AvccNormalizer`
///
/// Caller must keep COM & Media Foundation initialized on the calling thread for the lifetime
/// of `MfH264Encoder` (e.g. via `ComMfGuard::init()`).
pub struct MfH264Encoder {
    config: HwVideoConfig,
    dst_w: u16,
    dst_h: u16,
    mft_name: String,
    is_async: bool,
    in_stream_id: u32,
    out_stream_id: u32,
    mft_provides_output_samples: bool,
    out_buffer_size: u32,
    tracked_samples_supported: bool,
    pending_need_input: usize,
    pending_have_output: usize,
    drain_complete: bool,
    pending_force_keyframe: bool,
    has_retained_frame: bool,
    frame_counter: u32,
    last_pts_us: u64,
    normalizer: AvccNormalizer,
    in_flight_timings: VecDeque<(u64, f32, Instant)>,
    pool: Arc<SlotLeasePool>,
    wait_timer: HighResWaitableTimer,
    // COM/MF objects ordered so MFT releases before device manager and D3D11 resources.
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    mft: Option<IMFTransform>,
    activate: Option<IMFActivate>,
    _device_manager: IMFDXGIDeviceManager,
    vp: GpuVideoProcessor,
    pool_textures: Vec<ID3D11Texture2D>,
    retained_nv12: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}

impl MfH264Encoder {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        config: HwVideoConfig,
    ) -> Result<Self, HwVideoError> {
        if config.codec != VideoCodecKind::H264 {
            return Err(HwVideoError::Unsupported);
        }

        enable_d3d11_multithread(&device, &context);
        let (dst_w, dst_h) = config.normalized_dimensions();
        let fps = config.target_fps.max(1);

        let mut reset_token = 0u32;
        let mut device_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut device_manager).map_err(|e| {
                HwVideoError::EncoderFailed(format!("MFCreateDXGIDeviceManager failed: {e}"))
            })?;
        }
        let device_manager = device_manager.ok_or_else(|| {
            HwVideoError::EncoderFailed("MFCreateDXGIDeviceManager returned null".into())
        })?;
        unsafe {
            device_manager.ResetDevice(&device, reset_token).map_err(|e| {
                HwVideoError::EncoderFailed(format!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))
            })?;
        }

        let vp = GpuVideoProcessor::new(
            device.clone(),
            context.clone(),
            u32::from(dst_w),
            u32::from(dst_h),
            fps,
        )?;

        let mut pool_textures = Vec::with_capacity(NV12_POOL_SLOTS);
        for _ in 0..NV12_POOL_SLOTS {
            pool_textures.push(create_nv12_texture(
                &device,
                u32::from(dst_w),
                u32::from(dst_h),
            )?);
        }
        let retained_nv12 = create_nv12_texture(&device, u32::from(dst_w), u32::from(dst_h))?;

        let activates = MftActivateList::enumerate_hw_h264()?;
        if activates.as_slice().is_empty() {
            return Err(HwVideoError::Unsupported);
        }

        let mut last_error: Option<HwVideoError> = None;
        for activate in activates.as_slice().iter().flatten() {
            let name = read_activate_friendly_name(activate);
            match Self::try_init_mft(
                activate.clone(),
                &name,
                &device_manager,
                dst_w,
                dst_h,
                &config,
            ) {
                Ok((
                    mft,
                    codec_api,
                    event_gen,
                    is_async,
                    in_stream_id,
                    out_stream_id,
                    mft_provides_output_samples,
                    out_buffer_size,
                    zero_reorder_confirmed,
                )) => {
                    debug!(
                        "Initialized Windows hardware H.264 MFT '{}' (async={}, zero_reorder={}, {}x{}@{}fps, {} bps)",
                        name, is_async, zero_reorder_confirmed, dst_w, dst_h, fps, config.bitrate_bps
                    );
                    return Ok(Self {
                        config,
                        dst_w,
                        dst_h,
                        mft_name: name,
                        is_async,
                        in_stream_id,
                        out_stream_id,
                        mft_provides_output_samples,
                        out_buffer_size,
                        tracked_samples_supported: true,
                        pending_need_input: 0,
                        pending_have_output: 0,
                        drain_complete: false,
                        pending_force_keyframe: true,
                        has_retained_frame: false,
                        frame_counter: 0,
                        last_pts_us: 0,
                        normalizer: AvccNormalizer::new()
                            .with_zero_reorder_vui(zero_reorder_confirmed),
                        in_flight_timings: VecDeque::with_capacity(16),
                        pool: SlotLeasePool::new(NV12_POOL_SLOTS),
                        wait_timer: HighResWaitableTimer::new(),
                        event_gen,
                        codec_api,
                        mft: Some(mft),
                        activate: Some(activate.clone()),
                        _device_manager: device_manager,
                        vp,
                        pool_textures,
                        retained_nv12,
                        context,
                        device,
                    });
                }
                Err(err) => {
                    warn!("Hardware MFT candidate '{name}' failed initialization: {err}");
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                    last_error = Some(err);
                }
            }
        }

        Err(last_error.unwrap_or(HwVideoError::Unsupported))
    }

    #[allow(clippy::type_complexity)]
    fn try_init_mft(
        activate: IMFActivate,
        name: &str,
        device_manager: &IMFDXGIDeviceManager,
        dst_w: u16,
        dst_h: u16,
        config: &HwVideoConfig,
    ) -> Result<
        (
            IMFTransform,
            Option<ICodecAPI>,
            Option<IMFMediaEventGenerator>,
            bool,
            u32,
            u32,
            bool,
            u32,
            bool,
        ),
        HwVideoError,
    > {
        unsafe {
            let mft: IMFTransform = activate.ActivateObject().map_err(|e| {
                HwVideoError::EncoderFailed(format!("ActivateObject('{name}') failed: {e}"))
            })?;

            let mut is_async = false;
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    is_async = true;
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| {
                        HwVideoError::EncoderFailed(format!(
                            "MF_TRANSFORM_ASYNC_UNLOCK('{name}') failed: {e}"
                        ))
                    })?;
                }
            }

            let event_gen = if is_async {
                Some(mft.cast::<IMFMediaEventGenerator>().map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "IMFMediaEventGenerator cast('{name}') failed: {e}"
                    ))
                })?)
            } else {
                None
            };

            mft.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                device_manager.as_raw() as usize,
            )
            .map_err(|e| {
                HwVideoError::EncoderFailed(format!(
                    "MFT_MESSAGE_SET_D3D_MANAGER('{name}') failed: {e}"
                ))
            })?;

            let (in_stream_id, out_stream_id) = {
                let mut in_ids = [0u32; 1];
                let mut out_ids = [0u32; 1];
                match mft.GetStreamIDs(&mut in_ids, &mut out_ids) {
                    Ok(()) => (in_ids[0], out_ids[0]),
                    Err(e) if e.code() == E_NOTIMPL => (0, 0),
                    Err(e) => {
                        return Err(HwVideoError::EncoderFailed(format!(
                            "GetStreamIDs('{name}') failed: {e}"
                        )));
                    }
                }
            };

            let codec_api: Option<ICodecAPI> = mft.cast().ok();
            let mut low_latency_ok = false;
            let mut zero_b_frames_ok = false;
            if let Some(ref api) = codec_api {
                let (ll, zb) = configure_codec_api(api, config);
                low_latency_ok |= ll;
                zero_b_frames_ok |= zb;
            }

            // Media Foundation H.264 encoder MFTs require output type set BEFORE input type.
            configure_h264_output_type(&mft, out_stream_id, dst_w, dst_h, config)?;
            configure_nv12_input_type(
                &mft,
                in_stream_id,
                dst_w,
                dst_h,
                config.target_fps.max(1),
            )?;

            // Re-apply ICodecAPI settings after media types are set for drivers that apply them post-negotiation.
            if let Some(ref api) = codec_api {
                let (ll, zb) = configure_codec_api(api, config);
                low_latency_ok |= ll;
                zero_b_frames_ok |= zb;
            }
            let zero_reorder_confirmed = low_latency_ok && zero_b_frames_ok;

            let out_info = mft.GetOutputStreamInfo(out_stream_id).map_err(|e| {
                HwVideoError::EncoderFailed(format!("GetOutputStreamInfo('{name}') failed: {e}"))
            })?;
            let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            let mft_provides_output_samples = (out_info.dwFlags & provides_mask) != 0;
            let out_buffer_size = out_info.cbSize.max(512 * 1024);

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "MFT_MESSAGE_NOTIFY_START_OF_STREAM('{name}') failed: {e}"
                    ))
                })?;

            Ok((
                mft,
                codec_api,
                event_gen,
                is_async,
                in_stream_id,
                out_stream_id,
                mft_provides_output_samples,
                out_buffer_size,
                zero_reorder_confirmed,
            ))
        }
    }

    pub fn mft_name(&self) -> &str {
        &self.mft_name
    }

    pub fn is_async_mft(&self) -> bool {
        self.is_async
    }

    pub fn tracked_samples_supported(&self) -> bool {
        self.tracked_samples_supported
    }

    pub fn pool(&self) -> &Arc<SlotLeasePool> {
        &self.pool
    }

    pub fn has_retained_frame(&self) -> bool {
        self.has_retained_frame
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn request_keyframe(&mut self) {
        self.pending_force_keyframe = true;
    }

    pub fn update_bitrate(&mut self, bitrate_bps: u32) -> Result<(), HwVideoError> {
        let clamped = bitrate_bps.max(100_000);
        self.config.bitrate_bps = clamped;
        if let Some(ref api) = self.codec_api {
            let val = VARIANT::from(clamped);
            unsafe {
                if let Err(e) = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &val) {
                    debug!("dynamic CODECAPI_AVEncCommonMeanBitRate({clamped}) failed: {e}");
                }
            }
        }
        Ok(())
    }

    /// Helper for creating a synthetic GPU `DXGI_FORMAT_B8G8R8A8_UNORM` texture populated with
    /// deterministic motion patterns (useful for hardware MFT integration tests).
    pub fn create_synthetic_bgra_texture(
        &self,
        width: u32,
        height: u32,
        frame_idx: u32,
    ) -> Result<ID3D11Texture2D, HwVideoError> {
        let w = width.max(16);
        let h = height.max(16);
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let bar_x = ((frame_idx as usize) * 37) % (w as usize);
        for y in 0..(h as usize) {
            let row = &mut pixels[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
            let g = ((y * 255) / (h as usize)) as u8;
            for x in 0..(w as usize) {
                let off = x * 4;
                let moving_stripe = x.abs_diff(bar_x) < 40;
                row[off] = if moving_stripe {
                    240
                } else {
                    ((x + frame_idx as usize * 7) & 0xFF) as u8
                }; // B
                row[off + 1] = if moving_stripe { 220 } else { g }; // G
                row[off + 2] = if moving_stripe {
                    40
                } else {
                    ((frame_idx * 19 + (y as u32 / 4)) & 0xFF) as u8
                }; // R
                row[off + 3] = 255; // A
            }
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const c_void,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex))
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "CreateTexture2D synthetic BGRA failed: {e}"
                    ))
                })?;
        }
        tex.ok_or_else(|| {
            HwVideoError::EncoderFailed("CreateTexture2D synthetic BGRA returned null".into())
        })
    }

    /// Copies the dedicated `retained_nv12` luma (Y) plane into a temporary staging surface and
    /// computes a deterministic FNV-1a checksum (for GPU integration tests verifying retained-frame
    /// refresh during pool exhaustion).
    pub fn retained_nv12_luma_checksum_for_test(&self) -> Result<u64, HwVideoError> {
        let w = u32::from(self.dst_w);
        let h = u32::from(self.dst_h);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        unsafe {
            let mut staging: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "CreateTexture2D NV12 staging failed: {e}"
                    ))
                })?;
            let staging = staging.ok_or_else(|| {
                HwVideoError::EncoderFailed("CreateTexture2D NV12 staging returned null".into())
            })?;
            self.context.CopyResource(&staging, &self.retained_nv12);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| HwVideoError::EncoderFailed(format!("Map NV12 staging failed: {e}")))?;

            let mut hash = 0xcbf29ce484222325u64;
            if !mapped.pData.is_null() {
                let base = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                let row_len = w as usize;
                for y in 0..(h as usize) {
                    let row = std::slice::from_raw_parts(base.add(y * pitch), row_len);
                    for &b in row {
                        hash ^= u64::from(b);
                        hash = hash.wrapping_mul(0x100000001b3);
                    }
                }
            }
            self.context.Unmap(&staging, 0);
            Ok(hash)
        }
    }

    /// Leases a slot from `SlotLeasePool` and wraps its GPU NV12 texture in a real tracked
    /// `IMFSample` (`IMFTrackedSample::SetAllocator`), returning `(slot, sample)`.
    ///
    /// Dropping the returned `IMFSample` triggers `SlotReleaseCallback::Invoke` and returns the
    /// slot back to the pool.
    pub fn lease_tracked_sample_for_test(
        &self,
    ) -> Result<Option<(usize, IMFSample)>, HwVideoError> {
        let Some(slot) = self.pool.try_lease() else {
            return Ok(None);
        };
        let duration_100ns = 10_000_000i64 / i64::from(self.config.target_fps.max(1));
        match create_dxgi_sample_for_slot(
            &self.pool_textures[slot],
            self.pool.clone(),
            slot,
            0,
            duration_100ns,
            true,
        ) {
            Ok(bundle) => {
                if !bundle.is_tracked {
                    self.pool.release_unsubmitted(slot);
                    return Err(HwVideoError::EncoderFailed(
                        "IMFTrackedSample::SetAllocator was not supported for test sample".into(),
                    ));
                }
                Ok(Some((slot, bundle.sample)))
            }
            Err(err) => {
                self.pool.release_unsubmitted(slot);
                Err(err)
            }
        }
    }

    fn poll_async_events_nonblocking(&mut self) -> Result<(), HwVideoError> {
        let Some(ref event_gen) = self.event_gen else {
            return Ok(());
        };
        loop {
            match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let status = unsafe { event.GetStatus() }.map_err(|e| {
                        HwVideoError::EncoderFailed(format!("IMFMediaEvent::GetStatus failed: {e}"))
                    })?;
                    if status.is_err() {
                        return Err(HwVideoError::EncoderFailed(format!(
                            "Async MFT signaled error status 0x{:08X}",
                            status.0 as u32
                        )));
                    }
                    let event_type = unsafe { event.GetType() }.map_err(|e| {
                        HwVideoError::EncoderFailed(format!("IMFMediaEvent::GetType failed: {e}"))
                    })?;
                    let ev = MF_EVENT_TYPE(event_type as i32);
                    if ev == METransformNeedInput {
                        self.pending_need_input = self.pending_need_input.saturating_add(1);
                    } else if ev == METransformHaveOutput {
                        self.pending_have_output = self.pending_have_output.saturating_add(1);
                    } else if ev == METransformDrainComplete {
                        self.drain_complete = true;
                    } else {
                        trace!("Ignoring async MFT event {:?}", ev);
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => {
                    return Err(HwVideoError::EncoderFailed(format!(
                        "IMFMediaEventGenerator::GetEvent failed: {e}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn extract_one_output(&mut self) -> Result<OutputPoll, HwVideoError> {
        let Some(ref mft) = self.mft else {
            return Err(HwVideoError::Stopped);
        };

        let out_sample = if self.mft_provides_output_samples {
            None
        } else {
            unsafe {
                let sample = MFCreateSample().map_err(|e| {
                    HwVideoError::EncoderFailed(format!("output MFCreateSample failed: {e}"))
                })?;
                let buf = MFCreateMemoryBuffer(self.out_buffer_size).map_err(|e| {
                    HwVideoError::EncoderFailed(format!("output MFCreateMemoryBuffer failed: {e}"))
                })?;
                sample.AddBuffer(&buf).map_err(|e| {
                    HwVideoError::EncoderFailed(format!("output AddBuffer failed: {e}"))
                })?;
                Some(sample)
            }
        };

        let mut output_buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.out_stream_id,
            pSample: ManuallyDrop::new(out_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;

        let res = unsafe { mft.ProcessOutput(0, &mut output_buffers, &mut status) };

        // Always reclaim ManuallyDrop COM pointers so nothing ever leaks on any branch.
        let [out_buf] = output_buffers;
        let returned_sample = ManuallyDrop::into_inner(out_buf.pSample);
        let _returned_events = ManuallyDrop::into_inner(out_buf.pEvents);
        let buf_status = out_buf.dwStatus;

        match res {
            Ok(()) => {
                if (buf_status & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32) != 0 {
                    self.renegotiate_output_type()?;
                }
                let Some(sample) = returned_sample else {
                    return Ok(OutputPoll::Continue);
                };
                match self.decode_output_sample(&sample)? {
                    Some(frame) => Ok(OutputPoll::Frame(frame)),
                    None => Ok(OutputPoll::Continue),
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(OutputPoll::NeedMoreInput),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                self.renegotiate_output_type()?;
                Ok(OutputPoll::Continue)
            }
            Err(e) => Err(HwVideoError::EncoderFailed(format!(
                "IMFTransform::ProcessOutput failed: {e}"
            ))),
        }
    }

    fn renegotiate_output_type(&mut self) -> Result<(), HwVideoError> {
        let Some(ref mft) = self.mft else {
            return Err(HwVideoError::Stopped);
        };
        unsafe {
            let new_type = mft
                .GetOutputAvailableType(self.out_stream_id, 0)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "GetOutputAvailableType on STREAM_CHANGE failed: {e}"
                    ))
                })?;
            mft.SetOutputType(self.out_stream_id, &new_type, 0)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "SetOutputType on STREAM_CHANGE failed: {e}"
                    ))
                })?;
            let out_info = mft.GetOutputStreamInfo(self.out_stream_id).map_err(|e| {
                HwVideoError::EncoderFailed(format!(
                    "GetOutputStreamInfo on STREAM_CHANGE failed: {e}"
                ))
            })?;
            let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
            self.mft_provides_output_samples = (out_info.dwFlags & provides_mask) != 0;
            self.out_buffer_size = out_info.cbSize.max(512 * 1024);
        }
        Ok(())
    }

    fn decode_output_sample(
        &mut self,
        sample: &IMFSample,
    ) -> Result<Option<HwEncodedFrame>, HwVideoError> {
        let pts_us = unsafe {
            sample
                .GetSampleTime()
                .map(|hns| (hns.max(0) as u64) / 10)
                .unwrap_or(self.last_pts_us)
        };

        let annex_b = unsafe {
            let buf: IMFMediaBuffer = sample.ConvertToContiguousBuffer().map_err(|e| {
                HwVideoError::EncoderFailed(format!("ConvertToContiguousBuffer failed: {e}"))
            })?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut current_len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut current_len))
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!("IMFMediaBuffer::Lock failed: {e}"))
                })?;
            let bytes = if !ptr.is_null() && current_len > 0 {
                std::slice::from_raw_parts(ptr, current_len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = buf.Unlock();
            bytes
        };

        if annex_b.is_empty() {
            return Ok(None);
        }

        let (avcc_payload, is_keyframe, codec_config) = self
            .normalizer
            .normalize_annex_b(&annex_b)
            .map_err(|e| HwVideoError::EncoderFailed(format!("AVCC normalization failed: {e}")))?;

        if avcc_payload.is_empty() {
            // Parameter-set-only sample (SPS/PPS cached in `AvccNormalizer`); wait for slice AU.
            return Ok(None);
        }

        let timing = if let Some(pos) = self.in_flight_timings.iter().position(|(ts, _, _)| *ts == pts_us) {
            self.in_flight_timings.remove(pos)
        } else {
            self.in_flight_timings.pop_front()
        };
        let (capture_ms, encode_ms) = if let Some((_ts, cap_ms, submitted_at)) = timing {
            (cap_ms, submitted_at.elapsed().as_secs_f32() * 1000.0)
        } else {
            (0.0, 0.0)
        };

        Ok(Some(HwEncodedFrame {
            display_id: self.config.display_id,
            width: self.dst_w,
            height: self.dst_h,
            pts_us,
            is_keyframe,
            discontinuity: false,
            capture_ms,
            encode_ms,
            codec_config,
            data: avcc_payload,
        }))
    }

    fn drain_ready_outputs_into(&mut self, out: &mut Vec<HwEncodedFrame>) -> Result<(), HwVideoError> {
        if self.is_async {
            self.poll_async_events_nonblocking()?;
            while self.pending_have_output > 0 {
                self.pending_have_output -= 1;
                if let OutputPoll::Frame(frame) = self.extract_one_output()? {
                    out.push(frame);
                }
                self.poll_async_events_nonblocking()?;
            }
        } else {
            loop {
                match self.extract_one_output()? {
                    OutputPoll::Frame(frame) => out.push(frame),
                    OutputPoll::Continue => continue,
                    OutputPoll::NeedMoreInput => break,
                }
            }
        }
        Ok(())
    }

    /// Polls any available encoded H.264 frames, optionally waiting up to `wait` for at least one
    /// output frame to arrive.
    pub fn poll_outputs(&mut self, wait: Duration) -> Result<Vec<HwEncodedFrame>, HwVideoError> {
        let mut out = Vec::new();
        self.drain_ready_outputs_into(&mut out)?;
        if !out.is_empty() || wait.is_zero() {
            return Ok(out);
        }

        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            self.wait_timer.sleep(Duration::from_micros(250));
            self.drain_ready_outputs_into(&mut out)?;
            if !out.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    fn wait_for_async_need_input(
        &mut self,
        wait: Duration,
        drained_outputs: &mut Vec<HwEncodedFrame>,
    ) -> Result<bool, HwVideoError> {
        if !self.is_async {
            return Ok(true);
        }
        self.drain_ready_outputs_into(drained_outputs)?;
        if self.pending_need_input > 0 {
            return Ok(true);
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            self.wait_timer.sleep(Duration::from_micros(250));
            self.drain_ready_outputs_into(drained_outputs)?;
            if self.pending_need_input > 0 {
                return Ok(true);
            }
        }
        Ok(self.pending_need_input > 0)
    }

    fn drain_untracked_input(
        &mut self,
        drained_outputs: &mut Vec<HwEncodedFrame>,
    ) -> Result<(), HwVideoError> {
        let Some(ref mft) = self.mft else {
            return Err(HwVideoError::Stopped);
        };

        self.drain_complete = false;
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .map_err(|e| {
                    HwVideoError::EncoderFailed(format!(
                        "untracked MFT MFT_MESSAGE_COMMAND_DRAIN failed: {e}"
                    ))
                })?;
        }

        if self.is_async {
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                self.drain_ready_outputs_into(drained_outputs)?;
                if self.drain_complete && self.pending_have_output == 0 {
                    break;
                }
                self.wait_timer.sleep(Duration::from_micros(250));
            }
            if !self.drain_complete || self.pending_have_output > 0 {
                return Err(HwVideoError::EncoderFailed(
                    "untracked async MFT did not complete synchronous drain (METransformDrainComplete) before timeout".into(),
                ));
            }
            // Flush any residual retained input sample references and restart streaming cleanly.
            let Some(ref mft) = self.mft else {
                return Err(HwVideoError::Stopped);
            };
            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                    .map_err(|e| {
                        HwVideoError::EncoderFailed(format!(
                            "untracked async MFT MFT_MESSAGE_COMMAND_FLUSH failed: {e}"
                        ))
                    })?;
                self.pending_need_input = 0;
                self.pending_have_output = 0;
                self.drain_complete = false;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(|e| {
                        HwVideoError::EncoderFailed(format!(
                            "untracked async MFT MFT_MESSAGE_NOTIFY_START_OF_STREAM failed: {e}"
                        ))
                    })?;
            }
            self.pending_force_keyframe = true;
            self.poll_async_events_nonblocking()?;
        } else {
            // Synchronous MFT: drain outputs until MF_E_TRANSFORM_NEED_MORE_INPUT.
            let mut saw_need_more_input = false;
            for _ in 0..128 {
                match self.extract_one_output()? {
                    OutputPoll::Frame(frame) => drained_outputs.push(frame),
                    OutputPoll::Continue => continue,
                    OutputPoll::NeedMoreInput => {
                        saw_need_more_input = true;
                        break;
                    }
                }
            }
            if !saw_need_more_input {
                return Err(HwVideoError::EncoderFailed(
                    "untracked sync MFT did not reach MF_E_TRANSFORM_NEED_MORE_INPUT during drain"
                        .into(),
                ));
            }
            let Some(ref mft) = self.mft else {
                return Err(HwVideoError::Stopped);
            };
            unsafe {
                mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                    .map_err(|e| {
                        HwVideoError::EncoderFailed(format!(
                            "untracked sync MFT MFT_MESSAGE_COMMAND_FLUSH failed: {e}"
                        ))
                    })?;
            }
            self.pending_force_keyframe = true;
        }

        Ok(())
    }

    fn submit_leased_slot(
        &mut self,
        slot: usize,
        pts_us: u64,
        capture_ms: f32,
        force_idr_now: bool,
        drained_outputs: &mut Vec<HwEncodedFrame>,
    ) -> Result<SubmitOutcome, HwVideoError> {
        // Ensure D3D11 VideoProcessorBlt / CopyResource commands precede MFT GPU reads.
        unsafe {
            self.context.Flush();
        }

        let should_force_idr = force_idr_now || self.pending_force_keyframe;
        if should_force_idr {
            if let Some(ref api) = self.codec_api {
                let val = VARIANT::from(1u32);
                unsafe {
                    if let Err(e) = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &val) {
                        debug!("CODECAPI_AVEncVideoForceKeyFrame failed: {e}");
                    }
                }
            }
        }

        let pts_100ns = (pts_us as i64).saturating_mul(10);
        let duration_100ns = 10_000_000i64 / i64::from(self.config.target_fps.max(1));

        let bundle = match create_dxgi_sample_for_slot(
            &self.pool_textures[slot],
            self.pool.clone(),
            slot,
            pts_100ns,
            duration_100ns,
            self.tracked_samples_supported,
        ) {
            Ok(b) => b,
            Err(err) => {
                self.pool.release_unsubmitted(slot);
                return Err(err);
            }
        };

        if !bundle.is_tracked && self.tracked_samples_supported {
            warn!(
                "MFT '{}' declined IMFTrackedSample::SetAllocator; using synchronous drain fence fallback",
                self.mft_name
            );
            self.tracked_samples_supported = false;
        }

        let Some(ref mft) = self.mft else {
            bundle.count_as_tracked.store(false, Ordering::SeqCst);
            if !bundle.is_tracked {
                self.pool.release_unsubmitted(slot);
            }
            return Err(HwVideoError::Stopped);
        };

        let input_res = unsafe { mft.ProcessInput(self.in_stream_id, &bundle.sample, 0) };
        match input_res {
            Ok(()) => {
                // Release our local sample reference immediately so MF invokes SlotReleaseCallback
                // as soon as the MFT finishes reading and releases the input surface.
                drop(bundle.sample);

                if self.is_async {
                    self.pending_need_input = self.pending_need_input.saturating_sub(1);
                }
                if should_force_idr {
                    self.pending_force_keyframe = false;
                }
                self.last_pts_us = pts_us;
                if self.in_flight_timings.len() >= 64 {
                    self.in_flight_timings.pop_front();
                }
                self.in_flight_timings
                    .push_back((pts_us, capture_ms, Instant::now()));

                if !bundle.is_tracked {
                    // Driver did not support tracked sample callbacks: keep the NV12 slot leased
                    // until a documented synchronous drain + flush proves the MFT relinquished the
                    // input sample. If drain/flush fails or times out, leave the slot leased and
                    // return an error so Host safely restores Tile mode.
                    self.drain_untracked_input(drained_outputs)?;
                    self.pool.release_sync_fallback(slot);
                } else {
                    // Drain any already-completed outputs immediately.
                    self.drain_ready_outputs_into(drained_outputs)?;
                }

                Ok(SubmitOutcome::Submitted)
            }
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                bundle.count_as_tracked.store(false, Ordering::SeqCst);
                drop(bundle.sample);
                if !bundle.is_tracked {
                    self.pool.release_unsubmitted(slot);
                }
                self.drain_ready_outputs_into(drained_outputs)?;
                Ok(SubmitOutcome::SkippedBackpressure)
            }
            Err(e) => {
                bundle.count_as_tracked.store(false, Ordering::SeqCst);
                drop(bundle.sample);
                if !bundle.is_tracked {
                    self.pool.release_unsubmitted(slot);
                }
                Err(HwVideoError::EncoderFailed(format!(
                    "IMFTransform::ProcessInput failed: {e}"
                )))
            }
        }
    }

    /// Converts a GPU BGRA `ID3D11Texture2D` into the dedicated `retained_nv12` surface and
    /// flushes the D3D11 command queue before checking `SlotLeasePool` or MFT input credit.
    /// When a pool slot and MFT credit are available, copies `retained_nv12` into the leased pool
    /// slot, flushes, and submits a tracked `IMFSample` to the hardware H.264 MFT.
    ///
    /// Returns `(outcome, newly_emitted_frames)`. If all 6 pool slots are currently leased by the
    /// MFT, returns `SubmitOutcome::SkippedPoolExhausted` without modifying any leased pool slot
    /// while preserving the freshly updated `retained_nv12` surface.
    pub fn submit_bgra_texture(
        &mut self,
        bgra_tex: &ID3D11Texture2D,
        pts_us: u64,
        capture_ms: f32,
    ) -> Result<(SubmitOutcome, Vec<HwEncodedFrame>), HwVideoError> {
        self.submit_bgra_texture_with_wait(
            bgra_tex,
            pts_us,
            capture_ms,
            Duration::from_millis(20),
        )
    }

    /// Variant of [`Self::submit_bgra_texture`] that bounds how long we wait for an async MFT
    /// `METransformNeedInput` event while holding a caller-owned texture (e.g., an acquired DXGI
    /// desktop frame in the live capture loop).
    fn submit_bgra_texture_with_wait(
        &mut self,
        bgra_tex: &ID3D11Texture2D,
        pts_us: u64,
        capture_ms: f32,
        need_input_wait: Duration,
    ) -> Result<(SubmitOutcome, Vec<HwEncodedFrame>), HwVideoError> {
        let mut drained = Vec::new();
        self.drain_ready_outputs_into(&mut drained)?;

        if self.is_async && self.pending_need_input == 0 && !need_input_wait.is_zero() {
            let _ = self.wait_for_async_need_input(need_input_wait, &mut drained)?;
        }

        let frame_idx = self.frame_counter;
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let ready_for_mft = !self.is_async || self.pending_need_input > 0;
        let maybe_slot = if ready_for_mft {
            self.pool.try_lease()
        } else {
            None
        };

        if let Some(slot) = maybe_slot {
            // Fast single-Flush path: convert BGRA directly into the leased NV12 pool slot,
            // queue a GPU-to-GPU CopyResource into `retained_nv12` in the same command list so
            // static-desktop IDRs always stay fresh, then flush ONCE inside `submit_leased_slot`.
            if let Err(err) = self.vp.convert_bgra_to_nv12(
                bgra_tex,
                &self.retained_nv12,
                &self.pool_textures,
                Some(slot),
                frame_idx,
            ) {
                self.pool.release_unsubmitted(slot);
                return Err(err);
            }
            unsafe {
                self.context
                    .CopyResource(&self.retained_nv12, &self.pool_textures[slot]);
            }
            self.has_retained_frame = true;
            let outcome = self.submit_leased_slot(slot, pts_us, capture_ms, false, &mut drained)?;
            return Ok((outcome, drained));
        }

        // Pool-exhausted or MFT-backpressure path: still refresh dedicated `retained_nv12`
        // (never touching any leased pool slot) and Flush() immediately so GPU reads of `bgra_tex`
        // complete before releasing the acquired DXGI desktop frame.
        self.vp.convert_bgra_to_nv12(
            bgra_tex,
            &self.retained_nv12,
            &self.pool_textures,
            None,
            frame_idx,
        )?;
        unsafe {
            self.context.Flush();
        }
        self.has_retained_frame = true;

        if ready_for_mft {
            Ok((SubmitOutcome::SkippedPoolExhausted, drained))
        } else {
            Ok((SubmitOutcome::SkippedBackpressure, drained))
        }
    }

    /// Copies the dedicated `retained_nv12` surface into a freshly leased free pool slot and
    /// forces an immediate IDR keyframe (for static-desktop keyframe recovery).
    pub fn submit_retained_keyframe(
        &mut self,
        pts_us: u64,
    ) -> Result<(SubmitOutcome, Vec<HwEncodedFrame>), HwVideoError> {
        let mut drained = Vec::new();
        if !self.has_retained_frame {
            return Ok((SubmitOutcome::NoRetainedFrame, drained));
        }

        self.drain_ready_outputs_into(&mut drained)?;
        if self.is_async && self.pending_need_input == 0 {
            let _ = self.wait_for_async_need_input(Duration::from_millis(20), &mut drained)?;
        }

        let Some(slot) = self.pool.try_lease() else {
            return Ok((SubmitOutcome::SkippedPoolExhausted, drained));
        };

        if self.is_async && self.pending_need_input == 0 {
            self.pool.release_unsubmitted(slot);
            return Ok((SubmitOutcome::SkippedBackpressure, drained));
        }

        unsafe {
            self.context
                .CopyResource(&self.pool_textures[slot], &self.retained_nv12);
        }

        let outcome = self.submit_leased_slot(slot, pts_us, 0.0, true, &mut drained)?;
        Ok((outcome, drained))
    }

    /// Signals end-of-stream and drains all remaining buffered encoded frames from the MFT.
    pub fn drain(&mut self, timeout: Duration) -> Result<Vec<HwEncodedFrame>, HwVideoError> {
        let mut out = Vec::new();
        self.drain_ready_outputs_into(&mut out)?;

        if let Some(ref mft) = self.mft {
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
        }

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.drain_ready_outputs_into(&mut out)?;
            if self.is_async {
                if self.drain_complete && self.pending_have_output == 0 {
                    break;
                }
            } else {
                break;
            }
            self.wait_timer.sleep(Duration::from_micros(250));
        }
        Ok(out)
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        if let Some(mft) = self.mft.take() {
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
            self.event_gen = None;
            self.codec_api = None;
            drop(mft);
        }
        if let Some(activate) = self.activate.take() {
            unsafe {
                let _ = activate.ShutdownObject();
            }
            drop(activate);
        }
    }
}

struct AcquiredFrameGuard<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl<'a> AcquiredFrameGuard<'a> {
    fn new(duplication: &'a IDXGIOutputDuplication) -> Self {
        Self { duplication }
    }
}

impl Drop for AcquiredFrameGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.duplication.ReleaseFrame();
        }
    }
}

fn create_dxgi_duplication_for_monitor(
    entry: &WinMonitorEntry,
) -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGIOutputDuplication), HwVideoError> {
    if is_secure_desktop_active() {
        return Err(HwVideoError::SecureDesktopPaused);
    }

    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|e| HwVideoError::EncoderFailed(format!("CreateDXGIFactory1 failed: {e}")))?;

        let mut adapter_idx = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(adapter_idx) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => {
                    return Err(HwVideoError::EncoderFailed(format!(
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
                        return Err(HwVideoError::EncoderFailed(format!(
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

                let (device, context) = create_d3d11_device_on_adapter(&adapter)?;
                let output1: IDXGIOutput1 = output.cast().map_err(|e| {
                    HwVideoError::EncoderFailed(format!("IDXGIOutput1 cast failed: {e}"))
                })?;

                let duplication = output1.DuplicateOutput(&device).map_err(|e| {
                    let secure = is_secure_desktop_active();
                    classify_dxgi_error(e.code(), secure)
                })?;

                return Ok((device, context, duplication));
            }
        }
    }

    Err(HwVideoError::DisplayChanged)
}

fn push_encoded_frames(
    frames: Vec<HwEncodedFrame>,
    gate: &mut DiscontinuityGate,
    encoder: &mut MfH264Encoder,
    tx: &SyncSender<Result<HwEncodedFrame, HwVideoError>>,
) -> bool {
    for mut frame in frames {
        let Some(discontinuity) = gate.filter_frame(frame.is_keyframe) else {
            continue;
        };
        frame.discontinuity = discontinuity;
        match tx.try_send(Ok(frame)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                gate.mark_dropped();
                encoder.request_keyframe();
            }
            Err(TrySendError::Disconnected(_)) => {
                return false;
            }
        }
    }
    true
}

fn record_terminal_error(
    err: HwVideoError,
    tx: &SyncSender<Result<HwEncodedFrame, HwVideoError>>,
    terminal_error: &Arc<Mutex<Option<HwVideoError>>>,
) {
    *terminal_error.lock().unwrap() = Some(err.clone());
    let _ = tx.try_send(Err(err));
}

pub struct WindowsHwVideoSession {
    rx: Receiver<Result<HwEncodedFrame, HwVideoError>>,
    stop_flag: Arc<AtomicBool>,
    force_keyframe_flag: Arc<AtomicBool>,
    pending_bitrate: Arc<AtomicU32>,
    terminal_error: Arc<Mutex<Option<HwVideoError>>>,
    worker: Option<JoinHandle<()>>,
    stopped: bool,
}

impl WindowsHwVideoSession {
    pub fn start(config: HwVideoConfig) -> Result<Self, HwVideoError> {
        if config.codec != VideoCodecKind::H264 {
            return Err(HwVideoError::Unsupported);
        }
        if is_secure_desktop_active() {
            return Err(HwVideoError::SecureDesktopPaused);
        }

        let (tx, rx) = mpsc::sync_channel::<Result<HwEncodedFrame, HwVideoError>>(
            OUTPUT_CHANNEL_CAPACITY,
        );
        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<(), HwVideoError>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_keyframe_flag = Arc::new(AtomicBool::new(true));
        let pending_bitrate = Arc::new(AtomicU32::new(0));
        let terminal_error = Arc::new(Mutex::new(None));

        let stop_clone = stop_flag.clone();
        let fk_clone = force_keyframe_flag.clone();
        let br_clone = pending_bitrate.clone();
        let err_clone = terminal_error.clone();

        let worker = thread::Builder::new()
            .name("sl-win-hw-video".into())
            .spawn(move || {
                Self::worker_main(
                    config,
                    startup_tx,
                    tx,
                    stop_clone,
                    fk_clone,
                    br_clone,
                    err_clone,
                );
            })
            .map_err(|e| {
                HwVideoError::EncoderFailed(format!(
                    "failed to spawn Windows HW encoder thread: {e}"
                ))
            })?;

        match startup_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                rx,
                stop_flag,
                force_keyframe_flag,
                pending_bitrate,
                terminal_error,
                worker: Some(worker),
                stopped: false,
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(HwVideoError::EncoderFailed(
                    "Windows HW encoder thread exited before initialization completed".into(),
                ))
            }
        }
    }

    fn worker_main(
        config: HwVideoConfig,
        startup_tx: SyncSender<Result<(), HwVideoError>>,
        tx: SyncSender<Result<HwEncodedFrame, HwVideoError>>,
        stop_flag: Arc<AtomicBool>,
        force_keyframe_flag: Arc<AtomicBool>,
        pending_bitrate: Arc<AtomicU32>,
        terminal_error: Arc<Mutex<Option<HwVideoError>>>,
    ) {
        // `_com_mf` is declared first in the function stack so Rust drops it LAST (after
        // `encoder`, `duplication`, `context`, and `device`), ensuring COM/MF shutdown happens
        // strictly after all COM interfaces are released.
        let _com_mf = match ComMfGuard::init() {
            Ok(g) => g,
            Err(err) => {
                let _ = startup_tx.send(Err(err));
                return;
            }
        };

        let monitor = match find_win_monitor(config.display_id) {
            Ok(m) => m,
            Err(_) => {
                let _ = startup_tx.send(Err(HwVideoError::DisplayChanged));
                return;
            }
        };

        let (device, context, duplication) = match create_dxgi_duplication_for_monitor(&monitor) {
            Ok(parts) => parts,
            Err(err) => {
                let _ = startup_tx.send(Err(err));
                return;
            }
        };

        let mut encoder = match MfH264Encoder::new(device, context, config.clone()) {
            Ok(enc) => enc,
            Err(err) => {
                drop(duplication);
                let _ = startup_tx.send(Err(err));
                return;
            }
        };

        let _ = startup_tx.send(Ok(()));

        let mut gate = DiscontinuityGate::new();
        let wait_timer = HighResWaitableTimer::new();
        let start_time = Instant::now();
        let frame_interval = Duration::from_micros(1_000_000 / u64::from(config.target_fps.max(1)));
        let mut next_frame_due = Instant::now();
        let mut last_retained_idr_submit: Option<Instant> = None;

        let advance_frame_due = |due: &mut Instant| {
            let now_after = Instant::now();
            let candidate = *due + frame_interval;
            *due = if candidate + frame_interval < now_after {
                // Fell behind by >1 full interval: re-anchor cleanly without burst catch-up.
                now_after
            } else {
                candidate
            };
        };

        while !stop_flag.load(Ordering::SeqCst) {
            if is_secure_desktop_active() {
                record_terminal_error(HwVideoError::SecureDesktopPaused, &tx, &terminal_error);
                break;
            }

            let new_br = pending_bitrate.swap(0, Ordering::SeqCst);
            if new_br > 0 {
                let _ = encoder.update_bitrate(new_br);
            }

            let explicit_keyframe = force_keyframe_flag.load(Ordering::SeqCst);
            if explicit_keyframe {
                encoder.request_keyframe();
            }

            // Always drain ready MFT outputs first so tracked samples return slots promptly.
            match encoder.poll_outputs(Duration::ZERO) {
                Ok(frames) => {
                    if frames.iter().any(|f| f.is_keyframe) {
                        last_retained_idr_submit = None;
                    }
                    if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                        break;
                    }
                }
                Err(err) => {
                    record_terminal_error(err, &tx, &terminal_error);
                    break;
                }
            }

            let now = Instant::now();
            let recovery_idr_due = gate.is_awaiting_idr()
                && last_retained_idr_submit
                    .map(|t| t.elapsed() >= Duration::from_millis(50))
                    .unwrap_or(true);
            let keyframe_urgent = explicit_keyframe || recovery_idr_due;
            if !keyframe_urgent && now < next_frame_due {
                let remaining = next_frame_due - now;
                wait_timer.sleep(remaining.min(Duration::from_millis(2)));
                continue;
            }

            let acquire_start = Instant::now();
            let wait_ms = if keyframe_urgent {
                1u32
            } else {
                (frame_interval.as_millis() as u32).clamp(1, 8)
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let acquire_res =
                unsafe { duplication.AcquireNextFrame(wait_ms, &mut frame_info, &mut resource) };

            match acquire_res {
                Ok(()) => {
                    // Unconditionally calls `duplication.ReleaseFrame()` on drop, including when
                    // `frame_info.AccumulatedFrames == 0`.
                    let frame_guard = AcquiredFrameGuard::new(&duplication);
                    let capture_ms = acquire_start.elapsed().as_secs_f32() * 1000.0;
                    let pts_us = start_time.elapsed().as_micros() as u64;

                    if frame_info.AccumulatedFrames > 0
                        || (frame_info.LastPresentTime != 0 && !encoder.has_retained_frame())
                    {
                        let Some(res) = resource else {
                            drop(frame_guard);
                            continue;
                        };
                        let desktop_tex: ID3D11Texture2D = match res.cast() {
                            Ok(t) => t,
                            Err(e) => {
                                drop(frame_guard);
                                record_terminal_error(
                                    HwVideoError::EncoderFailed(format!(
                                        "DXGI ID3D11Texture2D cast failed: {e}"
                                    )),
                                    &tx,
                                    &terminal_error,
                                );
                                break;
                            }
                        };

                        // Cap MFT need-input wait to 2 ms while holding an acquired DXGI desktop frame so
                        // `frame_guard` (`duplication.ReleaseFrame()`) is never stalled across 20 ms.
                        let submit_res = encoder.submit_bgra_texture_with_wait(
                            &desktop_tex,
                            pts_us,
                            capture_ms,
                            Duration::from_millis(2),
                        );
                        // Release the DXGI frame immediately after GPU VideoProcessorBlt + Flush.
                        drop(frame_guard);

                        match submit_res {
                            Ok((SubmitOutcome::Submitted, frames)) => {
                                force_keyframe_flag.store(false, Ordering::SeqCst);
                                advance_frame_due(&mut next_frame_due);
                                if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                    break;
                                }
                            }
                            Ok((_, frames)) => {
                                if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                    break;
                                }
                            }
                            Err(err) => {
                                record_terminal_error(err, &tx, &terminal_error);
                                break;
                            }
                        }
                    } else {
                        // Pointer-only / zero-accumulation update: release DXGI frame via guard.
                        drop(frame_guard);
                        if keyframe_urgent && encoder.has_retained_frame() {
                            match encoder.submit_retained_keyframe(pts_us) {
                                Ok((SubmitOutcome::Submitted, frames)) => {
                                    force_keyframe_flag.store(false, Ordering::SeqCst);
                                    last_retained_idr_submit = Some(Instant::now());
                                    advance_frame_due(&mut next_frame_due);
                                    if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                        break;
                                    }
                                }
                                Ok((_, frames)) => {
                                    if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    record_terminal_error(err, &tx, &terminal_error);
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if keyframe_urgent && encoder.has_retained_frame() {
                        let pts_us = start_time.elapsed().as_micros() as u64;
                        match encoder.submit_retained_keyframe(pts_us) {
                            Ok((SubmitOutcome::Submitted, frames)) => {
                                force_keyframe_flag.store(false, Ordering::SeqCst);
                                last_retained_idr_submit = Some(Instant::now());
                                advance_frame_due(&mut next_frame_due);
                                if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                    break;
                                }
                            }
                            Ok((_, frames)) => {
                                if !push_encoded_frames(frames, &mut gate, &mut encoder, &tx) {
                                    break;
                                }
                            }
                            Err(err) => {
                                record_terminal_error(err, &tx, &terminal_error);
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    let secure = is_secure_desktop_active();
                    let err = classify_dxgi_error(e.code(), secure);
                    record_terminal_error(err, &tx, &terminal_error);
                    break;
                }
            }
        }

        // Explicitly drop encoder & DXGI duplication before `_com_mf` runs MFShutdown + CoUninitialize.
        drop(encoder);
        drop(duplication);
    }
}

impl HwVideoEncoderSession for WindowsHwVideoSession {
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<HwEncodedFrame>, HwVideoError> {
        if self.stopped {
            return Err(HwVideoError::Stopped);
        }
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(frame)) => Ok(Some(frame)),
            Ok(Err(err)) => Err(err),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(err) = self.terminal_error.lock().unwrap().clone() {
                    Err(err)
                } else {
                    Err(HwVideoError::Stopped)
                }
            }
        }
    }

    fn force_keyframe(&mut self) -> Result<(), HwVideoError> {
        if self.stopped {
            return Err(HwVideoError::Stopped);
        }
        self.force_keyframe_flag.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn update_bitrate(&mut self, bitrate_bps: u32) -> Result<(), HwVideoError> {
        if self.stopped {
            return Err(HwVideoError::Stopped);
        }
        self.pending_bitrate
            .store(bitrate_bps.max(100_000), Ordering::SeqCst);
        Ok(())
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WindowsHwVideoSession {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn create_hw_video_encoder(
    config: HwVideoConfig,
) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> {
    let session = WindowsHwVideoSession::start(config)?;
    Ok(Box::new(session))
}
