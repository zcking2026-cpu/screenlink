# ScreenLink v2 — High-Performance Hardware Video Engine & Adjustable High-Refresh FPS Design

**Date:** 2026-12-09  
**Branch:** `feat/screenlink-v1`  
**Status:** Design Revision 4 (Tightened after CrossVerify `aud_197aa51a9ad380f7` Round 3 `ESCALATE` — Awaiting User Sign-off)

---

## 1. Intent, Goals, Non-Goals & Target Hardware

### Intent
Upgrade ScreenLink's remote desktop video pipeline from a pure-CPU 64×64 tile JPEG/LZ4 architecture to a **zero-copy GPU hardware-accelerated H.264 video pipeline** with **WebCodecs hardware decoding** on the controller, achieving maximum LAN smoothness and minimum latency (up to **120–165 FPS** on high-refresh hosts/displays and locked **60 FPS** on 60 Hz Retina MacBooks), followed by exposing **user-adjustable target frame rate controls** including automatic display refresh-rate matching.

### Target Hardware Profile
- **Windows Host/Controller:** NVIDIA GeForce RTX 5060 Ti (NVENC hardware MFT), AMD Radeon, Intel QSV; primary display `2560×1440 @ 165 Hz`.
- **macOS Host/Controller:** Apple Silicon (`arm64`, macOS 27.2.1 / Sequoia+), Built-in Liquid Retina `2560×1664 @ 60 Hz` and ProMotion `120 Hz` / external high-refresh displays.
- **Linux Host/Controller:** X11 fallback retaining the existing tested Tile `SLVF` pipeline seamlessly, with XRandR refresh-rate discovery.

### Goals
1. **Eliminate host CPU readback & per-tile JPEG bottlenecks** on Windows and macOS via OS-native GPU capture → GPU scaling/NV12 conversion → hardware H.264 encoding (zero external runtime DLLs or FFmpeg dependencies).
2. **Eliminate controller localhost raw RGBA flooding** (up to 1.77–2.43 GB/s at 1440p@120–165fps) by forwarding compressed H.264 access units (`SLHV`) over the authenticated `127.0.0.1` WebSocket bridge directly into WebView `WebCodecs` (`VideoDecoder`) → WebGL2 `texImage2D(VideoFrame)`.
3. **Preserve 100% reliability & v1 CrispText Tile behavior:**
   - Start sessions safely on Tiles (`SLVF`) and upgrade dynamically only after the **owning rendering WebView** probes its full H.264 decoder capability envelope (exact accepted `(profile_idc, constraint_flags, max_level_idc)` profiles and `(max_width, max_height, max_fps)` mode tuples) AND confirms + decodes the candidate generation's first IDR frame (`F-002`, `F-005`, `F-014`).
   - Instant, automatic fallback to Tile `SLVF` with full snapshot if hardware encode, IDR delivery, or WebCodecs decode fails or expires its `2.5 s` end-to-end first-usable-frame deadline.
   - **CrispText policy (explicit decision, `F-001`):** `QualityMode::CrispText` intentionally preserves ScreenLink v1's existing, tested `TileEncoder` CrispText policy (LZ4 lossless when frame payload `<= CRISP_TEXT_MAX_PAYLOAD_BYTES = 2 MiB`; if an incompressible frame falls back to bounded JPEG, the 120 ms static settle pass refines tiles classified as text (`lossy_text_mask`) back to lossless LZ4 rather than guaranteeing bit-exact convergence on photographic/noise tiles, as pinned by `crates/sl-codec/tests/codec_tests.rs:937`). HUD copy describes CrispText accurately as `文字锐利（瓦片）`.
4. **Single authoritative media generation & end-to-end credit accounting (`F-003`, `F-004`, `F-016`):**
   - One atomic `(active_media_generation, active_pipeline)` commit point governs BOTH `VideoUni` (Tile) and `HwVideoUni` (HW).
   - Host QUIC credit for hardware video is released strictly by end-to-end `ControlMessage::VideoAck(gen, seq)` driven by owning-WebView `WS_OPCODE_HW_ACK(gen, seq)` admission/decode confirmation.
5. **Preserve shared-link control latency (`F-012`):** Hardware `HwVideoUni` writes reuse the exact same 16 KB chunked `shared_limiter()` writer as Tile video, maintaining loaded control P95 `< 15 ms` at 50 Mbps with concurrent file transfer.
6. **Adjustable high-refresh FPS (`F-008`, `F-010`, `F-011`):** Report known vs unknown monitor `refresh_hz: Option<u32>` across Windows/macOS/Linux, support `30 / 60 / 90 / 120 / 144 / 165 / MatchDisplay` with microsecond pacing, and report distinct WebGL draw-submission FPS separately from decode/ACK throughput.

### Non-Goals & Anti-Goals
- Do not bundle external native libraries (FFmpeg, GStreamer, CUDA SDK, x264) into installers.
- Do not replace the Tauri WebView session window with a separate native `wgpu`/Metal/D3D11 child surface.
- Do not ship Linux VA-API hardware encoding in this milestone (Linux stays on X11 Tile `SLVF`).
- Do not add speculative extra Wi-Fi keepalive packets without measured need (reuse existing 500 ms telemetry heartbeat).
- Never leave a session on a black screen on codec/driver rejection; never leak `VideoFrame` GPU handles (`frame.close()` on every dropped or drawn frame).

