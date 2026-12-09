use sl_protocol::{
    decode_frame, decode_slhv_packet, decode_ws_client_packet, encode_frame, encode_slhv_packet,
    encode_ws_client_packet, read_framed_async, validate_relative_segments, write_framed_async,
    AuthDecision, AuthHello, AvcProfileSpec, CaptureStatus, ClipboardKind, ClipboardPacket,
    ControlMessage, DeviceId, DirEntry, DiscoveryBeacon, DisplayInfo, DownloadKind, FileAccept,
    FileFinish, FileOffer, FileRejectReason, HostCapabilities, HostInfo, HwVideoModeCap,
    HwVideoPacket, MouseButton, OsKind, PermissionReport, PhysicalKeyCode, PointerDatagram,
    ProtocolError, QualityMode, RejectReason, ResolutionPreset, SessionCloseReason,
    SessionTelemetry, ShortcutId, SkippedEntry, SlhvHeader, StreamKind, TargetFps, TileEncoding,
    TransferDirection, VideoCodecKind, VideoFramePacket, VideoPipelineKind, VideoTile,
    WsClientPacket, DEFAULT_DISCOVERY_PORT, DEFAULT_QUIC_PORT, DISCOVERY_MULTICAST_V4,
    FILE_CHUNK_BYTES, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES, MAX_CODEC_CONFIG_BYTES,
    MAX_CONTROL_FRAME_BYTES, MAX_HW_VIDEO_PAYLOAD_BYTES, MAX_HW_VIDEO_WIRE_BYTES,
    MAX_TEXT_INPUT_BYTES, MAX_VIDEO_FRAME_BYTES, PROTOCOL_VERSION, SLHV_FLAG_GENERATION_CHANGED,
    SLHV_FLAG_KEYFRAME, SLHV_HEADER_BYTES, SLHV_MAGIC, SLVF_FLAG_FULL_SNAPSHOT,
    SLVF_FLAG_GENERATION_CHANGED, SLVF_HEADER_BYTES, SLVF_MAGIC,
};

