use std::collections::VecDeque;
use std::future::Future;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use screenlink_desktop_lib::state::{AppState, PortFallbackNotice};
use screenlink_desktop_lib::ws_bridge::{
    is_allowed_origin, BridgeError, BridgeSessionBackend, WsBridgeConfig, WsBridgeServer,
    MAX_HW_WS_INFLIGHT, MAX_WS_INFLIGHT, WS_TOKEN_SUBPROTOCOL_PREFIX,
};
use sl_capture::{MockCapturer, MockCursorCapturer};
use sl_clipboard::MockClipboard;
use sl_core::{
    AppPreferences, ControllerRuntime, ControllerRuntimeHooks, ControllerSessionState, CoreEvent,
    HostApprovalDecision, HostConfirmAction, HostDaemonRuntime, HostDaemonSnapshot,
    HostRuntimeHooks, SystemClock,
};
use sl_host_ipc::client::{HostClientNotification, HostIpcClient};
use sl_host_ipc::protocol::HostIpcEvent;
use sl_host_ipc::service::ServiceManager;
use sl_input::MockInjector;
use sl_protocol::{
    decode_slhv_packet, encode_slhv_packet, encode_ws_client_packet, AvcProfileSpec,
    CaptureStatus, DisplayInfo, HostCapabilities, HostInfo, HwVideoModeCap, HwVideoPacket,
    MouseButton, OsKind, PermissionReport, PhysicalKeyCode, RejectReason, SessionCloseReason,
    SessionTelemetry, VideoCodecKind, VideoPipelineKind, WsClientPacket,
    SLHV_FLAG_GENERATION_CHANGED, SLHV_FLAG_KEYFRAME, SLVF_FLAG_FULL_SNAPSHOT, SLVF_HEADER_BYTES,
    SLVF_MAGIC,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// Lightweight 128x128 (2x2 grid of 64x64 tiles) dirty-tile coalescing mock framebuffer
/// implementing `BridgeSessionBackend` without depending directly on `sl-codec`.
struct CoalescingMockBackend {
    notify: Arc<Notify>,
    state: Mutex<MockFramebufferState>,
    received_packets: Mutex<Vec<WsClientPacket>>,
    packet_notify: Arc<Notify>,
    present_samples: Mutex<Vec<f32>>,
    closed: AtomicBool,
}

struct MockFramebufferState {
    width: u16,
    height: u16,
    generation: u32,
    last_frame_seq: u64,
    tile_fills: [u8; 4],
    dirty: [bool; 4],
    full_snapshot_pending: bool,
    has_frame: bool,
}

impl CoalescingMockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: Arc::new(Notify::new()),
            state: Mutex::new(MockFramebufferState {
                width: 128,
                height: 128,
                generation: 1,
                last_frame_seq: 0,
                tile_fills: [0; 4],
                dirty: [false; 4],
                full_snapshot_pending: false,
                has_frame: false,
            }),
            received_packets: Mutex::new(Vec::new()),
            packet_notify: Arc::new(Notify::new()),
            present_samples: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        })
    }

    /// Apply a synthetic frame updating one 64x64 tile (`tile_idx` in 0..4) in place.
    fn push_tile_update(&self, frame_seq: u64, tile_idx: usize, fill_byte: u8) {
        {
            let mut st = self.state.lock().unwrap();
            st.has_frame = true;
            st.last_frame_seq = frame_seq;
            st.tile_fills[tile_idx] = fill_byte;
            st.dirty[tile_idx] = true;
        }
        self.notify.notify_waiters();
    }

    fn received_packets(&self) -> Vec<WsClientPacket> {
        self.received_packets.lock().unwrap().clone()
    }

    fn present_sample_count(&self) -> usize {
        self.present_samples.lock().unwrap().len()
    }
}

impl BridgeSessionBackend for CoalescingMockBackend {
    fn framebuffer_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    fn take_slvf_packet(&self) -> Option<Vec<u8>> {
        let mut st = self.state.lock().unwrap();
        if !st.has_frame {
            return None;
        }
        let dirty_indices: Vec<usize> = st
            .dirty
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| d.then_some(i))
            .collect();
        if dirty_indices.is_empty() && !st.full_snapshot_pending {
            return None;
        }

        let tile_count = dirty_indices.len() as u16;
        let flags = if st.full_snapshot_pending {
            SLVF_FLAG_FULL_SNAPSHOT
        } else {
            0
        };

        let tile_pixel_bytes = 64 * 64 * 4;
        let mut out = Vec::with_capacity(
            SLVF_HEADER_BYTES + dirty_indices.len() * (8 + tile_pixel_bytes),
        );
        out.extend_from_slice(&SLVF_MAGIC);
        out.extend_from_slice(&st.last_frame_seq.to_le_bytes());
        out.extend_from_slice(&st.width.to_le_bytes());
        out.extend_from_slice(&st.height.to_le_bytes());
        out.extend_from_slice(&st.generation.to_le_bytes());
        out.extend_from_slice(&tile_count.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        assert_eq!(out.len(), SLVF_HEADER_BYTES);

        for idx in dirty_indices {
            let x: u16 = ((idx % 2) * 64) as u16;
            let y: u16 = ((idx / 2) * 64) as u16;
            let w: u16 = 64;
            let h: u16 = 64;
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.resize(out.len() + tile_pixel_bytes, st.tile_fills[idx]);
        }

        st.dirty = [false; 4];
        st.full_snapshot_pending = false;
        Some(out)
    }

    fn mark_framebuffer_all_dirty(&self) {
        {
            let mut st = self.state.lock().unwrap();
            if st.has_frame {
                st.dirty = [true; 4];
            }
            st.full_snapshot_pending = true;
        }
        self.notify.notify_waiters();
    }

    fn record_ws_present_ms(&self, present_ms: f32) {
        self.present_samples.lock().unwrap().push(present_ms);
    }

    fn handle_ws_client_packet(
        &self,
        packet: WsClientPacket,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.received_packets.lock().unwrap().push(packet);
        self.packet_notify.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
struct ParsedSlvfTile {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    first_byte: u8,
}

#[derive(Debug)]
struct ParsedSlvf {
    frame_seq: u64,
    width: u16,
    height: u16,
    generation: u32,
    tile_count: u16,
    flags: u16,
    tiles: Vec<ParsedSlvfTile>,
}

fn parse_slvf(bytes: &[u8]) -> ParsedSlvf {
    assert!(bytes.len() >= SLVF_HEADER_BYTES, "SLVF frame truncated");
    assert_eq!(&bytes[0..4], &SLVF_MAGIC);
    let frame_seq = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
    let width = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
    let height = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
    let generation = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let tile_count = u16::from_le_bytes(bytes[20..22].try_into().unwrap());
    let flags = u16::from_le_bytes(bytes[22..24].try_into().unwrap());

    let mut offset = SLVF_HEADER_BYTES;
    let mut tiles = Vec::with_capacity(usize::from(tile_count));
    for _ in 0..tile_count {
        let x = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
        let y = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap());
        let w = u16::from_le_bytes(bytes[offset + 4..offset + 6].try_into().unwrap());
        let h = u16::from_le_bytes(bytes[offset + 6..offset + 8].try_into().unwrap());
        assert_eq!(w, 64, "expected 64px tile width");
        assert_eq!(h, 64, "expected 64px tile height");
        offset += 8;
        let pixel_len = usize::from(w) * usize::from(h) * 4;
        let first_byte = bytes[offset];
        assert!(
            bytes[offset..offset + pixel_len]
                .iter()
                .all(|&b| b == first_byte),
            "mock tile pixels should be uniform"
        );
        offset += pixel_len;
        tiles.push(ParsedSlvfTile {
            x,
            y,
            w,
            h,
            first_byte,
        });
    }
    assert_eq!(offset, bytes.len(), "unexpected trailing bytes in SLVF");

    ParsedSlvf {
        frame_seq,
        width,
        height,
        generation,
        tile_count,
        flags,
        tiles,
    }
}

fn build_ws_request(
    url: &str,
    origin: Option<&str>,
    subprotocol: Option<&str>,
) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut req = url.into_client_request().expect("valid ws url");
    if let Some(orig) = origin {
        req.headers_mut()
            .insert("Origin", HeaderValue::from_str(orig).unwrap());
    }
    if let Some(proto) = subprotocol {
        req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(proto).unwrap(),
        );
    }
    req
}

async fn connect_expect_http_status(
    url: &str,
    origin: Option<&str>,
    subprotocol: Option<&str>,
    expected: StatusCode,
) {
    let req = build_ws_request(url, origin, subprotocol);
    match tokio_tungstenite::connect_async(req).await {
        Err(WsError::Http(resp)) => {
            assert_eq!(
                resp.status(),
                expected,
                "expected HTTP {expected} for url={url} origin={origin:?}, got {}",
                resp.status()
            );
        }
        other => panic!(
            "expected HTTP error {expected} for url={url} origin={origin:?}, got {other:?}"
        ),
    }
}