---

## 2. Approaches Considered & Selection

CrossVerify blind option selection (`aud_a6a0dde3187c072a`) and our independent assessment evaluated three options and **unanimously selected Option A**:

- **Option A (Selected) — OS Native Zero-Copy Hardware Video + Frontend `WebCodecs` Decode (with Tile `SLVF` Fallback):** Eliminates both host CPU readback and controller raw RGBA WebSocket bottlenecks with zero external DLLs while keeping Tauri HTML/HUD/input contracts and Linux Tile fallback intact.
- **Option B (Rejected) — OS Native Hardware Video + Rust-Side Native Decode & Renderer:** Raw loopback hits 1.77–2.43 GB/s RGBA (0.66–0.91 GB/s NV12) at 1440p@120–165fps; native child-surface breaks Tauri WebView layout/HUD/input unity.
- **Option C (Rejected) — Enhanced Pure-CPU Tile Engine:** Without inter-frame P-frame compression, full-motion 1440p@120–165fps still scales linearly with changed area and saturates Wi-Fi and CPU.

---

## 3. Protocol, Negotiation & Framing Contracts (`crates/sl-protocol`)

### 3.1 Protocol Version & Persistence Compatibility
- Bump `PROTOCOL_VERSION: u16 = 2` (positional `postcard` framing; incompatible peers fail cleanly with `RejectReason::ProtocolMismatch`).
- Saved JSON files (`preferences.json`, `known_hosts.json`, `trusted_peers.json`) remain **100% backward-compatible**: `"Fps30"` and `"Fps60"` retain identical serde names, and all new fields carry `#[serde(default)]`.

### 3.2 QUIC Stream Kind, Bounded Wire Limits & Packet Validation (`F-008`, `F-015`)
- Add `StreamKind::HwVideoUni = 0x05` (same high stream priority as `StreamKind::VideoUni = 0x04` in `crates/sl-transport/src/lib.rs`, handled across all exhaustive matches in `crates/sl-core/src/{host.rs,controller.rs}`).
- **Three separate enforced limits (`F-008`):**
  1. `MAX_HW_VIDEO_WIRE_BYTES: usize = MAX_HW_VIDEO_PAYLOAD_BYTES + MAX_CODEC_CONFIG_BYTES + 4096` — passed directly into `read_framed_async` **before allocation**.
  2. `MAX_HW_VIDEO_PAYLOAD_BYTES: usize = 4 * 1024 * 1024` (4 MiB max compressed H.264 access unit).
  3. `MAX_CODEC_CONFIG_BYTES: usize = 4096` (4 KiB max ISO `avcC` record).
  - Controller `HwVideoQueue` total cap = `6 * 1024 * 1024` (6 MiB), `max_packets = 8`, `max_age = 200 ms`, guaranteeing any valid admissible IDR (`<= 4 MiB`) fits an empty queue.
- Wire types in `crates/sl-protocol/src/messages.rs`:
  ```rust
  #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
  pub enum VideoCodecKind {
      H264,
  }

  #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
  pub enum VideoPipelineKind {
      #[default]
      Tile,
      HwH264,
  }

  #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
  pub struct HwVideoPacket {
      pub generation: u32,
      pub frame_seq: u64,
      pub display_id: u32,
      pub codec: VideoCodecKind,
      pub width: u16,
      pub height: u16,
      pub pts_us: u64,
      pub is_keyframe: bool,
      pub capture_ms: f32,
      pub encode_ms: f32,
      /// Standard ISO/IEC 14496-15 `avcC` record (required on every IDR keyframe).
      pub codec_config: Option<Vec<u8>>,
      /// Strictly 4-byte big-endian length-prefixed AVCC NAL access unit.
      pub data: Vec<u8>,
  }
  ```

