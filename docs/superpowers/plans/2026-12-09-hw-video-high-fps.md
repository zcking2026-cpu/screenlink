# ScreenLink v2 — Hardware Video Engine & Adjustable High-Refresh FPS Implementation Plan

> **For agentic workers:** Follow the approved architecture in `docs/superpowers/specs/2026-12-09-hw-video-high-fps-design.md` (Revision 4) strictly. Use TDD for parsers, state machines, credit ledgers, and protocol framing. Verify every task with fresh test and clippy/typecheck commands before advancing.

**Goal:** Deliver an OS-native zero-copy H.264 hardware capture/encode + frontend WebCodecs/WebGL2 decode video pipeline (with zero-black-screen Tile `SLVF` fallback and Linux compatibility) capable of 120–165 FPS on high-refresh hardware, plus cross-platform display refresh-rate detection and user-adjustable FPS controls (`30/60/90/120/144/165/MatchDisplay`).

**Architecture:** Option A (approved): macOS `ScreenCaptureKit + VideoToolbox` (`macos_sc_vt.m` + `hw_macos.rs`) and Windows `DXGI + D3D11 VideoProcessor NV12 + Tracked-Sample Media Foundation Hardware H.264 MFT` (`hw_windows.rs`) emit 4-byte BE AVCC H.264 access units with persistent `avcC` caching and discontinuity gating over QUIC `StreamKind::HwVideoUni = 0x05` (sharing the 16 KB chunked `shared_limiter()`), forwarded through Controller validation + bounded `HwVideoQueue` + authenticated `127.0.0.1` WebSocket (`SLHV` 40-byte header + generation-scoped `WS_OPCODE_HW_ACK` end-to-end credits) into owning-WebView `WebCodecs VideoDecoder` → WebGL2.

**Tech Stack:** Rust workspace (`sl-protocol`, `sl-transport`, `sl-capture`, `sl-core`, `apps/desktop/src-tauri`), ObjC ARC (`ScreenCaptureKit`/`VideoToolbox`), Windows `windows = "0.58"` (`DXGI`/`D3D11`/`MediaFoundation`), TypeScript/React 19/Tailwind CSS v4/WebCodecs/WebGL2/Vitest.

---

## Task Dependency Graph

```
Task 1 (sl-protocol + sl-transport)
   ↓
Task 2 (sl-capture shared HW traits, AVCC/SPS RBSP parser, Mock, Linux refresh)
   ↓
 ┌───────────────────────────────┴───────────────────────────────┐
 ↓ (parallel)                                                    ↓ (parallel)
Task 3 (Windows DXGI/NV12/MF HW MFT)                  Task 4 (macOS SCStream + VT)
 └───────────────────────────────┬───────────────────────────────┘
                                 ↓
Task 5 (sl-core unified media controller + ws_bridge + src-tauri commands)
                                 ↓
Task 6 (Frontend SLHV + WebCodecs + WebGL2 + Adjustable FPS UI)
                                 ↓
Final Verification (Windows + macOS Release builds, real hardware tests, CrossVerify code_delivery)
```

---

### Task 1: Protocol v2 Types, Bridge Framing (`SLHV`, `HW_ACK`, `PRESENT_STATS`) & Transport Priority

**Files:**
- Modify: `crates/sl-protocol/src/lib.rs`
- Modify: `crates/sl-protocol/src/messages.rs`
- Modify: `crates/sl-protocol/src/bridge.rs`
- Modify: `crates/sl-protocol/tests/protocol_tests.rs`
- Modify: `crates/sl-transport/src/lib.rs`
- Touch (compile-fix exhaustive matches & new fields): `crates/sl-capture/src/{mock.rs,platform_windows.rs,platform_macos.rs,platform_linux.rs}`, `crates/sl-input/src/lib.rs`, `crates/sl-core/src/{host.rs,controller.rs,lib.rs}`, `apps/desktop/src-tauri/src/{ws_bridge.rs,state.rs}`