#[tokio::test]
async fn ws_bridge_enforces_origin_dev_gate_owner_auth_and_single_use_token() {
    // 1. Direct unit checks on pure helper `is_allowed_origin`
    assert!(is_allowed_origin("tauri://localhost", false));
    assert!(is_allowed_origin("http://tauri.localhost", false));
    assert!(is_allowed_origin("https://tauri.localhost", false));
    assert!(!is_allowed_origin("http://localhost:1420", false));
    assert!(is_allowed_origin("http://localhost:1420", true));
    assert!(!is_allowed_origin("https://evil.example", true));
    assert!(!is_allowed_origin("http://tauri.localhost.evil.example", true));
    assert!(!is_allowed_origin("http://localhost:1420/", true));
    assert!(!is_allowed_origin("", true));

    // 2. Release-mode bridge (`allow_dev_origin = false`)
    let bridge = WsBridgeServer::start_with_config(WsBridgeConfig {
        orphan_timeout: Duration::from_secs(10),
        allow_dev_origin: false,
    })
    .await
    .expect("start ws bridge");
    assert!(bridge.local_addr().ip().is_loopback());

    let backend = CoalescingMockBackend::new();
    let teardown_called = Arc::new(AtomicBool::new(false));
    let teardown_flag = Arc::clone(&teardown_called);
    bridge.register_session(
        "s-auth-1".to_string(),
        "session-s-auth-1".to_string(),
        Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(move |_sid, _reason| {
            teardown_flag.store(true, Ordering::SeqCst);
        }),
    );

    let info = bridge
        .issue_session_token("s-auth-1", "session-s-auth-1")
        .expect("owner window gets bridge token");
    assert_eq!(info.session_id, "s-auth-1");
    assert_eq!(info.max_inflight, MAX_WS_INFLIGHT);
    assert_eq!(info.ws_token.len(), 64, "token must be 256-bit hex");
    assert!(info.ws_token.bytes().all(|b| b.is_ascii_hexdigit()));

    let valid_url = format!("{}?token={}", info.ws_url, info.ws_token);
    let wrong_url = format!("{}?token={}", info.ws_url, "0".repeat(64));

    // Missing Origin -> HTTP 403
    connect_expect_http_status(&valid_url, None, None, StatusCode::FORBIDDEN).await;
    // Bad Origin -> HTTP 403
    connect_expect_http_status(
        &valid_url,
        Some("https://evil.example"),
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    // Dev origin rejected when `allow_dev_origin = false` -> HTTP 403
    connect_expect_http_status(
        &valid_url,
        Some("http://localhost:1420"),
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    // Wrong token with valid Origin -> HTTP 401 (must not consume valid pending token)
    connect_expect_http_status(
        &wrong_url,
        Some("tauri://localhost"),
        None,
        StatusCode::UNAUTHORIZED,
    )
    .await;

    // Valid Origin + valid token -> HTTP 101 Switching Protocols
    let (mut ws, resp) = tokio_tungstenite::connect_async(build_ws_request(
        &valid_url,
        Some("tauri://localhost"),
        None,
    ))
    .await
    .expect("valid upgrade must succeed");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // Reusing the same single-use token -> HTTP 401 Unauthorized
    connect_expect_http_status(
        &valid_url,
        Some("tauri://localhost"),
        None,
        StatusCode::UNAUTHORIZED,
    )
    .await;

    // Sibling window calling `issue_session_token` -> Err(UnauthorizedWindow) WITHOUT disturbing WS!
    let err = bridge
        .issue_session_token("s-auth-1", "session-sibling")
        .expect_err("sibling window must be rejected");
    assert!(
        matches!(err, BridgeError::UnauthorizedWindow { .. }),
        "expected UnauthorizedWindow, got {err:?}"
    );

    // Verify attached WS is completely undisturbed by sibling rejection
    backend.push_tile_update(1, 0, 0xAB);
    let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("timed out waiting for SLVF")
        .expect("ws stream ended unexpectedly")
        .expect("ws frame error");
    let Message::Binary(bin) = msg else {
        panic!("expected binary SLVF message, got {msg:?}");
    };
    let slvf = parse_slvf(&bin);
    assert_eq!(slvf.frame_seq, 1);
    assert_eq!(slvf.tiles.len(), 1);
    assert_eq!(slvf.tiles[0].w, 64);
    assert_eq!(slvf.tiles[0].h, 64);
    assert_eq!(slvf.tiles[0].first_byte, 0xAB);

    bridge.unregister_session("s-auth-1");
    bridge.shutdown();
    assert!(!teardown_called.load(Ordering::SeqCst));

    // 3. Dev-mode bridge (`allow_dev_origin = true`) + `Sec-WebSocket-Protocol` token auth
    let dev_bridge = WsBridgeServer::start_with_config(WsBridgeConfig {
        orphan_timeout: Duration::from_secs(10),
        allow_dev_origin: true,
    })
    .await
    .expect("start dev ws bridge");
    let dev_backend = CoalescingMockBackend::new();
    dev_bridge.register_session(
        "s-dev-1".to_string(),
        "session-s-dev-1".to_string(),
        Arc::clone(&dev_backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    let dev_info = dev_bridge
        .issue_session_token("s-dev-1", "session-s-dev-1")
        .expect("dev token");
    let subproto = format!("{WS_TOKEN_SUBPROTOCOL_PREFIX}{}", dev_info.ws_token);
    let (_dev_ws, dev_resp) = tokio_tungstenite::connect_async(build_ws_request(
        &dev_info.ws_url,
        Some("http://localhost:1420"),
        Some(&subproto),
    ))
    .await
    .expect("dev origin + subprotocol token must succeed");
    assert_eq!(dev_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        dev_resp
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some(subproto.as_str())
    );
    dev_bridge.shutdown();
}

#[tokio::test]
async fn ws_bridge_credit_coalescing_reattach_snapshot_and_orphan_teardown_without_upgrade() {
    let bridge = WsBridgeServer::start_with_config(WsBridgeConfig {
        orphan_timeout: Duration::from_millis(260),
        allow_dev_origin: true,
    })
    .await
    .expect("start ws bridge");

    let backend = CoalescingMockBackend::new();
    let teardown_count = Arc::new(AtomicUsize::new(0));
    let teardown_reason: Arc<Mutex<Option<(String, SessionCloseReason)>>> =
        Arc::new(Mutex::new(None));
    let teardown_notify = Arc::new(Notify::new());

    {
        let tc = Arc::clone(&teardown_count);
        let tr = Arc::clone(&teardown_reason);
        let tn = Arc::clone(&teardown_notify);
        bridge.register_session(
            "s-flow-1".to_string(),
            "session-s-flow-1".to_string(),
            Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
            Arc::new(move |sid, reason| {
                tc.fetch_add(1, Ordering::SeqCst);
                *tr.lock().unwrap() = Some((sid, reason));
                tn.notify_waiters();
            }),
        );
    }

    let info1 = bridge
        .issue_session_token("s-flow-1", "session-s-flow-1")
        .expect("issue first token");
    let url1 = format!("{}?token={}", info1.ws_url, info1.ws_token);
    let (mut ws1, resp1) = tokio_tungstenite::connect_async(build_ws_request(
        &url1,
        Some("http://tauri.localhost"),
        None,
    ))
    .await
    .expect("connect ws1");
    assert_eq!(resp1.status(), StatusCode::SWITCHING_PROTOCOLS);

    // --- Part A: Credit cap = 2 & dirty-tile coalescing (NO FIFO queue!) ---
    backend.push_tile_update(1, 0, 0x11);
    let f1_bin = match tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(b) => b,
        other => panic!("expected binary frame 1, got {other:?}"),
    };
    let f1 = parse_slvf(&f1_bin);
    assert_eq!(f1.frame_seq, 1);
    assert_eq!(f1.width, 128);
    assert_eq!(f1.height, 128);
    assert_eq!(f1.generation, 1);

    backend.push_tile_update(2, 1, 0x22);
    let f2_bin = match tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(b) => b,
        other => panic!("expected binary frame 2, got {other:?}"),
    };
    let f2 = parse_slvf(&f2_bin);
    assert_eq!(f2.frame_seq, 2);
    assert_eq!(f2.tile_count, 1);
    assert_eq!(f2.tiles[0].x, 64);
    assert_eq!(f2.tiles[0].y, 0);
    assert_eq!(f2.tiles[0].first_byte, 0x22);

    // Both credits (2) are now consumed! Push 3 frames while starved:
    // tile 2 -> 0x33, tile 3 -> 0x44, tile 2 overwritten -> 0x55 (seq 5).
    backend.push_tile_update(3, 2, 0x33);
    backend.push_tile_update(4, 3, 0x44);
    backend.push_tile_update(5, 2, 0x55);

    // Must NOT receive a 3rd frame while credits == 0.
    let starved = tokio::time::timeout(Duration::from_millis(80), ws1.next()).await;
    assert!(
        starved.is_err(),
        "bridge must block sending when MAX_WS_INFLIGHT=2 credits are exhausted"
    );

    // Send 9-byte WS_ACK(frame_seq = 1) -> grants 1 credit and drains ONE coalesced SLVF frame!
    let ack1 = encode_ws_client_packet(&WsClientPacket::WsAck { frame_seq: 1 }).unwrap();
    assert_eq!(ack1.len(), 9);
    ws1.send(Message::Binary(ack1.into())).await.unwrap();

    let f_coalesced_bin = match tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(b) => b,
        other => panic!("expected coalesced SLVF frame, got {other:?}"),
    };
    let f_coalesced = parse_slvf(&f_coalesced_bin);
    assert_eq!(
        f_coalesced.frame_seq, 5,
        "coalesced frame must reflect latest frame_seq=5, not queued seq 3"
    );
    assert_eq!(
        f_coalesced.tile_count, 2,
        "coalesced frame must include both tiles touched during starvation"
    );
    let tile2 = f_coalesced
        .tiles
        .iter()
        .find(|t| t.x == 0 && t.y == 64)
        .expect("tile (0,64) missing");
    let tile3 = f_coalesced
        .tiles
        .iter()
        .find(|t| t.x == 64 && t.y == 64)
        .expect("tile (64,64) missing");
    assert_eq!(
        tile2.first_byte, 0x55,
        "tile (0,64) must carry latest overwritten pixel 0x55 (coalesced, not FIFO 0x33)"
    );
    assert_eq!(tile3.first_byte, 0x44);

    // Ack frames 2 and 5 -> dirty mask is clean, so no extra stale queued frames should arrive!
    for seq in [2u64, 5u64] {
        let ack = encode_ws_client_packet(&WsClientPacket::WsAck { frame_seq: seq }).unwrap();
        ws1.send(Message::Binary(ack.into())).await.unwrap();
    }
    let no_extra = tokio::time::timeout(Duration::from_millis(60), ws1.next()).await;
    assert!(
        no_extra.is_err(),
        "dirty mask should be clean after single coalesced drain; no FIFO queue"
    );

    // --- Part B: Binary client input opcodes 0x02..0x07 ---
    let input_packets = vec![
        WsClientPacket::PointerMove {
            display_id: 1,
            nx: 0.25,
            ny: 0.75,
            input_seq: 10,
        },
        WsClientPacket::MouseButton {
            display_id: 1,
            nx: 0.25,
            ny: 0.75,
            input_seq: 11,
            button: MouseButton::Left,
            pressed: true,
        },
        WsClientPacket::MouseScroll {
            display_id: 1,
            nx: 0.25,
            ny: 0.75,
            input_seq: 12,
            dx: 0.0,
            dy: -3.5,
        },
        WsClientPacket::KeyEvent {
            code: PhysicalKeyCode(0x001E),
            pressed: true,
        },
        WsClientPacket::TextInput {
            text: "你好ScreenLink".to_string(),
        },
        WsClientPacket::ReleaseAllKeys,
    ];
    for pkt in &input_packets {
        let encoded = encode_ws_client_packet(pkt).unwrap();
        ws1.send(Message::Binary(encoded.into())).await.unwrap();
    }

    // Wait until all 6 input packets arrive at backend
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let received = backend.received_packets();
            let inputs_only: Vec<WsClientPacket> = received
                .into_iter()
                .filter(|p| !matches!(p, WsClientPacket::WsAck { .. }))
                .collect();
            if inputs_only.len() >= input_packets.len() {
                assert_eq!(inputs_only, input_packets);
                break;
            }
            backend.packet_notify.notified().await;
        }
    })
    .await
    .expect("all binary input opcodes 0x02..0x07 must be decoded and forwarded");
    assert!(
        backend.present_sample_count() >= 3,
        "WS_ACK should record present_ms telemetry samples"
    );

    // --- Part C: Reattachment kicks old WS, resets credits=2, pushes SLVF_FLAG_FULL_SNAPSHOT ---
    // Exhaust credits on ws1 to 0 before reattaching so credit reset is proven.
    backend.push_tile_update(6, 0, 0x66);
    let _ = tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap();
    backend.push_tile_update(7, 1, 0x77);
    let _ = tokio::time::timeout(Duration::from_secs(2), ws1.next())
        .await
        .unwrap();

    let info2 = bridge
        .issue_session_token("s-flow-1", "session-s-flow-1")
        .expect("re-issue token for owner");
    assert_ne!(info2.ws_token, info1.ws_token);

    // Old WS1 must be closed cleanly by the server.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match ws1.next().await {
                None | Some(Ok(Message::Close(_))) | Some(Err(_)) => break,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .expect("old WS1 must close when owner re-issues token");

    // Attach WS2 -> must immediately receive a full snapshot (`SLVF_FLAG_FULL_SNAPSHOT`) with all 4 tiles!
    let url2 = format!("{}?token={}", info2.ws_url, info2.ws_token);
    let (mut ws2, resp2) = tokio_tungstenite::connect_async(build_ws_request(
        &url2,
        Some("https://tauri.localhost"),
        None,
    ))
    .await
    .expect("connect ws2");
    assert_eq!(resp2.status(), StatusCode::SWITCHING_PROTOCOLS);

    let snap_bin = match tokio::time::timeout(Duration::from_secs(2), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(b) => b,
        other => panic!("expected full snapshot SLVF frame on reattach, got {other:?}"),
    };
    let snap = parse_slvf(&snap_bin);
    assert_ne!(
        snap.flags & SLVF_FLAG_FULL_SNAPSHOT,
        0,
        "reattach frame must set SLVF_FLAG_FULL_SNAPSHOT"
    );
    assert_eq!(snap.tile_count, 4, "full snapshot must contain all 4 tiles");

    // Credits were reset to 2: snapshot used 1 credit, so 1 credit remains for one more frame without ack!
    backend.push_tile_update(8, 3, 0x88);
    let f8_bin = match tokio::time::timeout(Duration::from_secs(2), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    {
        Message::Binary(b) => b,
        other => panic!("expected frame 8 using 2nd reset credit, got {other:?}"),
    };
    let f8 = parse_slvf(&f8_bin);
    assert_eq!(f8.frame_seq, 8);
    assert_eq!(f8.tile_count, 1);
    assert_eq!(f8.tiles[0].first_byte, 0x88);
    assert_eq!(teardown_count.load(Ordering::SeqCst), 0);

    // --- Part D: Orphan teardown fires even when owner keeps issuing tokens WITHOUT upgrading ---
    ws2.close(None).await.unwrap();
    drop(ws2);

    // Wait 90ms and re-issue token WITHOUT upgrading (must NOT extend/reset orphan timer!)
    tokio::time::sleep(Duration::from_millis(90)).await;
    let _ = bridge.issue_session_token("s-flow-1", "session-s-flow-1");

    // Wait another 90ms and re-issue token again WITHOUT upgrading
    tokio::time::sleep(Duration::from_millis(90)).await;
    let _ = bridge.issue_session_token("s-flow-1", "session-s-flow-1");

    // Orphan timer (260ms from ws2 disconnect) MUST fire shortly (~80ms remaining)
    tokio::time::timeout(Duration::from_millis(500), async {
        while teardown_count.load(Ordering::SeqCst) == 0 {
            teardown_notify.notified().await;
        }
    })
    .await
    .expect("orphan teardown callback must fire despite repeated token issuance without WS upgrade");

    assert_eq!(teardown_count.load(Ordering::SeqCst), 1);
    let recorded = teardown_reason.lock().unwrap().clone();
    assert_eq!(
        recorded,
        Some(("s-flow-1".to_string(), SessionCloseReason::OrphanBridgeTimeout))
    );

    // Session is now deregistered
    assert!(matches!(
        bridge.issue_session_token("s-flow-1", "session-s-flow-1"),
        Err(BridgeError::SessionNotFound(_))
    ));

    bridge.shutdown();
}

