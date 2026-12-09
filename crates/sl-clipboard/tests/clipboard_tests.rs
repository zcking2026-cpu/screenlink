use sha2::{Digest, Sha256};
use sl_clipboard::{
    ClipboardBackend, ClipboardContent, ClipboardError, ClipboardSyncEngine, MockClipboard,
};
use sl_protocol::{
    ClipboardKind, ClipboardPacket, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES,
};

fn text_packet(s: &str) -> ClipboardPacket {
    let payload = s.as_bytes().to_vec();
    let sha256: [u8; 32] = Sha256::digest(&payload).into();
    ClipboardPacket {
        kind: ClipboardKind::Text,
        sha256,
        payload,
    }
}

#[test]
fn intentional_recopy_x_y_x_emits_second_x_without_echo_loop() {
    let mut backend = MockClipboard::new();
    let mut engine = ClipboardSyncEngine::new();

    // 1. Local copies "X" -> emitted
    backend.set_local(ClipboardContent::Text("X".into()));
    let pkt_x1 = engine
        .poll_local(&mut backend)
        .expect("poll X1")
        .expect("should emit X");
    assert_eq!(pkt_x1.kind, ClipboardKind::Text);
    assert_eq!(pkt_x1.payload, b"X");

    // Polling again with unchanged clipboard emits None
    assert_eq!(engine.poll_local(&mut backend).expect("poll steady"), None);

    // 2. Remote writes "Y" -> written to backend, suppressed on next poll
    let pkt_y = text_packet("Y");
    assert!(engine
        .apply_remote(&pkt_y, &mut backend)
        .expect("apply remote Y"));
    assert_eq!(backend.current(), &ClipboardContent::Text("Y".into()));
    assert_eq!(
        engine.poll_local(&mut backend).expect("suppressed Y"),
        None,
        "remote write Y must not echo back"
    );

    // 3. Local intentionally re-copies "X" -> MUST emit second X!
    backend.set_local(ClipboardContent::Text("X".into()));
    let pkt_x2 = engine
        .poll_local(&mut backend)
        .expect("poll X2")
        .expect("intentional re-copy X -> Y -> X must emit second X");
    assert_eq!(pkt_x2.payload, b"X");
    assert_eq!(pkt_x2.sha256, pkt_x1.sha256);

    // Also verify rapid X -> remote Y -> local X BEFORE an intermediate poll!
    assert!(engine
        .apply_remote(&pkt_y, &mut backend)
        .expect("apply remote Y again"));
    backend.set_local(ClipboardContent::Text("X".into()));
    let pkt_x3 = engine
        .poll_local(&mut backend)
        .expect("poll rapid X3")
        .expect("rapid re-copy before intermediate poll must still emit X");
    assert_eq!(pkt_x3.payload, b"X");

    // Verify X -> Y -> X also works on platforms without a clipboard sequence counter (seq = None)
    let mut no_seq_backend = MockClipboard::new().with_no_sequence_counter();
    let mut no_seq_engine = ClipboardSyncEngine::new();
    no_seq_backend.set_local(ClipboardContent::Text("X".into()));
    assert!(no_seq_engine
        .poll_local(&mut no_seq_backend)
        .expect("no-seq X1")
        .is_some());
    assert!(no_seq_engine
        .apply_remote(&pkt_y, &mut no_seq_backend)
        .expect("no-seq remote Y"));
    assert_eq!(
        no_seq_engine
            .poll_local(&mut no_seq_backend)
            .expect("no-seq suppressed Y"),
        None
    );
    no_seq_backend.set_local(ClipboardContent::Text("X".into()));
    let pkt_x4 = no_seq_engine
        .poll_local(&mut no_seq_backend)
        .expect("no-seq X2")
        .expect("no-seq X -> Y -> X must still emit X");
    assert_eq!(pkt_x4.payload, b"X");
}