**Contract & Requirements:**
1. `PROTOCOL_VERSION = 2`. Add `MAX_HW_VIDEO_PAYLOAD_BYTES = 4 * 1024 * 1024`, `MAX_CODEC_CONFIG_BYTES = 4096`, `MAX_HW_VIDEO_WIRE_BYTES = MAX_HW_VIDEO_PAYLOAD_BYTES + MAX_CODEC_CONFIG_BYTES + 4096`.
2. `StreamKind::HwVideoUni = 0x05` (`TryFrom<u8>`, `From<StreamKind> for u8`, `sl_transport::stream_priority` maps to `PRIORITY_VIDEO`).
3. New message structs/enums in `sl-protocol/src/messages.rs`:
   - `VideoCodecKind { H264 }`
   - `VideoPipelineKind { #[default] Tile, HwH264 }`
   - `AvcProfileSpec { pub profile_idc: u8, pub constraint_flags: u8, pub max_level_idc: u8 }`
   - `HwVideoModeCap { pub max_width: u16, pub max_height: u16, pub max_fps: u16 }`
   - `HwVideoPacket { generation, frame_seq, display_id, codec, width, height, pts_us, is_keyframe, capture_ms, encode_ms, codec_config, data }`
   - `DisplayInfo`: add `#[serde(default)] pub refresh_hz: Option<u32>`.
   - `HostCapabilities`: add `#[serde(default)] pub supported_hw_codecs: Vec<VideoCodecKind>`.
   - `TargetFps`: `Fps30 | #[default] Fps60 | Fps90 | Fps120 | Fps144 | Fps165 | MatchDisplay` with:
     - `effective_hz(&self, display_refresh_hz: Option<u32>, decoder_max_fps: Option<u16>) -> u32` (`MatchDisplay` uses `display_refresh_hz.unwrap_or(60).clamp(30, 240)`; fixed `FpsN` clamps to `hz` ONLY when `display_refresh_hz == Some(hz)`; clamps to `decoder_max_fps` when `Some(max)` and `max > 0`).
     - `interval_us(&self, display_refresh_hz: Option<u32>, decoder_max_fps: Option<u16>) -> u64` (`1_000_000 / effective_hz`).
     - Retain `interval_ms(&self) -> u64` delegating to `(self.interval_us(None, None) / 1000).max(1)`.
   - `SessionTelemetry`: add `#[serde(default)]` fields `submitted_draw_fps: f32`, `dropped_frames: u32`, `active_pipeline: VideoPipelineKind`, `applied_fps: u16`.
   - `ControlMessage`: add `SetVideoPipeline { preferred_codec: Option<VideoCodecKind>, accepted_profiles: Vec<AvcProfileSpec>, supported_modes: Vec<HwVideoModeCap> }` and `VideoPipelineState { generation: u32, active: VideoPipelineKind, codec: Option<VideoCodecKind>, applied_fps: u16, coded_width: u16, coded_height: u16, display_id: u32, reason: Option<String> }`.
4. Bridge framing in `sl-protocol/src/bridge.rs`:
   - `SLHV_MAGIC = *b"SLHV"`, `SLHV_HEADER_BYTES = 40`, `SLHV_FLAG_KEYFRAME = 0x0001`, `SLHV_FLAG_GENERATION_CHANGED = 0x0002`.
   - `SlhvHeader` + `encode_slhv_packet(...) -> Result<Vec<u8>, ProtocolError>` + `decode_slhv_packet(buf: &[u8]) -> Result<(SlhvHeader, &[u8], &[u8]), ProtocolError>`.
   - `WS_OPCODE_PRESENT_STATS = 0x08` (17 bytes LE: `u8`, `f32 submitted_draw_fps`, `u32 dropped_frames`, `f32 decode_ms`, `f32 present_ms`, rejecting non-finite floats).
   - `WS_OPCODE_HW_ACK = 0x09` (13 bytes LE: `u8`, `u32 generation`, `u64 frame_seq`).
   - Add `WsClientPacket::PresentStats` and `WsClientPacket::HwAck`.
5. Keep existing `SLVF` 24-byte header and opcodes `0x01..0x07` untouched; keep existing JSON preference serde backward-compatible.

**Verification:**
- `cargo test -p sl-protocol -p sl-transport`
- `cargo check --workspace --all-targets`

---

### Task 2: `sl-capture` Shared Hardware Interface, AVCC/SPS RBSP Parser, Mock & Linux Refresh Rate

**Files:**
- Create: `crates/sl-capture/src/hw_video.rs`
- Create: `crates/sl-capture/src/hw_stub.rs`
- Modify: `crates/sl-capture/src/lib.rs`
- Modify: `crates/sl-capture/src/platform_linux.rs`
- Modify: `crates/sl-capture/src/mock.rs`
- Modify: `crates/sl-capture/tests/capture_tests.rs`

