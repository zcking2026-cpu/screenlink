# ScreenLink Host Daemon & Controller Split Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Split ScreenLink into a standalone pure-Rust persistent background host listener (`screenlink-hostd`) with user-session autostart and an on-demand Tauri desktop controller + local host admin GUI (`screenlink-desktop`), communicating over an authenticated local control IPC.

**Architecture:** Extract `HostDaemonRuntime` and `ControllerRuntime` in `sl-core` (keeping `CoreRuntime` intact for existing tests), add passive UDP `27891` discovery in `sl-transport` and locked first-boot identity creation in `sl-identity`, introduce a zero-GUI `sl-host-ipc` crate owning authenticated local IPC (Unix UDS `0700/0600` + Windows `127.0.0.1:0` with 256-bit constant-time Bearer token) plus cross-platform user-session `ServiceManager`, ship `apps/hostd` (`screenlink-hostd`), and refactor `apps/desktop` (`screenlink-desktop`) into a pure controller + local daemon management/approval client.

**Tech Stack:** Rust (stable ≥ 1.89 with `std::fs::File::lock`), Tokio, Serde/JSON, Quinn QUIC mTLS, Tauri v2, React 19, TypeScript, Vitest, macOS `LaunchAgent` (Aqua), Windows `HKCU\...\Run`, Linux `systemd --user` / XDG Autostart.