### 3.3 Capability Envelope Negotiation, Single Atomic Transition & Pending Candidate Commit (`F-002`, `F-003`, `F-005`, `F-006`, `F-014`, `F-015`)
- **Module ownership (`F-015`):** `sl-input::host_capabilities_for_os(os)` remains input-only. `sl-core` composes `HostCapabilities` at session admission by merging `sl-input` with `sl_capture::probe_supported_hw_codecs()`.
- `DisplayInfo`: add `#[serde(default)] pub refresh_hz: Option<u32>` (`Some(hz)` when measured; `None` when unknown, `F-010`).
- `HostCapabilities`: add `#[serde(default)] pub supported_hw_codecs: Vec<VideoCodecKind>`.
- New `ControlMessage` variants:
  - `SetVideoPipeline { preferred_codec: Option<VideoCodecKind>, accepted_profiles: Vec<AvcProfileSpec>, supported_modes: Vec<HwVideoModeCap> }`:
    - `AvcProfileSpec { profile_idc: u8, constraint_flags: u8, max_level_idc: u8 }`: exact H.264 profile + constraint byte + maximum `level_idc` confirmed by `VideoDecoder.isConfigSupported` (e.g. High `0x64/0x00`, Main `0x4D/0x00`, Constrained Baseline `0x42/0xE0`).
    - `HwVideoModeCap { max_width: u16, max_height: u16, max_fps: u16 }`: list of confirmed resolution/FPS mode tuples (e.g. `[(3840, 2160, 120), (2560, 1440, 165), (1920, 1080, 165)]`) so a 4K@60/120 ceiling never caps a valid 1440p@165 mode (`F-006`).
    - Sent ONLY by the **owning rendering session WebView** via Tauri command `negotiate_video_codec(window, state, session_id, ...)` enforcing `state.verify_session_owner(&session_id, window.label())?` (`F-014`).
  - `VideoPipelineState { generation: u32, active: VideoPipelineKind, codec: Option<VideoCodecKind>, applied_fps: u16, coded_width: u16, coded_height: u16, display_id: u32, reason: Option<String> }`:
    - Announces every candidate or committed pipeline generation atomically, binding `display_id` + coded geometry to generation `G` for **both** HW (`SLHV`) and Tile (`SLVF`, keeping its 24-byte header frozen) (`F-006`).
- **Full Capability Envelope Probe (`F-002`, `F-006`):**
  - Independent of the user's initial FPS/resolution preset, the owning `RemoteSessionWindow` probes `VideoDecoder.isConfigSupported` across H.264 profiles (`High 0x64/0x00`, `Main 0x4D/0x00`, `Constrained Baseline 0x42/0xE0`) and resolution/FPS tiers (`3840×2160@120/60`, `2560×1440@165/144/120/60`, `1920×1080@165/120/60`) and sends the exact confirmed `accepted_profiles` + `supported_modes` via `negotiate_video_codec`.
  - If a subsequent live `SwitchDisplay` / `SetResolutionPreset` / `SetTargetFps` requests a mode not yet covered by `supported_modes`, the WebView re-probes the exact requested mode and sends an updated `SetVideoPipeline`.
- **Single Atomic Mode & Generation Commit (`F-002`, `F-003`, `F-005`):**
  1. Session activates on `Tile` (`generation = 1`).
  2. When Host accepts `SetVideoPipeline { preferred_codec: Some(H264), accepted_profiles, supported_modes }` (and `QualityMode != CrispText`):
     - Host selects `(coded_width, coded_height, applied_fps)` matching a confirmed `HwVideoModeCap` tuple (and display bounds), stops Tile capture (`release_capture_resources()`), starts native HW session targeting an accepted `(profile_idc, constraint_flags, max_level_idc)`, bumps `media_generation = G`, opens `StreamKind::HwVideoUni`, and emits `ControlMessage::VideoPipelineState { generation: G, active: HwH264, ... }`.
     - Host validates the native encoder's actual SPS + `avcC` (actual SPS coded width/height, `profile_idc`, `constraint_flags`, `level_idc`) against the negotiated profile & mode before transmitting the first IDR; if the native encoder emits a violating config, Host immediately aborts HW and falls back to Tile (`G + 1`).
     - Host treats generation `G` as **candidate-pending** with a **`2.5 s` end-to-end first-usable-frame deadline** (`F-005`).
  3. On BOTH Controller and `WsBridgeServer`, separate `committed_gen` and single `pending_candidate: Option<CandidateState>` govern `VideoUni` and `HwVideoUni` (`F-003`):
     - **Bidirectional media-before-control ordering:** Whether upgrading (`Tile → HwH264`) OR falling back (`HwH264 → Tile`), if a newer generation `G > committed_gen` arrives on a media stream slightly ahead of `VideoPipelineState(G)`, Controller holds at most 1 bounded pending stream for `G` until `VideoPipelineState(G)` confirms it (or drops it if unconfirmed within 500 ms).
     - Before forwarding any `HwVideoPacket` for `G` to `WsBridgeServer`, Controller enforces ALL wire, field, and bitstream validations (`F-008`): `generation == G`, `data.len() <= 4 MiB`, `config.len() <= 4 KiB`, valid 4-byte AVCC NAL structure (`validate_avcc_payload`), AND on every keyframe or parameter-set change: parses the **SPS RBSP inside `avcC`** to verify actual SPS coded dimensions match `packet.width/height` and fit a negotiated `HwVideoModeCap`, verifies `(profile_idc, constraint_flags, level_idc)` satisfies an `accepted_profiles` entry, and verifies an IDR NAL unit (type 5) is present in `data`.
     - While `G` is pending, `committed_gen` (Tile) stays painted on canvas (zero black screen!).
     - The owning WebView verifies the emitted `avc1.PPCCLL` via `isConfigSupported`, creates a fresh `VideoDecoder` tagged with `decoderGeneration = G`, decodes the IDR, and ONLY **after the first `VideoFrame` emerges from `output(frame)` and renders**, sends **`WS_OPCODE_HW_ACK(G, idr_seq)`**!
     - Upon receiving `WS_OPCODE_HW_ACK(G, idr_seq)`: `WsBridgeServer` and Controller atomically promote `committed_gen = G`, `active_pipeline = HwH264`, retire all `< G` streams/queues/queued draws/Tile credits, and send `ControlMessage::VideoAck { generation: G, frame_seq: idr_seq }` over QUIC — completing Host's `2.5 s` candidate deadline!
     - If `2.5 s` expires without `VideoAck(G, idr_seq)` (including when an IDR reaches `VideoDecoder` but produces zero output) OR WebView reports rejection/decode error via `negotiate_video_codec(null)`: Host tears down HW, increments `generation = G + 1`, restores Tile `SLVF` with a full snapshot, and emits `VideoPipelineState { generation: G + 1, active: Tile }`. Controller and `WsBridgeServer` atomically replace `committed_gen = G + 1` as `Tile`, retire all `< G + 1` pending candidate state, HW queues, queued draws, and bridge credits, and the WebView closes any `< G + 1` `VideoDecoder` + queued `VideoFrame`s (`F-003`).