**Contract & Requirements:**
1. Add default method `fn release_capture_resources(&mut self) {}` to `ScreenCapturer` trait in `crates/sl-capture/src/lib.rs`.
2. In `crates/sl-capture/src/hw_video.rs`:
   - `HwVideoConfig { display_id, width, height, target_fps, bitrate_bps, target_profile: AvcProfileSpec, codec: VideoCodecKind }` with `normalized_dimensions()` rounding down to even integers `>= 16`.
   - `HwEncodedFrame { display_id, width, height, pts_us, is_keyframe, discontinuity, capture_ms, encode_ms, codec_config: Option<Vec<u8>>, data: Vec<u8> }`.
   - `HwVideoError { Unsupported, SecureDesktopPaused, DisplayChanged, PermissionDenied(String), EncoderFailed(String), Stopped }`.
   - `HwVideoEncoderSession: Send` (`recv_frame(timeout)`, `force_keyframe()`, `update_bitrate(bitrate_bps)`, `stop()`).
   - `SpsInfo { profile_idc: u8, constraint_flags: u8, level_idc: u8, coded_width: u16, coded_height: u16 }`.
   - **Real H.264 Bitstream / SPS RBSP Parser**:
     - `strip_emulation_prevention_bytes(nal: &[u8]) -> Vec<u8>`
     - `parse_sps_rbsp(sps_nal: &[u8]) -> Result<SpsInfo, String>`: proper Exp-Golomb (`ue(v)` / `se(v)`) parser handling `profile_idc`, `constraint_flags`, `level_idc`, high-profile `chroma_format_idc` / `separate_colour_plane_flag` / `bit_depth_*` / `seq_scaling_matrix_present_flag`, `log2_max_frame_num_minus4`, `pic_order_cnt_type` (0/1/2), `max_num_ref_frames`, `pic_width_in_mbs_minus1`, `pic_height_in_map_units_minus1`, `frame_mbs_only_flag`, `frame_cropping_flag` (`CropUnitX`/`CropUnitY` per H.264 Table 6-1).
     - `parse_avcc_sps_info(avcc: &[u8]) -> Result<SpsInfo, String>`: extracts first SPS from ISO 14496-15 `avcC`, checks `avcC[1..4]` matches SPS header bytes, parses SPS RBSP.
     - `profile_matches_accepted(sps: &SpsInfo, accepted: &[AvcProfileSpec]) -> bool` (exact `profile_idc`, `constraint_flags` compatibility, `level_idc <= max_level_idc`).
     - `validate_avcc_payload(data: &[u8], require_idr: bool) -> Result<(), String>`: walks strictly 4-byte BE length-prefixed NAL units with zero trailing/truncated bytes, verifying at least one NAL unit and (when `require_idr`) at least one IDR NAL (type 5).
     - `AvccNormalizer`: persistent SPS/PPS/`avcC` cache across samples; `normalize_annex_b(&mut self, annex_b: &[u8]) -> Result<(Vec<u8>, bool, Option<Vec<u8>>), String>` (handles 3/4-byte start codes, split SPS/PPS, strips AUD/SPS/PPS or keeps clean AVCC access unit, builds standard ISO `avcC` and attaches `Some(cached_avcC)` on every IDR); `normalize_length_prefixed(&mut self, payload: &[u8], nal_len_size: usize, external_avcc: Option<&[u8]>) -> Result<(Vec<u8>, bool, Option<Vec<u8>>), String>` (normalizes 1/2/4-byte length prefixes to strictly 4-byte BE AVCC and rewrites `lengthSizeMinusOne = 3` in cached `avcC`).
   - `MockHwVideoEncoder` + `MockHwBehavior` supporting steady motion (producing valid synthetic SPS/PPS/`avcC` + IDR/P-frame AVCC packets matching configured dimensions/profile!), static retained-frame IDR on `force_keyframe()`, stalled/no-output mode, discontinuity drop, `SecureDesktopPaused`, and `DisplayChanged`.
3. `crates/sl-capture/src/platform_linux.rs`: compute active XRandR CRTC mode refresh rate (`dot_clock / (htotal * vtotal)`) when `htotal > 0 && vtotal > 0` to populate `DisplayInfo.refresh_hz: Option<u32>`.
4. `crates/sl-capture/src/hw_stub.rs`: `probe_supported_hw_codecs() -> vec![]`, `create_hw_video_encoder(...) -> Err(HwVideoError::Unsupported)`.
5. Dispatch `probe_supported_hw_codecs()` and `create_hw_video_encoder(config)` in `crates/sl-capture/src/lib.rs` (initially calling `hw_stub` on Windows/macOS until Tasks 3 & 4 wire `hw_windows` and `hw_macos`).