**Spec:** [2026-12-10-host-daemon-split-design.md](file:///d:/Project/屏幕互联/docs/superpowers/specs/2026-12-10-host-daemon-split-design.md)

## Global Constraints

- `screenlink-hostd` (`apps/hostd`) and `crates/sl-host-ipc` MUST have **zero** Tauri, WebView, GTK, or WebKit2GTK dependencies.
- All platforms stay strictly within **user login sessions** (macOS Aqua `LaunchAgent`, Windows `HKCU\...\Run`, Linux `systemd --user` / XDG autostart); no Windows Session-0 service or root/UAC installer.
- Existing config directory (`com.screenlink.desktop` or `SCREENLINK_CONFIG_DIR`) and on-disk formats (`identity.key`, `identity.crt`, `trusted_peers.json`, `known_hosts.json`, `preferences.json`) MUST remain 100% backward compatible with zero re-pairing.
- Self-connection remains strictly forbidden in both passive and daemon-backed modes (`CoreError::SelfConnectionNotAllowed` + discovery prefix filtering).
- Closing `screenlink-desktop` MUST NEVER stop `screenlink-hostd`; opening `screenlink-desktop` MUST NEVER silently restart a stopped `screenlink-hostd`.
- macOS full bundle places `screenlink-hostd` at `ScreenLink.app/Contents/MacOS/screenlink-hostd` signed with `--identifier com.screenlink.desktop` (empirically verified on macOS 27.2.1 to inherit Screen Recording & Accessibility TCC without re-grant).
- Windows Release builds of `screenlink-desktop` MUST pass `--features custom-protocol`; `screenlink-hostd` Release builds on Windows use `windows_subsystem = "windows"` with `AttachConsole(ATTACH_PARENT_PROCESS)` for CLI subcommands so logon autostart has zero black console flash.
- Public repository hygiene: NEVER commit personal signing cert SHA-1 hashes, personal emails, local `.lan` hostnames, or `identity.key` files.
- Workspace quality bar: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `pnpm --dir apps/desktop typecheck`, and `pnpm --dir apps/desktop test` MUST all pass with 0 warnings.

## Review Focus

1. **Stale `hostd-ipc.json` & dead Unix socket after hard crash**: A newly started `screenlink-hostd` holding `hostd.lock` must cleanly unlink a stale socket and atomically replace `hostd-ipc.json`; `screenlink-desktop` must treat connection-refused on stale metadata as `Disconnected` and fall back to passive LAN discovery without crashing (pinned in Task 3 & Task 6).
2. **Concurrent first-boot race between `screenlink-hostd` and `screenlink-desktop`**: Simultaneous startup on an empty config dir must yield one identical `DeviceId` with valid matching `identity.key` and `identity.crt` (pinned in Task 1).
3. **Late-opening GUI / `--approval-prompt` race & multi-client resolution**: A client connecting 10+ seconds after an incoming request must receive live remaining `expires_in_secs` (never stale `60`), and submitting a decision from one client must broadcast `HostApprovalResolved` so all other clients close their modal (pinned in Task 2, Task 3, & Task 7).
4. **Slow/frozen IPC subscriber backpressure**: A client that stops reading from its IPC stream must never block `HostService` or other subscribers; `HostIpcServer` caps per-client queues at 256 frames and sends `ResyncRequired` or drops the stalled subscriber (pinned in Task 3).
5. **macOS `sun_path` 104-byte limit & autostart path drift**: Long config dir paths (e.g. macOS tempdirs > 92 bytes) must fall back to a uid-verified `0700` `/tmp/sl-<uid>-<hash>/hostd.sock`, and `ServiceManager::status()` must report `path_mismatch = true` when the registered autostart binary path differs from the active companion binary (pinned in Task 3 & Task 4).

---

### Task 1: Foundation Hardening — Locked Identity Generation & Passive LAN Discovery

**Files:**
- Modify: `crates/sl-identity/src/cert.rs`
- Test: `crates/sl-identity/tests/identity_tests.rs` (or inline `#[cfg(test)]` in `cert.rs`)
- Modify: `crates/sl-transport/src/discovery.rs`
- Modify: `crates/sl-transport/src/lib.rs` (only if re-exports change)
- Test: `crates/sl-transport/tests/discovery_tests.rs` (or inline `#[cfg(test)]` in `discovery.rs`)

**Interfaces:**
- Consumes: `std::fs::File::lock()` (Rust ≥ 1.89 stdlib), existing `DeviceIdentity::load_or_generate(&Path)`, existing `LanDiscoveryService`.
- Produces:
  - Race-safe `DeviceIdentity::load_or_generate(dir: &Path) -> Result<DeviceIdentity, IdentityError>` guarded by `dir.join(".identity.lock")`.
  - `LanDiscoveryService::start_passive(local_device_id_prefix: [u8; 8], port: u16) -> Result<LanDiscoveryService, TransportError>` (listens on UDP `port`, populates `peers()` while filtering out `local_device_id_prefix`, and NEVER sends discovery beacons).

- [ ] **Step 1: Write failing tests for concurrent identity creation and passive discovery**

Add concurrent first-boot test in `crates/sl-identity/src/cert.rs` (`#[cfg(test)]`):
```rust
#[test]
fn concurrent_load_or_generate_produces_single_valid_identity() {
    let dir = tempfile::tempdir().unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let p = dir.path().to_path_buf();
            let b = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                DeviceIdentity::load_or_generate(&p).expect("load_or_generate")
            })
        })
        .collect();
    let ids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap().device_id).collect();
    assert!(ids.iter().all(|id| id == &ids[0]));
}
```

Add passive discovery test in `crates/sl-transport/src/discovery.rs` (`#[cfg(test)]`):
- Spawn `LanDiscoveryService::start_passive(passive_prefix, 0)` on an ephemeral UDP port `P`.
- Verify that a second `LanDiscoveryService::start_passive(observer_prefix, ...)` or raw UDP socket on the same port receives **zero** beacons from the passive listener over 600 ms.
- Send two encoded `DiscoveryBeacon` datagrams to `127.0.0.1:P`: one with `passive_prefix` (must be filtered out) and one with `remote_prefix` (`quic_port: 27890`, must appear in `passive.peers()`).

- [ ] **Step 2: Run tests to verify failure**

Run:
`cargo test -p sl-identity concurrent_load_or_generate_produces_single_valid_identity`
`cargo test -p sl-transport passive_discovery`
Expected: FAIL (`start_passive` does not exist; concurrent identity test races or fails on `AlreadyExists`/partial cert).

- [ ] **Step 3: Implement `.identity.lock` in `crates/sl-identity/src/cert.rs` and `LanDiscoveryService::start_passive` in `crates/sl-transport/src/discovery.rs`**

- In `DeviceIdentity::load_or_generate(dir)`:
  - Create `dir` (`create_dir_all`), open/create `dir.join(".identity.lock")` (with Unix `0600` mode), call `lock_file.lock()?`.
  - Hold `lock_file` across the `(cert_exists, key_exists)` check and atomic key/cert generation so concurrent processes serialize cleanly and re-read the created pair.
- In `crates/sl-transport/src/discovery.rs`:
  - Change internal beacon state in `LanDiscoveryService` to `Option<DiscoveryBeacon>` plus `local_prefix: [u8; 8]`.
  - `LanDiscoveryService::start(beacon, port)` sets `local_prefix = beacon.device_id_prefix` and `beacon = Some(beacon)`.
  - `LanDiscoveryService::start_passive(local_device_id_prefix: [u8; 8], port: u16)` sets `local_prefix = local_device_id_prefix` and `beacon = None`; `send_beacon_once` becomes a no-op when `beacon` is `None`.
  - Keep `update_beacon(&self, beacon: DiscoveryBeacon)` updating `Some(beacon)` (preserving existing API behavior).

- [ ] **Step 4: Verify tests and clippy pass**

Run:
`cargo test -p sl-identity -p sl-transport`
`cargo clippy -p sl-identity -p sl-transport --all-targets -- -D warnings`
Expected: All tests PASS, 0 clippy warnings.

- [ ] **Step 5: Commit**

Commit `crates/sl-identity` and `crates/sl-transport` with message `feat(identity,transport): lock first-boot identity generation and add passive LAN discovery`.

---

### Task 2: `sl-core` Runtime Split — `HostDaemonRuntime`, `ControllerRuntime`, & `HostService` Snapshot Introspection

**Files:**
- Modify: `crates/sl-core/src/events.rs`
- Modify: `crates/sl-core/src/host.rs`
- Create: `crates/sl-core/src/host_runtime.rs`
- Create: `crates/sl-core/src/controller_runtime.rs`
- Modify: `crates/sl-core/src/runtime.rs` (extract shared `can_run_host` / `build_allowed_roots` / `start_host_with_port_fallback` helpers as `pub(crate)` so `CoreRuntime` and `HostDaemonRuntime` stay DRY)
- Modify: `crates/sl-core/src/lib.rs`
- Test: `crates/sl-core/tests/split_runtime_tests.rs`

**Interfaces:**
- Consumes: `DeviceIdentity::load_or_generate` (Task 1), `LanDiscoveryService::start` & `LanDiscoveryService::start_passive` (Task 1), existing `HostService` & `ControllerSession`.
- Produces (re-exported from `sl_core`):
  - `ActiveIncomingSessionInfo { device_id: DeviceId, display_name: String, os_kind: OsKind, remote_ip: String, trusted: bool }`
  - `PortFallbackNotice { requested: u16, actual: u16 }`
  - `RawDiscoveredPeer { device_id_prefix: [u8; 8], display_name: String, os_kind: OsKind, addr: String, quic_port: u16, accepting_connections: bool, last_seen_unix_ms: u64 }`
  - `HostDaemonSnapshot { local_info: LocalDeviceInfo, permissions: PermissionReport, preferences: AppPreferences, port_fallback: Option<PortFallbackNotice>, last_elevation_notice: Option<String>, active_incoming: Option<ActiveIncomingSessionInfo>, pending_approvals: Vec<HostApprovalRequest>, trusted_peers: Vec<TrustedPeerInfo> }`
  - `CoreEvent::HostApprovalResolved { request_id: u64 }`
  - `HostService::pending_approval_requests(&self) -> Vec<HostApprovalRequest>`
  - `HostService::active_incoming_session(&self) -> Option<ActiveIncomingSessionInfo>`
  - `HostRuntimeHooks` & `HostDaemonRuntime` (`start`, `start_with_hooks`, `local_device_info`, `permission_report`, `recheck_permissions`, `open_permission_settings`, `list_raw_discovered_peers`, `list_trusted_peers`, `revoke_trusted_peer`, `submit_host_approval`, `disconnect_active_host_session`, `set_accepting_connections`, `get_preferences`, `update_preferences`, `snapshot`, `shutdown`)
  - `ControllerRuntimeHooks` & `ControllerRuntime` (`start`, `start_with_hooks`, `local_device_info`, `set_passive_discovery_enabled`, `is_passive_discovery_enabled`, `list_passive_discovered_peers`, `enrich_discovered_peers`, `get_preferences`, `update_local_preferences`, `connect_discovered`, `connect_manual`, `get_controller_session`, `list_controller_sessions`, `close_controller_session`, `shutdown`)

- [ ] **Step 1: Write failing tests in `crates/sl-core/tests/split_runtime_tests.rs`**

Cover:
1. `host_service_pending_approvals_recomputes_remaining_expiry_and_emits_resolved`:
   - Start `HostDaemonRuntime` with `ManualClock` and a `ControllerRuntime` on separate temp config dirs.
   - Controller initiates connection to Host → Host emits `HostApprovalRequested` with `expires_in_secs == 60`.
   - Advance `ManualClock` by 17 seconds → `host_daemon.snapshot().await.pending_approvals` contains 1 item with `expires_in_secs == 43`.
   - Call `host_daemon.submit_host_approval(req_id, HostApprovalDecision::AllowAndTrust)` → verify `CoreEvent::HostApprovalResolved { request_id: req_id }` is emitted, `snapshot().await.active_incoming` is `Some(...)` with `trusted == true`, and `snapshot().await.pending_approvals` is empty.
2. `split_controller_rejects_self_connection_with_shared_identity`:
   - Start `HostDaemonRuntime` and `ControllerRuntime` pointing at the **same** temp config dir (sharing `identity.key`).
   - Verify `controller.enrich_discovered_peers(...)` strips the local host's `RawDiscoveredPeer` entry.
   - Verify `controller.connect_manual(host_addr, 4096)` fails with `SelfConnectionNotAllowed` (or emits `ControllerSessionRejected { reason: SelfConnectionNotAllowed }`).
3. `controller_passive_discovery_toggle_does_not_affect_active_sessions`:
   - Toggle `controller.set_passive_discovery_enabled(true)` then `false`, verify `is_passive_discovery_enabled()` reflects state cleanly and `shutdown()` closes cleanly.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-core --test split_runtime_tests`
Expected: FAIL (missing `HostDaemonRuntime`, `ControllerRuntime`, `HostDaemonSnapshot`, `HostApprovalResolved`).

- [ ] **Step 3: Implement `events.rs`, `host.rs` snapshot queries, `host_runtime.rs`, and `controller_runtime.rs`**

- In `crates/sl-core/src/events.rs`: add `ActiveIncomingSessionInfo`, `PortFallbackNotice`, `RawDiscoveredPeer`, `HostDaemonSnapshot`, and `CoreEvent::HostApprovalResolved { request_id: u64 }`.
- In `crates/sl-core/src/host.rs`:
  - Add `AdmissionCmd::GetPendingApprovals` and `AdmissionCmd::GetActiveSession` (running `sweep_expired` first as usual in `handle_cmd`).
  - Recompute `expires_in_secs = entry.expires_at_ms.saturating_sub(now_ms).div_ceil(1000)` and sort by `request_id` ascending.
  - Emit `CoreEvent::HostApprovalResolved { request_id }` whenever `SubmitApproval` removes and resolves a pending request (AllowOnce, AllowAndTrust, ReplaceActive, ReplaceActiveAndTrust, or Reject).
  - Store `remote_ip`, `display_name`, `os_kind`, `trusted` on `RunningHostSession` so `GetActiveSession` returns `ActiveIncomingSessionInfo`.
- In `crates/sl-core/src/host_runtime.rs`:
  - Implement `HostDaemonRuntime` wrapping `HostService`, active `LanDiscoveryService`, `AppPreferences`, `PermissionReport`, and cached `PortFallbackNotice` / `last_elevation_notice`.
  - Tap internal `event_tx` or update cached notices on `HostPortFallback` / `InputElevationRequired` (use an internal wrapper or direct recording on startup fallback + intercepting forwarder task if needed so `snapshot()` ALWAYS reflects `last_elevation_notice` even before any IPC client attaches!).
- In `crates/sl-core/src/controller_runtime.rs`:
  - Implement `ControllerRuntime` with shared `DeviceIdentity`, ephemeral `controller_transport`, `KnownHostStore`, `sessions`, cached `AppPreferences`, and lazy `LanDiscoveryService::start_passive` toggle.
  - `local_device_info()` returns `LocalDeviceInfo` with `quic_port: 0`, `host_active: false`, `accepting_connections: false` (used as offline fallback when `hostd` is disconnected).
  - `enrich_discovered_peers(raw_peers, trusted_ids)` filters out `self.identity.device_id.prefix8()` and enriches `known_device_id`, `is_known_host`, `is_trusted`.
- In `crates/sl-core/src/lib.rs`: export all new modules and types; keep `CoreRuntime` completely intact.

- [ ] **Step 4: Run all `sl-core` tests and clippy**

Run:
`cargo test -p sl-core`
`cargo clippy -p sl-core --all-targets -- -D warnings`
Expected: All existing `sl-core` tests + `split_runtime_tests` PASS, 0 clippy warnings.

- [ ] **Step 5: Commit**

Commit `crates/sl-core` with message `feat(core): split HostDaemonRuntime and ControllerRuntime with HostService snapshot hydration`.

---

### Task 3: Local Authenticated Control IPC Crate (`crates/sl-host-ipc`) — Paths, Protocol, Server & Client

**Files:**
- Modify: `Cargo.toml` (add `"crates/sl-host-ipc"` — already covered by `"crates/*"`, verify `Cargo.toml` members)
- Create: `crates/sl-host-ipc/Cargo.toml`
- Create: `crates/sl-host-ipc/src/lib.rs`
- Create: `crates/sl-host-ipc/src/paths.rs`
- Create: `crates/sl-host-ipc/src/protocol.rs`
- Create: `crates/sl-host-ipc/src/server.rs`
- Create: `crates/sl-host-ipc/src/client.rs`
- Test: `crates/sl-host-ipc/tests/ipc_tests.rs`

**Interfaces:**
- Consumes: `sl_core::{AppPreferences, CoreEvent, HostApprovalDecision, HostDaemonRuntime, HostDaemonSnapshot, RawDiscoveredPeer, TrustedPeerInfo}`, `sl_protocol::{DeviceId, PermissionReport}`.
- Produces (`sl_host_ipc`):
  - `HostIpcError`
  - `paths`: `default_config_dir() -> PathBuf`, `resolve_config_dir(override_dir: Option<&Path>) -> PathBuf`, `ipc_metadata_path(config_dir: &Path) -> PathBuf`, `hostd_lock_path(config_dir: &Path) -> PathBuf`, `resolve_unix_socket_path(config_dir: &Path) -> Result<PathBuf, HostIpcError>`, `find_companion_binary(name: &str) -> Option<PathBuf>`, `acquire_hostd_lock(config_dir: &Path) -> Result<std::fs::File, HostIpcError>`
  - `protocol`: `IPC_PROTOCOL_VERSION: u32 = 1`, `MAX_IPC_FRAME_BYTES: usize = 2 * 1024 * 1024`, `IpcEndpoint` (`Unix(PathBuf)` | `Tcp(String)`), `IpcMetadata`, `IpcClientKind` (`DesktopGui` | `Cli`), `IpcClientFrame`, `IpcServerFrame`, `IpcRequest`, `IpcResponsePayload`, `HostIpcEvent`, `constant_time_eq(&[u8], &[u8]) -> bool`
  - `server`: `HostIpcServer::start(config_dir: PathBuf, runtime: Arc<HostDaemonRuntime>, event_rx: mpsc::Receiver<CoreEvent>, approval_wakeup: Option<Arc<dyn Fn(&HostApprovalRequest) + Send + Sync>>) -> Result<(HostIpcServer, watch::Receiver<bool>), HostIpcError>` (the returned `watch::Receiver<bool>` signals when `ShutdownDaemon` is requested via IPC), `HostIpcServer::metadata(&self) -> &IpcMetadata`, `HostIpcServer::gui_subscriber_count(&self) -> usize`, `HostIpcServer::shutdown(self).await`
  - `client`:
    - One-shot CLI helper: `HostIpcConnection::connect(config_dir: &Path, kind: IpcClientKind, subscribe_events: bool) -> Result<(HostIpcConnection, HostDaemonSnapshot, u32, String), HostIpcError>`, `request(&self, req: IpcRequest) -> Result<IpcResponsePayload, HostIpcError>`, `recv_event(&mut self) -> Option<HostIpcStreamItem>`
    - Persistent auto-reconnecting GUI manager: `HostIpcClient` (`start(config_dir: PathBuf) -> (Self, mpsc::Receiver<HostClientNotification>)`, `is_connected(&self) -> bool`, `daemon_pid(&self) -> Option<u32>`, `cached_snapshot(&self) -> Option<HostDaemonSnapshot>`, `request(&self, req: IpcRequest) -> Result<IpcResponsePayload, HostIpcError>`, `trigger_reconnect(&self)`, `shutdown(&self)`)

- [ ] **Step 1: Write failing integration tests in `crates/sl-host-ipc/tests/ipc_tests.rs`**

Test cases:
1. `auth_rejects_wrong_token_and_wrong_protocol_version`:
   - Start `HostIpcServer` with mock/test `HostDaemonRuntime`.
   - Connect raw stream, send `Auth` with wrong token → expect `AuthErr` and closed stream.
   - Connect raw stream, send `Auth` with `protocol_version: 999` → expect `AuthErr`.
2. `authenticated_rpc_and_event_streaming_with_gui_subscriber_count`:
   - Connect `HostIpcConnection` with `DesktopGui` + `subscribe_events: true` → verify `gui_subscriber_count() == 1` and initial `HostDaemonSnapshot` matches `local_device_info()`.
   - Send `SetAcceptingConnections { accepting: false }` → verify `Ok` and subscribed client receives `HostIpcEvent::HostStateChanged` with `accepting_connections == false`.
   - Drop connection → verify `gui_subscriber_count()` returns to `0`.
3. `stale_metadata_and_dead_socket_recovery`:
   - Pre-write bogus `hostd-ipc.json` (and dead Unix socket file on Unix) in a tempdir.
   - Verify `HostIpcConnection::connect` returns `Err` (connection refused, no panic).
   - Start `HostIpcServer` on that same config dir → verify it replaces stale files and accepts new clients cleanly.
4. `long_config_dir_unix_socket_path_stays_within_sun_len` (`#[cfg(unix)]`):
   - Pass a 130-character config dir path to `resolve_unix_socket_path` → verify returned path is `< 96` bytes, parent dir mode is `0700`, and `HostIpcServer` binds cleanly.
5. `slow_subscriber_triggers_resync_without_blocking_other_clients`:
   - Connect two subscribed clients; stop reading from client A while pushing > 300 events (e.g. rapid `SetAcceptingConnections` / `TransferProgress` events).
   - Verify client B receives events promptly without blocking, and client A receives `ResyncRequired` or disconnects cleanly without stalling server RPCs.
6. `shutdown_daemon_rpc_triggers_shutdown_watch_and_reconnect_client_recovers`:
   - Start `HostIpcClient` auto-reconnect manager against server #1 → receives `Connected(snapshot)`.
   - Send `ShutdownDaemon` → server #1's shutdown watch becomes `true`; shut down server #1 → client emits `Disconnected`.
   - Start server #2 on same config dir → client automatically reconnects and emits `Connected(snapshot2)`.

- [ ] **Step 2: Scaffold `crates/sl-host-ipc` and run tests to verify failure**

Create `crates/sl-host-ipc/Cargo.toml` (dependencies: `sl-core`, `sl-protocol`, `tokio` with `["io-util", "macros", "net", "rt", "sync", "time"]`, `serde`, `serde_json`, `sha2`, `hex`, `rand`, `thiserror`, `tracing`; dev-deps: `tempfile`, `tokio` `rt-multi-thread`) and stub modules; run `cargo test -p sl-host-ipc --test ipc_tests` → Expected: FAIL.

- [ ] **Step 3: Implement `paths.rs`, `protocol.rs`, `server.rs`, and `client.rs`**

- `paths.rs`:
  - `default_config_dir()` matches Tauri `app_config_dir()` for `com.screenlink.desktop`: Windows `%APPDATA%\com.screenlink.desktop`, macOS `$HOME/Library/Application Support/com.screenlink.desktop`, Linux `${XDG_CONFIG_HOME:-$HOME/.config}/com.screenlink.desktop`.
  - `acquire_hostd_lock(config_dir)` opens/creates `hostd.lock` and calls `File::try_lock()`; returns `HostIpcError::AlreadyRunning` on `TryLockError::WouldBlock`.
  - On Unix, `resolve_unix_socket_path(config_dir)` creates `<config_dir>/run` with mode `0700`; if resulting path bytes `> 92`, uses `/tmp/sl-<uid>-<sha256(canonical_or_raw_config_dir)[..12]>/hostd.sock` and verifies `dir_meta.uid() == geteuid()` and `(mode & 0o777) == 0o700` (using `std::os::unix::fs::MetadataExt` / `PermissionsExt`).
  - `find_companion_binary(base_name)` checks `current_exe().parent()` (appending `.exe` on Windows) and returns absolute path if executable file exists.
- `protocol.rs`:
  - Length-prefixed `u32 BE` JSON framing bounded by `MAX_IPC_FRAME_BYTES` (`2 MiB`).
  - Constant-time token comparison (`constant_time_eq`).
  - Atomic metadata writer setting `0600` on Unix before rename.
- `server.rs`:
  - Unix binds `UnixListener` and sets socket permissions `0600` inside `0700` dir; Windows binds `TcpListener::bind("127.0.0.1:0")`.
  - Per-connection 5 s `tokio::time::timeout` on initial `Auth` frame.
  - Per-subscriber bounded channel (`256`); noisy progress frames drop when remaining capacity `<= 32`; if full on critical event, mark subscriber `needs_resync = true` and replace with a single `ResyncRequired(HostDaemonSnapshot)` once space frees (or drop dead writer on write timeout).
  - On `CoreEvent::HostApprovalRequested(ref req)`, broadcast to all subscribers AND if `gui_subscriber_count() == 0`, invoke `approval_wakeup(req)`.
  - Graceful `shutdown()` deletes `hostd-ipc.json` (and Unix socket file) and stops all tasks.
- `client.rs`:
  - `HostIpcConnection` multiplexed request/response map (`HashMap<u64, oneshot::Sender<...>>`) + event receiver.
  - `HostIpcClient` background supervisor task: connects on startup, polls every 2 s (or immediately on `trigger_reconnect()`) when disconnected, caches latest `HostDaemonSnapshot`, emits `HostClientNotification::Connected { pid, snapshot }`, `Event(HostIpcEvent)`, `Resynced(HostDaemonSnapshot)`, and `Disconnected`.

- [ ] **Step 4: Run tests and clippy**

Run:
`cargo test -p sl-host-ipc`
`cargo clippy -p sl-host-ipc --all-targets -- -D warnings`
Expected: All tests PASS, 0 clippy warnings.

- [ ] **Step 5: Commit**

Commit `crates/sl-host-ipc` with message `feat(host-ipc): add authenticated local control IPC server, client, and path helpers`.

---

### Task 4: Cross-Platform Login-Session Service Manager (`crates/sl-host-ipc/src/service.rs`)

**Files:**
- Create: `crates/sl-host-ipc/src/service.rs`
- Modify: `crates/sl-host-ipc/src/lib.rs` (export `service` module and types)

**Interfaces:**
- Consumes: `sl_host_ipc::client::HostIpcConnection`, `sl_host_ipc::paths::{ipc_metadata_path, resolve_config_dir}`, `sl_host_ipc::protocol::IpcRequest::ShutdownDaemon`.
- Produces (`sl_host_ipc::service`):
  - `ServiceMechanism`: `MacOsLaunchAgent` | `WindowsRegistryRun` | `LinuxSystemdUser` | `LinuxXdgAutostart`
  - `ServiceStatus`: `{ mechanism: ServiceMechanism, autostart_installed: bool, registered_binary_path: Option<PathBuf>, expected_binary_path: Option<PathBuf>, path_mismatch: bool, daemon_running: bool, daemon_pid: Option<u32> }`
  - `ServiceManager::new(config_dir: PathBuf, hostd_binary: Option<PathBuf>)`
  - `ServiceManager::status(&self) -> ServiceStatus` (async)
  - `ServiceManager::install(&self) -> Result<ServiceStatus, HostIpcError>` (async)
  - `ServiceManager::uninstall(&self) -> Result<ServiceStatus, HostIpcError>` (async)
  - `ServiceManager::start(&self) -> Result<ServiceStatus, HostIpcError>` (async)
  - `ServiceManager::stop(&self) -> Result<ServiceStatus, HostIpcError>` (async)
  - `ServiceManager::restart(&self) -> Result<ServiceStatus, HostIpcError>` (async)
  - Pure testable format/parse helpers: `render_macos_launch_agent_plist`, `parse_macos_plist_binary_path`, `format_windows_run_command`, `parse_windows_run_binary_path`, `render_linux_systemd_unit`, `parse_linux_systemd_exec_start`, `render_linux_xdg_autostart_desktop`.

- [ ] **Step 1: Write failing unit tests in `crates/sl-host-ipc/src/service.rs`**

Test cases (run on ALL platforms because formatters/parsers are pure functions!):
1. `macos_plist_includes_aqua_interactive_keepalive_and_escapes_xml`:
   - Verify generated plist contains `<string>com.screenlink.hostd</string>`, `<string>Aqua</string>`, `<string>Interactive</string>`, `<key>SuccessfulExit</key><false/>`, properly XML-escapes `&`/`<`/`>` in paths, and round-trips through `parse_macos_plist_binary_path`.
2. `windows_run_command_quotes_spaces_and_unicode_and_roundtrips`:
   - Test path `D:\Project\屏幕互联\target\release\screenlink-hostd.exe` with optional `--config-dir` → verify quoted command format and exact round-trip via `parse_windows_run_binary_path`.
3. `linux_systemd_unit_passes_graphical_env_and_roundtrips`:
   - Verify unit includes `After=graphical-session.target`, `PassEnvironment=DISPLAY XAUTHORITY XDG_SESSION_TYPE WAYLAND_DISPLAY XDG_RUNTIME_DIR`, `Restart=on-failure`, and round-trips via `parse_linux_systemd_exec_start`.
4. `path_mismatch_detected_when_registered_binary_differs`:
   - Verify helper computing `path_mismatch` returns `true` when registered path != expected path and `false` when equal (case-insensitive normalization on Windows).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p sl-host-ipc service::tests`
Expected: FAIL (`service` module not yet implemented).

- [ ] **Step 3: Implement `crates/sl-host-ipc/src/service.rs`**

- **macOS (`#[cfg(target_os = "macos")]`)**:
  - Plist path: `$HOME/Library/LaunchAgents/com.screenlink.hostd.plist`; logs in `$HOME/Library/Logs/ScreenLink/hostd.log`.
  - `install`: ensure directories, write plist atomically, run `launchctl bootout gui/<uid>/com.screenlink.hostd` (ignore error), `launchctl bootstrap gui/<uid> <plist>`, `launchctl kickstart -k gui/<uid>/com.screenlink.hostd`, wait up to 3 s for IPC readiness.
  - `uninstall`: `launchctl bootout gui/<uid>/com.screenlink.hostd` (ignore error), remove plist, send IPC `ShutdownDaemon` if still reachable.
  - `start`: if already reachable via IPC return status; if plist exists run `launchctl bootstrap` (ignore already-bootstrapped) + `launchctl kickstart gui/<uid>/com.screenlink.hostd`; else spawn detached `hostd_binary run`; wait up to 3 s for IPC readiness.
  - `stop`: send IPC `ShutdownDaemon` and wait up to 3 s for IPC unreachable (graceful exit code 0 keeps `KeepAlive.SuccessfulExit=false` from respawning without uninstalling autostart).
- **Windows (`#[cfg(windows)]`)**:
  - Registry key `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `ScreenLinkHost`, using `reg.exe add/delete/query` (zero extra registry crate needed, UTF-8/Unicode-safe via Win32 `reg.exe`? Careful: `reg.exe` uses OEM codepage on Chinese Windows for non-ASCII paths like `D:\Project\屏幕互联\...`! **Use direct Win32 `RegOpenKeyExW` / `RegSetValueExW` / `RegQueryValueExW` / `RegDeleteValueW` via `windows-sys` (`Win32_System_Registry`)** with UTF-16 wide strings so Chinese/Unicode paths work 100% reliably with zero encoding corruption!).
  - `start`: if not reachable via IPC, spawn `Command::new(hostd).arg("run").creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)` and wait up to 3 s for IPC readiness.
  - `stop`: send IPC `ShutdownDaemon` and wait up to 3 s for exit.
  - `install` / `uninstall`: set/delete `HKCU\...\Run\ScreenLinkHost` via UTF-16 Win32 Registry API + `start` / `stop`.
- **Linux (`#[cfg(target_os = "linux")]`)**:
  - Primary: `~/.config/systemd/user/screenlink-hostd.service` + `systemctl --user daemon-reload / enable --now / disable --now / start / stop / restart`.
  - Fallback when `systemctl --user` fails: `~/.config/autostart/screenlink-hostd.desktop` + direct detached spawn / IPC `ShutdownDaemon`.

