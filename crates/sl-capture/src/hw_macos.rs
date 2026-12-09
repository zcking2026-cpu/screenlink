use std::ffi::{c_char, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sl_protocol::VideoCodecKind;

use crate::hw_video::{
    AvccNormalizer, DiscontinuityGate, HwEncodedFrame, HwVideoConfig, HwVideoEncoderSession,
    HwVideoError,
};

const OUTPUT_CHANNEL_CAPACITY: usize = 10;
const STATIC_RECOVERY_IDR_COOLDOWN: Duration = Duration::from_millis(100);

const SL_MACOS_ERR_PERMISSION_DENIED: i32 = 1;
const SL_MACOS_ERR_DISPLAY_CHANGED: i32 = 2;
const SL_MACOS_ERR_ENCODER_FAILED: i32 = 3;
const SL_MACOS_ERR_FRAME_DROPPED: i32 = 4;
const SL_MACOS_ERR_UNSUPPORTED: i32 = 5;
const VT_COULD_NOT_FIND_VIDEO_ENCODER_ERR: i32 = -12908;

type SlMacosFrameCallback = unsafe extern "C" fn(
    user_data: *mut c_void,
    data: *const u8,
    data_len: usize,
    avcc: *const u8,
    avcc_len: usize,
    nal_len_size: i32,
    pts_us: u64,
    is_keyframe: i32,
    capture_ms: f32,
    encode_ms: f32,
);

type SlMacosErrorCallback =
    unsafe extern "C" fn(user_data: *mut c_void, err_code: i32, message: *const c_char);

extern "C" {
    fn sl_macos_hw_probe_h264() -> i32;
    fn sl_macos_hw_start(
        display_id: u32,
        width: u16,
        height: u16,
        target_fps: u32,
        bitrate_bps: u32,
        profile_idc: u8,
        frame_cb: SlMacosFrameCallback,
        err_cb: SlMacosErrorCallback,
        user_data: *mut c_void,
        out_err_code: *mut i32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn sl_macos_hw_force_keyframe(ctx: *mut c_void) -> i32;
    fn sl_macos_hw_mark_next_keyframe(ctx: *mut c_void);
    fn sl_macos_hw_update_bitrate(ctx: *mut c_void, bitrate_bps: u32) -> i32;
    fn sl_macos_hw_stop(ctx: *mut c_void);
    fn sl_macos_hw_encode_synthetic_smoke(
        width: u16,
        height: u16,
        target_fps: u32,
        profile_idc: u8,
        frame_cb: SlMacosFrameCallback,
        user_data: *mut c_void,
    ) -> i32;
    #[cfg(test)]
    fn sl_macos_hw_start_synthetic_retained_session(
        width: u16,
        height: u16,
        target_fps: u32,
        profile_idc: u8,
        frame_cb: SlMacosFrameCallback,
        err_cb: SlMacosErrorCallback,
        user_data: *mut c_void,
    ) -> *mut c_void;
}

enum SessionEvent {
    Frame(HwEncodedFrame),
    Error(HwVideoError),
}

struct CallbackInner {
    normalizer: AvccNormalizer,
    gate: DiscontinuityGate,
}

struct CallbackState {
    display_id: u32,
    width: u16,
    height: u16,
    tx: SyncSender<SessionEvent>,
    terminal_error: Arc<Mutex<Option<HwVideoError>>>,
    inner: Mutex<CallbackInner>,
    native_ctx: AtomicPtr<c_void>,
    pending_mark_keyframe: AtomicBool,
    pending_recovery_idr: AtomicBool,
    stopped: AtomicBool,
}

fn c_str_to_string(ptr: *const c_char, fallback: &str) -> String {
    if ptr.is_null() {
        return fallback.to_string();
    }
    let s = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .trim()
        .to_string();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

fn map_macos_error(err_code: i32, msg: String) -> HwVideoError {
    match err_code {
        SL_MACOS_ERR_PERMISSION_DENIED => HwVideoError::PermissionDenied(msg),
        SL_MACOS_ERR_DISPLAY_CHANGED => HwVideoError::DisplayChanged,
        SL_MACOS_ERR_UNSUPPORTED => HwVideoError::Unsupported,
        SL_MACOS_ERR_ENCODER_FAILED => HwVideoError::EncoderFailed(msg),
        _ => HwVideoError::EncoderFailed(msg),
    }
}

fn record_terminal_error(
    terminal_error: &Arc<Mutex<Option<HwVideoError>>>,
    tx: &SyncSender<SessionEvent>,
    err: HwVideoError,
) {
    let mut guard = terminal_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(err.clone());
    }
    drop(guard);
    let _ = tx.try_send(SessionEvent::Error(err));
}

unsafe extern "C" fn macos_frame_callback(
    user_data: *mut c_void,
    data: *const u8,
    data_len: usize,
    avcc: *const u8,
    avcc_len: usize,
    nal_len_size: i32,
    pts_us: u64,
    _is_keyframe: i32,
    capture_ms: f32,
    encode_ms: f32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user_data.is_null() {
            return;
        }
        let state = unsafe { &*(user_data as *const CallbackState) };
        if state.stopped.load(Ordering::Acquire) {
            return;
        }
        if data.is_null() || data_len == 0 {
            record_terminal_error(
                &state.terminal_error,
                &state.tx,
                HwVideoError::EncoderFailed(
                    "macOS VideoToolbox delivered an empty encoded sample".into(),
                ),
            );
            return;
        }

        let raw_payload = unsafe { std::slice::from_raw_parts(data, data_len) };
        let ext_avcc = if !avcc.is_null() && avcc_len > 0 {
            Some(unsafe { std::slice::from_raw_parts(avcc, avcc_len) })
        } else {
            None
        };
        let nal_len = if matches!(nal_len_size, 1 | 2 | 4) {
            nal_len_size as usize
        } else {
            4
        };

        let mut need_mark_keyframe = false;
        let mut normalize_err: Option<String> = None;

        {
            let mut inner = state
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            match inner
                .normalizer
                .normalize_length_prefixed(raw_payload, nal_len, ext_avcc)
            {
                Ok((avcc_payload, detected_idr, codec_config)) => {
                    if avcc_payload.is_empty() {
                        return;
                    }
                    let Some(discontinuity) = inner.gate.filter_frame(detected_idr) else {
                        return;
                    };

                    let frame = HwEncodedFrame {
                        display_id: state.display_id,
                        width: state.width,
                        height: state.height,
                        pts_us,
                        is_keyframe: detected_idr,
                        discontinuity,
                        capture_ms: if capture_ms.is_finite() && capture_ms >= 0.0 {
                            capture_ms
                        } else {
                            0.0
                        },
                        encode_ms: if encode_ms.is_finite() && encode_ms >= 0.0 {
                            encode_ms
                        } else {
                            0.0
                        },
                        codec_config,
                        data: avcc_payload,
                    };

                    match state.tx.try_send(SessionEvent::Frame(frame)) {
                        Ok(()) => {
                            if detected_idr {
                                state.pending_recovery_idr.store(false, Ordering::Release);
                            }
                        }
                        Err(TrySendError::Full(_)) => {
                            // Never synchronously trigger a retained-buffer IDR while the bounded
                            // output channel is already full (which would spin VideoToolbox at
                            // 150+ IDRs/sec). Mark the next live SCStream frame as an IDR and arm
                            // consumer-driven recovery if the desktop goes static after drain.
                            inner.gate.mark_dropped();
                            state.pending_recovery_idr.store(true, Ordering::Release);
                            need_mark_keyframe = true;
                        }
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                }
                Err(msg) => {
                    normalize_err = Some(msg);
                }
            }
        }

        if let Some(msg) = normalize_err {
            record_terminal_error(
                &state.terminal_error,
                &state.tx,
                HwVideoError::EncoderFailed(msg),
            );
            return;
        }

        if need_mark_keyframe && !state.stopped.load(Ordering::Acquire) {
            let ctx = state.native_ctx.load(Ordering::Acquire);
            if !ctx.is_null() {
                unsafe { sl_macos_hw_mark_next_keyframe(ctx) };
            } else {
                state.pending_mark_keyframe.store(true, Ordering::Release);
            }
        }
    }));
}