**Verification:**
- `cargo test -p sl-capture`
- `cargo clippy -p sl-capture --all-targets -- -D warnings`

---

### Task 3 (Parallel with Task 4): Windows Native Hardware Video Engine (`DXGI + D3D11 NV12 + Tracked-Sample Media Foundation MFT`)

**Files:**
- Modify: `crates/sl-capture/Cargo.toml` (add `Win32_Media_MediaFoundation`, `Win32_System_Com`, `Win32_System_Variant`, `implement` features on `windows = "0.58"`)
- Modify: `crates/sl-capture/src/platform_windows.rs` (implement `release_capture_resources`, populate `refresh_hz` from `dmDisplayFrequency`, export `pub(crate) fn is_secure_desktop_active() -> bool`)
- Create: `crates/sl-capture/src/hw_windows.rs`
- Modify: `crates/sl-capture/src/lib.rs` (wire `#[cfg(target_os = "windows")] pub mod hw_windows;`)
- Modify: `crates/sl-capture/tests/capture_tests.rs` (add `SlotLeasePool` exhaustion test + live Windows Media Foundation Hardware H.264 MFT synthetic-surface encode + pool-lease test)

**Contract & Requirements:**
1. `WindowsScreenCapturer::release_capture_resources(&mut self)` drops `IDXGIOutputDuplication` and staging state cleanly so `WindowsHwVideoSession` has exclusive ownership of DXGI duplication.
2. `WindowsHwVideoSession`:
   - `probe_supported_hw_codecs()` enumerates `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, NV12 -> H264)` (with safe COM/MF initialization on helper scope) and returns `vec![VideoCodecKind::H264]` if a hardware encoder activates.
   - Single multithread-protected `ID3D11Device` (`ID3D10Multithread::SetMultithreadProtected(true)`) shared with `IMFDXGIDeviceManager`.
   - `ID3D11VideoDevice` + `ID3D11VideoContext::VideoProcessorBlt` converts BGRA `ID3D11Texture2D` → GPU NV12 `ID3D11Texture2D` (`DXGI_FORMAT_NV12`) at `(dst_w, dst_h)` followed by `ID3D11DeviceContext::Flush()` before MFT submission.
   - `SlotLeasePool` of 6 NV12 GPU textures (`Arc<SlotLeasePool>`): wraps each leased texture in a tracked `IMFSample` via `MFCreateSample` + `MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)` + `IMFTrackedSample::SetAllocator(&SlotReleaseCallback)` (`#[implement(IMFAsyncCallback)]`). Returns slot to free queue ONLY inside `SlotReleaseCallback::Invoke`. If all 6 slots are leased, skips the frame cleanly without overwriting any in-flight surface. (If a driver declines `IMFTrackedSample`, falls back to synchronous sample drain before releasing slot.)
   - Dedicated `retained_nv12: ID3D11Texture2D` (never leased to MFT) updated via `CopyResource` before leasing; `force_keyframe()` copies `retained_nv12` into a newly leased pool slot to emit an immediate static-desktop IDR.
   - RAII `AcquiredFrameGuard` unconditionally calling `ReleaseFrame()` on drop (even when `AccumulatedFrames == 0`).
   - Exact error classification: `is_secure_desktop_active() == true` + (`E_ACCESSDENIED` / `DXGI_ERROR_ACCESS_LOST` / pre-check) → `HwVideoError::SecureDesktopPaused`; `is_secure_desktop_active() == false` + (`E_ACCESSDENIED` / `DXGI_ERROR_ACCESS_LOST` / `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET` / `DXGI_ERROR_SESSION_DISCONNECTED`) → `HwVideoError::DisplayChanged`.
   - Configures hardware H.264 MFT (handling both async `MF_TRANSFORM_ASYNC_UNLOCK = 1` + `IMFMediaEventGenerator` and sync MFTs): sets `CODECAPI_AVLowLatencyMode = true`, `CODECAPI_AVEncMPVDefaultBPictureCount = 0`, `CODECAPI_AVEncCommonRateControlMode`, `CODECAPI_AVEncCommonMeanBitRate`, output media type matching `target_profile` BEFORE NV12 input media type, `CODECAPI_AVEncVideoForceKeyFrame` for IDRs, dynamic `update_bitrate`, `AvccNormalizer`, and `awaiting_idr` discontinuity gate on `sync_channel(4)`.
   - Clean `stop()` + `Drop` joining thread and calling `MFShutdown` + `CoUninitialize` symmetrically.