- [ ] **Step 4: Run tests and clippy**

Run:
`cargo test -p sl-host-ipc`
`cargo clippy -p sl-host-ipc --all-targets -- -D warnings`
Expected: All tests PASS, 0 clippy warnings.

- [ ] **Step 5: Commit**

Commit `crates/sl-host-ipc` with message `feat(host-ipc): add cross-platform user-session ServiceManager`.

---

### Task 5: Standalone Pure-Rust Daemon & CLI (`apps/hostd` → `screenlink-hostd`)

**Files:**
- Modify: `Cargo.toml` (add `"apps/hostd"` to `[workspace] members`)
- Create: `apps/hostd/Cargo.toml`
- Create: `apps/hostd/src/main.rs`
- Create: `apps/hostd/src/cli.rs`
- Create: `apps/hostd/src/wakeup.rs`
- Test: `apps/hostd/tests/hostd_cli_tests.rs`

**Interfaces:**
- Consumes: `sl_core::{HostDaemonRuntime, AppPreferences, HostApprovalDecision, HostApprovalRequest}`, `sl_host_ipc::{paths, server::HostIpcServer, client::HostIpcConnection, protocol::IpcRequest, service::ServiceManager}`, `sl_protocol::DeviceId`.
- Produces:
  - Standalone binary `screenlink-hostd` (`target/release/screenlink-hostd[.exe]`) with ZERO Tauri/WebView/GTK dependencies.
  - CLI commands:
    - `screenlink-hostd [run] [--config-dir <dir>] [--smoke-check]`
    - `screenlink-hostd status [--config-dir <dir>] [--json]`
    - `screenlink-hostd service <install|uninstall|start|stop|restart|status> [--config-dir <dir>] [--json]`
    - `screenlink-hostd trust <list|revoke <device_id>> [--config-dir <dir>] [--json]`
    - `screenlink-hostd approve <list|allow <request_id> [--trust] [--replace]|reject <request_id>> [--config-dir <dir>] [--json]`
    - `screenlink-hostd set-accepting <on|off> [--config-dir <dir>]`
    - `screenlink-hostd stop [--config-dir <dir>]`
  - Approval wake-up controller (`ApprovalWakeup`) with 3 s cooldown (`SCREENLINK_DESKTOP_BIN` override, macOS `open -a <enclosing.app> --args --approval-prompt`, Windows/Linux sibling launch, CLI fallback log).