fn build_test_app_state(
    config_dir: std::path::PathBuf,
    controller: Arc<ControllerRuntime>,
    ws_bridge: Arc<WsBridgeServer>,
) -> AppState {
    let (host_client, _host_ipc_rx) = HostIpcClient::start(config_dir.clone());
    let service_manager = ServiceManager::new(config_dir.clone(), None);
    AppState::new(
        config_dir,
        controller,
        Arc::new(host_client),
        Arc::new(service_manager),
        ws_bridge,
    )
}

#[tokio::test]
async fn core_runtime_ws_bridge_and_app_state_smoke() {
    let suffix = hex::encode(rand::random::<[u8; 6]>());
    let config_dir = std::env::temp_dir().join(format!("screenlink-task8-smoke-{suffix}"));
    let _ = std::fs::create_dir_all(&config_dir);

    let prefs = AppPreferences::for_test(&config_dir);
    let (controller, _event_rx) = ControllerRuntime::start(config_dir.clone(), prefs)
        .await
        .expect("ControllerRuntime::start should succeed with production hooks");
    let ws_bridge = WsBridgeServer::start()
        .await
        .expect("WsBridgeServer::start should bind 127.0.0.1:0");

    let local = controller.local_device_info();
    assert_eq!(local.device_id.as_str().len(), 64);
    assert!(ws_bridge.local_addr().ip().is_loopback());
    assert_ne!(ws_bridge.port(), 0);

    let state = build_test_app_state(
        config_dir.clone(),
        Arc::new(controller),
        Arc::new(ws_bridge),
    );
    state.apply_core_event(&CoreEvent::ControllerSessionActivated {
        session_id: "s-snap-1".to_string(),
        host_info: HostInfo {
            device_id: local.device_id.clone(),
            display_name: "Demo Host".to_string(),
            os_kind: OsKind::Windows,
        },
        capabilities: HostCapabilities {
            supported_shortcuts: Vec::new(),
            supports_cursor_shape: true,
            supports_unicode_text: true,
            supported_hw_codecs: Vec::new(),
        },
        displays: Vec::new(),
        trusted: true,
    });
    state.apply_core_event(&CoreEvent::CaptureStatusChanged {
        session_id: "s-snap-1".to_string(),
        status: CaptureStatus::SecureDesktopPaused,
    });

    let snap = state
        .snapshot_for_window("s-snap-1", "main")
        .expect("snapshot available for cached session events");
    assert_eq!(snap.state, ControllerSessionState::Active);
    assert_eq!(snap.capture_status, CaptureStatus::SecureDesktopPaused);
    assert!(snap.trusted);
    assert_eq!(
        snap.host_info.as_ref().map(|h| h.display_name.as_str()),
        Some("Demo Host")
    );

    state.shutdown().await;
    let _ = std::fs::remove_dir_all(&config_dir);
}