**Verification (Live on RTX 5060 Ti Windows):**
- `cargo test -p sl-capture` (including real Media Foundation Hardware H.264 MFT test encoding synthetic GPU NV12 frames on RTX 5060 Ti, validating 4-byte AVCC + SPS RBSP dimensions/profile AND verifying all-6-slots-leased skips without overwrite)
- `cargo clippy -p sl-capture --all-targets -- -D warnings`

---

### Task 4 (Parallel with Task 3): macOS Native Hardware Video Engine (`ScreenCaptureKit + VideoToolbox`)

**Files:**
- Modify: `crates/sl-capture/Cargo.toml` (add `[target.'cfg(target_os = "macos")'.build-dependencies] cc = "1"`)
- Create: `crates/sl-capture/build.rs`
- Create: `crates/sl-capture/src/macos_sc_vt.m`
- Create: `crates/sl-capture/src/hw_macos.rs`
- Modify: `crates/sl-capture/src/platform_macos.rs` (populate `DisplayInfo.refresh_hz` via `CGDisplayMode::refresh_rate()`)
- Modify: `crates/sl-capture/src/lib.rs` (wire `#[cfg(target_os = "macos")] pub mod hw_macos;`)

**Contract & Requirements:**
1. `build.rs`: when `CARGO_CFG_TARGET_OS == "macos"`, compile `src/macos_sc_vt.m` via `cc::Build` with `-fobjc-arc` and emit `cargo:rustc-link-lib=framework=...` for `ScreenCaptureKit`, `VideoToolbox`, `CoreMedia`, `CoreVideo`, `Foundation`, `CoreGraphics`.
2. `macos_sc_vt.m`:
   - `sl_macos_hw_probe_h264() -> int`: checks ScreenCaptureKit class availability (`NSClassFromString(@"SCStream") != nil`) and VideoToolbox H.264 hardware encoder support (`VTCompressionSessionCreate` quick probe).
   - `sl_macos_hw_start(display_id, width, height, target_fps, bitrate_bps, profile_idc, callback, user_data, err_buf, err_buf_len) -> void*`:
     - Uses `SCShareableContent getShareableContentWithCompletionHandler:` (bounded semaphore wait) to find `SCDisplay` matching `display_id`.
     - Configures `SCStreamConfiguration`: `width`, `height`, `pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange`, `minimumFrameInterval = CMTimeMake(1, target_fps)`, `queueDepth = 3`, `showsCursor = YES`, `capturesAudio = NO`.
     - Creates `VTCompressionSession` (`kCMVideoCodecType_H264`, `kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder = kCFBooleanTrue`, `RealTime = true`, `AllowFrameReordering = false`, profile selected from `profile_idc`: `0x64` → `kVTProfileLevel_H264_High_AutoLevel`, `0x4D` → `kVTProfileLevel_H264_Main_AutoLevel`, else `kVTProfileLevel_H264_Baseline_AutoLevel`, `AverageBitRate`, `ExpectedFrameRate`, `MaxKeyFrameInterval = target_fps * 3`).
     - Retains latest `CVPixelBufferRef` under `NSLock` (`CFRetain`/`CFRelease`). `sl_macos_hw_force_keyframe(ctx)` immediately submits the retained `CVPixelBufferRef` to `VTCompressionSessionEncodeFrame` with `kVTEncodeFrameOptionKey_ForceKeyFrame = kCFBooleanTrue` (guaranteeing static-desktop IDR!).
     - `sl_macos_hw_update_bitrate(ctx, bitrate_bps)` updates `kVTCompressionPropertyKey_AverageBitRate`.
     - VT output callback extracts `avcC` atom (`CMVideoFormatDescriptionGetH264ParameterSetAtIndex` / `CMFormatDescriptionGetExtension(..., kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms)`), `nal_unit_header_length`, `is_keyframe`, `pts_us`, `capture_ms`, `encode_ms`, and contiguous `CMBlockBuffer` bytes, invoking the Rust C callback.
     - `sl_macos_hw_stop(ctx)`: stops `SCStream`, invalidates `VTCompressionSession`, drains serial queue, releases retained `CVPixelBufferRef`, frees context cleanly.
3. `hw_macos.rs`:
   - Implements `HwVideoEncoderSession`, normalizing `nal_unit_header_length` via `AvccNormalizer`, enforcing `awaiting_idr` discontinuity gate on `sync_channel(4)`, clean `Drop`.