- [ ] **Step 1: Write failing integration tests in `apps/hostd/tests/hostd_cli_tests.rs`**

Test cases (spawning compiled `env!("CARGO_BIN_EXE_screenlink-hostd")` against isolated `tempfile::tempdir()` via `SCREENLINK_CONFIG_DIR` + ephemeral `quic_port: 0`, `discovery_port: 0` pre-written in `preferences.json`):
1. `hostd_smoke_check_exits_zero_and_cleans_up_ipc_metadata`:
   - Run `screenlink-hostd run --config-dir <tmp> --smoke-check` → exit 0, stdout contains `SCREENLINK_HOSTD_SMOKE_OK`, and `hostd-ipc.json` is deleted on exit.
2. `hostd_lifecycle_status_set_accepting_duplicate_lock_and_stop`:
   - Spawn background `screenlink-hostd run --config-dir <tmp>`.
   - Wait for `hostd-ipc.json`, run `screenlink-hostd status --config-dir <tmp> --json` → valid JSON with matching `pid` and `daemon_running: true`.
   - Spawn a second `screenlink-hostd run --config-dir <tmp>` → exits non-zero immediately (single-instance `hostd.lock`).
   - Run `screenlink-hostd set-accepting off --config-dir <tmp>` → exit 0 (or expected permission-gated handling on headless Linux/CI where host may be gated; check status accordingly).
   - Run `screenlink-hostd stop --config-dir <tmp>` → exit 0, first daemon exits cleanly with code 0 within 3 s and removes `hostd-ipc.json`.