unsafe extern "C" fn macos_error_callback(
    user_data: *mut c_void,
    err_code: i32,
    message: *const c_char,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user_data.is_null() {
            return;
        }
        let state = unsafe { &*(user_data as *const CallbackState) };
        if state.stopped.load(Ordering::Acquire) {
            return;
        }
        if err_code == SL_MACOS_ERR_FRAME_DROPPED {
            {
                let mut inner = state
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner.gate.mark_dropped();
            }
            state.pending_recovery_idr.store(true, Ordering::Release);
            if !state.stopped.load(Ordering::Acquire) {
                let ctx = state.native_ctx.load(Ordering::Acquire);
                if !ctx.is_null() {
                    unsafe { sl_macos_hw_mark_next_keyframe(ctx) };
                } else {
                    state.pending_mark_keyframe.store(true, Ordering::Release);
                }
            }
            return;
        }
        let msg = c_str_to_string(message, "macOS ScreenCaptureKit/VideoToolbox error");
        let err = map_macos_error(err_code, msg);
        record_terminal_error(&state.terminal_error, &state.tx, err);
    }));
}

pub struct MacosHwVideoSession {
    native_ctx: *mut c_void,
    callback_state: Option<*mut CallbackState>,
    rx: Receiver<SessionEvent>,
    terminal_error: Arc<Mutex<Option<HwVideoError>>>,
    last_recovery_idr_at: Option<Instant>,
    stopped: bool,
}