### 3.4 Adjustable Target FPS & Honest Presentation Metrics (`F-008`, `F-010`, `F-011`)
- Expand `TargetFps` in `crates/sl-protocol/src/messages.rs` (mirrored in `apps/desktop/src/lib/tauriApi.ts`, `F-015`):
  ```rust
  #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
  pub enum TargetFps {
      Fps30,
      #[default]
      Fps60,
      Fps90,
      Fps120,
      Fps144,
      Fps165,
      MatchDisplay,
  }
  ```
- Pacing & clamping rules (`F-008`, `F-010`):
  - `TargetFps::effective_hz(&self, display_refresh_hz: Option<u32>, decoder_max_fps: Option<u16>) -> u32`:
    - `MatchDisplay`: `display_refresh_hz.unwrap_or(60).clamp(30, 240)`.
    - Fixed `FpsN`: `N`, clamped to `hz` **only when `display_refresh_hz == Some(hz)`** (when `None`, fixed targets are NOT clamped to 60 Hz).
    - In `HwH264` mode, also clamped to `decoder_max_fps`.
  - `TargetFps::interval_us(&self, display_refresh_hz: Option<u32>, decoder_max_fps: Option<u16>) -> u64`: `1_000_000 / effective_hz` (exact `Duration::from_micros` pacing).
- Extend `SessionTelemetry` with `#[serde(default)]` fields (`F-011`):
  - `submitted_draw_fps: f32` (distinct `requestAnimationFrame` WebGL draw submissions/sec — honestly defined as submitted draws rather than OS scanout confirmation)
  - `dropped_frames: u32`
  - `active_pipeline: VideoPipelineKind`
  - `applied_fps: u16`

### 3.5 Localhost Binary Bridge (`SLHV`, `WS_OPCODE_PRESENT_STATS`, `WS_OPCODE_HW_ACK`) (`F-003`, `F-006`)
- Keep `SLVF` (24-byte header) and client opcodes `0x01..0x07` frozen unchanged.
- Add `SLHV` (`0x53 0x4C 0x48 0x56`) **40-byte LE header** (includes `display_id` so displayed geometry & pointer input display ID commit atomically with the rendered frame, `F-006`):
  - `[0..4]` `"SLHV"`, `[4..12]` `frame_seq: u64`, `[12..20]` `pts_us: u64`, `[20..24]` `display_id: u32`, `[24..26]` `width: u16`, `[26..28]` `height: u16`, `[28..32]` `generation: u32`, `[32..34]` `flags: u16` (`0x0001 = KEYFRAME`, `0x0002 = GENERATION_CHANGED`), `[34..36]` `config_len: u16`, `[36..40]` `payload_len: u32`, followed by `codec_config[config_len]` + `data[payload_len]`.
- Add `WS_OPCODE_PRESENT_STATS = 0x08` (17 bytes: `u8 opcode`, `f32 submitted_draw_fps`, `u32 dropped_frames`, `f32 decode_ms`, `f32 present_ms`).
- Add `WS_OPCODE_HW_ACK = 0x09` (13 bytes: `u8 opcode`, `u32 generation`, `u64 frame_seq`) (`F-003`, `F-016`): strictly generation-scoped ACK that releases BOTH `WsBridgeServer` HW credits AND drives Controller's QUIC `ControlMessage::VideoAck { generation, frame_seq }`!

---

## 4. Native Hardware Capture & Encode Architecture (`crates/sl-capture`)