#[tokio::test]
async fn roundtrip_all_control_video_clipboard_file_messages_and_stream_kinds() {
    // Verify frozen protocol constants.
    assert_eq!(PROTOCOL_VERSION, 2);
    assert_eq!(DEFAULT_QUIC_PORT, 27890);
    assert_eq!(DEFAULT_DISCOVERY_PORT, 27891);
    assert_eq!(DISCOVERY_MULTICAST_V4, "239.255.42.99");
    assert_eq!(MAX_CONTROL_FRAME_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_VIDEO_FRAME_BYTES, 32 * 1024 * 1024);
    assert_eq!(MAX_HW_VIDEO_PAYLOAD_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_CODEC_CONFIG_BYTES, 4096);
    assert_eq!(
        MAX_HW_VIDEO_WIRE_BYTES,
        MAX_HW_VIDEO_PAYLOAD_BYTES + MAX_CODEC_CONFIG_BYTES + 4096
    );
    assert_eq!(MAX_CLIPBOARD_TEXT_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_CLIPBOARD_IMAGE_BYTES, 16 * 1024 * 1024);
    assert_eq!(MAX_TEXT_INPUT_BYTES, 4096);
    assert_eq!(FILE_CHUNK_BYTES, 256 * 1024);
    assert_eq!(SLVF_MAGIC, *b"SLVF");
    assert_eq!(SLVF_HEADER_BYTES, 24);
    assert_eq!(SLVF_FLAG_FULL_SNAPSHOT, 0x0001);
    assert_eq!(SLVF_FLAG_GENERATION_CHANGED, 0x0002);
    assert_eq!(SLHV_MAGIC, *b"SLHV");
    assert_eq!(SLHV_HEADER_BYTES, 40);
    assert_eq!(SLHV_FLAG_KEYFRAME, 0x0001);
    assert_eq!(SLHV_FLAG_GENERATION_CHANGED, 0x0002);

    // Defaults & helpers.
    assert_eq!(ResolutionPreset::default(), ResolutionPreset::Logical1x);
    assert_eq!(QualityMode::default(), QualityMode::Auto);
    assert_eq!(TargetFps::default(), TargetFps::Fps60);
    assert_eq!(VideoPipelineKind::default(), VideoPipelineKind::Tile);
    assert_eq!(TargetFps::Fps30.interval_ms(), 33);
    assert_eq!(TargetFps::Fps60.interval_ms(), 16);
    assert_eq!(TargetFps::Fps165.effective_hz(Some(165), None), 165);
    assert_eq!(TargetFps::Fps165.effective_hz(Some(60), None), 60);
    assert_eq!(TargetFps::Fps165.effective_hz(None, None), 165);
    assert_eq!(TargetFps::Fps165.effective_hz(Some(165), Some(120)), 120);
    assert_eq!(TargetFps::MatchDisplay.effective_hz(Some(165), None), 165);
    assert_eq!(TargetFps::MatchDisplay.effective_hz(None, None), 60);
    assert_eq!(TargetFps::Fps165.interval_us(Some(165), None), 6060);
    let _ = OsKind::current();

    // StreamKind u8 conversion.
    for (byte, kind) in [
        (0x01u8, StreamKind::Control),
        (0x02u8, StreamKind::Clipboard),
        (0x03u8, StreamKind::FileTransfer),
        (0x04u8, StreamKind::VideoUni),
        (0x05u8, StreamKind::HwVideoUni),
    ] {
        assert_eq!(kind as u8, byte);
        assert_eq!(StreamKind::try_from(byte).unwrap(), kind);
    }
    assert!(matches!(
        StreamKind::try_from(0x00),
        Err(ProtocolError::InvalidStreamKind(0x00))
    ));
    assert!(matches!(
        StreamKind::try_from(0x06),
        Err(ProtocolError::InvalidStreamKind(0x06))
    ));

    // MouseButton u8 conversion.
    for (byte, btn) in [
        (0u8, MouseButton::Left),
        (1u8, MouseButton::Right),
        (2u8, MouseButton::Middle),
        (3u8, MouseButton::Back),
        (4u8, MouseButton::Forward),
    ] {
        assert_eq!(btn as u8, byte);
        assert_eq!(MouseButton::try_from(byte).unwrap(), btn);
    }
    assert!(matches!(
        MouseButton::try_from(5),
        Err(ProtocolError::InvalidMouseButton(5))
    ));

    let device_id = DeviceId::from_bytes([0xAB; 32]);
    let display = DisplayInfo {
        id: 1,
        name: "Primary".into(),
        width_px: 2560,
        height_px: 1440,
        logical_width: 1280,
        logical_height: 720,
        scale_factor: 2.0,
        x: 0,
        y: 0,
        is_primary: true,
        refresh_hz: Some(165),
    };
    let capabilities = HostCapabilities {
        supported_shortcuts: vec![
            ShortcutId::AltTab,
            ShortcutId::CtrlShiftEsc,
            ShortcutId::WinD,
            ShortcutId::WinTab,
            ShortcutId::CmdTab,
            ShortcutId::CmdSpace,
            ShortcutId::CtrlUp,
            ShortcutId::Super,
        ],
        supports_cursor_shape: true,
        supports_unicode_text: true,
        supported_hw_codecs: vec![VideoCodecKind::H264],
    };
    let host_info = HostInfo {
        device_id: device_id.clone(),
        display_name: "Studio Mac".into(),
        os_kind: OsKind::MacOS,
    };

    // Every single ControlMessage variant (33 variants + key nested enum variants).
    let control_messages = vec![
        ControlMessage::AuthHello(AuthHello {
            protocol_version: PROTOCOL_VERSION,
            display_name: "ThinkPad".into(),
            os_kind: OsKind::Windows,
            max_texture_size: 8192,
            requested_clipboard: true,
        }),
        ControlMessage::AuthDecision(AuthDecision::Accepted {
            trusted: true,
            host_info,
            capabilities,
            displays: vec![display],
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::UserRejected,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::CooldownActive,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::TooManyPending,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::Timeout,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::HostBusy,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::HostNotAccepting,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::ProtocolMismatch,
        }),
        ControlMessage::AuthDecision(AuthDecision::Rejected {
            reason: RejectReason::SelfConnectionNotAllowed,
        }),
        ControlMessage::Ping {
            seq: 1,
            sent_unix_ms: 1_700_000_000_000,
        },
        ControlMessage::Pong {
            seq: 1,
            echoed_unix_ms: 1_700_000_000_000,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::UserDisconnected,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::ReplacedByNewSession,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::TrustRevoked,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::ProtocolViolation,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::OrphanBridgeTimeout,
        },
        ControlMessage::SessionClose {
            reason: SessionCloseReason::InternalError("boom".into()),
        },
        ControlMessage::VideoAck {
            generation: 3,
            frame_seq: 99,
        },
        ControlMessage::RequestKeyframe { generation: 4 },
        ControlMessage::SwitchDisplay { display_id: 2 },
        ControlMessage::SetQualityMode(QualityMode::CrispText),
        ControlMessage::SetQualityMode(QualityMode::Smooth),
        ControlMessage::SetResolutionPreset(ResolutionPreset::Cap1080p),
        ControlMessage::SetResolutionPreset(ResolutionPreset::Native),
        ControlMessage::SetTargetFps(TargetFps::Fps30),
        ControlMessage::SetTargetFps(TargetFps::Fps60),
        ControlMessage::SetTargetFps(TargetFps::Fps90),
        ControlMessage::SetTargetFps(TargetFps::Fps120),
        ControlMessage::SetTargetFps(TargetFps::Fps144),
        ControlMessage::SetTargetFps(TargetFps::Fps165),
        ControlMessage::SetTargetFps(TargetFps::MatchDisplay),
        ControlMessage::SetClipboardEnabled(false),
        ControlMessage::CursorShapeUpdate {
            shape_hash: [0x11; 32],
            visible: true,
            width: 32,
            height: 32,
            hotspot_x: 4,
            hotspot_y: 4,
            rgba_lz4: vec![1, 2, 3, 4],
        },
        ControlMessage::CaptureStatusChanged(CaptureStatus::Active),
        ControlMessage::CaptureStatusChanged(CaptureStatus::SecureDesktopPaused),
        ControlMessage::CaptureStatusChanged(CaptureStatus::Recovering),
        ControlMessage::MouseButton {
            display_id: 1,
            nx: 0.5,
            ny: 0.25,
            input_seq: 10,
            button: MouseButton::Left,
            pressed: true,
        },
        ControlMessage::MouseScroll {
            display_id: 1,
            nx: 0.5,
            ny: 0.25,
            input_seq: 11,
            dx: 0.0,
            dy: -120.0,
        },
        ControlMessage::KeyEvent {
            code: PhysicalKeyCode(0x001E),
            pressed: true,
        },
        ControlMessage::TextInput {
            text: "屏幕互联 ScreenLink".into(),
        },
        ControlMessage::SendShortcut {
            shortcut: ShortcutId::AltTab,
        },
        ControlMessage::ReleaseAllKeys,
        ControlMessage::ListDir {
            request_id: 100,
            path: Some("/home/user".into()),
        },
        ControlMessage::DirListing {
            request_id: 100,
            current_path: "/home/user".into(),
            entries: vec![DirEntry {
                name: "项目方案.pdf".into(),
                path: "/home/user/项目方案.pdf".into(),
                is_dir: false,
                size: 4096,
                modified_unix: 1_700_000_000,
            }],
            error: None,
        },
        ControlMessage::RequestFileDownload {
            request_id: 101,
            remote_path: "/home/user/docs".into(),
            expected_kind: DownloadKind::FolderBatch,
        },
        ControlMessage::RequestFileDownload {
            request_id: 102,
            remote_path: "/home/user/a.txt".into(),
            expected_kind: DownloadKind::SingleFile,
        },
        ControlMessage::FileDownloadRejected {
            request_id: 102,
            reason: "outside allowed_roots".into(),
        },
        ControlMessage::BatchStart {
            batch_id: 7,
            request_id: Some(101),
            root_folder_name: "docs".into(),
            target_dir: None,
            direction: TransferDirection::Download,
        },
        ControlMessage::BatchReady { batch_id: 7 },
        ControlMessage::BatchRejected {
            batch_id: 8,
            reason: "busy".into(),
        },
        ControlMessage::BatchDir {
            batch_id: 7,
            relative_segments: vec!["a".into(), "empty".into()],
        },
        ControlMessage::BatchComplete {
            batch_id: 7,
            total_offered_files: 3,
            total_declared_dirs: 2,
            skipped_entries: vec![SkippedEntry {
                relative_path: "a/link".into(),
                reason: "symlink skipped".into(),
            }],
        },
        ControlMessage::TransferSlotRequest { transfer_id: 50 },
        ControlMessage::TransferSlotGrant { transfer_id: 50 },
        ControlMessage::TransferSlotRelease { transfer_id: 50 },
        ControlMessage::TransferCancel {
            transfer_id: Some(50),
            batch_id: Some(7),
        },
        ControlMessage::SetVideoPipeline {
            preferred_codec: Some(VideoCodecKind::H264),
            accepted_profiles: vec![AvcProfileSpec {
                profile_idc: 0x64,
                constraint_flags: 0x00,
                max_level_idc: 60,
            }],
            supported_modes: vec![
                HwVideoModeCap {
                    max_width: 2560,
                    max_height: 1440,
                    max_fps: 165,
                },
                HwVideoModeCap {
                    max_width: 1920,
                    max_height: 1080,
                    max_fps: 165,
                },
            ],
        },
        ControlMessage::VideoPipelineState {
            generation: 5,
            active: VideoPipelineKind::HwH264,
            codec: Some(VideoCodecKind::H264),
            applied_fps: 165,
            coded_width: 2560,
            coded_height: 1440,
            display_id: 1,
            reason: None,
        },
    ];

    // Sync roundtrip of every ControlMessage.
    for msg in &control_messages {
        let encoded = encode_frame(msg, MAX_CONTROL_FRAME_BYTES).unwrap();
        let decoded: ControlMessage = decode_frame(&encoded, MAX_CONTROL_FRAME_BYTES).unwrap();
        assert_eq!(&decoded, msg);
    }

    // Async roundtrip using tokio::io::duplex.
    let (mut client, mut server) = tokio::io::duplex(64 * 1024);
    let write_msgs = control_messages.clone();
    let writer = tokio::spawn(async move {
        for msg in &write_msgs {
            write_framed_async(&mut client, msg, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap();
        }
    });
    for expected in &control_messages {
        let received: ControlMessage =
            read_framed_async(&mut server, MAX_CONTROL_FRAME_BYTES)
                .await
                .unwrap();
        assert_eq!(&received, expected);
    }
    writer.await.unwrap();

    // Other wire DTOs roundtrip: VideoFramePacket, PointerDatagram, ClipboardPacket,
    // FileOffer, FileAccept, FileFinish, DiscoveryBeacon, PermissionReport, SessionTelemetry.
    let video = VideoFramePacket {
        generation: 2,
        frame_seq: 42,
        display_id: 1,
        width: 1920,
        height: 1080,
        is_keyframe: true,
        capture_ms: 1.5,
        encode_ms: 2.25,
        tiles: vec![
            VideoTile {
                x: 0,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: vec![9, 8, 7],
            },
            VideoTile {
                x: 64,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Jpeg,
                payload: vec![0xFF, 0xD8, 0xFF, 0xD9],
            },
        ],
    };
    let enc = encode_frame(&video, MAX_VIDEO_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<VideoFramePacket>(&enc, MAX_VIDEO_FRAME_BYTES).unwrap(),
        video
    );

    let hw_video = HwVideoPacket {
        generation: 5,
        frame_seq: 100,
        display_id: 1,
        codec: VideoCodecKind::H264,
        width: 2560,
        height: 1440,
        pts_us: 1_234_567,
        is_keyframe: true,
        capture_ms: 0.5,
        encode_ms: 1.2,
        codec_config: Some(vec![0x01, 0x64, 0x00, 0x3C, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x3C, 0x01, 0x00, 0x02, 0x68, 0xEB]),
        data: vec![0x00, 0x00, 0x00, 0x02, 0x65, 0x88],
    };
    let enc = encode_frame(&hw_video, MAX_HW_VIDEO_WIRE_BYTES).unwrap();
    assert_eq!(
        decode_frame::<HwVideoPacket>(&enc, MAX_HW_VIDEO_WIRE_BYTES).unwrap(),
        hw_video
    );

    let pointer = PointerDatagram {
        display_id: 1,
        nx: 0.25,
        ny: 0.75,
        input_seq: 1234,
    };
    let enc = encode_frame(&pointer, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<PointerDatagram>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        pointer
    );

    let clip_text = ClipboardPacket {
        kind: ClipboardKind::Text,
        sha256: [0x22; 32],
        payload: b"hello clipboard".to_vec(),
    };
    let enc = encode_frame(&clip_text, MAX_CLIPBOARD_TEXT_BYTES).unwrap();
    assert_eq!(
        decode_frame::<ClipboardPacket>(&enc, MAX_CLIPBOARD_TEXT_BYTES).unwrap(),
        clip_text
    );

    let clip_img = ClipboardPacket {
        kind: ClipboardKind::ImageRgba {
            width: 2,
            height: 2,
        },
        sha256: [0x33; 32],
        payload: vec![255; 16],
    };
    let enc = encode_frame(&clip_img, MAX_CLIPBOARD_IMAGE_BYTES).unwrap();
    assert_eq!(
        decode_frame::<ClipboardPacket>(&enc, MAX_CLIPBOARD_IMAGE_BYTES).unwrap(),
        clip_img
    );

    let file_offer = FileOffer {
        transfer_id: 9,
        request_id: Some(101),
        batch_id: Some(7),
        target_dir: Some("/tmp".into()),
        relative_segments: vec!["docs".into(), "项目方案.pdf".into()],
        total_size: 1024,
        direction: TransferDirection::Upload,
    };
    let enc = encode_frame(&file_offer, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<FileOffer>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        file_offer
    );

    for accept in [
        FileAccept {
            accepted: true,
            reject_reason: None,
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::UnsolicitedPushNotAllowed),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::InvalidPath),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::UnauthorizedTarget),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::AlreadyBound),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::WrongKind),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::CapacityExceeded),
        },
        FileAccept {
            accepted: false,
            reject_reason: Some(FileRejectReason::IoError("disk full".into())),
        },
    ] {
        let enc = encode_frame(&accept, MAX_CONTROL_FRAME_BYTES).unwrap();
        assert_eq!(
            decode_frame::<FileAccept>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
            accept
        );
    }

    let file_finish = FileFinish { sha256: [0x55; 32] };
    let enc = encode_frame(&file_finish, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<FileFinish>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        file_finish
    );

    let beacon = DiscoveryBeacon {
        protocol_version: PROTOCOL_VERSION,
        device_id_prefix: device_id.prefix8(),
        display_name: "Linux Box".into(),
        os_kind: OsKind::Linux,
        quic_port: DEFAULT_QUIC_PORT,
        accepting_connections: true,
    };
    let enc = encode_frame(&beacon, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<DiscoveryBeacon>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        beacon
    );

    let perm = PermissionReport {
        screen_recording_granted: true,
        accessibility_granted: false,
        wayland_host_blocked: false,
        guidance: Some("Grant Accessibility permission".into()),
    };
    let enc = encode_frame(&perm, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<PermissionReport>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        perm
    );

    let telemetry = SessionTelemetry {
        rtt_ms: 1.5,
        fps: 60.0,
        capture_ms: 1.0,
        encode_ms: 1.5,
        decode_ms: 0.75,
        present_ms: 2.0,
        pipeline_latency_ms: 6.75,
        submitted_draw_fps: 164.5,
        dropped_frames: 1,
        active_pipeline: VideoPipelineKind::HwH264,
        applied_fps: 165,
    };
    let enc = encode_frame(&telemetry, MAX_CONTROL_FRAME_BYTES).unwrap();
    assert_eq!(
        decode_frame::<SessionTelemetry>(&enc, MAX_CONTROL_FRAME_BYTES).unwrap(),
        telemetry
    );
}