4. `platform_macos.rs`:
   - `CGDisplayMode::refresh_rate()`: `if rate > 0.5 { Some(rate.round() as u32) } else { None }`.

**Verification (macOS arm64):**
- `mac_sync` + `mac_exec`: `cargo test -p sl-capture` & `cargo clippy -p sl-capture --all-targets -- -D warnings` on macOS arm64.

---

### Task 5: Unified `sl-core` Media Controller, Bounded Controller Validation/Credits & `WsBridgeServer` / Tauri IPC

**Files:**
- Modify: `crates/sl-core/src/lib.rs`
- Modify: `crates/sl-core/src/host.rs`
- Modify: `crates/sl-core/src/controller.rs`
- Modify: `crates/sl-core/tests/e2e_session_tests.rs`
- Modify: `apps/desktop/src-tauri/src/ws_bridge.rs`
- Modify: `apps/desktop/src-tauri/src/state.rs`
- Modify: `apps/desktop/src-tauri/src/commands.rs`
- Modify: `apps/desktop/src-tauri/src/lib.rs`
- Modify: `apps/desktop/src-tauri/tests/ws_bridge_tests.rs`

**Contract & Requirements:**
1. **`sl-core/src/lib.rs`**:
   - Compose `HostCapabilities` from `sl_input::host_capabilities_for_os(OsKind::current())` + `supported_hw_codecs: sl_capture::probe_supported_hw_codecs()` (or injected test factory capability).
   - Add `hw_video_factory: Option<Arc<dyn Fn(HwVideoConfig) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> + Send + Sync>>` + `hw_supported_codecs_override: Option<Vec<VideoCodecKind>>` on `HostServiceConfig` (defaulting to native `sl_capture` functions in production, allowing deterministic `MockHwVideoEncoder` injection in E2E tests).
   - Add `CoreEvent::VideoPipelineChanged { session_id, generation, active, codec, applied_fps, coded_width, coded_height, display_id, reason }`.
2. **`sl-core/src/host.rs`**:
   - Unified media controller owning Tile and HW exclusively:
     - Always calls `capturer.release_capture_resources()` before creating `HwVideoEncoderSession`, and `capturer.recreate()` when restoring Tile fallback.
     - Selects `(coded_width, coded_height, applied_fps, target_profile)` matching Controller's `accepted_profiles` + `supported_modes` (and display bounds / `refresh_hz`). Stays on Tile when `QualityMode == CrispText` or `preferred_codec == None`.
     - Validates encoder's actual `avcC` + SPS RBSP (`parse_avcc_sps_info` + `profile_matches_accepted` + dimensions match) BEFORE transmitting first IDR; aborts to Tile (`generation + 1`) on mismatch.
     - Arms `2.5 s` candidate deadline awaiting `ControlMessage::VideoAck { generation: G, frame_seq: idr_seq }`. On timeout, tears down HW, increments `generation`, restores Tile with full snapshot, emits `VideoPipelineState { active: Tile }`.
     - Transmits `HwVideoPacket` on `StreamKind::HwVideoUni` through the exact same 16 KB chunked `shared_limiter()` writer (`write_frame_progress_aware`), preserving `< 15 ms` P95 loaded control latency at 50 Mbps.
     - Tracks HW inflight frames (`limit = ((rtt_ms / (interval_us / 1000.0)).ceil() as usize + 2).clamp(2, 8)` capped by `120 ms` age budget), releasing credit strictly on matching `ControlMessage::VideoAck { generation, frame_seq }` (idempotent set).
     - On `RequestKeyframe` or `frame.discontinuity == true`: performs explicit generation rollover (`generation += 1`), resets `HwVideoUni` stream, clears stale credit ledger, emits `VideoPipelineState`, sends fresh IDR.
     - Handles `HwVideoError::SecureDesktopPaused` (pause + backoff retry + `CaptureStatus::SecureDesktopPaused`) and `HwVideoError::DisplayChanged` (re-enumerate + restart HW or fallback to Tile + generation rollover).
     - Uses `Duration::from_micros(target_fps.interval_us(display_refresh_hz, decoder_max_fps))` pacing and ABR bitrate control (`Auto` 20–45 Mbps, `Smooth` 10–25 Mbps, -25% on stall down to 4 Mbps, +10% every 3 s recovery).