### 4.1 Unified Native Interface, Discontinuity & Persistent Parameter-Set Contracts (`F-004`, `F-005`, `F-007`, `F-013`)
Introduce `crates/sl-capture/src/hw_video.rs`:
- `HwVideoConfig { display_id: u32, width: u16, height: u16, target_fps: u32, bitrate_bps: u32, target_profile: AvcProfileSpec, codec: VideoCodecKind }` (dimensions rounded down to even integers `>= 16`).
- `HwEncodedFrame { display_id: u32, width: u16, height: u16, pts_us: u64, is_keyframe: bool, discontinuity: bool, capture_ms: f32, encode_ms: f32, codec_config: Option<Vec<u8>>, data: Vec<u8> }`.
- `HwVideoError`: `Unsupported`, `SecureDesktopPaused`, `DisplayChanged`, `PermissionDenied(String)`, `EncoderFailed(String)`, `Stopped`.
- `HwVideoEncoderSession: Send`: `recv_frame(timeout)`, `force_keyframe()`, `update_bitrate(bitrate_bps)`, `stop()`.
- **Unified Native Discontinuity Contract (`F-004`):** Both macOS and Windows native backends gate their bounded output channel (`sync_channel(4)`) with an internal `awaiting_idr` state: any dropped output access unit sets `awaiting_idr = true` + `force_keyframe = true`, drops ALL subsequent non-IDR P-frames inside the native backend, and tags the next emitted IDR with `discontinuity = true`. Core responds by rolling `generation += 1` + resetting `HwVideoUni` before sending that IDR.
- **Persistent Parameter-Set Cache & 4-Byte AVCC Normalization (`F-013`, `F-008`):** `AvccNormalizer` retains latest `(sps, pps, avcC)` across samples (even when delivered separately from IDR), attaches `Some(cached_avcC)` to every emitted IDR, normalizes 1/2/4-byte NAL length fields to strictly 4-byte BE AVCC, and `validate_avcc_payload` + `parse_sps_coded_dimensions_and_profile` validate NAL structure, SPS RBSP coded width/height, and `(profile_idc, constraint_flags, level_idc)`.
- **Exclusive Capture Ownership (`F-007`):** `ScreenCapturer::release_capture_resources(&mut self)` releases Windows `IDXGIOutputDuplication` strictly before `WindowsHwVideoSession` starts, with `recreate()` on rollback/fallback.
- `MockHwVideoEncoder`: supports steady motion, static retained-frame IDR, slow/stalled output (testing 2.5s deadline), discontinuity drop, `SecureDesktopPaused`, and `DisplayChanged`.

### 4.2 macOS Backend: `ScreenCaptureKit` (`SCStream`) + `VideoToolbox` (`VTCompressionSession`)
- Files: `crates/sl-capture/build.rs`, `crates/sl-capture/src/macos_sc_vt.m` (ObjC ARC via `cc` linking `-framework ScreenCaptureKit -framework VideoToolbox -framework CoreMedia -framework CoreVideo -framework Foundation`), `crates/sl-capture/src/hw_macos.rs`.
- Capture: `SCShareableContent` → `SCContentFilter` → `SCStreamConfiguration` (`width`, `height`, `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` GPU NV12, `minimumFrameInterval = CMTimeMake(1, target_fps)`, `queueDepth = 3`, `showsCursor = YES`, `capturesAudio = NO`).
- **Retained-frame static IDR (`F-005`):** Retains the last complete `CVPixelBufferRef` (`CFRetain`/`CFRelease` under `NSLock`). When `force_keyframe()` is called on an idle desktop, immediately submits the retained `CVPixelBufferRef` to `VTCompressionSessionEncodeFrame` with `kVTEncodeFrameOptionKey_ForceKeyFrame = kCFBooleanTrue`.
- Encode: `VTCompressionSessionCreate` (`kCMVideoCodecType_H264`, `RealTime = true`, `AllowFrameReordering = false`, profile selected to match `target_profile.profile_idc` (`kVTProfileLevel_H264_High_AutoLevel` / `Main_AutoLevel` / `Baseline_AutoLevel`), `AverageBitRate`, `ExpectedFrameRate`, `MaxKeyFrameInterval = target_fps * 3`, hardware encoder enabled).
- Output callback: inspects `nal_unit_header_length` (normalizing to 4-byte BE AVCC if `!= 4`), caches `avcC`, enforces `awaiting_idr` discontinuity gate, delivers via `sync_channel(4)`.
- Refresh rate (`F-010`): `CGDisplayMode::refresh_rate()` (`> 0.5` → `Some(rate.round() as u32)`; `0` → `None`; ProMotion reports nominal peak Hz).

### 4.3 Windows Backend: DXGI + D3D11 VideoProcessor + Tracked-Sample Media Foundation Hardware MFT (`F-005`, `F-007`, `F-009`, `F-013`)
- File: `crates/sl-capture/src/hw_windows.rs` (`windows = "0.58"` with `Win32_Media_MediaFoundation`, `Win32_System_Com`, `Win32_System_Variant`, `Win32_Graphics_Direct3D11`).
- **Strict DXGI Ownership, RAII `ReleaseFrame` & Exact Error Classification (`F-007`, `F-009`):**
  - Started strictly after `WindowsScreenCapturer::release_capture_resources()`.
  - Every successful `AcquireNextFrame(wait_ms)` binds an RAII `AcquiredFrameGuard` that unconditionally calls `ReleaseFrame()` on drop, including when `frame_info.AccumulatedFrames == 0`.
  - Exact error classification mirroring `platform_windows.rs:364-378`: when `is_secure_desktop_active() == true` (pre-check, `E_ACCESSDENIED`, or `DXGI_ERROR_ACCESS_LOST`), return `HwVideoError::SecureDesktopPaused`; when `is_secure_desktop_active() == false`, route **both** `E_ACCESSDENIED` and `DXGI_ERROR_ACCESS_LOST` (alongside `DXGI_ERROR_DEVICE_REMOVED`, `DXGI_ERROR_DEVICE_RESET`, and `DXGI_ERROR_SESSION_DISCONNECTED`) to `HwVideoError::DisplayChanged`.