#[tokio::test]
async fn regression_closed_detach_no_orphan_no_zombie_resurrection_dup_origin_and_port_fallback() {
    // 1. Duplicate Origin headers -> HTTP 403 Forbidden (even if both/first are allowed)
    let bridge = Arc::new(
        WsBridgeServer::start_with_config(WsBridgeConfig {
            orphan_timeout: Duration::from_millis(160),
            allow_dev_origin: false,
        })
        .await
        .expect("start bridge"),
    );

    let backend_closed = CoalescingMockBackend::new();
    let teardown_count = Arc::new(AtomicUsize::new(0));
    let tc = Arc::clone(&teardown_count);
    bridge.register_session(
        "s-closed-1".to_string(),
        "session-s-closed-1".to_string(),
        Arc::clone(&backend_closed) as Arc<dyn BridgeSessionBackend>,
        Arc::new(move |_sid, _reason| {
            tc.fetch_add(1, Ordering::SeqCst);
        }),
    );

    let info = bridge
        .issue_session_token("s-closed-1", "session-s-closed-1")
        .expect("issue token");
    let valid_url = format!("{}?token={}", info.ws_url, info.ws_token);

    // Duplicate Origin headers (valid + evil, and valid + valid) MUST return 403
    for second_origin in ["https://evil.example", "tauri://localhost"] {
        let mut req = valid_url.as_str().into_client_request().unwrap();
        req.headers_mut()
            .append("Origin", HeaderValue::from_static("tauri://localhost"));
        req.headers_mut()
            .append("Origin", HeaderValue::from_static(second_origin));
        match tokio_tungstenite::connect_async(req).await {
            Err(WsError::Http(resp)) => {
                assert_eq!(
                    resp.status(),
                    StatusCode::FORBIDDEN,
                    "duplicate Origin headers must be rejected with HTTP 403"
                );
            }
            other => panic!("expected HTTP 403 for duplicate Origin headers, got {other:?}"),
        }
    }

    // Valid single Origin upgrade still succeeds (duplicate Origin rejected before token consumption)
    let (mut ws, resp) = tokio_tungstenite::connect_async(build_ws_request(
        &valid_url,
        Some("tauri://localhost"),
        None,
    ))
    .await
    .expect("valid single-origin upgrade should succeed");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // 2. Closed backend detaching from WS prunes entry and does NOT arm orphan teardown callback
    backend_closed.closed.store(true, Ordering::SeqCst);
    ws.close(None).await.unwrap();
    drop(ws);

    // Wait well past orphan_timeout (160ms): teardown callback must NOT fire, and entry is pruned
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        teardown_count.load(Ordering::SeqCst),
        0,
        "closed backend detach must not trigger OrphanBridgeTimeout teardown"
    );
    assert!(matches!(
        bridge.issue_session_token("s-closed-1", "session-s-closed-1"),
        Err(BridgeError::SessionNotFound(_))
    ));

    // 3. AppState::apply_core_event unregisters closed/rejected sessions, preserves Rejected state,
    //    never resurrects removed sessions, and caches HostPortFallback on get_local_info.
    let suffix = hex::encode(rand::random::<[u8; 6]>());
    let config_dir = std::env::temp_dir().join(format!("screenlink-task8-reg-{suffix}"));
    let _ = std::fs::create_dir_all(&config_dir);
    let prefs = AppPreferences::for_test(&config_dir);
    let (controller, _event_rx) = ControllerRuntime::start(config_dir.clone(), prefs.clone())
        .await
        .expect("start ControllerRuntime");
    let local_device = controller.local_device_info();
    let local_id = local_device.device_id.clone();

    let state = build_test_app_state(
        config_dir.clone(),
        Arc::new(controller),
        Arc::clone(&bridge),
    );

    // Cache startup HostPortFallback notice via hostd IPC notification -> exposed via AppState::local_info()
    let _ = state.apply_host_notification(&HostClientNotification::Connected {
        daemon_pid: std::process::id(),
        binary_version: "0.1.0".to_string(),
        snapshot: Box::new(HostDaemonSnapshot {
            daemon_instance_id: 1,
            preferences_revision: 1,
            local_info: local_device,
            permissions: PermissionReport {
                screen_recording_granted: true,
                accessibility_granted: true,
                wayland_host_blocked: false,
                guidance: None,
            },
            preferences: prefs,
            port_fallback: None,
            last_elevation_notice: None,
            active_incoming: None,
            pending_approvals: Vec::new(),
            trusted_peers: Vec::new(),
        }),
    });
    let _ = state.apply_host_notification(&HostClientNotification::Event(HostIpcEvent::Core(
        Box::new(CoreEvent::HostPortFallback {
            requested: 27890,
            actual: 54321,
        }),
    )));
    let local_dto = state.local_info();
    assert_eq!(
        local_dto.port_fallback,
        Some(PortFallbackNotice {
            requested: 27890,
            actual: 54321,
        })
    );

    // Register s-remote-close in bridge + activate in AppState
    let backend_active = CoalescingMockBackend::new();
    bridge.register_session(
        "s-remote-close".to_string(),
        "session-s-remote-close".to_string(),
        Arc::clone(&backend_active) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    state.apply_core_event(&CoreEvent::ControllerSessionActivated {
        session_id: "s-remote-close".to_string(),
        host_info: HostInfo {
            device_id: local_id.clone(),
            display_name: "Remote Host".to_string(),
            os_kind: OsKind::Windows,
        },
        capabilities: HostCapabilities {
            supported_shortcuts: Vec::new(),
            supports_cursor_shape: true,
            supports_unicode_text: true,
            supported_hw_codecs: Vec::new(),
        },
        displays: Vec::new(),
        trusted: true,
    });

    // Remote ControllerSessionClosed unregisters s-remote-close from WsBridgeServer cleanly
    state.apply_core_event(&CoreEvent::ControllerSessionClosed {
        session_id: "s-remote-close".to_string(),
        reason: SessionCloseReason::TrustRevoked,
    });
    assert!(
        matches!(
            bridge.issue_session_token("s-remote-close", "session-s-remote-close"),
            Err(BridgeError::SessionNotFound(_))
        ),
        "ControllerSessionClosed must unregister session from WsBridgeServer"
    );
    let closed_snap = state
        .snapshot_for_window("s-remote-close", "main")
        .expect("closed snapshot remains readable until window closes");
    assert_eq!(
        closed_snap.state,
        ControllerSessionState::Closed(SessionCloseReason::TrustRevoked)
    );

    // Remove session tracking, then deliver late events -> MUST NOT resurrect zombie entry
    state.remove_session_tracking("s-remote-close");
    state.apply_core_event(&CoreEvent::TelemetryUpdated {
        session_id: "s-remote-close".to_string(),
        telemetry: SessionTelemetry::default(),
    });
    state.apply_core_event(&CoreEvent::CaptureStatusChanged {
        session_id: "s-remote-close".to_string(),
        status: CaptureStatus::Active,
    });
    state.apply_core_event(&CoreEvent::ControllerSessionClosed {
        session_id: "s-remote-close".to_string(),
        reason: SessionCloseReason::UserDisconnected,
    });
    assert!(
        state.snapshot_for_window("s-remote-close", "main").is_err(),
        "late events after remove_session_tracking must never resurrect a zombie session entry"
    );

    // ControllerSessionRejected unregisters bridge AND teardown_session preserves Rejected state
    bridge.register_session(
        "s-rejected".to_string(),
        "session-s-rejected".to_string(),
        Arc::clone(&backend_active) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    state.apply_core_event(&CoreEvent::ControllerSessionActivated {
        session_id: "s-rejected".to_string(),
        host_info: HostInfo {
            device_id: local_id,
            display_name: "Host".to_string(),
            os_kind: OsKind::Windows,
        },
        capabilities: HostCapabilities {
            supported_shortcuts: Vec::new(),
            supports_cursor_shape: false,
            supports_unicode_text: false,
            supported_hw_codecs: Vec::new(),
        },
        displays: Vec::new(),
        trusted: false,
    });
    state.apply_core_event(&CoreEvent::ControllerSessionRejected {
        session_id: "s-rejected".to_string(),
        reason: RejectReason::UserRejected,
    });
    assert!(matches!(
        bridge.issue_session_token("s-rejected", "session-s-rejected"),
        Err(BridgeError::SessionNotFound(_))
    ));
    state
        .teardown_session("s-rejected", SessionCloseReason::UserDisconnected, false)
        .await;
    let rej_snap = state
        .snapshot_for_window("s-rejected", "main")
        .expect("rejected snapshot preserved");
    assert_eq!(
        rej_snap.state,
        ControllerSessionState::Rejected(RejectReason::UserRejected),
        "teardown_session must preserve Rejected(RejectReason) state"
    );

    state.shutdown().await;
    let _ = std::fs::remove_dir_all(&config_dir);
}

/// Deterministic bidirectional async stream for testing post-auth WebSocket upgrade failure
/// and mid-handshake lifecycle transitions without loopback kernel buffer races.
struct ScriptedHandshakeStream {
    request: Cursor<Vec<u8>>,
    written: Arc<Mutex<Vec<u8>>>,
    fail_on_write: bool,
    on_first_write: Option<Box<dyn FnOnce() + Send>>,
}

impl ScriptedHandshakeStream {
    fn new(
        port: u16,
        session_id: &str,
        token: &str,
        origin: &str,
        fail_on_write: bool,
        on_first_write: Option<Box<dyn FnOnce() + Send>>,
    ) -> (Self, Arc<Mutex<Vec<u8>>>) {
        let raw_request = format!(
            "GET /ws/{session_id}?token={token} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Origin: {origin}\r\n\
             \r\n"
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                request: Cursor::new(raw_request.into_bytes()),
                written: Arc::clone(&written),
                fail_on_write,
                on_first_write,
            },
            written,
        )
    }
}