3. **`sl-core/src/controller.rs`**:
   - Single mutex-guarded `MediaPipelineState { committed_gen, pending_candidate, active_pipeline, negotiated_profiles, negotiated_modes, generation_displays: HashMap<u32, (u32, u16, u16)> }`.
   - Bidirectional media-before-control admission: buffers at most 1 pending newer-generation media stream (`VideoUni` OR `HwVideoUni`) up to 500 ms until `VideoPipelineState` confirms it.
   - Reads `HwVideoUni` using `MAX_HW_VIDEO_WIRE_BYTES` pre-alloc bound; validates `data.len() <= 4 MiB`, `config.len() <= 4 KiB`, `validate_avcc_payload`, and on keyframes / config changes `parse_avcc_sps_info` against packet `width/height` + `negotiated_profiles` + `negotiated_modes` BEFORE enqueuing.
   - Bounded `HwVideoQueue` (`max_packets = 8`, `max_bytes = 6 MiB`, `max_age = 200 ms`). On overflow/expiry/reattach: flush queue and send throttled `RequestKeyframe` (max 1 / 250 ms) prompting Host generation rollover.
   - `take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)>` builds `SLHV` 40-byte binary frame via `sl_protocol::encode_slhv_packet`.
   - `on_hw_frame_acked(&self, generation: u32, frame_seq: u64)` promotes `pending_candidate` to `committed_gen` if `generation == pending`, updates `active_pipeline`, and sends `ControlMessage::VideoAck { generation, frame_seq }` over QUIC.
   - `record_present_stats(&self, submitted_draw_fps, dropped_frames, decode_ms, present_ms)` updates `SessionTelemetry`.
   - `negotiate_video_pipeline(&self, preferred_codec, accepted_profiles, supported_modes)` stores negotiated envelope and sends `ControlMessage::SetVideoPipeline`.
4. **`apps/desktop/src-tauri/src/{ws_bridge.rs, state.rs, commands.rs, lib.rs}`**:
   - `WsBridgeServer`: maintains separate `committed_gen` + `pending_candidate` credit ledgers (`MAX_HW_WS_INFLIGHT = 4`) and an explicit `HashSet<(u32, u64)>` of in-flight HW frames so `WS_OPCODE_HW_ACK(G, seq)` releases bridge credit & notifies Controller **strictly once** per `(G, seq)`. Resets ledgers and drops queued frames on generation replacement/promotion or WS reattach.
   - Routes `WS_OPCODE_PRESENT_STATS (0x08)` to `backend.record_present_stats(...)`.
   - Adds Tauri command `negotiate_video_codec(window, state, session_id, preferred_codec, accepted_profiles, supported_modes)` enforcing `state.verify_session_owner(&session_id, window.label())?`, registered in `lib.rs` `generate_handler!`.
   - Extends `SessionSnapshot` with `active_pipeline`, `applied_fps`, `pipeline_generation`, `active_display_id`.

**Verification:**
- `cargo test -p sl-core` (all existing 12+ E2E tests + all 7 new HW E2E tests including 50 Mbps loaded latency `< 15 ms` P95 with `HwH264`)
- `cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml --test ws_bridge_tests`
- `cargo clippy --workspace --all-targets -- -D warnings`

---

### Task 6: Frontend `SLHV`, `WebCodecs` Decoder, WebGL2 `VideoFrame` Rendering & Adjustable High-Refresh FPS UI

**Files:**
- Modify: `apps/desktop/src/lib/slvfProtocol.ts`
- Create: `apps/desktop/src/lib/hwVideoRenderer.ts`
- Modify: `apps/desktop/src/lib/webglRenderer.ts`
- Modify: `apps/desktop/src/lib/tauriApi.ts`
- Modify: `apps/desktop/src/components/RemoteSessionWindow.tsx`
- Modify: `apps/desktop/src/components/RemoteHud.tsx`
- Modify: `apps/desktop/src/components/PreferencesView.tsx`
- Modify / Create tests: `apps/desktop/src/lib/__tests__/slvfProtocol.test.ts`, `apps/desktop/src/lib/__tests__/hwVideoRenderer.test.ts`

**Contract & Requirements:**
1. **`slvfProtocol.ts`**:
   - Add `SLHV_MAGIC_*`, `SLHV_HEADER_BYTES = 40`, `SLHV_FLAG_KEYFRAME`, `SLHV_FLAG_GENERATION_CHANGED`, `SlhvPacket`, `parseSlhvPacket`.
   - Add `codecStringFromAvcC(avcc: Uint8Array): string` formatting RFC 6381 `avc1.PPCCLL` (strict bounds validation).
   - Add `WS_OPCODE_PRESENT_STATS = 0x08` (`encodePresentStats`) and `WS_OPCODE_HW_ACK = 0x09` (`encodeWsHwAck`).