- **Explicit Lease-Tracked GPU NV12 Pool & Shared-Device Sync (`F-007`, `F-005`):**
  - Capture and MFT share one multithread-protected `ID3D11Device` (`ID3D10Multithread::SetMultithreadProtected(true)` bound to `IMFDXGIDeviceManager`). `ID3D11VideoDevice` + `ID3D11VideoContext::VideoProcessorBlt` converts BGRA desktop `ID3D11Texture2D` → GPU NV12 `ID3D11Texture2D` at `(dst_w, dst_h)`, followed by `ID3D11DeviceContext::Flush()` before MFT submission so D3D11 command-queue ordering strictly precedes MFT GPU reads.
  - Pool of 6 NV12 textures owned by a `SlotLeasePool` (`Mutex<VecDeque<usize>>` free list): each leased slot is packaged into a tracked `IMFSample` backed by **`MFCreateDXGISurfaceBuffer(IID_ID3D11Texture2D, nv12_tex, 0, false)`** with **`IMFTrackedSample::SetAllocator(&SlotReleaseCallback)`** (implementing `IMFAsyncCallback`; if a driver rejects tracked samples, fall back to a dedicated synchronous staging fence before returning the slot). The slot index returns to the free list **exclusively when Media Foundation invokes `SlotReleaseCallback::Invoke`** confirming the MFT has finished reading and released the sample! (If all 6 slots are currently leased by a slow MFT, capture skips the frame without overwriting any in-flight GPU surface.)
  - A **separate dedicated** GPU texture `retained_nv12` (never leased to the MFT; updated via `CopyResource` before leasing a pool slot) provides instant static-desktop forced IDRs by copying `retained_nv12` into a freshly leased free pool slot (`F-005`).
- **Media Foundation Hardware H.264 MFT:**
  - `CoInitializeEx(COINIT_MULTITHREADED)` + `MFStartup` on dedicated encoder thread; `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, NV12 -> H264)`; unlocks async MFTs (`MF_TRANSFORM_ASYNC_UNLOCK = 1`), binds `IMFDXGIDeviceManager`, configures H.264 output type matching `target_profile` (`profile_idc`, `level <= target_profile.max_level_idc`, `(dst_w, dst_h)`, `target_fps`, `bitrate_bps`) BEFORE NV12 input type, sets `CODECAPI_AVLowLatencyMode = true` and `CODECAPI_AVEncMPVDefaultBPictureCount = 0`.
  - Normalizes Annex-B output through persistent `AvccNormalizer` (`F-013`) and enforces the `awaiting_idr` discontinuity gate (`F-004`).
- Refresh rate (`F-010`): `platform_windows.rs` sets `refresh_hz: (devmode.dmDisplayFrequency > 0).then_some(devmode.dmDisplayFrequency)`.

### 4.4 Linux Refresh Rate & Fallback (`F-010`)
- `crates/sl-capture/src/hw_stub.rs`: `probe_supported_hw_codecs()` returns `vec![]` (Linux stays on X11 Tile `SLVF`).
- `crates/sl-capture/src/platform_linux.rs`: compute active XRandR CRTC mode refresh (`dot_clock / (htotal * vtotal)`) to populate `DisplayInfo.refresh_hz: Option<u32>`.

---

## 5. Unified Host Media Controller, End-to-End Credits & Backpressure (`sl-core`, `ws_bridge`, Frontend)

### 5.1 Unified Host Media Controller & Shared Link Limiter (`crates/sl-core/src/host.rs`) (`F-005`, `F-006`, `F-009`, `F-012`, `F-016`)
- Single coordinated media controller owns Tile and HW pipelines exclusively, routing live `SwitchDisplay`, `SetResolutionPreset`, `SetTargetFps`, `SetQualityMode`, and `SetVideoPipeline`:
  - Recomputes `(display_id, coded_w, coded_h, applied_fps, bitrate_bps)` clamped to display bounds, `refresh_hz`, and Controller's negotiated capability envelope; restarts HW session cleanly whenever `(display_id, coded_w, coded_h, applied_fps)` changes and emits `VideoPipelineState`.
  - Arms `2.5 s` candidate-generation deadline until `VideoAck(G, idr_seq)` arrives from Controller (confirming owning WebView decoded the first IDR); on timeout, tears down HW, increments `generation`, restores Tile `SLVF` with full snapshot, and emits `VideoPipelineState { active: Tile }`.
  - Reuses the exact same 16 KB chunked `write_frame_progress_aware` writer acquiring `self.conn.shared_limiter()` tokens for BOTH Tile and HW packets (`F-012`).
  - **Host HW Credit & Pacing (`F-008`, `F-016`):** Host tracks `inflight` HW frames (`limit = ((rtt_ms / (interval_us / 1000.0)).ceil() as usize + 2).clamp(2, 8)` capped by `<= 120 ms` frame-age budget). Each entry is released strictly by `ControlMessage::VideoAck { generation, frame_seq }` for the matching generation.
  - **Windows Secure Desktop & Display Loss (`F-009`):** On `SecureDesktopPaused`: stop HW session, emit `CaptureStatus::SecureDesktopPaused`, retry HW startup with `150ms..500ms` backoff until desktop unlocks (falling back to Tile if HW cannot recreate), roll `generation += 1`, emit `CaptureStatus::Active`. On `DisplayChanged`: re-enumerate displays, recompute dimensions/Hz, restart HW (or fallback to Tile), roll `generation += 1`.
  - **Adaptive Bitrate (ABR):** `Auto` 20–45 Mbps, `Smooth` 10–25 Mbps (scaled by pixels & FPS); step down 25% on `DeltaStall` (floor 4 Mbps) and recover +10% every 3 s without stalls.