impl AsyncRead for ScriptedHandshakeStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let pos = usize::try_from(self.request.position()).unwrap_or(usize::MAX);
        let bytes = self.request.get_ref();
        if pos >= bytes.len() {
            return Poll::Ready(Ok(()));
        }
        let remaining = &bytes[pos..];
        let to_copy = remaining.len().min(buf.remaining());
        buf.put_slice(&remaining[..to_copy]);
        self.request.set_position((pos + to_copy) as u64);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ScriptedHandshakeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.written.lock().unwrap().extend_from_slice(buf);
        if let Some(hook) = self.on_first_write.take() {
            hook();
        }
        if self.fail_on_write {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "simulated HTTP 101 response write failure",
            )));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn failed_ws_upgrade_after_token_validation_consumes_token_without_extending_orphan_deadline()
{
    let orphan_timeout = Duration::from_millis(450);
    let bridge = Arc::new(
        WsBridgeServer::start_with_config(WsBridgeConfig {
            orphan_timeout,
            allow_dev_origin: false,
        })
        .await
        .expect("start ws bridge"),
    );

    // --- Part 1: Failed HTTP 101 write after valid token auth consumes token & keeps original deadline ---
    let backend = CoalescingMockBackend::new();
    let teardown_count = Arc::new(AtomicUsize::new(0));
    let teardown_reason: Arc<Mutex<Option<(String, SessionCloseReason)>>> =
        Arc::new(Mutex::new(None));
    let teardown_notify = Arc::new(Notify::new());

    let registered_at = Instant::now();
    {
        let tc = Arc::clone(&teardown_count);
        let tr = Arc::clone(&teardown_reason);
        let tn = Arc::clone(&teardown_notify);
        bridge.register_session(
            "s-f003-fail-101".to_string(),
            "session-s-f003-fail-101".to_string(),
            Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
            Arc::new(move |sid, reason| {
                tc.fetch_add(1, Ordering::SeqCst);
                *tr.lock().unwrap() = Some((sid, reason));
                tn.notify_waiters();
            }),
        );
    }

    // Attempt 1 at ~150ms into the 450ms orphan window: token validates, writing HTTP 101 fails.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let info1 = bridge
        .issue_session_token("s-f003-fail-101", "session-s-f003-fail-101")
        .expect("issue token 1");
    let (stream1, written1) = ScriptedHandshakeStream::new(
        bridge.port(),
        "s-f003-fail-101",
        &info1.ws_token,
        "tauri://localhost",
        true,
        None,
    );
    bridge.handle_stream(stream1).await;
    assert!(
        written1.lock().unwrap().starts_with(b"HTTP/1.1 101 "),
        "handshake must pass token validation and attempt writing HTTP 101 before failing"
    );
    // Token 1 was consumed atomically and cannot be reused.
    let url1 = format!("{}?token={}", info1.ws_url, info1.ws_token);
    connect_expect_http_status(
        &url1,
        Some("tauri://localhost"),
        None,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_eq!(teardown_count.load(Ordering::SeqCst), 0);

    // Attempt 2 at ~300ms into the 450ms orphan window: second failed upgrade after token auth.
    // If failed upgrade reset the 450ms orphan timer, teardown would be postponed past ~750ms!
    tokio::time::sleep(Duration::from_millis(150)).await;
    let info2 = bridge
        .issue_session_token("s-f003-fail-101", "session-s-f003-fail-101")
        .expect("issue token 2");
    let (stream2, written2) = ScriptedHandshakeStream::new(
        bridge.port(),
        "s-f003-fail-101",
        &info2.ws_token,
        "tauri://localhost",
        true,
        None,
    );
    bridge.handle_stream(stream2).await;
    assert!(
        written2.lock().unwrap().starts_with(b"HTTP/1.1 101 "),
        "second handshake must pass token validation and attempt writing HTTP 101"
    );
    let url2 = format!("{}?token={}", info2.ws_url, info2.ws_token);
    connect_expect_http_status(
        &url2,
        Some("tauri://localhost"),
        None,
        StatusCode::UNAUTHORIZED,
    )
    .await;

    // Original 450ms deadline has ~140ms remaining; waiting 300ms covers scheduler jitter
    // while strictly ruling out a reset 450ms deadline (~750ms from registration).
    tokio::time::timeout(Duration::from_millis(300), async {
        while teardown_count.load(Ordering::SeqCst) == 0 {
            teardown_notify.notified().await;
        }
    })
    .await
    .expect("original orphan deadline must fire without being extended by failed WS upgrades");

    let elapsed = registered_at.elapsed();
    assert!(
        elapsed >= Duration::from_millis(400) && elapsed < Duration::from_millis(700),
        "expected orphan teardown near original 450ms deadline, elapsed={elapsed:?}"
    );
    assert_eq!(teardown_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        teardown_reason.lock().unwrap().clone(),
        Some((
            "s-f003-fail-101".to_string(),
            SessionCloseReason::OrphanBridgeTimeout
        ))
    );
    assert!(matches!(
        bridge.issue_session_token("s-f003-fail-101", "session-s-f003-fail-101"),
        Err(BridgeError::SessionNotFound(_))
    ));

    // --- Part 2: Mid-handshake session close/unregister/supersession closes cleanly ---
    // 2a. Backend closed between token validation and post-upgrade attachment -> bounded Close, no orphan teardown
    let closed_backend = CoalescingMockBackend::new();
    let closed_teardown_count = Arc::new(AtomicUsize::new(0));
    {
        let tc = Arc::clone(&closed_teardown_count);
        bridge.register_session(
            "s-f003-mid-close".to_string(),
            "session-s-f003-mid-close".to_string(),
            Arc::clone(&closed_backend) as Arc<dyn BridgeSessionBackend>,
            Arc::new(move |_sid, _reason| {
                tc.fetch_add(1, Ordering::SeqCst);
            }),
        );
    }
    let close_info = bridge
        .issue_session_token("s-f003-mid-close", "session-s-f003-mid-close")
        .expect("issue mid-close token");
    let backend_for_hook = Arc::clone(&closed_backend);
    let (close_stream, close_written) = ScriptedHandshakeStream::new(
        bridge.port(),
        "s-f003-mid-close",
        &close_info.ws_token,
        "tauri://localhost",
        false,
        Some(Box::new(move || {
            backend_for_hook.closed.store(true, Ordering::SeqCst);
        })),
    );
    bridge.handle_stream(close_stream).await;
    {
        let bytes = close_written.lock().unwrap();
        assert!(bytes.starts_with(b"HTTP/1.1 101 "));
        assert!(
            bytes.ends_with(&[0x88, 0x00]),
            "closed backend post-upgrade attach must send a clean WS Close frame"
        );
    }
    tokio::time::sleep(Duration::from_millis(520)).await;
    assert_eq!(
        closed_teardown_count.load(Ordering::SeqCst),
        0,
        "closed backend must not fire OrphanBridgeTimeout"
    );

    // 2b. Session unregistered mid-handshake -> bounded Close frame and clean exit
    let unreg_backend = CoalescingMockBackend::new();
    bridge.register_session(
        "s-f003-mid-unreg".to_string(),
        "session-s-f003-mid-unreg".to_string(),
        Arc::clone(&unreg_backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    let unreg_info = bridge
        .issue_session_token("s-f003-mid-unreg", "session-s-f003-mid-unreg")
        .expect("issue mid-unreg token");
    let bridge_for_unreg = Arc::clone(&bridge);
    let (unreg_stream, unreg_written) = ScriptedHandshakeStream::new(
        bridge.port(),
        "s-f003-mid-unreg",
        &unreg_info.ws_token,
        "tauri://localhost",
        false,
        Some(Box::new(move || {
            bridge_for_unreg.unregister_session("s-f003-mid-unreg");
        })),
    );
    bridge.handle_stream(unreg_stream).await;
    {
        let bytes = unreg_written.lock().unwrap();
        assert!(bytes.starts_with(b"HTTP/1.1 101 "));
        assert!(
            bytes.ends_with(&[0x88, 0x00]),
            "unregistered session post-upgrade attach must send a clean WS Close frame"
        );
    }

    // 2c. Token superseded mid-handshake by owner re-issuing token -> stale handshake gets Close,
    //     newer token upgrades and receives frames normally.
    let supersede_backend = CoalescingMockBackend::new();
    bridge.register_session(
        "s-f003-mid-supersede".to_string(),
        "session-s-f003-mid-supersede".to_string(),
        Arc::clone(&supersede_backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    let stale_info = bridge
        .issue_session_token("s-f003-mid-supersede", "session-s-f003-mid-supersede")
        .expect("issue stale token");
    let fresh_info_slot = Arc::new(Mutex::new(None));
    let fresh_info_for_hook = Arc::clone(&fresh_info_slot);
    let bridge_for_supersede = Arc::clone(&bridge);
    let (stale_stream, stale_written) = ScriptedHandshakeStream::new(
        bridge.port(),
        "s-f003-mid-supersede",
        &stale_info.ws_token,
        "tauri://localhost",
        false,
        Some(Box::new(move || {
            let fresh = bridge_for_supersede
                .issue_session_token("s-f003-mid-supersede", "session-s-f003-mid-supersede")
                .expect("issue superseding token");
            *fresh_info_for_hook.lock().unwrap() = Some(fresh);
        })),
    );
    bridge.handle_stream(stale_stream).await;
    {
        let bytes = stale_written.lock().unwrap();
        assert!(bytes.starts_with(b"HTTP/1.1 101 "));
        assert!(
            bytes.ends_with(&[0x88, 0x00]),
            "superseded handshake must receive a clean WS Close frame"
        );
    }

    let fresh_info = fresh_info_slot
        .lock()
        .unwrap()
        .take()
        .expect("superseding token must have been issued");
    let fresh_url = format!("{}?token={}", fresh_info.ws_url, fresh_info.ws_token);
    let (mut fresh_ws, fresh_resp) = tokio_tungstenite::connect_async(build_ws_request(
        &fresh_url,
        Some("tauri://localhost"),
        None,
    ))
    .await
    .expect("superseding token must upgrade cleanly");
    assert_eq!(fresh_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    supersede_backend.push_tile_update(1, 0, 0xCD);
    let msg = tokio::time::timeout(Duration::from_secs(2), fresh_ws.next())
        .await
        .expect("timed out waiting for SLVF on superseding WS")
        .expect("ws stream ended")
        .expect("ws frame error");
    let Message::Binary(bin) = msg else {
        panic!("expected binary SLVF message, got {msg:?}");
    };
    let slvf = parse_slvf(&bin);
    assert_eq!(slvf.frame_seq, 1);
    assert_eq!(slvf.tiles[0].first_byte, 0xCD);

    bridge.shutdown();
}

struct HwMockBackend {
    notify: Arc<Notify>,
    slhv_queue: Mutex<VecDeque<(u32, u64, Vec<u8>)>>,
    hw_acks: Mutex<Vec<(u32, u64)>>,
    hw_ack_notify: Arc<Notify>,
    reattach_count: AtomicUsize,
    present_stats: Mutex<Vec<(f32, u32, f32, f32)>>,
    present_stats_notify: Arc<Notify>,
    closed: AtomicBool,
}

impl HwMockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: Arc::new(Notify::new()),
            slhv_queue: Mutex::new(VecDeque::new()),
            hw_acks: Mutex::new(Vec::new()),
            hw_ack_notify: Arc::new(Notify::new()),
            reattach_count: AtomicUsize::new(0),
            present_stats: Mutex::new(Vec::new()),
            present_stats_notify: Arc::new(Notify::new()),
            closed: AtomicBool::new(false),
        })
    }

    fn push_slhv(&self, generation: u32, frame_seq: u64, is_keyframe: bool, gen_changed: bool) {
        let mut flags = 0u16;
        if is_keyframe {
            flags |= SLHV_FLAG_KEYFRAME;
        }
        if gen_changed {
            flags |= SLHV_FLAG_GENERATION_CHANGED;
        }
        let cfg = if is_keyframe {
            &[0x01u8, 0x64, 0x00, 0x33, 0xFF, 0xE1][..]
        } else {
            &[][..]
        };
        let payload = [0x00u8, 0x00, 0x00, 0x04, 0x65, 0x88, 0x88, 0x88];
        let pkt = encode_slhv_packet(
            frame_seq,
            frame_seq * 6_060,
            7,
            2560,
            1440,
            generation,
            flags,
            cfg,
            &payload,
        )
        .expect("encode synthetic SLHV");
        self.slhv_queue
            .lock()
            .unwrap()
            .push_back((generation, frame_seq, pkt));
        self.notify.notify_waiters();
    }

    fn clear_slhv_queue(&self) {
        self.slhv_queue.lock().unwrap().clear();
    }

    fn hw_acks(&self) -> Vec<(u32, u64)> {
        self.hw_acks.lock().unwrap().clone()
    }

    fn present_stats(&self) -> Vec<(f32, u32, f32, f32)> {
        self.present_stats.lock().unwrap().clone()
    }
}

impl BridgeSessionBackend for HwMockBackend {
    fn framebuffer_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    fn take_slvf_packet(&self) -> Option<Vec<u8>> {
        None
    }

    fn mark_framebuffer_all_dirty(&self) {}

    fn record_ws_present_ms(&self, _present_ms: f32) {}

    fn handle_ws_client_packet(
        &self,
        _packet: WsClientPacket,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn peek_slhv_generation(&self) -> Option<u32> {
        self.slhv_queue
            .lock()
            .unwrap()
            .front()
            .map(|(gen, _, _)| *gen)
    }

    fn take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)> {
        self.slhv_queue.lock().unwrap().pop_front()
    }

    fn on_hw_frame_acked(
        &self,
        generation: u32,
        frame_seq: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.hw_acks.lock().unwrap().push((generation, frame_seq));
        self.hw_ack_notify.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn on_hw_bridge_reattach(&self) {
        self.reattach_count.fetch_add(1, Ordering::SeqCst);
    }

    fn record_present_stats(
        &self,
        submitted_draw_fps: f32,
        dropped_frames: u32,
        decode_ms: f32,
        present_ms: f32,
    ) {
        self.present_stats.lock().unwrap().push((
            submitted_draw_fps,
            dropped_frames,
            decode_ms,
            present_ms,
        ));
        self.present_stats_notify.notify_waiters();
    }
}

#[tokio::test]
async fn ws_bridge_slhv_streaming_generation_scoped_hw_ack_credits_and_present_stats() {
    let bridge = WsBridgeServer::start_with_config(WsBridgeConfig {
        orphan_timeout: Duration::from_secs(10),
        allow_dev_origin: true,
    })
    .await
    .expect("start ws bridge");

    let backend = HwMockBackend::new();
    bridge.register_session(
        "s-hw-1".to_string(),
        "session-s-hw-1".to_string(),
        Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );

    let info = bridge
        .issue_session_token("s-hw-1", "session-s-hw-1")
        .expect("issue owner token");
    let url = format!("{}?token={}", info.ws_url, info.ws_token);
    let (mut ws, resp) = tokio_tungstenite::connect_async(build_ws_request(
        &url,
        Some("tauri://localhost"),
        None,
    ))
    .await
    .expect("connect ws");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // Initial connect triggers on_hw_bridge_reattach()
    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.reattach_count.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial WS attach must invoke on_hw_bridge_reattach");

    // Push MAX_HW_WS_INFLIGHT + 2 SLHV packets for generation 2 -> bridge MUST send exactly MAX_HW_WS_INFLIGHT!
    let total_gen2 = MAX_HW_WS_INFLIGHT as u64 + 2;
    let next_gated_seq = MAX_HW_WS_INFLIGHT as u64 + 1;
    for seq in 1..=total_gen2 {
        backend.push_slhv(2, seq, seq == 1, seq == 1);
    }

    for expected_seq in 1..=(MAX_HW_WS_INFLIGHT as u64) {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("SLHV frame timeout")
            .expect("ws stream open")
            .expect("ws binary frame");
        let Message::Binary(bin) = msg else {
            panic!("expected binary SLHV frame");
        };
        let (hdr, _cfg, _payload) = decode_slhv_packet(&bin).expect("valid SLHV packet");
        assert_eq!(hdr.generation, 2);
        assert_eq!(hdr.frame_seq, expected_seq);
        assert_eq!(hdr.display_id, 7);
        assert_eq!((hdr.width, hdr.height), (2560, 1440));
        if expected_seq == 1 {
            assert_ne!(hdr.flags & SLHV_FLAG_KEYFRAME, 0);
            assert_ne!(hdr.flags & SLHV_FLAG_GENERATION_CHANGED, 0);
        }
    }

    // Next frame MUST remain gated while MAX_HW_WS_INFLIGHT are in flight!
    assert!(
        tokio::time::timeout(Duration::from_millis(80), ws.next())
            .await
            .is_err(),
        "bridge must enforce MAX_HW_WS_INFLIGHT per generation"
    );

    // Send stale-generation HwAck(gen=1, seq=1) & unknown seq HwAck(gen=2, seq=99) -> MUST NOT release credit!
    for bogus in [
        WsClientPacket::HwAck {
            generation: 1,
            frame_seq: 1,
        },
        WsClientPacket::HwAck {
            generation: 2,
            frame_seq: 99,
        },
    ] {
        let bytes = encode_ws_client_packet(&bogus).unwrap();
        assert_eq!(bytes.len(), 13);
        ws.send(Message::Binary(bytes.into())).await.unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(80), ws.next())
            .await
            .is_err(),
        "stale or unissued HwAck must not release bridge credit"
    );
    assert!(backend.hw_acks().is_empty());

    // Send valid HwAck(gen=2, seq=1) -> releases EXACTLY 1 credit and forwards next_gated_seq!
    let ack_2_1 = encode_ws_client_packet(&WsClientPacket::HwAck {
        generation: 2,
        frame_seq: 1,
    })
    .unwrap();
    ws.send(Message::Binary(ack_2_1.clone().into()))
        .await
        .unwrap();

    let msg_next = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Binary(bin_next) = msg_next else {
        panic!("expected SLHV next_gated_seq");
    };
    let (hdr_next, _, _) = decode_slhv_packet(&bin_next).unwrap();
    assert_eq!((hdr_next.generation, hdr_next.frame_seq), (2, next_gated_seq));
    assert_eq!(backend.hw_acks(), vec![(2, 1)]);

    // Send DUPLICATE HwAck(gen=2, seq=1) twice -> MUST NOT double-release credit (seq 6 stays blocked)!
    ws.send(Message::Binary(ack_2_1.clone().into()))
        .await
        .unwrap();
    ws.send(Message::Binary(ack_2_1.into())).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(80), ws.next())
            .await
            .is_err(),
        "duplicate HwAck must never double-release credit"
    );
    assert_eq!(backend.hw_acks(), vec![(2, 1)]);

    // Generation rollover while gen 2 is at 4/4 full credits: gen 3 IDR MUST send immediately!
    backend.clear_slhv_queue();
    backend.push_slhv(3, 1, true, true);
    let msg_g3 = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("gen 3 rollover IDR must bypass saturated gen 2 credits")
        .unwrap()
        .unwrap();
    let Message::Binary(bin_g3) = msg_g3 else {
        panic!("expected SLHV gen 3 IDR");
    };
    let (hdr_g3, _, _) = decode_slhv_packet(&bin_g3).unwrap();
    assert_eq!((hdr_g3.generation, hdr_g3.frame_seq), (3, 1));

    // ACK gen 3 IDR -> promotes committed_gen=3 and retires all gen 2 in-flight entries!
    let ack_3_1 = encode_ws_client_packet(&WsClientPacket::HwAck {
        generation: 3,
        frame_seq: 1,
    })
    .unwrap();
    ws.send(Message::Binary(ack_3_1.into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !backend.hw_acks().contains(&(3, 1)) {
            backend.hw_ack_notify.notified().await;
        }
    })
    .await
    .expect("gen 3 HwAck must reach backend");

    // Late gen 2 HwAck(2, 2) after gen 3 promotion MUST be retired & ignored!
    let late_ack_2_2 = encode_ws_client_packet(&WsClientPacket::HwAck {
        generation: 2,
        frame_seq: 2,
    })
    .unwrap();
    ws.send(Message::Binary(late_ack_2_2.into())).await.unwrap();

    // Send WS_OPCODE_PRESENT_STATS (0x08) -> updates backend present stats
    let stats_pkt = encode_ws_client_packet(&WsClientPacket::PresentStats {
        submitted_draw_fps: 164.5,
        dropped_frames: 2,
        decode_ms: 1.4,
        present_ms: 0.7,
    })
    .unwrap();
    assert_eq!(stats_pkt.len(), 17);
    ws.send(Message::Binary(stats_pkt.into())).await.unwrap();

    tokio::time::timeout(Duration::from_secs(1), async {
        while backend.present_stats().is_empty() {
            backend.present_stats_notify.notified().await;
        }
    })
    .await
    .expect("PresentStats must update backend");

    let stats = backend.present_stats();
    assert_eq!(stats.len(), 1);
    assert!((stats[0].0 - 164.5).abs() < 0.01);
    assert_eq!(stats[0].1, 2);
    assert!((stats[0].2 - 1.4).abs() < 0.01);
    assert!((stats[0].3 - 0.7).abs() < 0.01);

    // Confirm late gen 2 HwAck was NOT forwarded after gen 3 committed!
    assert_eq!(backend.hw_acks(), vec![(2, 1), (3, 1)]);

    bridge.unregister_session("s-hw-1");
    bridge.shutdown();
}