#[test]
fn empty_clipboard_clears_suppression_without_panic_or_empty_packet() {
    let mut backend = MockClipboard::new();
    let mut engine = ClipboardSyncEngine::new();

    // Remote writes "secret"
    let pkt = text_packet("secret");
    assert!(engine.apply_remote(&pkt, &mut backend).expect("apply"));

    // Clipboard is cleared before poll observes "secret"
    backend.set_local(ClipboardContent::Empty);
    assert_eq!(
        engine.poll_local(&mut backend).expect("poll empty"),
        None,
        "empty clipboard must never emit an empty packet or panic"
    );

    // Polling empty repeatedly still returns Ok(None)
    assert_eq!(engine.poll_local(&mut backend).expect("poll empty 2"), None);

    // Because Empty cleared suppression & last_observed_hash, locally copying "secret" now emits!
    backend.set_local(ClipboardContent::Text("secret".into()));
    let emitted = engine
        .poll_local(&mut backend)
        .expect("poll after empty")
        .expect("local copy of 'secret' after Empty must emit");
    assert_eq!(emitted.payload, b"secret");
}

#[test]
fn rejects_oversized_text_and_rgba_image_and_corrupted_hashes() {
    let mut backend = MockClipboard::new();
    let mut engine = ClipboardSyncEngine::new();

    // > 4 MB text skipped cleanly in poll_local
    let big_text = "A".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
    backend.set_local(ClipboardContent::Text(big_text.clone()));
    assert_eq!(
        engine.poll_local(&mut backend).expect("poll oversized text"),
        None
    );

    // > 4 MB text rejected in apply_remote without mutating backend
    let big_text_bytes = big_text.into_bytes();
    let big_text_pkt = ClipboardPacket {
        kind: ClipboardKind::Text,
        sha256: Sha256::digest(&big_text_bytes).into(),
        payload: big_text_bytes,
    };
    let writes_before = backend.write_count();
    let err = engine
        .apply_remote(&big_text_pkt, &mut backend)
        .expect_err("reject >4MB text");
    assert!(matches!(err, ClipboardError::TextTooLarge { .. }));
    assert_eq!(backend.write_count(), writes_before);

    // > 16 MB RGBA image skipped cleanly in poll_local (2049x2048x4 = 16,785,408 > 16 MiB)
    let over_w = 2049u32;
    let over_h = 2048u32;
    let over_rgba = vec![0u8; (over_w * over_h * 4) as usize];
    assert!(over_rgba.len() > MAX_CLIPBOARD_IMAGE_BYTES);
    backend.set_local(ClipboardContent::ImageRgba {
        width: over_w,
        height: over_h,
        rgba: over_rgba.clone(),
    });
    assert_eq!(
        engine
            .poll_local(&mut backend)
            .expect("poll oversized image"),
        None
    );

    // > 16 MB RGBA image rejected in apply_remote
    let big_img_pkt = ClipboardPacket {
        kind: ClipboardKind::ImageRgba {
            width: over_w,
            height: over_h,
        },
        sha256: Sha256::digest(&over_rgba).into(),
        payload: over_rgba,
    };
    let err = engine
        .apply_remote(&big_img_pkt, &mut backend)
        .expect_err("reject >16MB image");
    assert!(matches!(err, ClipboardError::ImageTooLarge { .. }));
    assert_eq!(backend.write_count(), writes_before);

    // Valid small image roundtrips cleanly and bad SHA-256 is rejected
    let valid_rgba = vec![10, 20, 30, 255, 40, 50, 60, 255];
    let mut bad_pkt = ClipboardPacket {
        kind: ClipboardKind::ImageRgba {
            width: 2,
            height: 1,
        },
        sha256: [0xFF; 32],
        payload: valid_rgba.clone(),
    };
    assert_eq!(
        engine.apply_remote(&bad_pkt, &mut backend),
        Err(ClipboardError::HashMismatch)
    );

    bad_pkt.sha256 = Sha256::digest(&valid_rgba).into();
    assert!(engine
        .apply_remote(&bad_pkt, &mut backend)
        .expect("valid image"));
    let (content, _) = backend.read().expect("read image");
    assert_eq!(
        content,
        ClipboardContent::ImageRgba {
            width: 2,
            height: 1,
            rgba: valid_rgba,
        }
    );
}