3. `approval_wakeup_enforces_3s_cooldown`:
   - Unit test in `apps/hostd/src/wakeup.rs` verifying rapid calls within 3 seconds trigger the launcher closure only once, and a call after 3 seconds triggers again.

- [ ] **Step 2: Scaffold `apps/hostd` and run tests to verify failure**

Add `"apps/hostd"` to root `Cargo.toml`, create `apps/hostd/Cargo.toml` (verify `cargo tree -p screenlink-hostd` contains ZERO `tauri`/`webkit`/`gtk`/`webview2` crates!) and stub source files.
Run: `cargo test -p screenlink-hostd`
Expected: FAIL.

- [ ] **Step 3: Implement `apps/hostd/src/{cli.rs, wakeup.rs, main.rs}`**

- `cli.rs`: zero-dependency deterministic argument parser + help text + JSON/human formatters.
- `wakeup.rs`: `ApprovalWakeup` with `Mutex<Option<Instant>>` 3 s debounce; resolves desktop binary via `SCREENLINK_DESKTOP_BIN` or sibling executable (`screenlink-desktop[.exe]`); on macOS detects enclosing `*.app` bundle (`.../Contents/MacOS/screenlink-hostd`) and runs `/usr/bin/open -a <app_bundle> --args --approval-prompt`; when no desktop binary exists, logs structured CLI approval instructions (`screenlink-hostd approve allow <id> --trust`).
- `main.rs`:
  - `#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]`
  - On Windows release builds, when CLI subcommand != `Run`, attach parent console via `AttachConsole(ATTACH_PARENT_PROCESS)` ONLY if stdout is not already a valid redirected handle (`GetStdHandle(STD_OUTPUT_HANDLE)`).
  - `run` subcommand: acquire `hostd.lock`, load `preferences.json`, start `HostDaemonRuntime`, start `HostIpcServer` with `ApprovalWakeup` callback; if `--smoke-check`, verify IPC self-ping, print `SCREENLINK_HOSTD_SMOKE_OK`, shut down cleanly and exit 0; otherwise await `tokio::select!` on `ctrl_c()`, Unix `SIGTERM`, or IPC `ShutdownDaemon` watch signal, then shut down `HostIpcServer` and `HostDaemonRuntime` cleanly and exit 0.