#[tokio::test]
async fn app_state_video_pipeline_snapshot_and_negotiate_video_codec_owner_authorization() {
    let suffix = hex::encode(rand::random::<[u8; 6]>());
    let config_dir = std::env::temp_dir().join(format!("screenlink-v2-owner-{suffix}"));
    let _ = std::fs::create_dir_all(&config_dir);

    let prefs = AppPreferences::for_test(&config_dir);
    let (controller, _event_rx) = ControllerRuntime::start(config_dir.clone(), prefs)
        .await
        .expect("start ControllerRuntime");
    let local_id = controller.local_device_info().device_id.clone();
    let ws_bridge = Arc::new(WsBridgeServer::start().await.expect("start WsBridgeServer"));
    let state = build_test_app_state(
        config_dir.clone(),
        Arc::new(controller),
        Arc::clone(&ws_bridge),
    );

    let backend = HwMockBackend::new();
    ws_bridge.register_session(
        "s-owner-1".to_string(),
        "session-s-owner-1".to_string(),
        Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );

    state.apply_core_event(&CoreEvent::ControllerSessionActivated {
        session_id: "s-owner-1".to_string(),
        host_info: HostInfo {
            device_id: local_id,
            display_name: "Demo Host".to_string(),
            os_kind: OsKind::Windows,
        },
        capabilities: HostCapabilities {
            supported_shortcuts: Vec::new(),
            supports_cursor_shape: true,
            supports_unicode_text: true,
            supported_hw_codecs: vec![VideoCodecKind::H264],
        },
        displays: Vec::new(),
        trusted: true,
    });
    state.apply_core_event(&CoreEvent::VideoPipelineChanged {
        session_id: "s-owner-1".to_string(),
        generation: 1,
        active: VideoPipelineKind::Tile,
        codec: None,
        applied_fps: 60,
        coded_width: 1920,
        coded_height: 1080,
        display_id: 0,
        reason: None,
    });
    // F-008: Uncommitted HwH264 candidate announcement MUST NOT overwrite cached Tile snapshot!
    state.apply_core_event(&CoreEvent::VideoPipelineChanged {
        session_id: "s-owner-1".to_string(),
        generation: 2,
        active: VideoPipelineKind::HwH264,
        codec: Some(VideoCodecKind::H264),
        applied_fps: 165,
        coded_width: 2560,
        coded_height: 1440,
        display_id: 7,
        reason: None,
    });

    // Verify snapshot stays on committed Tile gen 1 while HwH264 candidate is uncommitted
    let snap = state
        .snapshot_for_window("s-owner-1", "session-s-owner-1")
        .expect("snapshot for owner window");
    assert_eq!(snap.active_pipeline, VideoPipelineKind::Tile);
    assert_eq!(snap.applied_fps, 60);
    assert_eq!(snap.pipeline_generation, 1);
    assert_eq!(snap.active_display_id, 0);

    // Owner window passes verify_session_owner
    assert!(state
        .verify_session_owner("s-owner-1", "session-s-owner-1")
        .is_ok());

    // Non-owner windows ("main", sibling window, unknown session) MUST be rejected (`F-014`)!
    let profiles = vec![AvcProfileSpec {
        profile_idc: 0x64,
        constraint_flags: 0x00,
        max_level_idc: 0x33,
    }];
    let modes = vec![HwVideoModeCap {
        max_width: 2560,
        max_height: 1440,
        max_fps: 165,
    }];

    for unauthorized in ["main", "session-s-sibling"] {
        assert!(
            state.verify_session_owner("s-owner-1", unauthorized).is_err(),
            "unauthorized window '{unauthorized}' must fail verify_session_owner"
        );
        let err = state
            .negotiate_video_codec_for_window(
                "s-owner-1",
                unauthorized,
                Some(VideoCodecKind::H264),
                profiles.clone(),
                modes.clone(),
            )
            .await
            .expect_err("unauthorized window must be rejected on negotiate_video_codec");
        assert!(
            err.contains("not authorized"),
            "expected authorization error for '{unauthorized}', got: {err}"
        );
    }

    assert!(state
        .verify_session_owner("s-nonexistent", "session-s-nonexistent")
        .is_err());

    state.shutdown().await;
    let _ = std::fs::remove_dir_all(&config_dir);
}

