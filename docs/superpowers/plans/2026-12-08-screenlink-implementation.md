# ScreenLink（屏幕互联）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build **ScreenLink**, a cross-platform (macOS / Windows / Linux) LAN low-latency remote desktop client with Tauri v2 Apple-minimalist UI, standalone remote control windows, cryptographic Trust-on-Accept passwordless reconnect, bidirectional clipboard sharing, and concurrent single-file/recursive-folder transfer.

**Architecture:** A 9-crate strictly acyclic Rust workspace (`sl-protocol` → domain crates → `sl-core`) implements Ed25519/X.509 QUIC mTLS, adaptive 64×64 dirty-tile hybrid encoding (4:4:4 LZ4 + JPEG + static lossless refinement), native OS screen/cursor/input/clipboard backends, and handle-bound atomic no-replace file transfer. A Tauri v2 desktop shell (`apps/desktop`, depending strictly on `sl-core` and `sl-protocol`) hosts the Apple-minimalist React 19 + Tailwind CSS v4 UI and connects each standalone remote session window to Rust via an authenticated `127.0.0.1` single-use-token binary WebSocket driving WebGL2 `texSubImage2D` dirty-tile rendering.

**Tech Stack:** Rust 1.99 (`quinn`, `rustls` with `ring`, `rcgen`, `postcard`, `lz4_flex`, `jpeg-encoder`, `zune-jpeg`, `rayon`, `tokio-tungstenite`, `windows` DXGI/Win32, macOS `core-graphics`, Linux pure-Rust `x11rb`, `enigo`, `arboard`), Tauri v2, React 19, TypeScript, Vite, Tailwind CSS v4, WebGL2, Vitest.