#[test]
fn bridge_binary_packet_golden_byte_fixtures_match_frozen_layout() {
    // 0x01 WS_ACK (9 bytes)
    let ack = WsClientPacket::WsAck {
        frame_seq: 0x0102_0304_0506_0708,
    };
    let ack_bytes = [0x01, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
    assert_eq!(encode_ws_client_packet(&ack).unwrap(), ack_bytes);
    assert_eq!(decode_ws_client_packet(&ack_bytes).unwrap(), ack);

    // 0x02 PointerMove (17 bytes)
    let ptr = WsClientPacket::PointerMove {
        display_id: 0x1122_3344,
        nx: 0.5,
        ny: 0.25,
        input_seq: 0x5566_7788,
    };
    let ptr_bytes = [
        0x02, // opcode
        0x44, 0x33, 0x22, 0x11, // display_id LE
        0x00, 0x00, 0x00, 0x3F, // nx = 0.5 f32 LE
        0x00, 0x00, 0x80, 0x3E, // ny = 0.25 f32 LE
        0x88, 0x77, 0x66, 0x55, // input_seq LE
    ];
    assert_eq!(ptr_bytes.len(), 17);
    assert_eq!(encode_ws_client_packet(&ptr).unwrap(), ptr_bytes);
    assert_eq!(decode_ws_client_packet(&ptr_bytes).unwrap(), ptr);

    // 0x03 MouseButton (19 bytes)
    let btn = WsClientPacket::MouseButton {
        display_id: 1,
        nx: 0.75,
        ny: 1.0,
        input_seq: 42,
        button: MouseButton::Right,
        pressed: true,
    };
    let btn_bytes = [
        0x03, // opcode
        0x01, 0x00, 0x00, 0x00, // display_id LE
        0x00, 0x00, 0x40, 0x3F, // nx = 0.75 f32 LE
        0x00, 0x00, 0x80, 0x3F, // ny = 1.0 f32 LE
        0x2A, 0x00, 0x00, 0x00, // input_seq = 42 LE
        0x01, // button = Right
        0x01, // pressed = true
    ];
    assert_eq!(btn_bytes.len(), 19);
    assert_eq!(encode_ws_client_packet(&btn).unwrap(), btn_bytes);
    assert_eq!(decode_ws_client_packet(&btn_bytes).unwrap(), btn);

    // 0x04 MouseScroll (25 bytes)
    let scroll = WsClientPacket::MouseScroll {
        display_id: 2,
        nx: 0.5,
        ny: 0.5,
        input_seq: 99,
        dx: -1.5,
        dy: 2.0,
    };
    let scroll_bytes = [
        0x04, // opcode
        0x02, 0x00, 0x00, 0x00, // display_id LE
        0x00, 0x00, 0x00, 0x3F, // nx = 0.5 f32 LE
        0x00, 0x00, 0x00, 0x3F, // ny = 0.5 f32 LE
        0x63, 0x00, 0x00, 0x00, // input_seq = 99 LE
        0x00, 0x00, 0xC0, 0xBF, // dx = -1.5 f32 LE
        0x00, 0x00, 0x00, 0x40, // dy = 2.0 f32 LE
    ];
    assert_eq!(scroll_bytes.len(), 25);
    assert_eq!(encode_ws_client_packet(&scroll).unwrap(), scroll_bytes);
    assert_eq!(decode_ws_client_packet(&scroll_bytes).unwrap(), scroll);

    // 0x05 KeyEvent (4 bytes)
    let key = WsClientPacket::KeyEvent {
        code: PhysicalKeyCode(0x012B),
        pressed: false,
    };
    let key_bytes = [0x05, 0x2B, 0x01, 0x00];
    assert_eq!(encode_ws_client_packet(&key).unwrap(), key_bytes);
    assert_eq!(decode_ws_client_packet(&key_bytes).unwrap(), key);

    // 0x06 TextInput (5 + N bytes, UTF-8 Chinese)
    let text = WsClientPacket::TextInput {
        text: "你好".into(),
    };
    let text_bytes = [
        0x06, // opcode
        0x06, 0x00, 0x00, 0x00, // byte_len = 6 LE
        0xE4, 0xBD, 0xA0, 0xE5, 0xA5, 0xBD, // "你好" UTF-8
    ];
    assert_eq!(encode_ws_client_packet(&text).unwrap(), text_bytes);
    assert_eq!(decode_ws_client_packet(&text_bytes).unwrap(), text);

    // 0x07 ReleaseAllKeys (1 byte)
    let rel = WsClientPacket::ReleaseAllKeys;
    let rel_bytes = [0x07];
    assert_eq!(encode_ws_client_packet(&rel).unwrap(), rel_bytes);
    assert_eq!(decode_ws_client_packet(&rel_bytes).unwrap(), rel);

    // 0x08 PresentStats (17 bytes)
    let stats = WsClientPacket::PresentStats {
        submitted_draw_fps: 165.0,
        dropped_frames: 3,
        decode_ms: 0.5,
        present_ms: 1.25,
    };
    let stats_bytes = [
        0x08, // opcode
        0x00, 0x00, 0x25, 0x43, // 165.0 f32 LE
        0x03, 0x00, 0x00, 0x00, // dropped_frames = 3 LE
        0x00, 0x00, 0x00, 0x3F, // decode_ms = 0.5 f32 LE
        0x00, 0x00, 0xA0, 0x3F, // present_ms = 1.25 f32 LE
    ];
    assert_eq!(stats_bytes.len(), 17);
    assert_eq!(encode_ws_client_packet(&stats).unwrap(), stats_bytes);
    assert_eq!(decode_ws_client_packet(&stats_bytes).unwrap(), stats);

    // 0x09 HwAck (13 bytes)
    let hw_ack = WsClientPacket::HwAck {
        generation: 7,
        frame_seq: 0x0102_0304_0506_0708,
    };
    let hw_ack_bytes = [
        0x09, // opcode
        0x07, 0x00, 0x00, 0x00, // generation = 7 LE
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // frame_seq LE
    ];
    assert_eq!(hw_ack_bytes.len(), 13);
    assert_eq!(encode_ws_client_packet(&hw_ack).unwrap(), hw_ack_bytes);
    assert_eq!(decode_ws_client_packet(&hw_ack_bytes).unwrap(), hw_ack);

    // SLHV 40-byte header + config + payload golden roundtrip & negative tests.
    let cfg = [0x01u8, 0x64, 0x00, 0x3C];
    let payload = [0x00u8, 0x00, 0x00, 0x02, 0x65, 0x88];
    let slhv = encode_slhv_packet(
        42,
        123_456,
        9,
        2560,
        1440,
        3,
        SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED,
        &cfg,
        &payload,
    )
    .unwrap();
    assert_eq!(slhv.len(), SLHV_HEADER_BYTES + cfg.len() + payload.len());
    assert_eq!(&slhv[0..4], b"SLHV");
    let (hdr, dec_cfg, dec_payload) = decode_slhv_packet(&slhv).unwrap();
    assert_eq!(
        hdr,
        SlhvHeader {
            frame_seq: 42,
            pts_us: 123_456,
            display_id: 9,
            width: 2560,
            height: 1440,
            generation: 3,
            flags: SLHV_FLAG_KEYFRAME | SLHV_FLAG_GENERATION_CHANGED,
            config_len: 4,
            payload_len: 6,
        }
    );
    assert_eq!(dec_cfg, &cfg);
    assert_eq!(dec_payload, &payload);
    assert!(decode_slhv_packet(&slhv[..39]).is_err());
    assert!(decode_slhv_packet(&slhv[..slhv.len() - 1]).is_err());
    let mut slhv_extra = slhv.clone();
    slhv_extra.push(0xAA);
    assert!(decode_slhv_packet(&slhv_extra).is_err());

    // Negative cases: empty, invalid opcode, truncated, trailing bytes, invalid button/pressed,
    // invalid UTF-8, and TextInput > MAX_TEXT_INPUT_BYTES (4096).
    assert!(decode_ws_client_packet(&[]).is_err());
    assert!(matches!(
        decode_ws_client_packet(&[0x00]),
        Err(ProtocolError::InvalidBridgeOpcode(0x00))
    ));
    assert!(matches!(
        decode_ws_client_packet(&[0x0A]),
        Err(ProtocolError::InvalidBridgeOpcode(0x0A))
    ));
    assert!(decode_ws_client_packet(&stats_bytes[..16]).is_err());
    assert!(decode_ws_client_packet(&hw_ack_bytes[..12]).is_err());
    assert!(encode_ws_client_packet(&WsClientPacket::PresentStats {
        submitted_draw_fps: f32::NAN,
        dropped_frames: 0,
        decode_ms: 0.0,
        present_ms: 0.0,
    })
    .is_err());

    // Truncated packets for opcodes 0x01..0x06.
    assert!(decode_ws_client_packet(&ack_bytes[..8]).is_err());
    assert!(decode_ws_client_packet(&ptr_bytes[..16]).is_err());
    assert!(decode_ws_client_packet(&btn_bytes[..18]).is_err());
    assert!(decode_ws_client_packet(&scroll_bytes[..24]).is_err());
    assert!(decode_ws_client_packet(&key_bytes[..3]).is_err());
    assert!(decode_ws_client_packet(&text_bytes[..4]).is_err());
    assert!(decode_ws_client_packet(&text_bytes[..10]).is_err());

    // Extra trailing bytes rejected.
    let mut ack_extra = ack_bytes.to_vec();
    ack_extra.push(0xFF);
    assert!(decode_ws_client_packet(&ack_extra).is_err());
    assert!(decode_ws_client_packet(&[0x07, 0x00]).is_err());

    // Invalid button and invalid pressed value.
    let mut bad_btn = btn_bytes;
    bad_btn[17] = 99;
    assert!(decode_ws_client_packet(&bad_btn).is_err());
    let mut bad_btn_pressed = btn_bytes;
    bad_btn_pressed[18] = 2;
    assert!(decode_ws_client_packet(&bad_btn_pressed).is_err());
    let mut bad_pressed = key_bytes;
    bad_pressed[3] = 2;
    assert!(decode_ws_client_packet(&bad_pressed).is_err());

    // Non-finite float coordinates/deltas rejected on both encode and decode.
    assert!(encode_ws_client_packet(&WsClientPacket::PointerMove {
        display_id: 1,
        nx: f32::NAN,
        ny: 0.5,
        input_seq: 1,
    })
    .is_err());
    assert!(encode_ws_client_packet(&WsClientPacket::MouseScroll {
        display_id: 1,
        nx: 0.5,
        ny: 0.5,
        input_seq: 1,
        dx: f32::INFINITY,
        dy: 0.0,
    })
    .is_err());
    let mut nan_ptr = ptr_bytes;
    nan_ptr[5..9].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(decode_ws_client_packet(&nan_ptr).is_err());

    // Empty TextInput (5 bytes) roundtrips and trailing bytes are rejected.
    let empty_text = WsClientPacket::TextInput {
        text: String::new(),
    };
    let empty_text_bytes = [0x06, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(encode_ws_client_packet(&empty_text).unwrap(), empty_text_bytes);
    assert_eq!(decode_ws_client_packet(&empty_text_bytes).unwrap(), empty_text);
    assert!(decode_ws_client_packet(&[0x06, 0x00, 0x00, 0x00, 0x00, 0x41]).is_err());

    // Invalid UTF-8 in TextInput.
    let invalid_utf8 = [0x06, 0x02, 0x00, 0x00, 0x00, 0xFF, 0xFE];
    assert!(decode_ws_client_packet(&invalid_utf8).is_err());

    // TextInput exact max (4096) succeeds, 4097 fails on both encode and decode.
    let max_ok = WsClientPacket::TextInput {
        text: "a".repeat(MAX_TEXT_INPUT_BYTES),
    };
    let max_ok_encoded = encode_ws_client_packet(&max_ok).unwrap();
    assert_eq!(max_ok_encoded.len(), 5 + MAX_TEXT_INPUT_BYTES);
    assert_eq!(decode_ws_client_packet(&max_ok_encoded).unwrap(), max_ok);

    let too_big = WsClientPacket::TextInput {
        text: "a".repeat(MAX_TEXT_INPUT_BYTES + 1),
    };
    assert!(matches!(
        encode_ws_client_packet(&too_big),
        Err(ProtocolError::TextInputTooLarge { .. })
    ));

    let mut wire_too_big = Vec::with_capacity(5 + MAX_TEXT_INPUT_BYTES + 1);
    wire_too_big.push(0x06);
    wire_too_big.extend_from_slice(&((MAX_TEXT_INPUT_BYTES + 1) as u32).to_le_bytes());
    wire_too_big.resize(5 + MAX_TEXT_INPUT_BYTES + 1, b'a');
    assert!(matches!(
        decode_ws_client_packet(&wire_too_big),
        Err(ProtocolError::TextInputTooLarge { .. })
    ));
}

#[tokio::test]
async fn rejects_oversized_and_truncated_frames() {
    let msg = ControlMessage::TextInput {
        text: "x".repeat(200),
    };

    // Encode exceeding max_bytes fails.
    assert!(matches!(
        encode_frame(&msg, 64),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Valid frame decoded with smaller max_bytes fails with FrameTooLarge.
    let encoded = encode_frame(&msg, 1024).unwrap();
    assert!(matches!(
        decode_frame::<ControlMessage>(&encoded, 64),
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Header shorter than 4 bytes fails with TruncatedFrame.
    assert!(matches!(
        decode_frame::<ControlMessage>(&encoded[..3], 1024),
        Err(ProtocolError::TruncatedFrame { .. })
    ));

    // Payload shorter than declared 4-byte BE length fails with TruncatedFrame.
    assert!(matches!(
        decode_frame::<ControlMessage>(&encoded[..encoded.len() - 1], 1024),
        Err(ProtocolError::TruncatedFrame { .. })
    ));

    // Trailing bytes rejected (both outside declared length and inside declared postcard payload).
    let mut with_extra = encoded.clone();
    with_extra.push(0x00);
    assert!(matches!(
        decode_frame::<ControlMessage>(&with_extra, 1024),
        Err(ProtocolError::TrailingBytes(1))
    ));

    let mut inner_extra_payload = encoded[4..].to_vec();
    inner_extra_payload.push(0xAA);
    let mut inner_extra_frame = (inner_extra_payload.len() as u32).to_be_bytes().to_vec();
    inner_extra_frame.extend_from_slice(&inner_extra_payload);
    assert!(matches!(
        decode_frame::<ControlMessage>(&inner_extra_frame, 1024),
        Err(ProtocolError::TrailingBytes(1))
    ));

    // Async write exceeding max_bytes fails before writing.
    let (mut tx_big, _rx_big) = tokio::io::duplex(1024);
    assert!(matches!(
        write_framed_async(&mut tx_big, &msg, 64).await,
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Async oversized header rejected without allocating huge payload.
    let (mut tx, mut rx) = tokio::io::duplex(1024);
    let oversized_header = (1024u32 * 1024 * 64).to_be_bytes();
    tokio::io::AsyncWriteExt::write_all(&mut tx, &oversized_header)
        .await
        .unwrap();
    assert!(matches!(
        read_framed_async::<_, ControlMessage>(&mut rx, 1024).await,
        Err(ProtocolError::FrameTooLarge { .. })
    ));

    // Async inner trailing postcard bytes rejected.
    let (mut tx_trail, mut rx_trail) = tokio::io::duplex(1024);
    tokio::io::AsyncWriteExt::write_all(&mut tx_trail, &inner_extra_frame)
        .await
        .unwrap();
    assert!(matches!(
        read_framed_async::<_, ControlMessage>(&mut rx_trail, 1024).await,
        Err(ProtocolError::TrailingBytes(1))
    ));

    // Async truncated payload returns Io(UnexpectedEof).
    let (mut tx2, mut rx2) = tokio::io::duplex(1024);
    tokio::io::AsyncWriteExt::write_all(&mut tx2, &encoded[..encoded.len() - 5])
        .await
        .unwrap();
    drop(tx2);
    assert!(read_framed_async::<_, ControlMessage>(&mut rx2, 1024)
        .await
        .is_err());
}

#[test]
fn validates_relative_segments_and_rejects_traversal_or_windows_reserved() {
    // Valid paths including UTF-8 Chinese filenames, nested directories, dotfiles, non-reserved stems.
    for good in [
        vec!["项目方案.pdf".to_string()],
        vec!["设计文档".into(), "项目方案 (1).pdf".into()],
        vec!["src".into(), "main.rs".into()],
        vec![".gitignore".into()],
        vec!["console.log".into()],
        vec!["com10.txt".into()],
        vec!["lpt0.txt".into()],
    ] {
        assert!(
            validate_relative_segments(&good).is_ok(),
            "expected ok for {good:?}"
        );
    }

    // Invalid paths: empty, whitespace, traversal, separators, forbidden chars, control chars,
    // trailing dot/space, and Windows reserved device stems (case-insensitive, with/without ext).
    for bad in [
        vec![],
        vec!["".to_string()],
        vec!["   ".into()],
        vec![".".into()],
        vec!["..".into()],
        vec!["safe".into(), "..".into(), "etc".into()],
        vec!["a/b".into()],
        vec!["a\\b".into()],
        vec!["C:".into()],
        vec!["a:b".into()],
        vec!["a*b".into()],
        vec!["a?b".into()],
        vec!["a\"b".into()],
        vec!["a<b".into()],
        vec!["a>b".into()],
        vec!["a|b".into()],
        vec!["CON".into()],
        vec!["con".into()],
        vec!["PRN".into()],
        vec!["AUX".into()],
        vec!["NUL".into()],
        vec!["NUL.txt".into()],
        vec!["nul.tar.gz".into()],
        vec!["CON .txt".into()],
        vec!["COM1".into()],
        vec!["COM\u{00B9}".into()],
        vec!["com\u{00B2}.txt".into()],
        vec!["com9.log".into()],
        vec!["LPT1".into()],
        vec!["LPT\u{00B3}".into()],
        vec!["lpt9.pdf".into()],
        vec!["bad.".into()],
        vec!["bad ".into()],
        vec!["dir.".into(), "ok.txt".into()],
        vec!["dir ".into(), "ok.txt".into()],
        vec!["\u{3000}".into()],
        vec!["a\0b".into()],
        vec!["a\nb".into()],
        vec!["a\x1fb".into()],
        vec!["a\x7fb".into()],
        vec!["bad\u{0085}name".into()],
    ] {
        assert!(
            validate_relative_segments(&bad).is_err(),
            "expected err for {bad:?}"
        );
    }

    // Exhaustively verify all 28 Windows reserved stems (bare, lowercase, with extension).
    for stem in [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "COM\u{00B9}",
        "COM\u{00B2}",
        "COM\u{00B3}",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "LPT\u{00B9}",
        "LPT\u{00B2}",
        "LPT\u{00B3}",
    ] {
        assert!(validate_relative_segments(&[stem.into()]).is_err());
        assert!(validate_relative_segments(&[stem.to_ascii_lowercase()]).is_err());
        assert!(validate_relative_segments(&[format!("{stem}.txt")]).is_err());
        assert!(validate_relative_segments(&[format!("{}.tar.gz", stem.to_ascii_lowercase())]).is_err());
    }
}

#[test]
fn device_id_short_code_prefix_and_parse_validation() {
    let mut raw = [0u8; 32];
    raw[0] = 0xAB;
    raw[1] = 0xCD;
    raw[2] = 0xEF;
    raw[3] = 0x01;
    raw[4] = 0x23;
    raw[5] = 0x45;
    raw[6] = 0x67;
    raw[7] = 0x89;
    for (i, slot) in raw.iter_mut().enumerate().skip(8) {
        *slot = i as u8;
    }

    let id = DeviceId::from_bytes(raw);
    assert_eq!(id.as_bytes(), &raw);
    assert_eq!(id.as_str().len(), 64);
    assert!(id
        .as_str()
        .starts_with("abcdef012345678908090a0b0c0d0e0f"));
    assert_eq!(id.short_code(), "ABCD-EF01-2345");
    assert_eq!(
        id.prefix8(),
        [0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89]
    );

    // Parse lowercase and uppercase hex -> normalized to lowercase.
    let parsed_lower = DeviceId::parse(id.as_str()).unwrap();
    assert_eq!(parsed_lower, id);
    assert_eq!(id.to_string(), id.as_str());
    assert_eq!(id.as_ref(), id.as_str());
    assert_eq!(id.as_str().parse::<DeviceId>().unwrap(), id);

    let mut set = std::collections::HashSet::new();
    set.insert(id.clone());
    assert!(set.contains(&parsed_lower));

    let upper = id.as_str().to_ascii_uppercase();
    let parsed_upper = DeviceId::parse(&upper).unwrap();
    assert_eq!(parsed_upper, id);
    assert_eq!(parsed_upper.as_str(), id.as_str());

    // Serde JSON & postcard canonical roundtrip (including as JSON map key).
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(json, format!("\"{}\"", id.as_str()));
    let from_json: DeviceId = serde_json::from_str(&json).unwrap();
    assert_eq!(from_json, id);

    let mut map = std::collections::BTreeMap::new();
    map.insert(id.clone(), 1u32);
    let map_json = serde_json::to_string(&map).unwrap();
    let map_back: std::collections::BTreeMap<DeviceId, u32> =
        serde_json::from_str(&map_json).unwrap();
    assert_eq!(map_back.get(&id), Some(&1u32));

    // Invalid DeviceId strings rejected by both parse and serde deserialize.
    let non_ascii_64_bytes = "é".repeat(32); // 64 UTF-8 bytes, non-ASCII
    assert_eq!(non_ascii_64_bytes.len(), 64);
    for bad in [
        "",
        "abcd",
        &"a".repeat(63),
        &"a".repeat(65),
        &"g".repeat(64),
        &format!("0x{}", "a".repeat(62)),
        &format!("{} ", "a".repeat(63)),
        &non_ascii_64_bytes,
    ] {
        assert!(
            DeviceId::parse(bad).is_err(),
            "expected DeviceId::parse err for {bad:?}"
        );
        let bad_json = serde_json::to_string(bad).unwrap();
        assert!(
            serde_json::from_str::<DeviceId>(&bad_json).is_err(),
            "expected serde err for {bad:?}"
        );
    }
}