- [ ] **Step 4: Verify tests, clippy, and zero-GUI dependency tree**

Run:
`cargo test -p screenlink-hostd`
`cargo clippy -p screenlink-hostd --all-targets -- -D warnings`
`cargo tree -p screenlink-hostd` (verify zero `tauri`, `wry`, `webview2`, `gtk`, `webkit` hits!)
Expected: All tests PASS, 0 clippy warnings, zero GUI deps.

- [ ] **Step 5: Commit**

Commit `Cargo.toml` and `apps/hostd` with message `feat(hostd): implement standalone pure-Rust screenlink-hostd daemon and CLI`.

---

### Task 6: Refactor `screenlink-desktop` Tauri Backend to Pure Controller + Local `hostd` Admin Client

**Files:**
- Modify: `apps/desktop/src-tauri/Cargo.toml` (add `sl-host-ipc`)
- Modify: `apps/desktop/src-tauri/src/state.rs`
- Modify: `apps/desktop/src-tauri/src/commands.rs`
- Modify: `apps/desktop/src-tauri/src/lib.rs`

**Interfaces:**
- Consumes: `sl_core::ControllerRuntime`, `sl_host_ipc::{client::{HostIpcClient, HostClientNotification}, paths, protocol::{HostIpcEvent, IpcRequest, IpcResponsePayload}, service::{ServiceManager, ServiceStatus}}`.
- Produces (Tauri IPC commands & events):
  - Event topic `screenlink://core-event` (all existing `CoreEvent` variants forwarded from BOTH `ControllerRuntime` and `HostIpcClient`) + new topic `screenlink://host-daemon-state` emitting `HostServiceStatusDto`.
  - `HostServiceStatusDto`: `{ daemon_connected: bool, daemon_pid: Option<u32>, autostart_installed: bool, path_mismatch: bool, hostd_binary_found: bool, hostd_binary_path: Option<String>, service_mechanism: ServiceMechanism, pending_approvals: Vec<HostApprovalRequest>, active_incoming: Option<ActiveIncomingSessionInfo> }`
  - New commands: `get_host_service_status`, `install_host_service`, `uninstall_host_service`, `start_host_service`, `stop_host_service`, `restart_host_service`.
  - Updated existing commands: `get_local_info`, `get_permissions`, `recheck_permissions`, `open_permission_settings`, `list_discovered_peers`, `list_trusted_peers`, `revoke_trusted_peer`, `submit_host_approval`, `disconnect_active_host_session`, `set_accepting_connections`, `get_preferences`, `update_preferences` — routed transparently to `host_client` when connected, with clean controller-only offline fallback (passive discovery, offline preferences/trusted reads, local identity code).