### 5.2 Controller & Localhost Bridge End-to-End ACK Flow (`crates/sl-core/src/controller.rs`, `ws_bridge.rs`) (`F-002`, `F-003`, `F-008`, `F-016`)
- **Explicit End-to-End HW Credit Contract (`F-016`):**
  1. Controller receives `HwVideoPacket(G, seq)` on `HwVideoUni`, validates pre-alloc/field/AVCC/profile/level bounds (`F-008`), and enqueues into bounded `HwVideoQueue` (`max_packets = 8`, `max_bytes = 6 MiB`, `max_age = 200 ms`). Does **NOT** send QUIC `VideoAck` yet!
  2. `WsBridgeServer` dequeues `SLHV(G, seq)` when `hw_credits > 0` (`MAX_HW_WS_INFLIGHT = 4`, reset on every generation change) and sends over `127.0.0.1` WS.
  3. Owning WebView submits `EncodedVideoChunk` to `VideoDecoder`:
     - For a **candidate generation's first IDR**: waits until the first decoded `VideoFrame` emerges in `output(frame)` and renders before sending `WS_OPCODE_HW_ACK(G, seq)`!
     - For **steady-state frames** on an already-committed generation: sends `WS_OPCODE_HW_ACK(G, seq)` immediately when `decoder.decodeQueueSize <= 3` (or as soon as the next frame drains below 3), applying bounded backpressure directly from `WebCodecs`.
  4. `WsBridgeServer` tracks an explicit in-flight `(generation, frame_seq)` set so each `(generation, frame_seq)` releases credit **strictly once** (duplicate or stale-generation ACKs are ignored). On valid `WS_OPCODE_HW_ACK(G, seq)`: releases 1 bridge HW credit AND calls `ControllerSession::on_hw_frame_acked(G, seq)`, which promotes `G` (if pending) and sends `ControlMessage::VideoAck { generation: G, frame_seq: seq }` over QUIC to release Host credit!
- **Queue Overflow, Expiry & Reattach Rollover (`F-002`, `F-016`):** On `HwVideoQueue` overflow/age expiry or WS bridge reattach: flush the queue, send throttled `ControlMessage::RequestKeyframe { generation }` (max 1 per 250 ms), and have Host perform an **explicit generation rollover (`generation += 1`)** that cleanly retires BOTH Host and Bridge credit ledgers for `< new_gen` before emitting the replacement IDR — guaranteeing zero leaked or double-counted credits across recovery.

### 5.3 Frontend `WebCodecs` Decoder + WebGL2 Renderer (`apps/desktop/src/lib/hwVideoRenderer.ts`, `webglRenderer.ts`, `RemoteSessionWindow.tsx`)
- Probes full H.264 decoder capability envelope (`accepted_profiles` + `supported_modes`) and invokes owner-checked `negotiate_video_codec`.
- Tags every `VideoDecoder` with `decoderGeneration`; any callback from `< activeGeneration` closes the `VideoFrame` and returns (`F-003`).
- On `SLHV` IDR: parses exact RFC 6381 `avc1.PPCCLL` from `avcC[1..4]`, configures `VideoDecoder`, and keeps the prior Tile canvas visible until the first `VideoFrame` actually draws (`F-002`, `F-005`).
- Commits displayed geometry (`width`, `height`) and pointer input `display_id` strictly upon the first drawn frame of generation `G` — from the `SLHV` packet's `display_id` + `width/height` in `HwH264` mode, and from generation `G`'s `VideoPipelineState` metadata in `Tile` mode (`F-006`).
- Closes every superseded unpresented `VideoFrame` (`prev.close()`, `droppedFrames++`) and every drawn `VideoFrame` immediately after `gl.texImage2D` + `gl.drawArrays`, emitting `WS_OPCODE_PRESENT_STATS (0x08)` every 500 ms.
- On `VideoDecoder` error: closes decoder and invokes `negotiate_video_codec(null)` for instant Tile `SLVF` fallback.

---

## 6. UI: Pipeline Indicator & Adjustable Frame Rate Controls