/// Authoritative dual-pipeline mock implementing `media_generation_state()` alongside both
/// Tile SLVF and HW SLHV queues to verify `F-003` cross-pipeline credit retirement & suppression.
struct DualPipelineMockBackend {
    notify: Arc<Notify>,
    gen_state: Mutex<(u32, Option<u32>, VideoPipelineKind)>,
    slvf_queue: Mutex<VecDeque<Vec<u8>>>,
    slhv_queue: Mutex<VecDeque<(u32, u64, Vec<u8>)>>,
    hw_acks: Mutex<Vec<(u32, u64)>>,
    hw_ack_notify: Arc<Notify>,
    closed: AtomicBool,
}

impl DualPipelineMockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: Arc::new(Notify::new()),
            gen_state: Mutex::new((1, None, VideoPipelineKind::Tile)),
            slvf_queue: Mutex::new(VecDeque::new()),
            slhv_queue: Mutex::new(VecDeque::new()),
            hw_acks: Mutex::new(Vec::new()),
            hw_ack_notify: Arc::new(Notify::new()),
            closed: AtomicBool::new(false),
        })
    }

    fn set_gen_state(
        &self,
        committed: u32,
        pending: Option<u32>,
        pipeline: VideoPipelineKind,
    ) {
        *self.gen_state.lock().unwrap() = (committed, pending, pipeline);
        self.notify.notify_waiters();
    }

    fn push_slvf(&self, generation: u32, frame_seq: u64, fill: u8) {
        let tile_pixel_bytes = 64 * 64 * 4;
        let mut out = Vec::with_capacity(SLVF_HEADER_BYTES + 8 + tile_pixel_bytes);
        out.extend_from_slice(&SLVF_MAGIC);
        out.extend_from_slice(&frame_seq.to_le_bytes());
        out.extend_from_slice(&128u16.to_le_bytes());
        out.extend_from_slice(&128u16.to_le_bytes());
        out.extend_from_slice(&generation.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&64u16.to_le_bytes());
        out.extend_from_slice(&64u16.to_le_bytes());
        out.resize(out.len() + tile_pixel_bytes, fill);
        self.slvf_queue.lock().unwrap().push_back(out);
        self.notify.notify_waiters();
    }

    fn push_slhv(&self, generation: u32, frame_seq: u64, is_keyframe: bool) {
        let flags = if is_keyframe {
            SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED
        } else {
            0
        };
        let cfg = if is_keyframe {
            &[0x01u8, 0x64, 0x00, 0x33, 0xFF, 0xE1][..]
        } else {
            &[][..]
        };
        let payload = [0x00u8, 0x00, 0x00, 0x04, 0x65, 0x88, 0x88, 0x88];
        let pkt = encode_slhv_packet(
            frame_seq,
            frame_seq * 6_060,
            0,
            1920,
            1080,
            generation,
            flags,
            cfg,
            &payload,
        )
        .unwrap();
        self.slhv_queue
            .lock()
            .unwrap()
            .push_back((generation, frame_seq, pkt));
        self.notify.notify_waiters();
    }
}

impl BridgeSessionBackend for DualPipelineMockBackend {
    fn framebuffer_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    fn take_slvf_packet(&self) -> Option<Vec<u8>> {
        self.slvf_queue.lock().unwrap().pop_front()
    }

    fn mark_framebuffer_all_dirty(&self) {}
    fn record_ws_present_ms(&self, _present_ms: f32) {}

    fn handle_ws_client_packet(
        &self,
        _packet: WsClientPacket,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn peek_slhv_generation(&self) -> Option<u32> {
        self.slhv_queue
            .lock()
            .unwrap()
            .front()
            .map(|(g, _, _)| *g)
    }

    fn take_slhv_packet(&self) -> Option<(u32, u64, Vec<u8>)> {
        self.slhv_queue.lock().unwrap().pop_front()
    }

    fn on_hw_frame_acked(
        &self,
        generation: u32,
        frame_seq: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.hw_acks.lock().unwrap().push((generation, frame_seq));
        // Simulate authoritative ControllerSession promoting candidate gen 2 on first IDR (seq == 1)
        {
            let mut st = self.gen_state.lock().unwrap();
            if st.1 == Some(generation) && frame_seq == 1 {
                *st = (generation, None, VideoPipelineKind::HwH264);
            }
        }
        self.hw_ack_notify.notify_waiters();
        Box::pin(async { Ok(()) })
    }

    fn media_generation_state(&self) -> (u32, Option<u32>, VideoPipelineKind) {
        *self.gen_state.lock().unwrap()
    }
}

#[tokio::test]
async fn ws_bridge_retires_tile_and_hw_credits_on_transitions_and_suppresses_stale_tile() {
    let bridge = WsBridgeServer::start_with_config(WsBridgeConfig {
        orphan_timeout: Duration::from_secs(10),
        allow_dev_origin: true,
    })
    .await
    .expect("start ws bridge");

    let backend = DualPipelineMockBackend::new();
    bridge.register_session(
        "s-dual-1".to_string(),
        "session-s-dual-1".to_string(),
        Arc::clone(&backend) as Arc<dyn BridgeSessionBackend>,
        Arc::new(|_, _| {}),
    );
    let info = bridge
        .issue_session_token("s-dual-1", "session-s-dual-1")
        .unwrap();
    let url = format!("{}?token={}", info.ws_url, info.ws_token);
    let (mut ws, _) = tokio_tungstenite::connect_async(build_ws_request(
        &url,
        Some("tauri://localhost"),
        None,
    ))
    .await
    .unwrap();

    // 1) Exhaust Tile gen 1 credits (2/2 in flight) WITHOUT sending WS_ACK!
    backend.push_slvf(1, 1, 0x11);
    backend.push_slvf(1, 2, 0x22);
    for expected_seq in [1u64, 2u64] {
        let Message::Binary(bin) = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected SLVF");
        };
        let parsed = parse_slvf(&bin);
        assert_eq!((parsed.generation, parsed.frame_seq), (1, expected_seq));
    }
    // 3rd gen 1 Tile frame is gated because 2/2 Tile credits are exhausted
    backend.push_slvf(1, 3, 0x33);
    assert!(
        tokio::time::timeout(Duration::from_millis(60), ws.next())
            .await
            .is_err(),
        "gen 1 Tile frame 3 must be blocked while 2/2 gen 1 credits are exhausted"
    );

    // 2) Transition to HW candidate gen 2 -> send 4 HW frames -> promote on HwAck(2, 1)
    backend.set_gen_state(1, Some(2), VideoPipelineKind::Tile);
    for seq in 1..=4u64 {
        backend.push_slhv(2, seq, seq == 1);
    }
    for expected_seq in 1..=4u64 {
        let Message::Binary(bin) = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected SLHV");
        };
        let (hdr, _, _) = decode_slhv_packet(&bin).unwrap();
        assert_eq!((hdr.generation, hdr.frame_seq), (2, expected_seq));
    }

    // ACK gen 2 IDR -> promotes to (2, None, HwH264) & retires gen 1 Tile credits!
    let ack_2_1 = encode_ws_client_packet(&WsClientPacket::HwAck {
        generation: 2,
        frame_seq: 1,
    })
    .unwrap();
    ws.send(Message::Binary(ack_2_1.into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !backend.hw_acks.lock().unwrap().contains(&(2, 1)) {
            backend.hw_ack_notify.notified().await;
        }
    })
    .await
    .unwrap();

    // 3) Transition HW (gen 2) -> Tile fallback (gen 3):
    //    - Retires ALL gen 2 HW credits AND gen 1 Tile credits!
    //    - Suppresses stale Tile SLVF packet whose generation (1) < committed_gen (3)!
    //    - Immediately delivers 2 fresh gen 3 Tile frames even though gen 1 WS_ACKs never arrived!
    backend.set_gen_state(3, None, VideoPipelineKind::Tile);
    // Late gen 2 HwAck(2, 2) must be retired & dropped (never forwarded to backend)
    let late_ack_2_2 = encode_ws_client_packet(&WsClientPacket::HwAck {
        generation: 2,
        frame_seq: 2,
    })
    .unwrap();
    ws.send(Message::Binary(late_ack_2_2.into())).await.unwrap();

    // Push a stale gen 1 Tile packet followed by fresh gen 3 Tile frames (seq 10 & 11)
    backend.push_slvf(1, 4, 0x44);
    backend.push_slvf(3, 10, 0xAA);
    backend.push_slvf(3, 11, 0xBB);

    for (expected_seq, expected_fill) in [(10u64, 0xAAu8), (11u64, 0xBBu8)] {
        let Message::Binary(bin) = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("gen 3 Tile frames must send immediately with retired gen 1 credits")
            .unwrap()
            .unwrap()
        else {
            panic!("expected SLVF gen 3");
        };
        let parsed = parse_slvf(&bin);
        assert_eq!(
            parsed.generation, 3,
            "stale gen 1 SLVF packets (< committed_gen 3) must be suppressed"
        );
        assert_eq!(parsed.frame_seq, expected_seq);
        assert_eq!(parsed.tiles[0].first_byte, expected_fill);
    }

    assert_eq!(
        *backend.hw_acks.lock().unwrap(),
        vec![(2, 1)],
        "late gen 2 HwAck after HW->Tile gen 3 fallback must be retired and never forwarded"
    );

    bridge.unregister_session("s-dual-1");
    bridge.shutdown();
}