- [ ] **Step 1: Write failing tests in `apps/desktop/src-tauri/src/state.rs` (`#[cfg(test)]`)**

Test cases:
1. `desktop_state_works_offline_and_never_stops_hostd_on_shutdown`:
   - Start a real `HostDaemonRuntime` + `HostIpcServer` on tempdir `D`.
   - Start desktop `AppState` (`ControllerRuntime` + `HostIpcClient` + `WsBridgeServer`) on the same tempdir `D`.
   - Verify `AppState` connects via IPC, `local_info()` reports daemon's `quic_port` and `host_active`, and `controller.is_passive_discovery_enabled()` is `false`.
   - Call `state.shutdown().await` → verify `HostIpcServer` is STILL running and accepts a fresh `HostIpcConnection`!
2. `desktop_state_enables_passive_discovery_when_hostd_absent`:
   - Start `AppState` on an empty tempdir with no running `hostd` → verify `local_info().device.host_active == false`, `controller.is_passive_discovery_enabled() == true`, and `get_preferences()` / `list_discovered_peers()` succeed cleanly without error.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p screenlink-desktop desktop_state_`
Expected: FAIL (`AppState` still constructs `CoreRuntime` in-process).

- [ ] **Step 3: Refactor `state.rs`, `commands.rs`, and `lib.rs`**

- `state.rs`:
  - Replace `runtime: Arc<CoreRuntime>` with `controller: Arc<ControllerRuntime>`, `host_client: Arc<HostIpcClient>`, `service_manager: Arc<ServiceManager>`, and cached daemon snapshot/notices.
  - Keep all session-window tracking, `verify_session_owner`, `negotiate_video_codec_for_window`, `snapshot_for_window`, `teardown_session`, and `WsBridgeServer` integration untouched.
  - `shutdown()` shuts down ONLY `ws_bridge`, `host_client` (closes client socket, NEVER sends `ShutdownDaemon`), and `controller`.
- `lib.rs`:
  - Resolve config dir via `sl_host_ipc::paths::resolve_config_dir` (honoring `SCREENLINK_CONFIG_DIR` or Tauri `app_config_dir()`).
  - Detect `--approval-prompt` CLI arg: focus/unminimize main window on startup.
  - Spawn two event forwarder tasks:
    1. `controller_event_rx` → `state.apply_core_event(&ev)` + emit `CORE_EVENT_TOPIC`.
    2. `host_ipc_rx` (`HostClientNotification`):
       - On `Connected { snapshot, .. }`: disable controller passive discovery, update cached host snapshot, focus main window if `!snapshot.pending_approvals.is_empty()`, emit `HOST_DAEMON_STATE_TOPIC`.
       - On `Disconnected`: enable controller passive discovery fallback, clear cached live host state, emit `HOST_DAEMON_STATE_TOPIC`.
       - On `Event(HostIpcEvent::Core(ev))`: apply host notices, focus main window on `CoreEvent::HostApprovalRequested(_)`, emit `CORE_EVENT_TOPIC`.
       - On `Event(HostIpcEvent::HostStateChanged(snap))` / `Resynced(snap)`: refresh cached snapshot and emit `HOST_DAEMON_STATE_TOPIC`.
  - Keep `--smoke-check` validating `ControllerRuntime` + `WsBridgeServer` cleanly even with no running `hostd`.
- `commands.rs`:
  - Wire all host commands to `host_client` (with offline fallbacks where safe: `get_local_info`, `list_discovered_peers` via `controller.list_passive_discovered_peers()`, `list_trusted_peers` disk read, `get_preferences` / `update_preferences` disk read/write when disconnected; mutating host-only actions like `set_accepting_connections` / `submit_host_approval` return clear error `"后台监听服务未运行"` when disconnected).
  - Wire `get_host_service_status` + `install/uninstall/start/stop/restart_host_service` to `ServiceManager` and call `host_client.trigger_reconnect()` after `start`/`install`/`restart`.

- [ ] **Step 4: Run Rust tests, clippy, and smoke-check**

Run:
`cargo test -p screenlink-desktop`
`cargo clippy -p screenlink-desktop --all-targets -- -D warnings`
Expected: All tests PASS, 0 clippy warnings.

- [ ] **Step 5: Commit**

Commit `apps/desktop/src-tauri` with message `refactor(desktop): decouple Tauri shell from in-process HostService via sl-host-ipc`.

---

### Task 7: Frontend UI, Packaging Scripts, CI & Cross-Platform Release Verification

**Files:**
- Modify: `apps/desktop/src/lib/tauriApi.ts`
- Modify: `apps/desktop/src/App.tsx`
- Modify: `apps/desktop/src/components/Sidebar.tsx`
- Modify: `apps/desktop/src/components/PreferencesView.tsx`
- Create: `apps/desktop/src/components/__tests__/HostDaemonUi.test.tsx`
- Create: `scripts/bundle-macos-app.sh`
- Create: `scripts/package-macos-hostd.sh`
- Modify: `.github/workflows/ci.yml`
- Modify: `README.md`

**Interfaces:**
- Consumes: Tauri commands `get_host_service_status`, `install_host_service`, `uninstall_host_service`, `start_host_service`, `stop_host_service`, `restart_host_service`; event topics `screenlink://core-event` (including `HostApprovalResolved`) and `screenlink://host-daemon-state`.
- Produces:
  - Updated Apple-minimalist UI with live daemon status, one-click start/stop/restart, login autostart toggle, path-drift re-register banner, and race-free approval hydration.
  - Cross-platform macOS bundle & host-only packaging scripts + CI coverage + updated README.