- **`RemoteHud.tsx`**:
  - Display list shows real refresh rate when `Some(hz)` (`DISPLAY1 · 2560×1440 · 165Hz`) or omits Hz when `None`.
  - Quality/Performance menu exposes:
    - 画质模式：`自动 (H.264 硬解)` / `流畅 (低延迟 H.264)` / `文字锐利 (瓦片)`
    - 分辨率：`逻辑 1x` / `1080p` / `原生`
    - **帧率档位**：`30` / `60` / `90` / `120` / `144` / `165` / `自动匹配屏幕` — shows applied effective Hz (`applied_fps`) and notes when capped by a known lower display refresh rate (or "刷新率未知" when `refresh_hz == None`).
  - Telemetry pill shows active pipeline badge (`H.264` / `瓦片`), distinct `submitted_draw_fps`, and latency ms.
- **`PreferencesView.tsx`**:
  - Default Target FPS selector updated to `30 / 60 / 90 / 120 / 144 / 165 / 自动匹配屏幕` (preserving saved `Fps30`/`Fps60`).

---

## 7. Verification Criteria & Test Matrix (`F-011`, `F-012`)

1. **Automated Unit, Bridge & E2E Tests:**
   - `sl-protocol`: `PROTOCOL_VERSION == 2`, `StreamKind::HwVideoUni = 0x05`, `HwVideoPacket` roundtrip, `SLHV` (40-byte header incl. `display_id`) + `WS_OPCODE_HW_ACK` + `WS_OPCODE_PRESENT_STATS` golden bytes, `TargetFps` clamping for `Some(165)` / `Some(60)` / `None`.
   - `sl-capture`: `AvccNormalizer` & `annex_b_to_avcc_and_config` (split SPS/PPS samples, 3/4-byte start codes, 1/2/4-byte length normalization, SPS RBSP coded dimensions & `profile_idc`/`constraint_flags`/`level_idc` validation); Windows `SlotLeasePool` slow-consumer pool-exhaustion test AND real Windows MFT test verifying zero surface reuse while all 6 pool slots are leased (`F-007`); live Windows MediaFoundation HW smoke & live macOS `SCStream + VideoToolbox` smoke.
   - `sl-core` E2E (`MockHwVideoEncoder`):
     - Tile → `HwH264` upgrade + adversarial out-of-order Tile/HW/control arrival + generation-scoped `WS_OPCODE_HW_ACK` end-to-end credit flow (`F-003`, `F-016`).
     - Bounded framing/field rejection cases: legal wire size with `payload > 4 MiB`, `config > 4 KiB`, out-of-envelope dimensions, or out-of-profile `avcC` (`F-008`).
     - Native discontinuity drop skips dependent P-frames and triggers rollover IDR (`F-004`).
     - Static-desktop reattach IDR + `2.5 s` no-output candidate-generation fallback to Tile (`F-005`).
     - Live `SwitchDisplay` / `SetResolutionPreset` / `SetTargetFps` reconfiguring HW encoder (`F-006`).
     - Windows `SecureDesktopPaused` vs ordinary `DisplayChanged` access-loss recovery in HW mode (`F-009`).
     - **50 Mbps loaded control P95 `< 15 ms` with active `HwH264` + concurrent file transfer** (`F-012`).
   - `ws_bridge_tests`: generation-scoped `WS_OPCODE_HW_ACK` credit isolation & owner-window authorization on `negotiate_video_codec` (`F-003`, `F-014`).
   - Frontend Vitest: `SLHV` parser, `codecStringFromAvcC`, `WS_OPCODE_HW_ACK` / `WS_OPCODE_PRESENT_STATS` encoders, `RemoteHud` FPS controls & display-cap messaging.
2. **Physical Hardware Acceptance Matrix (`F-011`):**
   - *Metric scope note:* `submitted_draw_fps` explicitly measures distinct WebGL `requestAnimationFrame` draw submissions per second inside the session window (distinct from OS compositor / external hardware scanout verification; optional Windows ETW/PresentMon capture can additionally inspect OS swapchain flips on the 165 Hz display).
   - **High-Refresh End-to-End Presentation (Windows 165 Hz Dual-Instance Test):** Two distinct `SCREENLINK_CONFIG_DIR` instances on the `2560×1440 @ 165 Hz` RTX 5060 Ti Windows machine (DXGI + NVENC Hardware MFT → loopback QUIC → real WebView2 165 Hz `WebCodecs` + WebGL2 window) under continuous desktop motion:
     - `1440p @ 120 Hz` target: `>= 110 submitted_draw_fps`, host `capture+encode < 5 ms`.
     - `1440p @ 165 Hz` target: `>= 135 submitted_draw_fps`, host `capture+encode < 5 ms`.
   - **Cross-Machine LAN Verification (`Windows RTX 5060 Ti 165 Hz` ↔ `macOS Apple Silicon 60 Hz`):**
     - macOS Host (`SCStream + VideoToolbox`) → Windows Controller (`165 Hz` WebView2): `>= 55 submitted_draw_fps`, `capture+encode < 5 ms`, zero black screen on `Auto ↔ CrispText` live toggles.
     - Windows Host (`DXGI + NVENC MFT`) → macOS Controller (`60 Hz` WKWebView): `>= 55 submitted_draw_fps` (or clean Tile fallback if WKWebView rejects level), zero `VideoFrame` memory growth across 60 s run.