**Spec:** [docs/superpowers/specs/2026-12-08-lan-remote-desktop-design.md](file:///d:/Project/屏幕互联/docs/superpowers/specs/2026-12-08-lan-remote-desktop-design.md)

## Global Constraints

- **Zero third-party C codec/OpenSSL/libclang dependencies**: `rustls` MUST use `ring` (not `aws-lc-rs`); codecs MUST be pure Rust (`lz4_flex`, `jpeg-encoder`, `zune-jpeg`); Linux capture MUST use pure Rust `x11rb` (never `xcap`/`libpipewire`).
- **Strict one-way crate DAG**: `sl-protocol` is the leaf crate with zero platform/network/GUI dependencies; all wire DTOs (`DisplayInfo`, `PhysicalKeyCode`, `HostCapabilities`, `TargetFps`, `StreamKind`, `ControlMessage`, `VideoFramePacket`, `ClipboardPacket`, `FileOffer`, `DirEntry`, etc.) live exclusively in `sl-protocol`. `apps/desktop/src-tauri` MUST depend ONLY on `sl-core` and `sl-protocol` (never directly on `sl-identity`, `sl-transport`, `sl-capture`, etc.).
- **Platform boundaries**: Windows V1 is strictly user-mode (`Ctrl+Alt+Del` and `Win+L` MUST be omitted from `HostCapabilities`); Linux Controller supports X11 + Wayland while Linux Host natively supports X11 and gracefully degrades to Controller-only on Wayland (`XDG_SESSION_TYPE=wayland`); macOS Host checks Screen Recording and Accessibility TCC permissions before activating native Host backends while keeping Controller mode active.
- **Default ports, cadences & limits**: QUIC `27890/udp`, LAN discovery multicast `239.255.42.99:27891` + broadcast every `2s` (`7s` TTL), `TargetFps` defaults to `60 fps` (selectable `30`/`60 fps`), `MAX_QUIC_VIDEO_INFLIGHT = 2`, `MAX_WS_INFLIGHT = 2`, ordinary delta stall `150ms` (write stall OR oldest unacked delta expiration), replacement keyframe no-progress `500ms` / ack ceiling `max(1000ms, frame_bytes / 128 KB/s)`, pending approval limits (`10s` per-`device_id` reject cooldown, max `5` global pending requests, `60s` expiry), clipboard caps `4 MB` text / `16 MB` RGBA image, file chunks `256 KB`, max `3` concurrent file streams, `allowed_roots` defaults to `$HOME` + `~/Downloads/ScreenLink`.
- **Frozen Binary Bridge Wire Layout (Little-Endian, shared across `sl-protocol` / `sl-codec` / Task 8 / Task 9)**:
  - **Server → WebView `SLVF` frame (24-byte LE header + `tile_count` tiles)**:
    - `[0..4]` `magic: [u8; 4] = *b"SLVF"`
    - `[4..12]` `frame_seq: u64`
    - `[12..14]` `width: u16` (clamped `<= 65535`)
    - `[14..16]` `height: u16` (clamped `<= 65535`)
    - `[16..20]` `generation: u32`
    - `[20..22]` `tile_count: u16`
    - `[22..24]` `flags: u16` (`bit 0 = is_full_snapshot`, `bit 1 = generation_changed`)
    - Per tile: `[x: u16, y: u16, w: u16, h: u16, rgba_bytes[w * h * 4]]`
  - **WebView → Server binary packets (Little-Endian)**:
    - `0x01 WS_ACK` (9 bytes): `[0x01, frame_seq: u64]`
    - `0x02 PointerMove` (17 bytes): `[0x02, display_id: u32, nx: f32, ny: f32, input_seq: u32]`
    - `0x03 MouseButton` (19 bytes): `[0x03, display_id: u32, nx: f32, ny: f32, input_seq: u32, button: u8, pressed: u8]`
    - `0x04 MouseScroll` (25 bytes): `[0x04, display_id: u32, nx: f32, ny: f32, input_seq: u32, dx: f32, dy: f32]`
    - `0x05 KeyEvent` (4 bytes): `[0x05, physical_key_code: u16, pressed: u8]`
    - `0x06 TextInput` (5 + N bytes, `N <= 4096`): `[0x06, byte_len: u32, utf8_bytes[byte_len]]`
    - `0x07 ReleaseAllKeys` (1 byte): `[0x07]`
- **Apple Minimalist UI tokens**: System/Light/Dark adaptive (`#F5F5F7`/`#FFFFFF`/`#007AFF` light; `#1C1C1E`/`#2C2C2E`/`#0A84FF` dark), SF Pro + PingFang SC/Microsoft YaHei UI font stack, `tabular-nums` on all numeric telemetry, `14px` cards, `180ms cubic-bezier(0.2, 0.8, 0.2, 1)` transitions.
- **TDD & verification hygiene**: Every task writes failing tests first, verifies failure, implements minimal code, verifies passing tests, and commits cleanly.

## Review Focus

1. **Corrupted, oversized, or out-of-bounds video tile headers (`x + w > width`, `y + h > height`, malicious LZ4 decompressed size, mismatched JPEG dimensions)** must fail cleanly with bounded allocation in `ClientFramebuffer::apply_frame` without panicking or corrupting prior pixels (pinned in **Task 3**).
2. **Stale approval after caller disconnect** (Controller drops QUIC while Host approval sheet is open, then Host user clicks "Allow & Trust") must fail admission cleanly without writing durable trust to `trusted_peers.json` (pinned in **Task 7**).
3. **UTF-8 Chinese filenames vs. Windows reserved/control-char filenames** (`"项目方案.pdf"` allowed; `"CON"`, `"NUL.txt"`, trailing dots/spaces, control chars, `..` rejected) in `validate_relative_segments` and file publishing (pinned in **Task 1** & **Task 6**).
4. **Zero-sized / minimized canvas or letterbox-bar clicks** in WebGL2 coordinate mapping must never emit `NaN`/`Infinity` and must cleanly ignore or clamp clicks outside the video rect (pinned in **Task 9**).
5. **Non-text/non-image OS clipboard transitions** (e.g., copying an empty string or Finder/Explorer file handle yielding `ClipboardContent::Empty`) must not panic, spam empty packets, or leave `pending_remote_suppression` stuck (pinned in **Task 4**).

---

### Task 1: Workspace Bootstrap & `sl-protocol` (Wire DTOs, Stream Kinds, Bridge Format & Path Validator)

**Files:**
- Create: `.gitignore`
- Create: `Cargo.toml`
- Create: `crates/sl-protocol/Cargo.toml`
- Create: `crates/sl-protocol/src/lib.rs`
- Create: `crates/sl-protocol/src/messages.rs`
- Create: `crates/sl-protocol/src/framing.rs`
- Create: `crates/sl-protocol/src/bridge.rs`
- Create: `crates/sl-protocol/src/path.rs`
- Test: `crates/sl-protocol/tests/protocol_tests.rs`

**Interfaces:**
- Consumes: none (leaf crate).
- Produces:
  - Constants: `PROTOCOL_VERSION: u16 = 1`, `DEFAULT_QUIC_PORT: u16 = 27890`, `DEFAULT_DISCOVERY_PORT: u16 = 27891`, `DISCOVERY_MULTICAST_V4: &str = "239.255.42.99"`, `MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024`, `MAX_VIDEO_FRAME_BYTES: usize = 32 * 1024 * 1024`, `MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024`, `MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024`, `FILE_CHUNK_BYTES: usize = 256 * 1024`, `SLVF_MAGIC: [u8; 4] = *b"SLVF"`, `SLVF_HEADER_BYTES: usize = 24`.
  - Stream classification & initiator rules:
    - `StreamKind` (`#[repr(u8)]`): `Control = 0x01` (Stream #0, Controller-initiated, cardinality 1), `Clipboard = 0x02` (Controller-initiated after `SessionActive`, cardinality 1), `FileTransfer = 0x03` (either peer after `SessionActive`, **shared connection budget of at most 3 concurrent file streams total across both directions**), `VideoUni = 0x04` (Host-initiated unidirectional stream after `SessionActive`, 1 active per `generation`).
  - Types: `DeviceId` (validated 64-char lowercase hex newtype with `short_code(&self) -> String` and `prefix8(&self) -> [u8; 8]`), `OsKind`, `ShortcutId`, `HostCapabilities`, `DisplayInfo`, `ResolutionPreset`, `QualityMode`, `TargetFps` (`Fps30 | Fps60`, default `Fps60`), `PhysicalKeyCode(u16)`, `MouseButton`, `CaptureStatus`, `PermissionReport`, `DiscoveryBeacon`, `AuthHello`, `AuthDecision`, `RejectReason`, `SessionCloseReason`, `ControlMessage` (including `BatchStart`, `BatchReady`, `BatchRejected`, `BatchDir`, `BatchComplete`), `PointerDatagram`, `TileEncoding`, `VideoTile`, `VideoFramePacket`, `ClipboardKind`, `ClipboardPacket`, `TransferDirection`, `DownloadKind` (`SingleFile | FolderBatch`), `FileOffer`, `FileAccept`, `FileRejectReason`, `FileFinish`, `DirEntry`, `SkippedEntry`, `SessionTelemetry`, `WsClientPacket` (`WsAck`, `PointerMove`, `MouseButton`, `MouseScroll`, `KeyEvent`, `TextInput`, `ReleaseAllKeys`).
  - Functions: `encode_frame<T: Serialize>(&T, max_bytes: usize) -> Result<Vec<u8>, ProtocolError>`, `decode_frame<T: DeserializeOwned>(&[u8], max_bytes: usize) -> Result<T, ProtocolError>`, `write_framed_async`, `read_framed_async`, `decode_ws_client_packet(&[u8]) -> Result<WsClientPacket, ProtocolError>`, `encode_ws_client_packet(&WsClientPacket) -> Result<Vec<u8>, ProtocolError>`, `validate_relative_segments(&[String]) -> Result<(), ProtocolError>`.

- [ ] **Step 1: Initialize Git repository, `.gitignore`, root `Cargo.toml` workspace, and `crates/sl-protocol/Cargo.toml`**

Initialize git (`git init`), commit the approved spec & plan on `main`, and create working branch `feat/screenlink-v1`. Create `.gitignore` (`/target`, `node_modules`, `dist`, `*.slpart`, `.env*`), root `Cargo.toml` (`members = ["crates/*"]`), and `crates/sl-protocol/Cargo.toml` depending only on pure-Rust leaf support crates (`serde`, `postcard`, `thiserror`, `hex`, `tokio` with `io-util`, zero platform/network/GUI/C deps).

- [ ] **Step 2: Write failing tests in `crates/sl-protocol/tests/protocol_tests.rs`**

```rust
#[test]
fn roundtrip_all_control_video_clipboard_file_messages_and_stream_kinds() {
    // Assert encode_frame -> decode_frame roundtrip for all ControlMessage variants
    // (including TargetFps, VideoAck, MouseButton, MouseScroll, Key, TextInput, ReleaseAllKeys,
    // CursorShapeUpdate, CaptureStatusChanged, ListDir, DirListing, RequestFileDownload,
    // FileDownloadRejected, BatchStart, BatchDir, BatchComplete, Ping, Pong),
    // VideoFramePacket, PointerDatagram, ClipboardPacket, FileOffer, FileFinish, and StreamKind u8 conversion.
}

#[test]
fn bridge_binary_packet_golden_byte_fixtures_match_frozen_layout() {
    // Verify exact byte offsets and little-endian encoding for 9-byte WS_ACK (0x01),
    // 17-byte PointerMove (0x02), 19-byte MouseButton (0x03), 25-byte MouseScroll (0x04),
    // 4-byte KeyEvent (0x05), TextInput (0x06), and 1-byte ReleaseAllKeys (0x07),
    // plus rejection of truncated packets and TextInput > 4096 bytes.
}

#[test]
fn rejects_oversized_and_truncated_frames() { ... }

#[test]
fn validates_relative_segments_and_rejects_traversal_or_windows_reserved() {
    assert!(validate_relative_segments(&["项目方案.pdf".into()]).is_ok());
    assert!(validate_relative_segments(&["src".into(), "main.rs".into()]).is_ok());
    for bad in [
        vec![], vec!["".into()], vec![".".into()], vec!["..".into()],
        vec!["a/b".into()], vec!["a\\b".into()], vec!["C:".into()],
        vec!["CON".into()], vec!["NUL.txt".into()], vec!["bad.".into()],
        vec!["bad ".into()], vec!["a\0b".into()],
    ] {
        assert!(validate_relative_segments(&bad).is_err(), "expected err for {bad:?}");
    }
}
```

- [ ] **Step 3: Run tests to verify failure**

Run: `cargo test -p sl-protocol`
Expected: FAIL.

- [ ] **Step 4: Implement `crates/sl-protocol/src/{lib.rs, messages.rs, framing.rs, bridge.rs, path.rs}`**

Implement all wire DTOs, 4-byte BE length-prefixed `postcard` framing, frozen LE binary WS bridge codec, and strict `validate_relative_segments`.

- [ ] **Step 5: Run tests to verify pass and commit**

Run: `cargo test -p sl-protocol`
Expected: PASS.
Commit: `git add -A; git commit -m "feat(protocol): bootstrap workspace and sl-protocol wire DTOs"`

---

### Task 2: `sl-identity` (Ed25519/X.509 Identity, Atomic Trust Store & Discovery/Manual Pin Resolution)

**Files:**
- Create: `crates/sl-identity/Cargo.toml`
- Create: `crates/sl-identity/src/lib.rs`
- Create: `crates/sl-identity/src/cert.rs`
- Create: `crates/sl-identity/src/store.rs`
- Test: `crates/sl-identity/tests/identity_tests.rs`

**Interfaces:**
- Consumes: `sl_protocol::{DeviceId, OsKind}`.
- Produces:
  - `DeviceIdentity { device_id: DeviceId, cert_der: Vec<u8>, key_pkcs8_der: Vec<u8> }`: `load_or_generate(dir: &Path) -> Result<Self, IdentityError>`.
  - `spki_fingerprint_from_cert_der(cert_der: &[u8]) -> Result<DeviceId, IdentityError>`.
  - `TrustedPeerRecord { device_id: DeviceId, display_name: String, os_kind: OsKind, trusted_at_unix: i64, last_connected_at_unix: i64, last_ip: String }`.
  - `TrustedPeerStore`: `load(path: PathBuf)`, `is_trusted(&DeviceId) -> bool`, `trust(TrustedPeerRecord) -> Result<()>`, `revoke(&DeviceId) -> Result<bool>`, `touch_connected(&DeviceId, ip: &str, now: i64) -> Result<bool>`, `list() -> Vec<TrustedPeerRecord>`.
  - `KnownHostRecord { host_device_id: DeviceId, display_name: String, last_ip: String, quic_port: u16, first_seen_at_unix: i64, last_connected_at_unix: i64 }`.
  - `DiscoveryPinResolution { UniqueKnown(KnownHostRecord), Unknown, Ambiguous(Vec<KnownHostRecord>), EndpointConflict { by_prefix: KnownHostRecord, by_addr: KnownHostRecord } }`.
  - `HostSelection { expected_device_id: Option<DeviceId>, discovery_prefix: Option<[u8; 8]>, addr: String }`.
  - `HostIdentityVerdict { KnownMatch(KnownHostRecord), FirstUse { actual: DeviceId }, KeyMismatch { expected: DeviceId, actual: DeviceId, last_display_name: String }, AmbiguousPin { candidates: Vec<KnownHostRecord>, actual: DeviceId } }`.
  - `KnownHostStore`: `load(path: PathBuf)`, `resolve_discovery_pin(prefix: [u8; 8], addr: &str) -> DiscoveryPinResolution`, `verify_host(&HostSelection, &DeviceId) -> HostIdentityVerdict`, `record_or_update(KnownHostRecord) -> Result<()>`, `list() -> Vec<KnownHostRecord>`.

- [ ] **Step 1: Add `crates/sl-identity/Cargo.toml` and write failing tests in `crates/sl-identity/tests/identity_tests.rs`**

```rust
#[test]
fn generates_persists_and_reloads_ed25519_identity_with_matching_spki() { ... }

#[test]
fn trusted_peer_store_persists_and_revokes_atomically() { ... }

#[test]
fn discovery_pin_resolution_handles_changed_ip_mismatch_and_prefix_ambiguity() {
    // 1) Record known host H1 at 192.168.1.10:27890.
    // 2) H1 appears in discovery at a CHANGED IP 192.168.1.44:27890 with H1.prefix8() ->
    //    resolve_discovery_pin returns UniqueKnown(H1), and verify_host against actual H1 returns KnownMatch;
    //    verify_host against impostor H2 with same prefix/IP returns KeyMismatch { expected: H1, actual: H2 }.
    // 3) Manual IP connection to 192.168.1.10:27890 presenting H2 returns KeyMismatch.
    // 4) Two stored known hosts sharing the same 8-byte prefix return Ambiguous -> verify_host returns AmbiguousPin.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-identity`
Expected: FAIL.

- [ ] **Step 3: Implement `cert.rs` and `store.rs`**

Use `rcgen` (`PKCS_ED25519`, 20-year cert) + `x509-parser` + `sha2::Sha256` + sibling temp file + `sync_all` + atomic rename (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH` on Windows for config JSON updates; `0600` key perms on Unix).

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-identity`
Expected: PASS.
Commit: `git add crates/sl-identity Cargo.lock; git commit -m "feat(identity): add Ed25519 identity, atomic stores, and discovery pin resolution"`

---

### Task 3: `sl-codec` (Adaptive 64×64 Dirty-Tile Codec, Bounded Decoding, Lossless Text Refinement & `ClientFramebuffer`)

**Files:**
- Create: `crates/sl-codec/Cargo.toml`
- Create: `crates/sl-codec/src/lib.rs`
- Create: `crates/sl-codec/src/tile.rs`
- Create: `crates/sl-codec/src/encoder.rs`
- Create: `crates/sl-codec/src/framebuffer.rs`
- Test: `crates/sl-codec/tests/codec_tests.rs`

**Interfaces:**
- Consumes: `sl_protocol::{QualityMode, TileEncoding, VideoFramePacket, VideoTile, SLVF_MAGIC, SLVF_HEADER_BYTES}`.
- Produces:
  - Constants: `TILE_SIZE: u32 = 64`, `LOSSY_MOTION_RATIO_THRESHOLD: f32 = 0.45`, `SETTLE_DIRTY_RATIO_THRESHOLD: f32 = 0.10`, `SETTLE_ELAPSED_MS: u64 = 120`, `SETTLE_MIN_TICKS: u32 = 2`, `REFINEMENT_TILES_PER_TICK: usize = 64`, `SLVF_FLAG_FULL_SNAPSHOT: u16 = 0x0001`, `SLVF_FLAG_GENERATION_CHANGED: u16 = 0x0002`.
  - `TileEncoder`: `new(mode)`, `set_mode(mode)`, `reset_generation(new_generation)`, `has_pending_refinement(&self) -> bool`, `encode_frame(&mut self, display_id, width, height, rgba, now_ms) -> Result<Option<VideoFramePacket>, CodecError>`.
  - `ClientFramebuffer`: `new()`, `apply_frame(&mut self, packet) -> Result<ApplyOutcome, CodecError>`, `mark_all_dirty(&mut self)`, `take_slvf_packet(&mut self) -> Option<Vec<u8>>` (exact 24-byte LE header per Global Constraints), `pixels(&self) -> &[u8]`, `dimensions(&self) -> (u16, u16)`, `active_generation(&self) -> u32`.

- [ ] **Step 1: Add `crates/sl-codec/Cargo.toml` and write failing tests in `crates/sl-codec/tests/codec_tests.rs`**

```rust
#[test]
fn static_frame_emits_none_when_clean_and_no_lossy_refinement_pending() { ... }

#[test]
fn auto_mode_lossy_keyframe_converges_to_bit_exact_lossless_text_at_30fps_and_60fps() {
    // Runs unchanged synthetic crisp text frame at 33ms ticks (30fps) AND 16ms ticks (60fps):
    // verifies bypass of zero-dirty shortcut after >=120ms & >=2 ticks, batched <=64 tiles/tick
    // Lz4Rgba refinement, and final bit-exact RGBA equality in ClientFramebuffer.
}

#[test]
fn slvf_golden_layout_generation_change_and_reattach_full_snapshot() {
    // Verify exact 24-byte LE header offsets ([0..4]="SLVF", [4..12]=frame_seq, [12..14]=width,
    // [14..16]=height, [16..20]=generation, [20..22]=tile_count, [22..24]=flags),
    // verify SLVF_FLAG_GENERATION_CHANGED on generation bump and SLVF_FLAG_FULL_SNAPSHOT after mark_all_dirty().
}

#[test]
fn rejects_out_of_bounds_corrupted_lz4_and_mismatched_jpeg_sizes_with_bounded_allocation() {
    // Review Focus #1 & F-011:
    // 1) x+w > width or w==0 returns Err without mutating prior pixels.
    // 2) LZ4 payload whose raw length cannot fit validated w*h*4 returns Err via bounded decompress_into.
    // 3) Valid JPEG whose header dimensions differ from tile (w, h) is rejected BEFORE pixel allocation,
    //    leaving prior framebuffer pixels intact.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-codec`
Expected: FAIL.

- [ ] **Step 3: Implement `tile.rs`, `encoder.rs`, and `framebuffer.rs`**

Use `rayon::prelude::*` for parallel 64×64 diff/encode/decode. Encode `TileEncoding::Lz4Rgba` with raw `lz4_flex::block::compress` (NO untrusted prepended size header!) and decode into a pre-allocated buffer sized via `usize::checked_mul` (`w.checked_mul(h)?.checked_mul(4)`) using `lz4_flex::block::decompress_into`, verifying returned decoded byte count equals exact expected tile bytes. For `TileEncoding::Jpeg`, call `zune_jpeg::JpegDecoder::decode_headers()` FIRST and assert `decoder.dimensions() == Some((w as usize, h as usize))` BEFORE decoding pixels. Validate ALL tiles of a packet into staged decoded slices before mutating `ClientFramebuffer::pixels` so partial errors leave prior framebuffer state completely untouched.

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-codec`
Expected: PASS.
Commit: `git add crates/sl-codec Cargo.lock; git commit -m "feat(codec): add bounded 64x64 hybrid codec, lossless text refinement, and 24-byte SLVF framing"`

---

### Task 4: OS Integration Crates (`sl-capture`, `sl-input`, `sl-clipboard`) with Mocks & Native Backends

**Files:**
- Create: `crates/sl-capture/Cargo.toml` + `src/{lib.rs, scale.rs, mock.rs, platform_windows.rs, platform_macos.rs, platform_linux.rs}` + `tests/capture_tests.rs`
- Create: `crates/sl-input/Cargo.toml` + `src/{lib.rs, coords.rs, sequencer.rs, keys.rs, mock.rs, enigo_backend.rs}` + `tests/input_tests.rs`
- Create: `crates/sl-clipboard/Cargo.toml` + `src/{lib.rs, state.rs, arboard_backend.rs}` + `tests/clipboard_tests.rs`

**Interfaces:**
- Consumes: `sl_protocol::{DisplayInfo, ResolutionPreset, CaptureStatus, PermissionReport, PhysicalKeyCode, MouseButton, HostCapabilities, ShortcutId, ClipboardKind, ClipboardPacket, PointerDatagram, OsKind}`.
- Produces:
  - `sl-capture`:
    - `CapturedFrame { display_id: u32, width: u32, height: u32, rgba: Vec<u8> }`, `CursorSprite { shape_hash: [u8; 32], visible: bool, width: u16, height: u16, hotspot_x: u16, hotspot_y: u16, rgba: Vec<u8> }`, `CaptureError { SecureDesktopPaused, DisplayChanged, PermissionDenied(String), WaylandHostUnsupported, Backend(String) }`.
    - Traits: `ScreenCapturer` (`list_displays`, `capture_frame(&mut self, display_id, preset, max_texture_size)`, **`recreate(&mut self) -> Result<(), CaptureError>`** to explicitly reconstruct DXGI Desktop Duplication / platform capture handles after `SecureDesktopPaused` or `DisplayChanged`), `CursorCapturer` (`poll_cursor(&mut self) -> Option<CursorSprite>`), `MockCapturer` (tracks `recreate_count()`), `MockCursorCapturer`, `default_platform_capturer() -> Result<Box<dyn ScreenCapturer>, CaptureError>`, `default_platform_cursor_capturer() -> Box<dyn CursorCapturer>`, `check_platform_permissions() -> PermissionReport`, `open_os_permission_settings() -> Result<(), CaptureError>`, `compute_target_dimensions(phys_w, phys_h, scale_factor, preset, controller_max_texture_size) -> (u32, u32)`.
  - `sl-input`:
    - Free function **`host_capabilities_for_os(os: OsKind) -> HostCapabilities`** (respecting Rust orphan rules — `HostCapabilities` lives in `sl-protocol`; Windows omits `CtrlAltDel` and `WinL`).
    - `VirtualDesktopBounds { x: i32, y: i32, width: u32, height: u32 }`, `map_normalized_to_target_coords(os: OsKind, display: &DisplayInfo, vdesk: VirtualDesktopBounds, nx: f32, ny: f32) -> (i32, i32)`.
    - `InputInjector` trait (`move_mouse`, `mouse_button`, `mouse_scroll`, `key_event`, `text_input`, `release_all_keys`) + `MockInjector` + `EnigoInjector`.
    - `PointerSequencer` (`apply_move`, `apply_button`, `apply_scroll` injecting reliable click/scroll at supplied `(display_id, nx, ny)`, discarding older moves, and preserving newer already-received pointer position when `last_mouse_seq > event.input_seq`) + `PressedKeyTracker`.
  - `sl-clipboard`:
    - `ClipboardContent { Empty, Text(String), ImageRgba { width: u32, height: u32, rgba: Vec<u8> } }`.
    - `ClipboardBackend` trait + `MockClipboard` + `ArboardClipboard`.
    - `ClipboardSyncEngine`: `poll_local`, `apply_remote` with one-shot `PendingRemoteWrite { sha256, post_write_seq }`.

- [ ] **Step 1: Create crate manifests and write failing tests across all three crates**

Write unit tests in:
- `crates/sl-capture/tests/capture_tests.rs`: `compute_target_dimensions` for 5K Retina logical 1× (clamped <= 2560 & <= `max_texture_size`), 1080p, Native; `MockCapturer` returning `SecureDesktopPaused` then recovering; `PermissionReport` helper tests for simulated missing macOS TCC grants and `XDG_SESSION_TYPE=wayland`.
- `crates/sl-input/tests/input_tests.rs`: HiDPI coordinate mapping across 100%/150%/200% and negative-offset secondary monitor; `PointerSequencer` dropped-move & newer-move-arrived-before-click preservation tests; `PressedKeyTracker` `release_all_keys`; **`host_capabilities_for_os(OsKind::Windows)`** omits `CtrlAltDel` and `WinL`; Unicode `TextInput`.
- `crates/sl-clipboard/tests/clipboard_tests.rs`: `X -> Y -> X` sequence; Review Focus #5 `ClipboardContent::Empty` clears `pending_remote_suppression` without panicking or emitting packets; rejects >4 MB text and >16 MB RGBA image.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-capture -p sl-input -p sl-clipboard`
Expected: FAIL.

- [ ] **Step 3: Implement `sl-capture`, `sl-input`, and `sl-clipboard` (mocks + `#[cfg(target_os = ...)]` native backends)**

- `sl-capture`: Windows DXGI Desktop Duplication (`windows` crate, `DXGI_ERROR_ACCESS_LOST` → `SecureDesktopPaused`, GDI `BitBlt` fallback for non-DXGI normal desktops, Win32 `GetCursorInfo`/`GetIconInfo`); macOS CoreGraphics + Screen Recording/Accessibility TCC preflight; Linux pure-Rust `x11rb` (`get_image` + `xfixes`, detecting `XDG_SESSION_TYPE=wayland` -> `WaylandHostUnsupported`).
- `sl-input`: `host_capabilities_for_os`, `coords.rs`, `sequencer.rs`, `keys.rs`, `enigo_backend.rs` (Linux X11 feature only; Windows/macOS native + Unicode `TextInput`).
- `sl-clipboard`: `state.rs` (one-shot suppression) + `arboard_backend.rs` (Windows `GetClipboardSequenceNumber`).

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-capture -p sl-input -p sl-clipboard`
Expected: PASS.
Commit: `git add crates/sl-capture crates/sl-input crates/sl-clipboard Cargo.lock; git commit -m "feat(platform): add sl-capture, sl-input, and sl-clipboard crates"`

---

### Task 5: `sl-transport` (QUIC mTLS, Typed Stream Dispatch, Aggregate File Pacer & UDP LAN Discovery)

**Files:**
- Create: `crates/sl-transport/Cargo.toml`
- Create: `crates/sl-transport/src/lib.rs`
- Create: `crates/sl-transport/src/tls.rs`
- Create: `crates/sl-transport/src/quic.rs`
- Create: `crates/sl-transport/src/pacer.rs`
- Create: `crates/sl-transport/src/discovery.rs`
- Test: `crates/sl-transport/tests/transport_tests.rs`

**Interfaces:**
- Consumes: `sl_protocol::{DeviceId, DiscoveryBeacon, StreamKind, DEFAULT_DISCOVERY_PORT, DISCOVERY_MULTICAST_V4}`, `sl_identity::{DeviceIdentity, spki_fingerprint_from_cert_der}`.
- Produces:
  - Constants: `PRIORITY_CONTROL: i32 = 10`, `PRIORITY_CLIPBOARD: i32 = 5`, `PRIORITY_VIDEO: i32 = 3`, `PRIORITY_FILE: i32 = -10`.
  - `QuicTransportConfig { bind_addr: SocketAddr, shared_link_rate_limit_bps: Option<u64> }` (optional portable shared-link limiter supporting deterministic 50 Mbps bottleneck integration tests in Task 7 without requiring OS root `tc`/`netem`).
  - `QuicTransport`: `bind(config, identity) -> Result<Self>`, `local_addr(&self)`, `accept(&self) -> Option<PeerConnection>`, `connect(&self, remote: SocketAddr) -> Result<PeerConnection>`.
  - `PeerConnection`:
    - `peer_device_id(&self) -> &DeviceId`, `remote_addr(&self) -> SocketAddr`, `rtt_ms(&self) -> f64`, `pacer(&self) -> Arc<AggregateFilePacer>`, `shared_limiter(&self) -> Option<Arc<SharedLinkLimiter>>`.
    - Typed stream APIs (writing/reading the 1-byte `StreamKind` prefix and applying `set_priority` automatically):
      - `open_typed_bi(&self, kind: StreamKind) -> Result<(SendStream, RecvStream)>`
      - `accept_typed_bi(&self) -> Result<(StreamKind, SendStream, RecvStream)>`
      - `open_typed_uni(&self, kind: StreamKind) -> Result<SendStream>`
      - `accept_typed_uni(&self) -> Result<(StreamKind, RecvStream)>`
    - `send_datagram(&self, Bytes)`, `read_datagram(&self)`, `close(&self, code: u32, reason: &[u8])`.
  - `AggregateFilePacer` (`new`, `with_max_rate`, `notify_interactive_activity`, `update_rtt_sample`, `acquire`) + `SharedLinkLimiter` (portable async token-bucket shared across video + control + file sends when configured in tests).
  - `LanDiscoveryService`: `start(beacon, port)`, `peers(&self) -> Vec<DiscoveredPeer>`, `update_beacon(&self, DiscoveryBeacon)`.

- [ ] **Step 1: Add `crates/sl-transport/Cargo.toml` and write failing tests in `crates/sl-transport/tests/transport_tests.rs`**

```rust
#[tokio::test]
async fn quic_mtls_loopback_authenticates_spki_and_typed_stream_dispatch() {
    // Bind two QuicTransport instances on 127.0.0.1:0.
    // Open Control, Clipboard, FileTransfer bi streams and VideoUni uni stream concurrently;
    // assert receiver classifies every StreamKind accurately and verifies both peer_device_id()s + datagrams.
}

#[tokio::test]
async fn aggregate_file_pacer_throttles_under_rtt_inflation_and_interactive_activity() { ... }

#[tokio::test]
async fn discovery_beacon_encodes_decodes_and_expires_after_ttl() { ... }
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-transport`
Expected: FAIL.

- [ ] **Step 3: Implement `tls.rs`, `quic.rs`, `pacer.rs`, and `discovery.rs`**

Use `rustls::crypto::ring::default_provider()` with custom self-signed TLS 1.3 `ServerCertVerifier` & `ClientCertVerifier` proving private-key possession. Write the 1-byte `StreamKind` discriminator on stream open (flushing/sending immediately) and read 1 byte on accept, mapping `StreamKind` to Quinn priorities (`+10`, `+5`, `+3`, `-10`).

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-transport`
Expected: PASS.
Commit: `git add crates/sl-transport Cargo.lock; git commit -m "feat(transport): add QUIC mTLS, typed stream dispatch, file pacer, and LAN discovery"`

---

### Task 6: `sl-transfer` (Handle-Bound Confinement, Atomic No-Replace Publish & Recursive Batch Lifecycle)

**Files:**
- Create: `crates/sl-transfer/Cargo.toml`
- Create: `crates/sl-transfer/src/lib.rs`
- Create: `crates/sl-transfer/src/roots.rs`
- Create: `crates/sl-transfer/src/publish.rs`
- Create: `crates/sl-transfer/src/batch.rs`
- Create: `crates/sl-transfer/src/engine.rs`
- Test: `crates/sl-transfer/tests/transfer_tests.rs`

**Interfaces:**
- Consumes: `sl_protocol::{FileOffer, FileAccept, FileRejectReason, FileFinish, DirEntry, SkippedEntry, TransferDirection, DownloadKind, StreamKind, validate_relative_segments, FILE_CHUNK_BYTES}`, `sl_transport::PeerConnection`.
- Produces:
  - **`AuthorizedDirHandle`** (opaque handle owned inside `sl-transfer`): pins the resolved authorized directory boundary using native OS handles (Unix open directory fd via `openat` + `O_NOFOLLOW | O_DIRECTORY`, creating a mode-`0700` app-owned `.screenlink-staging` subdir on the same filesystem to preserve staging object identity across `openat(O_CREAT | O_EXCL | O_NOFOLLOW)`, directory-relative `mkdirat`, atomic no-replace `linkat` + `unlinkat`, and cleanup `unlinkat`; Windows opened directory handle verified via `GetFinalPathNameByHandleW` + reparse-point check, performing handle-bound subdir creation, `create_new(true)` staging, atomic no-replace rename via `SetFileInformationByHandle(FileRenameInfo, ReplaceIfExists=FALSE)` bound to the opened staging file handle and verified destination directory handle, and handle-verified cleanup).
  - `AllowedRootsPolicy`: `new(roots, default_receive_dir)`, using the **same handle-based safe-open traversal** for `list_dir(path)`, direct `open_authorized_regular_file(path) -> Result<std::fs::File>` (Unix `openat` + `O_NOFOLLOW | O_NONBLOCK`; Windows opened handle + `GetFinalPathNameByHandleW` + reparse-point check; verifies `file.metadata()?.is_file()` on the opened handle itself so FIFOs/sockets/devices/symlinks are rejected without blocking), recursive directory enumeration, and `open_authorized_dir_handle(target_dir: Option<&str>) -> Result<AuthorizedDirHandle>`.
  - `PendingDownloadRegistry`: `register(request_id, local_dest_dir: PathBuf, expected_kind: DownloadKind)`, `bind_single_file(request_id, transfer_id) -> Result<AuthorizedDirHandle, FileRejectReason>`, `bind_batch(request_id, batch_id) -> Result<AuthorizedDirHandle, FileRejectReason>`, `retire_request(request_id)`, `retire_batch(batch_id)`, `clear_all()`.
  - **`BatchTracker`** (session-level recursive folder completion, cross-stream admission & cancellation owner inside `sl-transfer`, fed by `sl-core` control stream events):
    - Cross-stream race elimination: sender emits `BatchStart` and waits (bounded 5s timeout) for receiver's `ControlMessage::BatchReady { batch_id }` or terminal `ControlMessage::BatchRejected { batch_id, reason }` (same handshake on both receiving roles; rejection retires pending authorization immediately); additionally, `BatchTracker` maintains a small bounded pending-offer waiter (up to 16 entries, 5s timeout) so an early `FileOffer(batch_id)` arriving before `BatchStart` is safely admitted once `BatchStart` arrives (or rejected on timeout/unknown batch).
    - `on_batch_start(batch_id, request_id, root_folder_name, dest_handle) -> Result<BatchRootHandle>`
    - `on_batch_dir(batch_id, relative_segments) -> Result<()>` (creates empty/nested directory inside pinned `BatchRootHandle`)
    - `on_batch_file_started(batch_id, transfer_id) -> Result<AuthorizedDirHandle>`
    - `on_batch_file_terminal(batch_id, transfer_id, outcome) -> Option<BatchSummary>`
    - `on_batch_complete(batch_id, total_offered_files, total_declared_dirs, skipped_entries) -> Option<BatchSummary>` (completes ONLY when `BatchComplete` received AND `declared_dirs_applied == total_declared_dirs` AND `terminal_files == total_offered_files` — handles `BatchComplete` arriving BEFORE the final file finishes, AND 0-file pure empty-dir trees!)
    - `cancel_transfer(transfer_id)` / `cancel_batch(batch_id)` (cancels active tokens, cleans `.slpart` via `AuthorizedDirHandle`, retires `request_id`).
  - `TransferEngine`: `send_file` (computes streaming SHA-256 and sends `FileFinish { sha256 }`), `receive_file` (computes streaming SHA-256 and calls `publish_no_replace` **strictly after** matching `FileFinish.sha256`; on mismatch deletes staging `.slpart` leaving neither final nor staging file), `walk_authorized_folder` (streaming `BatchDir` discoveries + handle-verified regular files + `SkippedEntry` summary), coordinated by a connection-level `TransferSlotCoordinator` enforcing a **single shared budget of 3 concurrent file streams across BOTH upload and download directions** (simultaneous initiators request/release slots without deadlock; 4th mixed-direction transfer queues until a slot releases) and `PeerConnection::pacer()`.

- [ ] **Step 1: Add `crates/sl-transfer/Cargo.toml` and write failing tests in `crates/sl-transfer/tests/transfer_tests.rs`**

```rust
#[test]
fn allowed_roots_rejects_traversal_symlink_escape_non_regular_sources_and_component_redirect() {
    // Rejects "../../etc/passwd" and symlink pointing outside allowed_roots in list_dir, direct download,
    // and recursive walk; accepts "设计方案.pdf".
    // Unix-gated test: FIFO (mkfifo) inside allowed root is rejected without blocking via O_NONBLOCK + is_file().
    // Platform-gated test against native backend: obtain AuthorizedDirHandle, swap an intermediate destination
    // component with a symlink outside root before commit -> staging/publish MUST fail closed without escaping boundary.
}

#[tokio::test]
async fn concurrent_same_name_atomic_publish_never_overwrites() { ... }

#[test]
fn pending_download_registry_enforces_single_binding_and_rejects_unsolicited() { ... }

#[tokio::test]
async fn batch_tracker_handles_early_offer_batch_complete_before_final_file_and_mixed_3_stream_budget() {
    // 1) Cross-stream race: FileOffer(batch_id) arrives before BatchStart -> held cleanly and admitted once BatchStart arrives,
    //    publishing into the receiver-selected local directory.
    // 2) Mixed batch: BatchComplete(total_offered_files=1, total_declared_dirs=1) arrives BEFORE final file finishes ->
    //    batch finishes ONLY after final file reaches terminal state and retires request_id.
    // 3) Pure empty directory tree ("a/b/empty") with 0 files -> completes cleanly on BatchComplete and preserves empty dir.
    // 4) Mixed-direction 3-stream concurrency budget: 2 uploads + 1 download active -> 4th mixed-direction offer queues until a slot releases.
    // 5) Cancellation cleans up .slpart via AuthorizedDirHandle and retires authorization.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-transfer`
Expected: FAIL.

- [ ] **Step 3: Implement `roots.rs`, `publish.rs`, `batch.rs`, and `engine.rs`**

Ensure `AuthorizedDirHandle` stays bound from authorization through staging, no-replace publication, and cleanup without falling back to re-resolving unverified string paths.

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-transfer`
Expected: PASS.
Commit: `git add crates/sl-transfer Cargo.lock; git commit -m "feat(transfer): add handle-bound AuthorizedDirHandle, BatchTracker, and atomic publish"`

---

### Task 7: `sl-core` (`CoreRuntime` Facade, Serialized Admission, Capture Recovery & `ControllerSession`)

**Files:**
- Create: `crates/sl-core/Cargo.toml`
- Create: `crates/sl-core/src/lib.rs`
- Create: `crates/sl-core/src/events.rs`
- Create: `crates/sl-core/src/preferences.rs`
- Create: `crates/sl-core/src/runtime.rs`
- Create: `crates/sl-core/src/host.rs`
- Create: `crates/sl-core/src/controller.rs`
- Test: `crates/sl-core/tests/e2e_session_tests.rs`

**Interfaces:**
- Consumes: `sl-protocol`, `sl-identity`, `sl-transport`, `sl-codec`, `sl-capture`, `sl-input` (`host_capabilities_for_os`), `sl-clipboard`, `sl-transfer`.
- Produces (ALL desktop-facing types exposed through `sl-core` + `sl-protocol` only, so Task 8 never imports `sl-identity`/`sl-transport`/`sl-capture` directly):
  - `AppPreferences { display_name, quic_port, discovery_port, target_fps: TargetFps, default_quality: QualityMode, default_resolution: ResolutionPreset, clipboard_enabled: bool, map_cmd_to_ctrl: bool, receive_dir: PathBuf, allowed_roots: Vec<PathBuf>, theme: String }`.
  - **`CoreRuntime::start(config_dir: PathBuf, prefs: AppPreferences) -> Result<(Self, mpsc::Receiver<CoreEvent>)>`** (production constructor that checks `check_platform_permissions()` at startup, detects Windows UDP port bind fallback to an ephemeral port — immediately updating both `DiscoveryBeacon.quic_port` and `local_device_info()` to the effective bound port and emitting `CoreEvent::HostPortFallback { requested, actual }` — surfaces Windows `InputError::ElevationRequired` as `CoreEvent::InputElevationRequired`, and gates native Host construction on macOS TCC / Linux Wayland while keeping Controller mode always usable; exposes `local_device_info()`, `permission_report()`, `recheck_permissions()` — automatically reconstructing Host when previously missing macOS grants become granted!, `open_permission_settings()`, `list_discovered_peers()`, `list_trusted_peers()`, `revoke_trusted_peer(device_id)`, `submit_host_approval(request_id, decision)`, `set_accepting_connections(bool)`, `get_preferences()`, `update_preferences(prefs)` — applying `target_fps` live to Host capture cadence!, `connect_discovered(prefix, addr, max_texture_size)` / `connect_manual(addr, max_texture_size)`, `get_controller_session(session_id)`).
  - Testable dependency-injected constructors: `HostService::start_with_backends(..., clock: Arc<dyn Clock>)` and `ControllerSession::connect_with_backends(...)` for deterministic headless E2E testing.
  - **Single Incoming Stream Dispatcher on BOTH roles**:
    - `HostService` owns one `accept_typed_bi` dispatcher routing `StreamKind::Control` (Stream #0), `StreamKind::Clipboard`, and `StreamKind::FileTransfer` (shared 3-stream budget), gated by `PendingApproval` BEFORE domain dispatch (silently dropping Pointer Datagrams, rejecting non-Control streams, and whitelisting ONLY `{ AuthHello, Ping, Pong, SessionClose }` on Stream #0).
    - `ControllerSession` owns one `accept_typed_bi` + `accept_typed_uni` dispatcher routing incoming `StreamKind::FileTransfer` (downloads, shared 3-stream budget) and `StreamKind::VideoUni` streams.
  - `HostService` admission & video/capture pipeline:
    - Enforces 3 pending-request limits (`10s` reject cooldown per `device_id`, max `5` global pending requests, `60s` expiry) inside the serialized admission actor.
    - Validates request liveness & non-revocation BEFORE durable `trusted_peers.json` persistence, and synchronously completes `ReleaseAllKeys` + capture teardown + old QUIC close before activating any replacement.
    - **Capacity-1 Latest-Frame Slot & Unified Generation Rollover**: Capture loop runs at live `TargetFps` (30 or 60 fps) overwriting a single-slot `LatestFrameSlot` (only latest capture survives credit starvation). Encoder loop consumes from `LatestFrameSlot` gated by `MAX_QUIC_VIDEO_INFLIGHT = 2` generation-scoped `VideoAck` credits. One unified `rollover_video_generation(reason)` transition handles all 6 triggers (display switch, resolution change, `RequestKeyframe`, ordinary delta `150ms` write/ack expiration, replacement keyframe `500ms` no-progress / `max(1000ms, bytes / 128 KB/s)` deadline, and capture recovery): calls `old_stream.reset()`, increments `generation += 1`, clears `ref_frame` and `lossy_text_mask`, opens a fresh `StreamKind::VideoUni` stream with a full keyframe, and ignores all stale-generation `VideoAck`s.
    - **Windows Secure Desktop Recovery**: On `CaptureError::SecureDesktopPaused`, emits `CaptureStatusChanged(SecureDesktopPaused)`, retries with `150ms -> 500ms` backoff calling **`capturer.recreate()`** until capture succeeds again, and then triggers `rollover_video_generation(CaptureRecovered)` producing a fresh keyframe from the recreated backend on the **same active QUIC session**.
  - **`ControllerSession` Pending Identity Confirmation & Pinning**:
    - Resolves discovery selections via `KnownHostStore::resolve_discovery_pin(prefix, addr)` (falling back to the stored `ip:port` pin when an advertised prefix has no stored match, and surfacing `UniqueKnown`, `Unknown`, `Ambiguous`, or `EndpointConflict`) and checks `verify_host` on ALL paths (discovery + manual IP) before activating any feature channel or updating `known_hosts.json`.
    - When verdict is `FirstUse`, `KeyMismatch`, `AmbiguousPin`, or `EndpointConflict`, holds session in `PendingHostIdentityConfirmation` (no Video/Input/Clipboard/File activation, no `known_hosts.json` mutation) until explicit `confirm_host_identity(HostConfirmAction::ConfirmFirstUse | RePairAndReplace | Reject)` (where `RePairAndReplace` atomically updates both the `host_device_id` record and `ip:port` index).
    - Feeds `BatchTracker` on `BatchStart` (replied with `BatchReady`) / `BatchDir` / `BatchComplete` and exposes `cancel_transfer` / `cancel_batch`.

- [ ] **Step 1: Add `crates/sl-core/Cargo.toml` and write failing end-to-end tests in `crates/sl-core/tests/e2e_session_tests.rs`**

```rust
#[tokio::test]
async fn pending_approval_isolates_datagrams_non_control_streams_and_reliable_control_separately() { ... }

#[tokio::test]
async fn pending_limits_cooldown_max_queue_expiry_and_stale_approval() { ... }

#[tokio::test]
async fn trust_lifecycle_serialized_replacement_and_instant_revocation() { ... }

#[tokio::test]
async fn discovery_pin_confirmation_repair_and_concurrent_clipboard_file_dispatch() {
    // 1) Discovery pin resolves known host after LAN IP change; impostor or EndpointConflict pauses in
    //    PendingHostIdentityConfirmation with ZERO active feature channels and unchanged known_hosts.json;
    //    Reject closes QUIC without mutating pin; RePairAndReplace updates pin and activates session.
    // 2) Active session concurrently opens Clipboard + FileTransfer streams via single accept-and-dispatch owners on both roles.
}

#[tokio::test]
async fn windows_secure_desktop_recreate_recovery_and_runtime_fps_cadence_switch() {
    // 1) MockCapturer returns SecureDesktopPaused -> Controller sees CaptureStatusChanged(SecureDesktopPaused) ->
    //    Host calls capturer.recreate() (assert recreate_count() >= 1) and delivers resumed generation + 1 keyframe
    //    on the SAME QUIC connection.
    // 2) Default TargetFps is Fps60; switching preference to Fps30 measurably changes capture cadence to ~33ms.
}

#[tokio::test]
async fn video_latest_slot_stale_generation_slow_keyframe_and_50mbps_loaded_latency() {
    // 1) Credit starvation: capture produces 5 frames while 0 VideoAck credits available -> only latest frame encoded when credit returns.
    // 2) Stale-generation frames and stale-generation VideoAcks are ignored and never affect the new generation's credits or pixels.
    // 3) Stop VideoAck after write finishes -> >150ms oldest unacked delta triggers generation + 1 recovery stream.
    // 4) Portable 50 Mbps shared-link limiter: replacement keyframe taking >150ms completes via progress-aware deadline and
    //    restores ClientFramebuffer pixels accurately.
    // 5) Under sustained bidirectional file transfer on 50 Mbps shared limiter: assert P95 control latency < 15ms and video frame age < 50ms.
    // 6) Mixed Browse-to-Download folder batch (BatchComplete before final file finishes) writes into receiver-owned local destination.
}

#[tokio::test]
async fn permission_gating_windows_port_fallback_and_uac_feedback() {
    // Verifies missing macOS grants / Wayland keep Controller usable while Host is gated,
    // recheck_permissions() enables Host once grants arrive, and port-in-use emits HostPortFallback.
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-core`
Expected: FAIL.

- [ ] **Step 3: Implement `events.rs`, `preferences.rs`, `runtime.rs`, `host.rs`, and `controller.rs`**

Wire `sl_input::host_capabilities_for_os(OsKind::current())`, single admission actor, single QUIC accept-and-dispatch loop, `BatchTracker` integration, and `CoreRuntime` desktop facade.

- [ ] **Step 4: Run tests to verify pass and commit**

Run: `cargo test -p sl-core`
Expected: PASS.
Commit: `git add crates/sl-core Cargo.lock; git commit -m "feat(core): add CoreRuntime facade, admission actor, capture recovery, and E2E tests"`

---

### Task 8: Tauri v2 Desktop Shell & Authenticated `127.0.0.1` Binary WebSocket Bridge (`apps/desktop/src-tauri`)

**Files:**
- Modify: `Cargo.toml` (add `"apps/desktop/src-tauri"` to workspace `members`)
- Create: `apps/desktop/src-tauri/Cargo.toml` (depends strictly on `sl-core` and `sl-protocol`, plus Tauri/Tokio/Tungstenite — NO direct dependency on `sl-identity`, `sl-transport`, `sl-capture`, etc.)
- Create: `apps/desktop/src-tauri/tauri.conf.json`
- Create: `apps/desktop/src-tauri/build.rs` (ensures `../dist/index.html` exists deterministically on a clean checkout before `tauri_build::build()` runs so Task 8 builds and passes `ws_bridge_tests` cleanly even when `dist/` is gitignored and Task 9 has not run yet)
- Create: `apps/desktop/src-tauri/capabilities/default.json`
- Create: `apps/desktop/src-tauri/icons/` (valid minimal PNG/ICO/ICNS app icon assets)
- Create: `apps/desktop/src-tauri/src/main.rs`
- Create: `apps/desktop/src-tauri/src/lib.rs`
- Create: `apps/desktop/src-tauri/src/ws_bridge.rs`
- Create: `apps/desktop/src-tauri/src/commands.rs`
- Create: `apps/desktop/src-tauri/src/state.rs`
- Test: `apps/desktop/src-tauri/tests/ws_bridge_tests.rs`

**Interfaces:**
- Consumes: `sl_core::{CoreRuntime, CoreEvent, ControllerSession, AppPreferences, HostApprovalDecision, HostConfirmAction}`, `sl_protocol::*` (strictly respecting §7.1 DAG).
- Produces:
  - `WsBridgeServer`:
    - Binds `127.0.0.1:0` ephemeral loopback port.
    - Strict `Origin` validation: accepts `tauri://localhost`, `http://tauri.localhost`, `https://tauri.localhost` in ALL builds, and accepts `http://localhost:1420` **ONLY under `#[cfg(debug_assertions)]`** (rejected with HTTP 403 in release builds!).
    - `issue_session_token(session_id, caller_window_label)` verifies `caller_window_label == stored_owner_window_label` **before mutating any bridge state or revoking any existing socket** (a sibling window calling `get_session_bridge_info` receives `Err(UnauthorizedWindow)` and the active socket stays intact!). For the authorized owner, mints a 256-bit crypto-random single-use token and revokes any prior WS for that session, **keeping the 10-second orphan deadline armed until an authenticated WS upgrade actually attaches**! Only upon successful WS upgrade attachment does `WsBridgeServer` cancel the orphan timer, reset `ws_inflight_credits = 2`, and trigger `mark_framebuffer_all_dirty()` to push an immediate full 24-byte-header `SLVF` snapshot (`SLVF_FLAG_FULL_SNAPSHOT`). While `ws_inflight_credits == 0`, incoming QUIC frames continue applying directly into `ClientFramebuffer::dirty_mask` (zero FIFO frame queue!), so the single next `SLVF` drained when a valid `WS_ACK` returns credit carries the latest pixels for ALL tiles touched during starvation. If no WS attaches before the 10-second orphan deadline expires (even if replacement tokens were requested without upgrading), `WsBridgeServer` invokes the session teardown callback closing QUIC cleanly.
    - Decodes binary client input opcodes (`0x01`–`0x07`) via `sl_protocol::decode_ws_client_packet` and forwards directly to `ControllerSession`.
  - Tauri IPC commands (`commands.rs`): `get_local_info`, `get_permissions`, `recheck_permissions`, `open_permission_settings`, `list_discovered_peers`, `list_trusted_peers`, `revoke_trusted_peer`, `submit_host_approval`, `set_accepting_connections`, `get_preferences`, `update_preferences`, `connect_discovered_peer(prefix_hex, addr, max_texture_size)`, `connect_manual_peer(addr, max_texture_size)`, `confirm_host_identity(session_id, action)`, `get_session_bridge_info`, `close_session`, `switch_display`, `set_quality_mode`, `set_resolution_preset`, `set_target_fps`, `set_clipboard_enabled`, `send_shortcut`, `list_remote_dir`, `request_file_download`, `upload_local_paths`, `cancel_transfer`, `cancel_batch`.
  - Standalone multi-window spawning: creates native Tauri window `session-<id>` (`1280×800`, route `#/session/<id>`) and handles `WindowEvent::CloseRequested` to release keys and close QUIC cleanly.

- [ ] **Step 1: Scaffold `apps/desktop/src-tauri` (with deterministic stub creation in `build.rs`) and write failing tests in `apps/desktop/src-tauri/tests/ws_bridge_tests.rs`**

```rust
#[tokio::test]
async fn ws_bridge_enforces_origin_dev_gate_and_single_use_token() {
    // Bad Origin (https://evil.example) -> HTTP 403;
    // is_allowed_origin("http://localhost:1420", /*is_dev=*/ false) == false, is_dev=true == true;
    // wrong token -> HTTP 401; valid Origin + token -> 101 upgrade; reusing same token -> HTTP 401.
}

#[tokio::test]
async fn ws_bridge_credit_flow_reattach_snapshot_and_orphan_teardown_without_upgrade() {
    // 1) Push 3 frames -> client receives at most 2 before sending 9-byte WS_ACK (0x01 + frame_seq LE);
    //    after WS_ACK, 3rd frame arrives with verified 24-byte SLVF header.
    // 2) Send binary input opcodes (0x02..0x07) -> decoded accurately via sl_protocol.
    // 3) Re-issue token for same session_id -> old WS closes, new WS attaches and immediately receives SLVF_FLAG_FULL_SNAPSHOT.
    // 4) Disconnect WS and repeatedly call issue_session_token WITHOUT completing WS upgrade ->
    //    orphan deadline (injectable short duration in test) STILL fires and triggers QUIC session teardown callback!
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p screenlink-desktop --test ws_bridge_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `ws_bridge.rs`, `state.rs`, `commands.rs`, `lib.rs`, `main.rs`, `build.rs`, `tauri.conf.json`, and `capabilities/default.json`**

Ensure `apps/desktop/src-tauri/Cargo.toml` lists ONLY `sl-core` and `sl-protocol` from the workspace (`cargo tree -p screenlink-desktop --depth 1` confirms no direct `sl-identity`/`sl-transport`/`sl-capture` dependency), and `build.rs` creates `../dist/index.html` cleanly if absent so clean checkouts pass Task 8 before Task 9 exists.

- [ ] **Step 4: Run tests from a clean `dist`-free state to verify pass, then commit**

Run: `cargo test -p screenlink-desktop --test ws_bridge_tests`
Expected: PASS.
Commit: `git add apps/desktop/src-tauri Cargo.toml Cargo.lock; git commit -m "feat(desktop-backend): add Tauri v2 shell and authenticated localhost WS bridge"`

---

### Task 9: Apple Minimalist React + WebGL2 Frontend, Windows Smoke Launch, Latency Benchmark & 3-OS CI

**Files:**
- Create: `apps/desktop/package.json`
- Create: `apps/desktop/tsconfig.json`
- Create: `apps/desktop/vite.config.ts`
- Create: `apps/desktop/index.html`
- Create: `apps/desktop/src/styles/apple.css`
- Create: `apps/desktop/src/lib/slvfProtocol.ts`
- Create: `apps/desktop/src/lib/coords.ts`
- Create: `apps/desktop/src/lib/webglRenderer.ts`
- Create: `apps/desktop/src/lib/inputHandler.ts`
- Create: `apps/desktop/src/lib/tauriApi.ts`
- Create: `apps/desktop/src/components/Sidebar.tsx`
- Create: `apps/desktop/src/components/PermissionBanner.tsx`
- Create: `apps/desktop/src/components/DeviceListView.tsx`
- Create: `apps/desktop/src/components/TrustedDevicesView.tsx`
- Create: `apps/desktop/src/components/TransfersView.tsx`
- Create: `apps/desktop/src/components/PreferencesView.tsx`
- Create: `apps/desktop/src/components/ApprovalSheet.tsx`
- Create: `apps/desktop/src/components/HostVerifySheet.tsx`
- Create: `apps/desktop/src/components/RemoteSessionWindow.tsx`
- Create: `apps/desktop/src/components/RemoteHud.tsx`
- Create: `apps/desktop/src/components/FileTransferDrawer.tsx`
- Create: `apps/desktop/src/App.tsx`
- Create: `apps/desktop/src/main.tsx`
- Create: `apps/desktop/src/lib/__tests__/coords.test.ts`
- Create: `apps/desktop/src/lib/__tests__/slvfProtocol.test.ts`
- Create: `apps/desktop/src/lib/__tests__/inputHandler.test.ts`
- Create: `scripts/lan-latency-bench.md` (standardized gigabit Ethernet + Wi-Fi 6 1080p60 real-desktop acceptance procedure recording WebGL `WS_ACK` P50/P95 idle & loaded metrics)
- Create: `.github/workflows/ci.yml`

**Interfaces:**
- Consumes: Tauri IPC commands & events from Task 8; frozen 24-byte `SLVF` header & binary opcodes `0x01`–`0x07` from `sl-protocol`.
- Produces:
  - Complete runnable Tauri v2 desktop app in Apple Minimalist style (Main Window with PermissionBanner + Quick Connect + Devices + Trusted Devices + Transfers + Preferences including `30/60 fps`, `allowed_roots`, theme, `Cmd↔Ctrl`; ApprovalSheet; HostVerifySheet; Standalone Remote Session Window with WebGL2 `texSubImage2D`, SecureDesktopPaused glass pill, floating auto-hide HUD with latency breakdown tooltip & HostCapabilities-gated shortcuts, CSS custom remote cursor, native drag-and-drop overlay, slide-over File Transfer & Remote Browser Drawer).
  - Three-platform CI (`.github/workflows/ci.yml`) installing OS prerequisites (`ubuntu-latest`: `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `libx11-dev`, `libxtst-dev`, `libxfixes-dev`; `macos-latest` & `windows-latest`: Rust + Node 24 + pnpm) and running Rust workspace tests, Vitest, TypeScript typecheck, Vite build, and Tauri check/build.

- [ ] **Step 1: Initialize `apps/desktop` (`pnpm install`) and write failing Vitest unit tests**

Write tests in:
- `coords.test.ts`: Fit letterbox mapping, 1:1 scroll mapping, **Review Focus #4** zero-sized `(0x0)` canvas returns `null` (never `NaN`/`Infinity`), letterbox-bar click clamped/ignored cleanly.
- `slvfProtocol.test.ts`: verifies exact **same golden hex fixtures** as Task 1 & Task 3 for 24-byte LE `SLVF` header (normal delta, `SLVF_FLAG_GENERATION_CHANGED`, `SLVF_FLAG_FULL_SNAPSHOT`), rejects invalid magic/truncated payload, encodes exact 9-byte `WS_ACK` and input packets `0x01`–`0x07`.
- `inputHandler.test.ts`: physical `KeyboardEvent.code` mapping, CJK IME `compositionstart`/`compositionend` suppressing raw keydowns and emitting `TextInput`, `preventDefault()` on `Ctrl+W`/`Ctrl+R`/`Tab`, and `ReleaseAllKeys` on window blur.

- [ ] **Step 2: Run Vitest to verify failure**

Run: `pnpm --dir apps/desktop test`
Expected: FAIL.

- [ ] **Step 3: Implement `src/lib/*`, `src/styles/apple.css`, all UI components, `scripts/lan-latency-bench.md`, and `.github/workflows/ci.yml`**

Ensure:
- Main window probes WebGL2 `MAX_TEXTURE_SIZE` once on startup and passes it into `connect_discovered_peer` / `connect_manual_peer`.
- `PermissionBanner.tsx` surfaces missing macOS Screen Recording/Accessibility permissions (with "打开系统设置" calling `open_permission_settings` and **automatic `recheck_permissions()` triggered on window `focus` return** plus manual refresh), keeps the "允许被控" toggle disabled with guidance on Linux Wayland while keeping Controller UI fully usable, and shows non-blocking notices for Windows `HostPortFallback` and `InputElevationRequired`.
- `RemoteSessionWindow.tsx` displays the translucent Apple pause pill on `CaptureStatus::SecureDesktopPaused` and clears it automatically when resumed frames arrive, renders WebGL2 `texSubImage2D` dirty tiles and sends `WS_ACK(frame_seq)` after `gl.drawArrays`, and captures real-time pipeline latency (`capture_ms`, `encode_ms`, `rtt_ms`, `decode_ms`, `present_ms` through WebGL `WS_ACK`) for both the HUD tooltip and the required LAN acceptance benchmark (`scripts/lan-latency-bench.md`).
- `PreferencesView.tsx` exposes `TargetFps` (`30 fps` / `60 fps`, default `60 fps`) wired to `update_preferences` / `set_target_fps`.

- [ ] **Step 4: Run full automated suite, native Windows build & launch smoke check, and LAN latency acceptance checklist, then commit**

Run:
- `pnpm --dir apps/desktop test`
- `pnpm --dir apps/desktop typecheck`
- `pnpm --dir apps/desktop build`
- `cargo test --workspace`
- `cargo build -p screenlink-desktop` (native Windows Tauri desktop binary build)
- Native Windows launch smoke check: launch `target/debug/screenlink-desktop.exe` via the normal desktop entry point with a temp `SCREENLINK_CONFIG_DIR` verifying main Tauri window, `CoreRuntime`, QUIC listener, and `127.0.0.1` WS bridge initialize cleanly without panic/error, then shut down cleanly.
- Real-desktop LAN acceptance run (`scripts/lan-latency-bench.md`): execute 1080p60 idle & bidirectional-transfer-loaded runs on gigabit Ethernet and Wi-Fi 6 and record measured WebGL `WS_ACK` percentiles against spec thresholds (idle P50 <= 15 ms, P95 <= 25 ms; loaded input P95 <= 20 ms, frame-age P95 <= 40 ms) before release sign-off.
Expected: ALL automated suites and Windows smoke launch PASS with zero errors.
Commit: `git add apps/desktop scripts .github; git commit -m "feat(desktop-ui): add Apple-minimalist React/WebGL2 UI, Windows smoke check, and 3-OS CI"`