- [ ] **Step 1: Write failing Vitest tests in `apps/desktop/src/components/__tests__/HostDaemonUi.test.tsx`**

Test cases:
1. `sidebar_shows_daemon_stopped_state_with_one_click_start_button`:
   - Render `Sidebar` with `hostService.daemon_connected = false`, `hostService.hostd_binary_found = true`.
   - Assert text `"后台监听未运行"` and button `"启动监听服务"` are visible, and clicking it invokes `onStartHostService`.
2. `sidebar_shows_resident_running_badge_when_daemon_connected`:
   - Render `Sidebar` with `hostService.daemon_connected = true`, `localInfo.host_active = true`, `localInfo.quic_port = 27890`.
   - Assert `"后台常驻 · UDP :27890"` is rendered.
3. `preferences_view_renders_host_daemon_section_and_path_mismatch_notice`:
   - Render `PreferencesView` with `hostService` (`autostart_installed: true`, `path_mismatch: true`, `daemon_connected: true`, `daemon_pid: 4242`).
   - Assert `"常驻监听服务"` section, PID `4242`, autostart toggle, path-mismatch warning, and window-close persistence hint are rendered; clicking stop invokes `onStopHostService`.

- [ ] **Step 2: Run Vitest to verify failure**

Run: `pnpm --dir apps/desktop test`
Expected: FAIL (new props/types not yet added).

- [ ] **Step 3: Implement frontend updates (`tauriApi.ts`, `App.tsx`, `Sidebar.tsx`, `PreferencesView.tsx`)**

- `tauriApi.ts`: add `HOST_DAEMON_STATE_TOPIC = "screenlink://host-daemon-state"`, `ServiceMechanism`, `HostServiceStatusDto`, `ActiveIncomingSessionInfo`, `HostApprovalResolved` in `CoreEvent`, `onHostDaemonState`, and invoke wrappers for the 6 service commands.
- `App.tsx`:
  - Subscribe to `onHostDaemonState`; on bootstrap and on every daemon state event, hydrate `hostService`, `approvalQueue` (merging/replacing from `status.pending_approvals` without duplicates), `activeIncoming`, plus refresh `localInfo`, `permissions`, `prefs`, `trustedPeers`, `discoveredPeers`.
  - Handle `"HostApprovalResolved" in ev` by removing `ev.HostApprovalResolved.request_id` from `approvalQueue`.
  - Pass `hostService` and `onStart/Stop/Restart/ToggleAutostart` handlers into `Sidebar` and `PreferencesView`.
- `Sidebar.tsx`:
  - When `!hostService?.daemon_connected`: show `"后台监听未运行"` status line, disabled accepting switch, and a compact `"启动监听服务"` button (if `hostd_binary_found`).
  - When `hostService.daemon_connected && localInfo?.host_active`: show `"后台常驻 · UDP :{quic_port}"`.
- `PreferencesView.tsx`:
  - Add Section「常驻监听服务」at the top (or right below performance) with:
    - Live status pill (`运行中 · PID xxx` / `未运行`), mechanism label (`macOS LaunchAgent` / `Windows 登录自启` / `systemd --user`), and binary path.
    - Path-drift inline notice when `path_mismatch === true` with one-click「重新注册自启路径」button.
    - 「登录时自动启动监听服务」switch (`installHostService` / `uninstallHostService`).
    - 「启动 / 停止 / 重启服务」buttons.
    - Subtle footnote: `"关闭主窗口仅退出控制端界面，后台监听服务将继续在登录会话中常驻运行。"`

- [ ] **Step 4: Add macOS bundle scripts, update CI and `README.md`**

- `scripts/bundle-macos-app.sh`: copies `target/release/screenlink-hostd` into `ScreenLink.app/Contents/MacOS/screenlink-hostd`; if `SIGN_IDENTITY` env var is supplied, signs `Contents/MacOS/screenlink-hostd` with `--identifier com.screenlink.desktop`, then signs `ScreenLink.app` with `--identifier com.screenlink.desktop`, then runs `codesign --verify --deep --strict`.
- `scripts/package-macos-hostd.sh`: builds minimal standalone `ScreenLinkHost.app` (`LSUIElement=true`, `CFBundleIdentifier=com.screenlink.hostd`) for host-only macOS machines.
- `.github/workflows/ci.yml`: build both `cargo build -p screenlink-hostd` and `cargo build -p screenlink-desktop`.
- `README.md`: update architecture tree, quick-start build instructions (`screenlink-hostd` + `screenlink-desktop`), login-session residency & CLI commands, and macOS bundle/TCC notes.

- [ ] **Step 5: Run full local verification (Windows + Frontend) and real-machine macOS build/verify**

Run on Windows:
- `pnpm --dir apps/desktop typecheck`
- `pnpm --dir apps/desktop test`
- `pnpm --dir apps/desktop build`
- `cargo test --workspace --locked`
- `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `cargo build --locked --release -p screenlink-hostd`
- `cargo build --locked --release -p screenlink-desktop --features custom-protocol`
- Verify `target/release/screenlink-hostd.exe run --smoke-check` and live Windows start → status → stop.

Run on remote Apple Silicon Mac (`mac-agent` MCP):
- Sync workspace, run `cargo test --workspace --locked` & `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- Build release `screenlink-hostd` + `ScreenLink.app`, bundle `Contents/MacOS/screenlink-hostd`, sign with developer identity (`com.screenlink.desktop`), install to `/Applications/ScreenLink.app`, and verify `LaunchAgent` TCC (`screen_recording=true`, `accessibility=true`) + IPC `status` + closing GUI while daemon stays resident!

- [ ] **Step 6: Commit**

Commit frontend, scripts, CI, and README changes with message `feat(desktop): add host daemon management UI, packaging scripts, and docs`.

---

## Verification Matrix (Final Gate Before Done)

| Gate | Command / Check | Pass Criterion |
| :--- | :--- | :--- |
| Rust Tests (Win + macOS) | `cargo test --workspace --locked` | 100% pass, 0 ignored regressions |
| Rust Clippy (Win + macOS) | `cargo clippy --workspace --all-targets --locked -- -D warnings` | 0 warnings |
| Zero-GUI `hostd` Check | `cargo tree -p screenlink-hostd` | Zero `tauri`/`wry`/`webview2`/`gtk`/`webkit` crates |
| Frontend Typecheck + Tests | `pnpm --dir apps/desktop typecheck` & `test` | 0 errors, all Vitest suites pass |
| Release Binaries | Win `screenlink-hostd.exe` + `screenlink-desktop.exe --features custom-protocol`; macOS `/Applications/ScreenLink.app` | Both built, signed, smoke-checked |
| Public Repo Hygiene | `git grep` for personal cert SHA-1 / `.lan` / `identity.key` | 0 matches |
| Cross-Model Audit | CrossVerify `code_delivery` (when local reviewer gateway is online) | `PASS` (or transparent report if gateway remains offline) |