// SAFETY: `MacosHwVideoSession` exclusively owns its opaque ObjC context handle and boxed
// `CallbackState`. All C entry points synchronize internally via GCD serial queues / mutexes,
// and `stop()` synchronizes callback teardown before freeing `CallbackState`.
unsafe impl Send for MacosHwVideoSession {}

impl MacosHwVideoSession {
    pub fn start(config: HwVideoConfig) -> Result<Self, HwVideoError> {
        match config.codec {
            VideoCodecKind::H264 => {}
        }

        let (width, height) = config.normalized_dimensions();
        let target_fps = config.target_fps.clamp(1, 240);
        let bitrate_bps = config.bitrate_bps.max(500_000);
        let profile_idc = config.target_profile.profile_idc;

        let (tx, rx) = mpsc::sync_channel::<SessionEvent>(OUTPUT_CHANNEL_CAPACITY);
        let terminal_error = Arc::new(Mutex::new(None));

        let state = Box::new(CallbackState {
            display_id: config.display_id,
            width,
            height,
            tx,
            terminal_error: Arc::clone(&terminal_error),
            inner: Mutex::new(CallbackInner {
                normalizer: AvccNormalizer::new().with_zero_reorder_vui(true),
                gate: DiscontinuityGate::new(),
            }),
            native_ctx: AtomicPtr::new(ptr::null_mut()),
            pending_mark_keyframe: AtomicBool::new(false),
            pending_recovery_idr: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        let state_ptr = Box::into_raw(state);

        let mut err_code: i32 = 0;
        let mut err_buf = [0 as c_char; 512];

        let native_ctx = unsafe {
            sl_macos_hw_start(
                config.display_id,
                width,
                height,
                target_fps,
                bitrate_bps,
                profile_idc,
                macos_frame_callback,
                macos_error_callback,
                state_ptr as *mut c_void,
                &mut err_code,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if native_ctx.is_null() {
            // `sl_macos_hw_start` failed and guaranteed no callbacks are active; reclaim state.
            unsafe {
                drop(Box::from_raw(state_ptr));
            }
            let msg = c_str_to_string(
                err_buf.as_ptr(),
                "failed to start macOS ScreenCaptureKit + VideoToolbox session",
            );
            return Err(map_macos_error(err_code, msg));
        }

        unsafe {
            let state_ref = &*state_ptr;
            state_ref.native_ctx.store(native_ctx, Ordering::Release);
            if state_ref
                .pending_mark_keyframe
                .swap(false, Ordering::AcqRel)
            {
                sl_macos_hw_mark_next_keyframe(native_ctx);
            }
        }

        Ok(Self {
            native_ctx,
            callback_state: Some(state_ptr),
            rx,
            terminal_error,
            last_recovery_idr_at: None,
            stopped: false,
        })
    }

    fn peek_terminal_error(&self) -> Option<HwVideoError> {
        self.terminal_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl HwVideoEncoderSession for MacosHwVideoSession {
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<HwEncodedFrame>, HwVideoError> {
        if self.stopped {
            return Err(HwVideoError::Stopped);
        }
        if let Some(err) = self.peek_terminal_error() {
            return Err(err);
        }

        match self.rx.recv_timeout(timeout) {
            Ok(SessionEvent::Frame(frame)) => Ok(Some(frame)),
            Ok(SessionEvent::Error(err)) => Err(err),
            Err(RecvTimeoutError::Timeout) => {
                if let Some(err) = self.peek_terminal_error() {
                    return Err(err);
                }
                // Channel is now completely drained: if a prior drop occurred and the desktop
                // went static before a live IDR arrived, emit one throttled retained-buffer IDR.
                if let Some(state_ptr) = self.callback_state {
                    let state = unsafe { &*state_ptr };
                    let cooldown_ok = self
                        .last_recovery_idr_at
                        .is_none_or(|t| t.elapsed() >= STATIC_RECOVERY_IDR_COOLDOWN);
                    if cooldown_ok
                        && !self.native_ctx.is_null()
                        && state.pending_recovery_idr.swap(false, Ordering::AcqRel)
                    {
                        self.last_recovery_idr_at = Some(Instant::now());
                        let _ = unsafe { sl_macos_hw_force_keyframe(self.native_ctx) };
                    }
                }
                Ok(None)
            }
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(err) = self.peek_terminal_error() {
                    Err(err)
                } else {
                    Err(HwVideoError::Stopped)
                }
            }
        }
    }

    fn force_keyframe(&mut self) -> Result<(), HwVideoError> {
        if self.stopped || self.native_ctx.is_null() {
            return Err(HwVideoError::Stopped);
        }
        if let Some(err) = self.peek_terminal_error() {
            return Err(err);
        }
        let rc = unsafe { sl_macos_hw_force_keyframe(self.native_ctx) };
        if rc == 0 {
            Ok(())
        } else {
            Err(HwVideoError::EncoderFailed(format!(
                "sl_macos_hw_force_keyframe failed (rc={rc})"
            )))
        }
    }

    fn update_bitrate(&mut self, bitrate_bps: u32) -> Result<(), HwVideoError> {
        if self.stopped || self.native_ctx.is_null() {
            return Err(HwVideoError::Stopped);
        }
        if let Some(err) = self.peek_terminal_error() {
            return Err(err);
        }
        let rc = unsafe { sl_macos_hw_update_bitrate(self.native_ctx, bitrate_bps.max(500_000)) };
        if rc == 0 {
            Ok(())
        } else {
            Err(HwVideoError::EncoderFailed(format!(
                "sl_macos_hw_update_bitrate failed (rc={rc})"
            )))
        }
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;

        if let Some(state_ptr) = self.callback_state {
            unsafe {
                let state = &*state_ptr;
                state.stopped.store(true, Ordering::SeqCst);
                state.native_ctx.store(ptr::null_mut(), Ordering::SeqCst);
            }
        }

        let ctx = std::mem::replace(&mut self.native_ctx, ptr::null_mut());
        if !ctx.is_null() {
            // Quiesces all ObjC/VT callbacks and nulls native user_data before returning.
            unsafe {
                sl_macos_hw_stop(ctx);
            }
        }

        // Only free `CallbackState` strictly after `sl_macos_hw_stop` has synchronized teardown.
        if let Some(state_ptr) = self.callback_state.take() {
            unsafe {
                drop(Box::from_raw(state_ptr));
            }
        }
    }
}

impl Drop for MacosHwVideoSession {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn probe_supported_hw_codecs() -> Vec<VideoCodecKind> {
    if unsafe { sl_macos_hw_probe_h264() } == 1 {
        vec![VideoCodecKind::H264]
    } else {
        Vec::new()
    }
}

pub fn create_hw_video_encoder(
    config: HwVideoConfig,
) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> {
    let session = MacosHwVideoSession::start(config)?;
    Ok(Box::new(session))
}

struct SmokeCollector {
    width: u16,
    height: u16,
    normalizer: AvccNormalizer,
    frames: Vec<HwEncodedFrame>,
    error: Option<String>,
}

unsafe extern "C" fn smoke_frame_callback(
    user_data: *mut c_void,
    data: *const u8,
    data_len: usize,
    avcc: *const u8,
    avcc_len: usize,
    nal_len_size: i32,
    pts_us: u64,
    _is_keyframe: i32,
    capture_ms: f32,
    encode_ms: f32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if user_data.is_null() {
            return;
        }
        let mutex = unsafe { &*(user_data as *const Mutex<SmokeCollector>) };
        let mut collector = mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if collector.error.is_some() {
            return;
        }
        if data.is_null() || data_len == 0 {
            collector.error =
                Some("macOS VideoToolbox synthetic smoke delivered an empty encoded sample".into());
            return;
        }

        let raw_payload = unsafe { std::slice::from_raw_parts(data, data_len) };
        let ext_avcc = if !avcc.is_null() && avcc_len > 0 {
            Some(unsafe { std::slice::from_raw_parts(avcc, avcc_len) })
        } else {
            None
        };
        let nal_len = if matches!(nal_len_size, 1 | 2 | 4) {
            nal_len_size as usize
        } else {
            4
        };

        match collector
            .normalizer
            .normalize_length_prefixed(raw_payload, nal_len, ext_avcc)
        {
            Ok((avcc_payload, detected_idr, codec_config)) => {
                if avcc_payload.is_empty() {
                    return;
                }
                let width = collector.width;
                let height = collector.height;
                collector.frames.push(HwEncodedFrame {
                    display_id: 0,
                    width,
                    height,
                    pts_us,
                    is_keyframe: detected_idr,
                    discontinuity: false,
                    capture_ms: if capture_ms.is_finite() && capture_ms >= 0.0 {
                        capture_ms
                    } else {
                        0.0
                    },
                    encode_ms: if encode_ms.is_finite() && encode_ms >= 0.0 {
                        encode_ms
                    } else {
                        0.0
                    },
                    codec_config,
                    data: avcc_payload,
                });
            }
            Err(err) => {
                collector.error = Some(err);
            }
        }
    }));
}

/// Runs an offline real hardware VideoToolbox NV12 H.264 encode smoke test without requiring
/// Screen Recording TCC permission, returning all emitted 4-byte AVCC frames.
pub fn encode_synthetic_smoke(
    width: u16,
    height: u16,
    target_fps: u32,
    profile_idc: u8,
) -> Result<Vec<HwEncodedFrame>, HwVideoError> {
    let w = (width & !1).max(16);
    let h = (height & !1).max(16);
    let fps = target_fps.clamp(1, 240);

    let collector = Mutex::new(SmokeCollector {
        width: w,
        height: h,
        normalizer: AvccNormalizer::new().with_zero_reorder_vui(true),
        frames: Vec::with_capacity(6),
        error: None,
    });

    let rc = unsafe {
        sl_macos_hw_encode_synthetic_smoke(
            w,
            h,
            fps,
            profile_idc,
            smoke_frame_callback,
            (&collector as *const Mutex<SmokeCollector>) as *mut c_void,
        )
    };

    let collector = collector
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(err) = collector.error {
        return Err(HwVideoError::EncoderFailed(err));
    }
    if rc == VT_COULD_NOT_FIND_VIDEO_ENCODER_ERR {
        return Err(HwVideoError::Unsupported);
    }
    if rc != 0 {
        return Err(HwVideoError::EncoderFailed(format!(
            "VideoToolbox synthetic NV12 smoke failed (OSStatus {rc})"
        )));
    }
    Ok(collector.frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw_video::{
        parse_avcc_sps_info, sps_has_zero_reorder_guarantee, validate_avcc_payload,
    };

    fn start_synthetic_retained_session_for_test(
        width: u16,
        height: u16,
    ) -> (MacosHwVideoSession, *mut CallbackState) {
        let (tx, rx) = mpsc::sync_channel::<SessionEvent>(OUTPUT_CHANNEL_CAPACITY);
        let terminal_error = Arc::new(Mutex::new(None));
        let state = Box::new(CallbackState {
            display_id: 0,
            width,
            height,
            tx,
            terminal_error: Arc::clone(&terminal_error),
            inner: Mutex::new(CallbackInner {
                normalizer: AvccNormalizer::new().with_zero_reorder_vui(true),
                gate: DiscontinuityGate::new(),
            }),
            native_ctx: AtomicPtr::new(ptr::null_mut()),
            pending_mark_keyframe: AtomicBool::new(false),
            pending_recovery_idr: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        let state_ptr = Box::into_raw(state);
        let native_ctx = unsafe {
            sl_macos_hw_start_synthetic_retained_session(
                width,
                height,
                60,
                0x64,
                macos_frame_callback,
                macos_error_callback,
                state_ptr as *mut c_void,
            )
        };
        assert!(
            !native_ctx.is_null(),
            "synthetic Apple VideoToolbox retained session must initialize"
        );
        unsafe {
            (*state_ptr).native_ctx.store(native_ctx, Ordering::Release);
        }
        let session = MacosHwVideoSession {
            native_ctx,
            callback_state: Some(state_ptr),
            rx,
            terminal_error,
            last_recovery_idr_at: None,
            stopped: false,
        };
        (session, state_ptr)
    }

    #[test]
    fn static_desktop_recovery_inside_native_cooldown_delivers_discontinuity_idr() {
        let (mut session, state_ptr) = start_synthetic_retained_session_for_test(1280, 720);

        // 1. Trigger an explicit retained IDR at t=0 ms (sets native `_lastRetainedIdrNs`).
        session
            .force_keyframe()
            .expect("initial force_keyframe succeeds");
        let first_deadline = Instant::now() + Duration::from_secs(2);
        let mut first = None;
        while Instant::now() < first_deadline {
            if let Some(frame) = session
                .recv_frame(Duration::from_millis(20))
                .expect("recv initial retained IDR")
            {
                first = Some(frame);
                break;
            }
        }
        let first = first.expect("expected initial retained IDR within 2s");
        assert!(first.is_keyframe);
        assert!(!first.discontinuity);

        // 2. Immediately (well inside the 50 ms native cooldown) simulate a VideoToolbox drop
        // with ZERO subsequent live frames (idle/static desktop).
        unsafe {
            macos_error_callback(
                state_ptr as *mut c_void,
                SL_MACOS_ERR_FRAME_DROPPED,
                ptr::null(),
            );
        }

        // 3. Poll `recv_frame` with short 15 ms timeouts so the drained channel triggers
        // consumer-side recovery inside the 50 ms native cooldown; native deferral MUST still
        // deliver the discontinuity IDR once the cooldown expires!
        let recovery_deadline = Instant::now() + Duration::from_secs(2);
        let mut recovered = None;
        while Instant::now() < recovery_deadline {
            if let Some(frame) = session
                .recv_frame(Duration::from_millis(15))
                .expect("recv recovery IDR")
            {
                recovered = Some(frame);
                break;
            }
        }
        let recovered = recovered.expect(
            "static-desktop recovery IDR must be delivered after native 50 ms cooldown expires",
        );
        assert!(recovered.is_keyframe);
        assert!(
            recovered.discontinuity,
            "recovery IDR after drop must be tagged discontinuity=true"
        );
        validate_avcc_payload(&recovered.data, true).expect("valid AVCC recovery IDR");
        let avcc = recovered
            .codec_config
            .as_deref()
            .expect("recovery IDR carries avcC");
        assert_eq!(parse_avcc_sps_info(avcc).unwrap().coded_width, 1280);
        let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
        assert!(sps_has_zero_reorder_guarantee(&avcc[8..8 + sps_len]).unwrap());

        // 4. Confirm zero runaway spin-loop after recovery: no extra frames should arrive while idle.
        let idle_end = Instant::now() + Duration::from_millis(200);
        let mut spurious = 0usize;
        while Instant::now() < idle_end {
            if session
                .recv_frame(Duration::from_millis(25))
                .expect("idle poll")
                .is_some()
            {
                spurious += 1;
            }
        }
        assert_eq!(spurious, 0, "idle session must not spin extra retained IDRs");

        session.stop();
    }
}