2. **`hwVideoRenderer.ts`**:
   - `probeWebCodecsCapabilities(extraMode?: HwVideoModeCap)`: probes `VideoDecoder.isConfigSupported` across High (`0x64/0x00`), Main (`0x4D/0x00`), Constrained Baseline (`0x42/0xE0`) and mode tiers (`3840×2160@120/60`, `2560×1440@165/144/120/60`, `1920×1080@165/120/60`), returning `{ supported, acceptedProfiles, supportedModes }`.
   - `HwVideoDecoderController`:
     - Tracks `activeGeneration` and `committedGeneration`; tags every `VideoDecoder` instance with `decoderGeneration`; ignores & closes `VideoFrame` from any `< activeGeneration`.
     - On `SLHV` keyframe: verifies exact `avc1.PPCCLL` via `isConfigSupported`, creates/reconfigures `VideoDecoder` with `description: codecConfig`, `optimizeForLatency: true`, `hardwareAcceleration: "prefer-hardware"`.
     - While `generation` is pending candidate: keeps prior Tile frame painted; sends `WS_OPCODE_HW_ACK(G, seq)` ONLY after first `VideoFrame` emerges in `output(frame)` and renders via WebGL2!
     - Steady-state committed frames: sends `WS_OPCODE_HW_ACK(G, seq)` when `decoder.decodeQueueSize <= 3` (or upon queue drain).
     - Strict `VideoFrame.close()` hygiene on every superseded, stale, or rendered frame (`droppedFrames++` when superseded before draw).
     - On decode/config error: tears down decoder cleanly and invokes `onFallbackToTile(reason)` calling `tauriApi.negotiateVideoCodec(sessionId, null, [], [])`.
3. **`webglRenderer.ts`**:
   - Add `renderVideoFrame(frame: VideoFrame, width: number, height: number, onDrawn: () => void)` uploading `gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, frame)` and closing the `VideoFrame` right after `gl.drawArrays` (closing any superseded pending `VideoFrame` if a newer frame arrives before `rAF`).
   - Add `retireQueuedDraws()` for generation transitions.
   - Track distinct `submittedDrawCount` per 500 ms window for honest `submitted_draw_fps`.
4. **`RemoteSessionWindow.tsx` + `RemoteHud.tsx` + `PreferencesView.tsx`**:
   - Route incoming WS binary messages by 4-byte magic (`SLVF` vs `SLHV`).
   - Probe WebCodecs on session activation and re-probe if a live display/resolution/FPS change exceeds current `supportedModes`.
   - Commit `display_id` + geometry strictly on first drawn frame of generation `G` for BOTH `SLHV` (from header `display_id` + `width/height`) and `SLVF` (from per-generation `VideoPipelineState` map).
   - Emit `WS_OPCODE_PRESENT_STATS (0x08)` every 500 ms.
   - `RemoteHud.tsx` & `PreferencesView.tsx`: show monitor `refresh_hz` (`2560×1440 · 165Hz`), adjustable FPS selector (`30 / 60 / 90 / 120 / 144 / 165 / 自动匹配屏幕`), `applied_fps` + display cap / unknown refresh-rate indicator, active pipeline badge (`H.264` / `瓦片`), `submitted_draw_fps`, and CrispText label `文字锐利（瓦片）`.

**Verification:**
- `pnpm --dir apps/desktop --config.verify-deps-before-run=false exec tsc --noEmit`
- `pnpm --dir apps/desktop --config.verify-deps-before-run=false test`
- `pnpm --dir apps/desktop --config.verify-deps-before-run=false build`

---

### Final End-to-End Verification & Cross-Platform Delivery
1. Windows full Rust test suite (`cargo test --workspace`), Clippy (`cargo clippy --workspace --all-targets -- -D warnings`), Release build (`cargo build --release -p screenlink-desktop`).
2. macOS full Rust test suite, Clippy, Release bundle + Apple Development signing (`<APPLE_DEVELOPMENT_CERT_SHA1>` / `com.screenlink.desktop`) + `/Applications/ScreenLink.app` & `~/Downloads/ScreenLink_0.1.0_aarch64.dmg` update (removing duplicate workspace `.app`).
3. Hardware smoke checks: Windows RTX 5060 Ti Media Foundation H.264 encode test + macOS `SCStream + VideoToolbox` H.264 encode test + live Windows ↔ macOS LAN verification.
4. Parallel small-batch CrossVerify `code_delivery` audits before final report/commit.