#[tokio::test]
async fn app_state_live_session_snapshot_stays_tile_until_first_idr_ack_then_flips_hwh264() {
    let suffix = hex::encode(rand::random::<[u8; 6]>());
    let host_dir = std::env::temp_dir().join(format!("screenlink-f008-host-{suffix}"));
    let ctrl_dir = std::env::temp_dir().join(format!("screenlink-f008-ctrl-{suffix}"));
    let _ = std::fs::create_dir_all(&host_dir);
    let _ = std::fs::create_dir_all(&ctrl_dir);

    let mut host_prefs = AppPreferences::for_test(&host_dir);
    host_prefs.display_name = "F008-Host".to_string();
    let (host_rt, mut host_ev_rx) = HostDaemonRuntime::start_with_hooks(
        host_dir.clone(),
        host_prefs,
        HostRuntimeHooks {
            os_kind: OsKind::current(),
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            enable_discovery: false,
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            permission_checker: Arc::new(|| PermissionReport {
                screen_recording_granted: true,
                accessibility_granted: true,
                wayland_host_blocked: false,
                guidance: None,
            }),
            host_backend_factory: Arc::new(|| {
                Ok((
                    Box::new(MockCapturer::new(vec![DisplayInfo {
                        id: 0,
                        name: "Primary".to_string(),
                        width_px: 256,
                        height_px: 192,
                        logical_width: 256,
                        logical_height: 192,
                        scale_factor: 1.0,
                        x: 0,
                        y: 0,
                        is_primary: true,
                        refresh_hz: Some(60),
                    }])),
                    Box::new(MockCursorCapturer::new()),
                    Box::new(MockInjector::new()),
                    Box::new(MockClipboard::new()),
                ))
            }),
        },
    )
    .await
    .expect("start host HostDaemonRuntime");
    let host_info = host_rt.local_device_info();
    assert!(host_info.host_active && host_info.quic_port > 0);

    let mut ctrl_prefs = AppPreferences::for_test(&ctrl_dir);
    ctrl_prefs.display_name = "F008-Ctrl".to_string();
    let (ctrl_rt, mut ctrl_ev_rx) = ControllerRuntime::start_with_hooks(
        ctrl_dir.clone(),
        ctrl_prefs,
        ControllerRuntimeHooks {
            os_kind: OsKind::current(),
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            shared_link_rate_limit_bps: None,
            clock: Arc::new(SystemClock::new()),
            controller_clipboard_factory: Arc::new(|| Box::new(MockClipboard::new())),
        },
    )
    .await
    .expect("start ctrl ControllerRuntime");
    let ctrl_rt = Arc::new(ctrl_rt);
    let ws_bridge = Arc::new(WsBridgeServer::start().await.expect("start WsBridgeServer"));
    let state = build_test_app_state(
        ctrl_dir.clone(),
        Arc::clone(&ctrl_rt),
        Arc::clone(&ws_bridge),
    );

    let host_addr = format!("127.0.0.1:{}", host_info.quic_port);
    let session = ctrl_rt
        .connect_manual(host_addr, 4096)
        .await
        .expect("connect to loopback host");
    let sid = session.session_id().to_string();
    let win_label = format!("session-{sid}");
    state.register_session_window(&session, win_label.clone());

    // Approve first-use identity on Controller & allow connection on Host concurrently
    let approve_host = tokio::spawn(async move {
        let req_id = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = host_ev_rx.recv().await {
                if let CoreEvent::HostApprovalRequested(req) = ev {
                    return req.request_id;
                }
            }
            panic!("host event channel closed before approval request");
        })
        .await
        .expect("host approval request timeout");
        host_rt
            .submit_host_approval(req_id, HostApprovalDecision::AllowOnce)
            .await
            .expect("host submit_host_approval");
        host_rt
    });

    session
        .confirm_host_identity(HostConfirmAction::ConfirmFirstUse)
        .await
        .expect("confirm first-use host identity");
    let host_rt = approve_host.await.unwrap();

    // Feed initial CoreEvents into AppState until initial Tile gen 1 is established
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(50), ctrl_ev_rx.recv()).await
        {
            state.apply_core_event(&ev);
        }
        if session.active_pipeline_state().2 >= 1 {
            break;
        }
    }
    let init_snap = state
        .snapshot_for_window(&sid, &win_label)
        .expect("initial snapshot");
    assert_eq!(init_snap.active_pipeline, VideoPipelineKind::Tile);
    assert!(init_snap.pipeline_generation >= 1);

    // Negotiate Constrained Baseline profile & announce candidate HwH264 generation
    let baseline = AvcProfileSpec {
        profile_idc: 0x42,
        constraint_flags: 0xE0,
        max_level_idc: 0x33,
    };
    let modes = vec![HwVideoModeCap {
        max_width: 2560,
        max_height: 1440,
        max_fps: 165,
    }];
    state
        .negotiate_video_codec_for_window(
            &sid,
            &win_label,
            Some(VideoCodecKind::H264),
            vec![baseline],
            modes,
        )
        .await
        .expect("owner window negotiates codec");

    let cand_gen = init_snap.pipeline_generation + 10;
    session.apply_video_pipeline_state_for_test(
        cand_gen,
        VideoPipelineKind::HwH264,
        Some(VideoCodecKind::H264),
        165,
        256,
        192,
        7,
        None,
    );
    // Apply the corresponding CoreEvent::VideoPipelineChanged to AppState too
    state.apply_core_event(&CoreEvent::VideoPipelineChanged {
        session_id: sid.clone(),
        generation: cand_gen,
        active: VideoPipelineKind::HwH264,
        codec: Some(VideoCodecKind::H264),
        applied_fps: 165,
        coded_width: 256,
        coded_height: 192,
        display_id: 7,
        reason: None,
    });

    // F-008: While HwH264 candidate is pending, SessionSnapshot MUST stay Tile!
    let pending_snap = state
        .snapshot_for_window(&sid, &win_label)
        .expect("pending snapshot");
    assert_eq!(
        pending_snap.active_pipeline,
        VideoPipelineKind::Tile,
        "SessionSnapshot must remain Tile while HwH264 candidate is pending"
    );
    assert_eq!(pending_snap.pipeline_generation, init_snap.pipeline_generation);

    // Valid ISO avcC for 256x192 Constrained Baseline (0x42/0xE0/0x33) + AVCC IDR & delta payloads
    let avcc_256x192: Vec<u8> = vec![
        0x01, 0x42, 0xE0, 0x33, 0xFF, 0xE1, 0x00, 0x08, 0x67, 0x42, 0xE0, 0x33, 0xDA, 0x04, 0x06,
        0x64, 0x01, 0x00, 0x06, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0,
    ];
    let idr_avcc = vec![0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x88, 0x88, 0x88];
    let delta_avcc = vec![0x00, 0x00, 0x00, 0x05, 0x41, 0x9A, 0x9A, 0x9A, 0x9A];

    session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 1,
            display_id: 7,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 16_666,
            is_keyframe: true,
            capture_ms: 0.1,
            encode_ms: 0.2,
            codec_config: Some(avcc_256x192),
            data: idr_avcc,
        })
        .expect("valid candidate IDR accepted");
    session
        .validate_and_enqueue_hw_packet(HwVideoPacket {
            generation: cand_gen,
            frame_seq: 2,
            display_id: 7,
            codec: VideoCodecKind::H264,
            width: 256,
            height: 192,
            pts_us: 33_332,
            is_keyframe: false,
            capture_ms: 0.1,
            encode_ms: 0.2,
            codec_config: None,
            data: delta_avcc,
        })
        .expect("valid candidate delta accepted");

    let (g1, s1, _) = session.take_slhv_packet().expect("dequeue IDR");
    let (g2, s2, _) = session.take_slhv_packet().expect("dequeue delta");
    assert_eq!((g1, s1), (cand_gen, 1));
    assert_eq!((g2, s2), (cand_gen, 2));

    // ACK delta frame first -> snapshot MUST STILL stay Tile!
    session.on_hw_frame_acked(cand_gen, 2).await.unwrap();
    let after_delta_snap = state
        .snapshot_for_window(&sid, &win_label)
        .expect("after delta snapshot");
    assert_eq!(
        after_delta_snap.active_pipeline,
        VideoPipelineKind::Tile,
        "delta ACK must not flip SessionSnapshot to HwH264"
    );

    // ACK first IDR -> SessionSnapshot MUST immediately flip to HwH264 with committed tuple!
    session.on_hw_frame_acked(cand_gen, 1).await.unwrap();
    let promoted_snap = state
        .snapshot_for_window(&sid, &win_label)
        .expect("promoted snapshot");
    assert_eq!(promoted_snap.active_pipeline, VideoPipelineKind::HwH264);
    assert_eq!(promoted_snap.applied_fps, 165);
    assert_eq!(promoted_snap.pipeline_generation, cand_gen);
    assert_eq!(promoted_snap.active_display_id, 7);

    state.shutdown().await;
    host_rt.shutdown().await;
    let _ = std::fs::remove_dir_all(&host_dir);
    let _ = std::fs::remove_dir_all(&ctrl_dir);
}


