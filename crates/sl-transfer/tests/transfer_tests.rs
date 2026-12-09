use std::collections::HashSet;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use sl_identity::DeviceIdentity;
use sl_protocol::{
    read_framed_async, write_framed_async, ControlMessage, DownloadKind, FileAccept, FileFinish,
    FileOffer, FileRejectReason, SkippedEntry, StreamKind, TransferDirection,
    MAX_CONTROL_FRAME_BYTES,
};
use sl_transfer::{
    AllowedRootsPolicy, BatchTracker, CancellationToken, PendingDownloadRegistry, TransferEngine,
    TransferError, TransferItemState, TransferProgressEvent, TransferSlotCoordinator,
};
use sl_transport::{PeerConnection, QuicTransport, QuicTransportConfig};
use tempfile::tempdir;
use tokio::sync::mpsc;

#[cfg(unix)]
fn create_dir_link(link: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(unix)]
fn create_file_link(link: &Path, target: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_dir_link(link: &Path, target: &Path) -> std::io::Result<()> {
    match std::os::windows::fs::symlink_dir(target, link) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Fall back to NTFS directory junction (works without SeCreateSymbolicLinkPrivilege).
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()?;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other("mklink /J failed"))
            }
        }
    }
}

#[cfg(windows)]
fn create_file_link(link: &Path, target: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

async fn setup_loopback_quic() -> (
    QuicTransport,
    QuicTransport,
    PeerConnection,
    PeerConnection,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let dir_a = tempdir().expect("tempdir a");
    let dir_b = tempdir().expect("tempdir b");
    let id_a = DeviceIdentity::load_or_generate(dir_a.path()).expect("id a");
    let id_b = DeviceIdentity::load_or_generate(dir_b.path()).expect("id b");

    let cfg = QuicTransportConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        shared_link_rate_limit_bps: None,
    };
    let ta = QuicTransport::bind(cfg.clone(), &id_a).expect("bind host");
    let tb = QuicTransport::bind(cfg, &id_b).expect("bind controller");
    let addr_a = ta.local_addr().expect("host addr");

    let accept_task = tokio::spawn({
        let ta = ta.clone();
        async move { ta.accept().await.expect("accept on host") }
    });
    let conn_b = tb.connect(addr_a).await.expect("connect controller -> host");
    let conn_a = accept_task.await.expect("host accept joined");

    (ta, tb, conn_a, conn_b, dir_a, dir_b)
}

#[test]
fn allowed_roots_rejects_traversal_symlink_escape_non_regular_sources_and_component_redirect() {
    let base = tempdir().expect("base tempdir");
    let root = base.path().join("allowed");
    let recv = base.path().join("receive");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&root).expect("create allowed");
    std::fs::create_dir_all(&recv).expect("create receive");
    std::fs::create_dir_all(&outside).expect("create outside");

    // Create legitimate UTF-8 Chinese filename inside allowed root.
    let utf8_file = root.join("设计方案.pdf");
    std::fs::write(&utf8_file, b"screenlink-utf8-content").expect("write utf8 file");

    // Create secret file outside allowed roots.
    let outside_secret = outside.join("secret.txt");
    std::fs::write(&outside_secret, b"top-secret").expect("write outside secret");

    // Create directory link inside allowed root pointing outside.
    let escape_dir_link = root.join("escape_dir");
    create_dir_link(&escape_dir_link, &outside).expect("create dir link to outside");

    // Optionally create file symlink pointing outside (may require privilege on some Windows hosts).
    let escape_file_link = root.join("escape_file.txt");
    let has_file_link = create_file_link(&escape_file_link, &outside_secret).is_ok();

    let policy = AllowedRootsPolicy::new(vec![root.clone()], recv.clone()).expect("init policy");
    assert_eq!(policy.allowed_roots().len(), 1);
    assert!(policy.default_receive_dir().exists());

    // 1. Rejects traversal strings and outside paths across list_dir, direct file open, dir handle, and walk.
    let traversal_rel = Path::new("../../etc/passwd");
    let traversal_parent = root.join("..").join("outside").join("secret.txt");
    assert!(policy.list_dir(Some("../../etc/passwd")).is_err());
    assert!(policy
        .list_dir(Some(&outside.to_string_lossy()))
        .is_err());
    assert!(policy
        .list_dir(Some(&escape_dir_link.to_string_lossy()))
        .is_err());
    assert!(policy.open_authorized_regular_file(traversal_rel).is_err());
    assert!(policy
        .open_authorized_regular_file(&traversal_parent)
        .is_err());
    assert!(policy
        .open_authorized_regular_file(&outside_secret)
        .is_err());
    assert!(policy
        .open_authorized_regular_file(&escape_dir_link.join("secret.txt"))
        .is_err());
    if has_file_link {
        assert!(policy
            .open_authorized_regular_file(&escape_file_link)
            .is_err());
    }
    assert!(policy
        .open_authorized_dir_handle(Some("../../etc/passwd"))
        .is_err());
    assert!(policy
        .open_authorized_dir_handle(Some(&escape_dir_link.to_string_lossy()))
        .is_err());
    assert!(policy.walk_authorized_folder(&escape_dir_link).is_err());
    assert!(policy.walk_authorized_folder(&outside).is_err());

    // 2. Accepts UTF-8 Chinese filename ("设计方案.pdf") in list_dir, direct open, and walk.
    let (roots_cur, root_shortcuts) = policy.list_dir(None).expect("list root shortcuts");
    assert!(roots_cur.is_empty());
    assert_eq!(root_shortcuts.len(), 1);
    assert!(root_shortcuts[0].is_dir);

    let (_cur, entries) = policy
        .list_dir(Some(&root.to_string_lossy()))
        .expect("list allowed root");
    assert!(
        entries.iter().any(|e| e.name == "设计方案.pdf" && !e.is_dir),
        "expected 设计方案.pdf in listing: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.name == "escape_dir"),
        "symlink/junction escape_dir must not appear in dir listing"
    );

    let mut opened = policy
        .open_authorized_regular_file(&utf8_file)
        .expect("open utf8 file");
    let mut contents = Vec::new();
    opened.read_to_end(&mut contents).expect("read utf8 file");
    assert_eq!(contents, b"screenlink-utf8-content");

    let walk = policy
        .walk_authorized_folder(&root)
        .expect("walk allowed root");
    assert!(
        walk.files
            .iter()
            .any(|(segs, _, size)| segs == &vec!["设计方案.pdf".to_string()] && *size == 23),
        "walk must include 设计方案.pdf"
    );
    assert!(
        !walk
            .files
            .iter()
            .any(|(segs, _, _)| segs.iter().any(|s| s == "secret.txt")),
        "walk must never follow escape link to outside secret.txt"
    );
    assert!(
        walk.skipped
            .iter()
            .any(|s| s.relative_path.contains("escape_dir")),
        "walk must record skipped symlink/reparse dir: {:?}",
        walk.skipped
    );

    // 3. Unix-gated FIFO non-blocking rejection check.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let fifo_path = root.join("pipe.fifo");
        let fifo_c = CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("fifo cstr");
        let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        let err = policy
            .open_authorized_regular_file(&fifo_path)
            .expect_err("FIFO must be rejected without blocking");
        assert!(
            matches!(
                err,
                TransferError::NonRegularFile(_) | TransferError::Io(_)
            ),
            "unexpected FIFO error: {err:?}"
        );
    }

    // 4. Destination component redirect checks (both intermediate subdir swap and live handle swap).
    let recv_handle = policy
        .open_authorized_dir_handle(None)
        .expect("open default receive handle");
    let redirect_sub = recv.join("redirect_mid");
    create_dir_link(&redirect_sub, &outside).expect("create redirect_mid -> outside");
    assert!(
        recv_handle
            .open_subdir_safe(&["redirect_mid".into(), "nested".into()])
            .is_err(),
        "open_subdir_safe must reject symlinked intermediate component"
    );
    assert!(
        !outside.join("nested").exists(),
        "must never create nested directory inside outside target"
    );

    // Swap a live pinned directory component with a symlink/junction outside root before commit.
    let pinned_sub = recv_handle
        .open_subdir_safe(&["swappable".into()])
        .expect("open swappable subdir");
    let swappable_path = recv.join("swappable");
    let moved_path = recv.join("swappable_moved");
    std::fs::rename(&swappable_path, &moved_path).expect("rename swappable out of the way");
    create_dir_link(&swappable_path, &outside).expect("replace swappable with link to outside");

    // Attempt staging/publish through the previously acquired handle -> must fail closed and never write to outside.
    let stage_or_pub = pinned_sub
        .create_exclusive_staging(77)
        .and_then(|staged| pinned_sub.publish_no_replace(staged, "escaped.txt"));
    assert!(
        stage_or_pub.is_err(),
        "staging/publish after component redirect must fail closed"
    );
    assert!(
        !outside.join("escaped.txt").exists(),
        "escaped.txt must NOT exist in outside directory"
    );

    // Reject Windows reserved device names / invalid names during publish, leaving zero .slpart files.
    let clean_handle = policy
        .open_authorized_dir_handle(None)
        .expect("reopen default receive handle");
    let staged_bad = clean_handle
        .create_exclusive_staging(78)
        .expect("stage bad name test");
    assert!(clean_handle.publish_no_replace(staged_bad, "CON").is_err());
    for entry in std::fs::read_dir(&recv).expect("read recv after CON reject") {
        let name = entry.expect("entry").file_name().to_string_lossy().to_string();
        assert!(!name.ends_with(".slpart"), "leaked staging file: {name}");
    }
}

#[tokio::test]
async fn concurrent_same_name_atomic_publish_never_overwrites() {
    let base = tempdir().expect("tempdir");
    let recv = base.path().join("receive");
    std::fs::create_dir_all(&recv).expect("create receive");

    let policy = AllowedRootsPolicy::new(vec![recv.clone()], recv.clone()).expect("policy");
    let handle = policy
        .open_authorized_dir_handle(None)
        .expect("receive handle");

    let mut tasks = Vec::new();
    for i in 1u64..=6 {
        let h = handle.clone();
        tasks.push(tokio::spawn(async move {
            let mut staged = h.create_exclusive_staging(i).expect("create staging");
            let payload = format!("unique-report-payload-{i:04}");
            staged
                .write_all(payload.as_bytes())
                .expect("write staging payload");
            let published = h
                .publish_no_replace(staged, "report.pdf")
                .expect("atomic no-replace publish");
            (published, payload)
        }));
    }

    let mut published_paths = HashSet::new();
    let mut recovered_payloads = HashSet::new();
    for task in tasks {
        let (path, expected_payload) = task.await.expect("task joined");
        assert!(
            published_paths.insert(path.clone()),
            "duplicate published path: {path:?}"
        );
        let actual = std::fs::read_to_string(&path).expect("read published file");
        assert_eq!(actual, expected_payload);
        recovered_payloads.insert(actual);
    }

    assert_eq!(published_paths.len(), 6);
    assert_eq!(recovered_payloads.len(), 6);

    // Verify 0 leftover .slpart files anywhere in receive dir.
    for entry in std::fs::read_dir(&recv).expect("read recv dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(
            !name.ends_with(".slpart"),
            "unexpected leftover staging file: {name}"
        );
    }
    let staging_subdir = recv.join(".screenlink-staging");
    if staging_subdir.exists() {
        let remaining: Vec<_> = std::fs::read_dir(&staging_subdir)
            .expect("read staging subdir")
            .collect();
        assert!(
            remaining.is_empty(),
            "expected empty .screenlink-staging dir, found: {remaining:?}"
        );
    }
}

#[test]
fn pending_download_registry_enforces_single_binding_and_rejects_unsolicited() {
    let base = tempdir().expect("tempdir");
    let dest_single = base.path().join("single_dest");
    let dest_batch = base.path().join("batch_dest");
    std::fs::create_dir_all(&dest_single).expect("create single_dest");
    std::fs::create_dir_all(&dest_batch).expect("create batch_dest");

    let mut reg = PendingDownloadRegistry::new();

    // Unsolicited request_id rejected for both single file and batch.
    assert_eq!(
        reg.bind_single_file(999, 1).unwrap_err(),
        FileRejectReason::UnsolicitedPushNotAllowed
    );
    assert_eq!(
        reg.bind_batch(999, 10).unwrap_err(),
        FileRejectReason::UnsolicitedPushNotAllowed
    );

    // Register SingleFile request: rejects FolderBatch, binds once, rejects second bind, retires cleanly.
    reg.register(101, dest_single.clone(), DownloadKind::SingleFile)
        .expect("register single");
    assert_eq!(
        reg.bind_batch(101, 50).unwrap_err(),
        FileRejectReason::WrongKind
    );
    let single_handle = reg
        .bind_single_file(101, 501)
        .expect("first single bind succeeds");
    assert_eq!(
        single_handle.path(),
        std::fs::canonicalize(&dest_single).expect("canon single")
    );
    assert_eq!(
        reg.bind_single_file(101, 502).unwrap_err(),
        FileRejectReason::AlreadyBound
    );
    reg.retire_request(101);
    assert_eq!(
        reg.bind_single_file(101, 503).unwrap_err(),
        FileRejectReason::UnsolicitedPushNotAllowed
    );

    // Register FolderBatch request: rejects SingleFile, binds once, rejects second bind, retires via retire_batch.
    reg.register(202, dest_batch.clone(), DownloadKind::FolderBatch)
        .expect("register batch");
    assert_eq!(
        reg.bind_single_file(202, 601).unwrap_err(),
        FileRejectReason::WrongKind
    );
    let batch_handle = reg
        .bind_batch(202, 77)
        .expect("first batch bind succeeds");
    assert_eq!(
        batch_handle.path(),
        std::fs::canonicalize(&dest_batch).expect("canon batch")
    );
    assert_eq!(
        reg.bind_batch(202, 78).unwrap_err(),
        FileRejectReason::AlreadyBound
    );
    reg.retire_batch(77);
    assert_eq!(
        reg.bind_batch(202, 79).unwrap_err(),
        FileRejectReason::UnsolicitedPushNotAllowed
    );

    // clear_all retires all remaining requests.
    reg.register(303, dest_single, DownloadKind::SingleFile)
        .expect("register 303");
    reg.clear_all();
    assert_eq!(
        reg.bind_single_file(303, 801).unwrap_err(),
        FileRejectReason::UnsolicitedPushNotAllowed
    );
}

#[tokio::test]
async fn sha256_mismatch_removes_staging_and_leaves_no_final_file() {
    let (ta, tb, conn_host, conn_ctrl, _da, _db) = setup_loopback_quic().await;
    let recv_dir = tempdir().expect("recv tempdir");
    let policy =
        AllowedRootsPolicy::new(vec![recv_dir.path().to_path_buf()], recv_dir.path().to_path_buf())
            .expect("policy");
    let dest_handle = policy
        .open_authorized_dir_handle(None)
        .expect("dest handle");

    let payload = vec![0x5Au8; 64 * 1024 + 13];
    let offer = FileOffer {
        transfer_id: 4242,
        request_id: None,
        batch_id: None,
        target_dir: None,
        relative_segments: vec!["corrupt.bin".to_string()],
        total_size: payload.len() as u64,
        direction: TransferDirection::Upload,
    };

    let receiver_task = tokio::spawn({
        let conn_host = conn_host.clone();
        async move {
            let (kind, send, mut recv) = conn_host
                .accept_typed_bi()
                .await
                .expect("accept file stream");
            assert_eq!(kind, StreamKind::FileTransfer);
            let received_offer: FileOffer =
                read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .expect("read offer");
            TransferEngine::receive_file_stream(
                send,
                recv,
                received_offer,
                dest_handle,
                CancellationToken::new(),
                None,
            )
            .await
        }
    });

    // Sender sends offer, reads accept, streams valid bytes, then sends WRONG SHA-256 in FileFinish.
    let (mut send, mut recv) = conn_ctrl
        .open_typed_bi(StreamKind::FileTransfer)
        .await
        .expect("open file stream");
    write_framed_async(&mut send, &offer, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("write offer");
    let accept: FileAccept = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("read accept");
    assert!(accept.accepted);

    tokio::io::AsyncWriteExt::write_all(&mut send, &payload)
        .await
        .expect("write payload");
    let wrong_finish = FileFinish { sha256: [0xDE; 32] };
    write_framed_async(&mut send, &wrong_finish, MAX_CONTROL_FRAME_BYTES)
        .await
        .expect("write wrong finish");
    send.finish().expect("finish send");

    let recv_result = receiver_task.await.expect("receiver joined");
    assert!(
        matches!(recv_result, Err(TransferError::Sha256Mismatch { .. })),
        "expected Sha256Mismatch, got: {recv_result:?}"
    );

    // Neither final file nor staging .slpart file may exist.
    assert!(!recv_dir.path().join("corrupt.bin").exists());
    for entry in std::fs::read_dir(recv_dir.path()).expect("read recv dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".screenlink-staging" {
            let inner: Vec<_> = std::fs::read_dir(entry.path()).expect("read staging").collect();
            assert!(inner.is_empty(), "leftover staging files: {inner:?}");
        } else {
            panic!("unexpected file left behind after SHA-256 mismatch: {name}");
        }
    }

    conn_ctrl.close(0, b"done");
    ta.close();
    tb.close();
}

#[tokio::test]
async fn batch_tracker_handles_early_offer_batch_complete_before_final_file_rejection_and_zero_file_empty_dirs() {
    let base = tempdir().expect("tempdir");
    let dest_dir = base.path().join("downloads");
    std::fs::create_dir_all(&dest_dir).expect("create downloads");

    let registry = Arc::new(Mutex::new(PendingDownloadRegistry::new()));
    let tracker = BatchTracker::with_registry(Arc::clone(&registry));

    // 1. Cross-stream race: early FileOffer(batch_id=10) arrives BEFORE BatchStart.
    registry
        .lock()
        .unwrap()
        .register(1001, dest_dir.clone(), DownloadKind::FolderBatch)
        .expect("register req 1001");
    let dest_handle_1 = registry
        .lock()
        .unwrap()
        .bind_batch(1001, 10)
        .expect("bind batch 10");

    let early_waiter = tokio::spawn({
        let tracker = tracker.clone();
        async move {
            tracker
                .wait_or_bind_batch_file(10, 5001, Duration::from_secs(2))
                .await
        }
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    let root_path_1 = tracker
        .on_batch_start(10, Some(1001), "项目资料", dest_handle_1)
        .expect("on_batch_start 10");
    assert!(root_path_1.exists() && root_path_1.is_dir());

    let bound_handle = early_waiter
        .await
        .expect("waiter joined")
        .expect("early offer admitted");
    assert_eq!(bound_handle.path(), root_path_1);

    // 2. BatchComplete arrives BEFORE the final file reaches terminal state.
    tracker
        .on_batch_dir(10, &["docs".into(), "specs".into()])
        .expect("create nested batch dir");
    assert!(root_path_1.join("docs").join("specs").is_dir());

    let skipped = vec![SkippedEntry {
        relative_path: "bad_link".to_string(),
        reason: "symlink skipped".to_string(),
    }];
    let premature = tracker.on_batch_complete(10, 1, 1, skipped.clone());
    assert!(
        premature.is_none(),
        "batch must NOT complete before final file finishes"
    );
    assert!(
        registry.lock().unwrap().is_pending(1001),
        "request 1001 must stay active until batch finishes"
    );

    let summary = tracker
        .on_batch_file_terminal(
            10,
            5001,
            TransferItemState::Completed(root_path_1.join("docs").join("readme.md")),
        )
        .expect("batch must finalize when final file reaches terminal state");
    assert_eq!(summary.batch_id, 10);
    assert_eq!(summary.request_id, Some(1001));
    assert_eq!(summary.root_path, root_path_1);
    assert_eq!(summary.completed_files, 1);
    assert_eq!(summary.failed_files, 0);
    assert_eq!(summary.cancelled_files, 0);
    assert_eq!(summary.declared_dirs, 1);
    assert_eq!(summary.skipped_entries, skipped);
    assert!(
        !registry.lock().unwrap().is_pending(1001),
        "request 1001 must be retired after batch completes"
    );

    // Replaying BatchStart for an already-completed batch_id must be rejected.
    let replay_policy =
        AllowedRootsPolicy::new(vec![dest_dir.clone()], dest_dir.clone()).expect("replay policy");
    let replay_handle = replay_policy
        .open_authorized_dir_handle(None)
        .expect("replay handle");
    assert!(
        matches!(
            tracker.on_batch_start(10, None, "replayed_batch", replay_handle),
            Err(TransferError::InvalidState(_))
        ),
        "completed batch_id must not be accepted again"
    );

    // 3. Batch rejection wakes early waiter immediately and retires pending request authorization.
    registry
        .lock()
        .unwrap()
        .register(1002, dest_dir.clone(), DownloadKind::FolderBatch)
        .expect("register req 1002");
    let _dest_handle_2 = registry
        .lock()
        .unwrap()
        .bind_batch(1002, 20)
        .expect("bind batch 20");

    let rejected_waiter = tokio::spawn({
        let tracker = tracker.clone();
        async move {
            tracker
                .wait_or_bind_batch_file(20, 5002, Duration::from_secs(5))
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    tracker.on_batch_rejected(20);
    let rej_res = tokio::time::timeout(Duration::from_millis(500), rejected_waiter)
        .await
        .expect("rejected waiter must wake promptly")
        .expect("waiter joined");
    assert!(rej_res.is_err(), "rejected batch waiter must fail");
    assert!(
        !registry.lock().unwrap().is_pending(1002),
        "request 1002 must be retired on batch rejection"
    );

    // 4. Pure empty directory tree with 0 files completes immediately on BatchComplete and handles collision-safe root name.
    registry
        .lock()
        .unwrap()
        .register(1003, dest_dir.clone(), DownloadKind::FolderBatch)
        .expect("register req 1003");
    let dest_handle_3 = registry
        .lock()
        .unwrap()
        .bind_batch(1003, 30)
        .expect("bind batch 30");

    // Reuse same root folder name "项目资料" -> must create collision-safe "项目资料 (1)".
    let root_path_3 = tracker
        .on_batch_start(30, Some(1003), "项目资料", dest_handle_3)
        .expect("on_batch_start 30");
    assert_ne!(root_path_3, root_path_1);
    assert!(
        root_path_3
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("(1)"),
        "expected collision-safe suffix (1), got {root_path_3:?}"
    );

    tracker
        .on_batch_dir(30, &["a".into(), "b".into(), "empty".into()])
        .expect("create nested empty dir");
    assert!(root_path_3.join("a").join("b").join("empty").is_dir());

    let empty_summary = tracker
        .on_batch_complete(30, 0, 1, vec![])
        .expect("0-file pure empty dir batch must complete on BatchComplete");
    assert_eq!(empty_summary.completed_files, 0);
    assert_eq!(empty_summary.declared_dirs, 1);
    assert!(!registry.lock().unwrap().is_pending(1003));

    // 5. Batch cancellation propagates to child transfer tokens and retires authorization.
    registry
        .lock()
        .unwrap()
        .register(1004, dest_dir, DownloadKind::FolderBatch)
        .expect("register req 1004");
    let dest_handle_4 = registry
        .lock()
        .unwrap()
        .bind_batch(1004, 40)
        .expect("bind batch 40");
    let _ = tracker
        .on_batch_start(40, Some(1004), "cancel_me", dest_handle_4)
        .expect("start batch 40");
    let _ = tracker
        .wait_or_bind_batch_file(40, 6001, Duration::from_secs(1))
        .await
        .expect("bind file 6001");
    let file_tok = tracker
        .token_for_transfer(6001)
        .expect("transfer token exists");
    assert!(!file_tok.is_cancelled());
    tracker.cancel_batch(40);
    assert!(file_tok.is_cancelled());
    assert!(!registry.lock().unwrap().is_pending(1004));
}

#[tokio::test]
async fn loopback_quic_transfers_single_file_and_enforces_shared_3_stream_budget_across_both_directions() {
    let (ta, tb, conn_host, conn_ctrl, _da, _db) = setup_loopback_quic().await;

    let src_dir = tempdir().expect("src tempdir");
    let host_recv_dir = tempdir().expect("host recv tempdir");
    let ctrl_recv_dir = tempdir().expect("ctrl recv tempdir");

    // --- Part A: Single multi-chunk file transfer with progress events & SHA-256 verification ---
    let big_payload: Vec<u8> = (0..(700 * 1024))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let expected_sha: [u8; 32] = Sha256::digest(&big_payload).into();
    let src_file_path = src_dir.path().join("设计方案.pdf");
    std::fs::write(&src_file_path, &big_payload).expect("write source file");

    let host_policy = AllowedRootsPolicy::new(
        vec![host_recv_dir.path().to_path_buf()],
        host_recv_dir.path().to_path_buf(),
    )
    .expect("host policy");
    let host_dest = host_policy
        .open_authorized_dir_handle(None)
        .expect("host dest");

    let (rx_prog_tx, mut rx_prog_rx) = mpsc::channel::<TransferProgressEvent>(64);
    let (tx_prog_tx, mut tx_prog_rx) = mpsc::channel::<TransferProgressEvent>(64);

    let recv_task = tokio::spawn({
        let conn_host = conn_host.clone();
        async move {
            let (kind, send, mut recv) = conn_host.accept_typed_bi().await.expect("accept bi");
            assert_eq!(kind, StreamKind::FileTransfer);
            let offer: FileOffer = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read offer");
            TransferEngine::receive_file_stream(
                send,
                recv,
                offer,
                host_dest,
                CancellationToken::new(),
                Some(rx_prog_tx),
            )
            .await
            .expect("receive single file")
        }
    });

    let offer = FileOffer {
        transfer_id: 1,
        request_id: None,
        batch_id: None,
        target_dir: None,
        relative_segments: vec!["设计方案.pdf".to_string()],
        total_size: big_payload.len() as u64,
        direction: TransferDirection::Upload,
    };
    let send_file = std::fs::File::open(&src_file_path).expect("open src file");
    let sent_sha = TransferEngine::send_file_stream(
        &conn_ctrl,
        offer,
        send_file,
        CancellationToken::new(),
        Some(tx_prog_tx),
    )
    .await
    .expect("send single file");
    assert_eq!(sent_sha, expected_sha);

    let published_path = recv_task.await.expect("recv task joined");
    let received_bytes = std::fs::read(&published_path).expect("read published file");
    assert_eq!(received_bytes, big_payload);

    let mut saw_tx_completed = false;
    while let Ok(ev) = tx_prog_rx.try_recv() {
        if matches!(ev.state, TransferItemState::Completed(_)) {
            saw_tx_completed = true;
        }
    }
    let mut saw_rx_completed = false;
    while let Ok(ev) = rx_prog_rx.try_recv() {
        if matches!(ev.state, TransferItemState::Completed(_)) {
            saw_rx_completed = true;
        }
    }
    assert!(saw_tx_completed, "sender must emit Completed progress event");
    assert!(saw_rx_completed, "receiver must emit Completed progress event");

    // --- Part B: Shared 3-stream budget across BOTH directions over real QUIC Control Stream ---
    let (host_ctrl_tx, mut host_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (ctrl_ctrl_tx, mut ctrl_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();

    let host_slots = TransferSlotCoordinator::new_authority(3, host_ctrl_tx);
    let ctrl_slots = TransferSlotCoordinator::new_requester(3, ctrl_ctrl_tx);

    // Open StreamKind::Control bi-stream to relay TransferSlotRequest/Grant/Release messages.
    let accept_ctrl = tokio::spawn({
        let conn_host = conn_host.clone();
        async move {
            let (kind, send, recv) = conn_host
                .accept_typed_bi()
                .await
                .expect("accept control bi");
            assert_eq!(kind, StreamKind::Control);
            (send, recv)
        }
    });
    let (mut ctrl_send, mut ctrl_recv) = conn_ctrl
        .open_typed_bi(StreamKind::Control)
        .await
        .expect("open control bi");
    let (mut host_send, mut host_recv) = accept_ctrl.await.expect("accept control joined");

    let stop_pump = CancellationToken::new();

    // Pump ControlMessages host -> controller.
    let pump_h2c = tokio::spawn({
        let stop = stop_pump.clone();
        async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    msg = host_ctrl_rx.recv() => {
                        let Some(msg) = msg else { break; };
                        if write_framed_async(&mut host_send, &msg, MAX_CONTROL_FRAME_BYTES).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    // Pump ControlMessages controller -> host.
    let pump_c2h = tokio::spawn({
        let stop = stop_pump.clone();
        async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    msg = ctrl_ctrl_rx.recv() => {
                        let Some(msg) = msg else { break; };
                        if write_framed_async(&mut ctrl_send, &msg, MAX_CONTROL_FRAME_BYTES).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    // Host control reader feeding TransferSlotCoordinator.
    let read_host_ctrl = tokio::spawn({
        let host_slots = host_slots.clone();
        let stop = stop_pump.clone();
        async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    res = read_framed_async::<_, ControlMessage>(&mut host_recv, MAX_CONTROL_FRAME_BYTES) => {
                        match res {
                            Ok(ControlMessage::TransferSlotRequest { transfer_id }) => {
                                host_slots.on_remote_slot_request(transfer_id);
                            }
                            Ok(ControlMessage::TransferSlotRelease { transfer_id }) => {
                                host_slots.on_remote_slot_release(transfer_id);
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    });
    // Controller control reader feeding TransferSlotCoordinator.
    let read_ctrl_ctrl = tokio::spawn({
        let ctrl_slots = ctrl_slots.clone();
        let stop = stop_pump.clone();
        async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    res = read_framed_async::<_, ControlMessage>(&mut ctrl_recv, MAX_CONTROL_FRAME_BYTES) => {
                        match res {
                            Ok(ControlMessage::TransferSlotGrant { transfer_id }) => {
                                ctrl_slots.on_slot_grant(transfer_id);
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    });

    // --- Deterministic 2-upload + 1-download saturation check: 4th mixed-direction queues until release ---
    let hold_up_1 = ctrl_slots
        .acquire_local(9001, &CancellationToken::new())
        .await
        .expect("slot upload 1");
    let hold_up_2 = ctrl_slots
        .acquire_local(9002, &CancellationToken::new())
        .await
        .expect("slot upload 2");
    let hold_dl_1 = host_slots
        .acquire_local(9003, &CancellationToken::new())
        .await
        .expect("slot download 1");
    assert_eq!(host_slots.active_slots(), 3);

    let fourth_cancel = CancellationToken::new();
    let mut fourth_fut = Box::pin(host_slots.acquire_local(9004, &fourth_cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut fourth_fut)
            .await
            .is_err(),
        "4th mixed-direction stream must queue while 2 uploads + 1 download hold all 3 slots"
    );

    drop(hold_up_1);
    let hold_dl_2 = tokio::time::timeout(Duration::from_secs(2), fourth_fut)
        .await
        .expect("4th stream must acquire promptly after upload 1 releases")
        .expect("4th slot granted");
    drop(hold_up_2);
    drop(hold_dl_1);
    drop(hold_dl_2);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(host_slots.active_slots(), 0);

    // Spawn incoming FileTransfer acceptors on BOTH Host (receives 3 uploads) and Controller (receives 3 downloads).
    let active_streams = Arc::new(AtomicUsize::new(0));
    let peak_streams = Arc::new(AtomicUsize::new(0));

    let host_accept_files = tokio::spawn({
        let conn_host = conn_host.clone();
        let host_dest = host_policy
            .open_authorized_dir_handle(None)
            .expect("host dest 2");
        async move {
            let mut handles = Vec::new();
            for _ in 0..3 {
                let (kind, send, mut recv) =
                    conn_host.accept_typed_bi().await.expect("host accept upload");
                assert_eq!(kind, StreamKind::FileTransfer);
                let dest = host_dest.clone();
                handles.push(tokio::spawn(async move {
                    let offer: FileOffer = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .expect("read upload offer");
                    TransferEngine::receive_file_stream(
                        send,
                        recv,
                        offer,
                        dest,
                        CancellationToken::new(),
                        None,
                    )
                    .await
                    .expect("receive upload")
                }));
            }
            for h in handles {
                let path = h.await.expect("upload receiver join");
                assert!(path.exists());
            }
        }
    });

    let ctrl_policy = AllowedRootsPolicy::new(
        vec![ctrl_recv_dir.path().to_path_buf()],
        ctrl_recv_dir.path().to_path_buf(),
    )
    .expect("ctrl policy");
    let ctrl_accept_files = tokio::spawn({
        let conn_ctrl = conn_ctrl.clone();
        let ctrl_dest = ctrl_policy
            .open_authorized_dir_handle(None)
            .expect("ctrl dest");
        async move {
            let mut handles = Vec::new();
            for _ in 0..3 {
                let (kind, send, mut recv) = conn_ctrl
                    .accept_typed_bi()
                    .await
                    .expect("ctrl accept download");
                assert_eq!(kind, StreamKind::FileTransfer);
                let dest = ctrl_dest.clone();
                handles.push(tokio::spawn(async move {
                    let offer: FileOffer = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .expect("read download offer");
                    TransferEngine::receive_file_stream(
                        send,
                        recv,
                        offer,
                        dest,
                        CancellationToken::new(),
                        None,
                    )
                    .await
                    .expect("receive download")
                }));
            }
            for h in handles {
                let path = h.await.expect("download receiver join");
                assert!(path.exists());
            }
        }
    });

    // Launch 3 uploads (Controller -> Host) and 3 downloads (Host -> Controller) simultaneously!
    let mut sender_tasks = Vec::new();
    for i in 0u64..3 {
        // Upload task
        let up_path = src_dir.path().join(format!("upload-{i}.bin"));
        let up_bytes = vec![(i as u8).wrapping_add(10); 128 * 1024];
        std::fs::write(&up_path, &up_bytes).expect("write upload src");
        let conn_ctrl = conn_ctrl.clone();
        let ctrl_slots = ctrl_slots.clone();
        let active = Arc::clone(&active_streams);
        let peak = Arc::clone(&peak_streams);
        sender_tasks.push(tokio::spawn(async move {
            let transfer_id = 100 + i;
            let _permit = ctrl_slots
                .acquire_local(transfer_id, &CancellationToken::new())
                .await
                .expect("acquire upload slot");
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(45)).await;
            let file = std::fs::File::open(&up_path).expect("open upload src");
            let offer = FileOffer {
                transfer_id,
                request_id: None,
                batch_id: None,
                target_dir: None,
                relative_segments: vec![format!("upload-{i}.bin")],
                total_size: up_bytes.len() as u64,
                direction: TransferDirection::Upload,
            };
            let sha = TransferEngine::send_file_stream(
                &conn_ctrl,
                offer,
                file,
                CancellationToken::new(),
                None,
            )
            .await
            .expect("send upload");
            active.fetch_sub(1, Ordering::SeqCst);
            assert_eq!(sha, <[u8; 32]>::from(Sha256::digest(&up_bytes)));
        }));

        // Download task
        let dl_path = src_dir.path().join(format!("download-{i}.bin"));
        let dl_bytes = vec![(i as u8).wrapping_add(50); 128 * 1024];
        std::fs::write(&dl_path, &dl_bytes).expect("write download src");
        let conn_host = conn_host.clone();
        let host_slots = host_slots.clone();
        let active = Arc::clone(&active_streams);
        let peak = Arc::clone(&peak_streams);
        sender_tasks.push(tokio::spawn(async move {
            let transfer_id = 200 + i;
            let _permit = host_slots
                .acquire_local(transfer_id, &CancellationToken::new())
                .await
                .expect("acquire download slot");
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(45)).await;
            let file = std::fs::File::open(&dl_path).expect("open download src");
            let offer = FileOffer {
                transfer_id,
                request_id: None,
                batch_id: None,
                target_dir: None,
                relative_segments: vec![format!("download-{i}.bin")],
                total_size: dl_bytes.len() as u64,
                direction: TransferDirection::Download,
            };
            let sha = TransferEngine::send_file_stream(
                &conn_host,
                offer,
                file,
                CancellationToken::new(),
                None,
            )
            .await
            .expect("send download");
            active.fetch_sub(1, Ordering::SeqCst);
            assert_eq!(sha, <[u8; 32]>::from(Sha256::digest(&dl_bytes)));
        }));
    }

    for task in sender_tasks {
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("transfer task must not deadlock")
            .expect("sender task joined");
    }
    host_accept_files.await.expect("host file acceptors joined");
    ctrl_accept_files.await.expect("ctrl file acceptors joined");

    let observed_peak = peak_streams.load(Ordering::SeqCst);
    assert!(
        observed_peak <= 3,
        "shared budget violated: observed {observed_peak} concurrent streams > 3"
    );
    assert_eq!(
        observed_peak, 3,
        "expected mixed-direction transfers to utilize all 3 slots, got peak {observed_peak}"
    );
    assert_eq!(active_streams.load(Ordering::SeqCst), 0);

    // Wait briefly for final TransferSlotRelease to reach Authority.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(host_slots.active_slots(), 0);

    stop_pump.cancel();
    let _ = tokio::join!(pump_h2c, pump_c2h, read_host_ctrl, read_ctrl_ctrl);

    conn_ctrl.close(0, b"done");
    ta.close();
    tb.close();
}

#[tokio::test]
async fn send_file_stream_emits_terminal_failed_progress_on_mid_stream_error() {
    let (ta, tb, conn_host, conn_ctrl, _da, _db) = setup_loopback_quic().await;
    let src_dir = tempdir().expect("src tempdir");

    // Large payload so sender enters Active streaming and hits peer reset mid-write/finish.
    let payload = vec![0xABu8; 2 * 1024 * 1024];
    let src_path = src_dir.path().join("interrupted.bin");
    std::fs::write(&src_path, &payload).expect("write src");

    let peer_task = tokio::spawn({
        let conn_host = conn_host.clone();
        async move {
            let (kind, mut send, mut recv) = conn_host.accept_typed_bi().await.expect("accept bi");
            assert_eq!(kind, StreamKind::FileTransfer);
            let _offer: FileOffer = read_framed_async(&mut recv, MAX_CONTROL_FRAME_BYTES)
                .await
                .expect("read offer");
            write_framed_async(
                &mut send,
                &FileAccept {
                    accepted: true,
                    reject_reason: None,
                },
                MAX_CONTROL_FRAME_BYTES,
            )
            .await
            .expect("write accept");
            // Read one partial chunk so sender is actively streaming, then abruptly abort both directions.
            let mut probe = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut recv, &mut probe).await;
            let _ = recv.stop(99u32.into());
            let _ = send.reset(99u32.into());
        }
    });

    let (prog_tx, mut prog_rx) = mpsc::channel::<TransferProgressEvent>(64);
    let offer = FileOffer {
        transfer_id: 777,
        request_id: None,
        batch_id: None,
        target_dir: None,
        relative_segments: vec!["interrupted.bin".to_string()],
        total_size: payload.len() as u64,
        direction: TransferDirection::Upload,
    };
    let file = std::fs::File::open(&src_path).expect("open src");
    let res = TransferEngine::send_file_stream(
        &conn_ctrl,
        offer,
        file,
        CancellationToken::new(),
        Some(prog_tx),
    )
    .await;
    assert!(res.is_err(), "mid-stream peer abort must fail send_file_stream");
    peer_task.await.expect("peer task joined");

    let mut events = Vec::new();
    while let Ok(ev) = prog_rx.try_recv() {
        events.push(ev);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e.state, TransferItemState::Active)),
        "expected Active progress event before failure: {events:?}"
    );
    assert!(
        matches!(
            events.last().map(|e| &e.state),
            Some(TransferItemState::Failed(_))
        ),
        "expected terminal Failed progress event on mid-stream error, got: {events:?}"
    );

    conn_ctrl.close(0, b"done");
    ta.close();
    tb.close();
}

#[tokio::test]
async fn slot_coordinator_future_drop_after_grant_never_leaks_slots() {
    // 1. Authority role: drop acquire_local future AFTER grant_ready moves transfer_id into local_active
    //    and signals the oneshot, BEFORE the future is polled again to build TransferSlotPermit.
    let (auth_ctrl_tx, mut auth_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let authority = TransferSlotCoordinator::new_authority(1, auth_ctrl_tx);
    let cancel = CancellationToken::new();

    // Hold the single shared slot via a remote peer request so local_semaphore still permits
    // acquire_local(2) to register directly in Authority's wait_queue.
    authority.on_remote_slot_request(1);
    assert_eq!(
        auth_ctrl_rx.try_recv().expect("remote slot 1 granted"),
        ControlMessage::TransferSlotGrant { transfer_id: 1 }
    );
    assert_eq!(authority.active_slots(), 1);

    let mut fut2 = Box::pin(authority.acquire_local(2, &cancel));
    // Poll fut2 until it registers in Authority's wait_queue.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fut2)
            .await
            .is_err(),
        "fut2 must stay pending while remote transfer 1 holds the only slot"
    );

    // Releasing remote transfer 1 runs grant_ready() -> inserts 2 into local_active and signals fut2's oneshot.
    authority.on_remote_slot_release(1);
    assert_eq!(
        authority.active_slots(),
        1,
        "grant_ready should have moved transfer_id=2 into local_active"
    );

    // Drop fut2 WITHOUT polling it again -> PendingSlotGuard must release transfer_id=2 immediately!
    drop(fut2);
    assert_eq!(
        authority.active_slots(),
        0,
        "dropping granted-but-unpolled authority acquire_local future must not leak slot"
    );

    // Subsequent acquisition must succeed immediately without deadlocking.
    let permit3 = tokio::time::timeout(Duration::from_millis(200), authority.acquire_local(3, &cancel))
        .await
        .expect("slot 3 must not deadlock after dropped future")
        .expect("slot 3 acquired");
    drop(permit3);
    assert_eq!(authority.active_slots(), 0);

    // 2. Requester role: drop acquire_local future AFTER on_slot_grant inserts transfer_id into
    //    active_remote_grants and signals the oneshot, BEFORE the future is polled again.
    let (req_ctrl_tx, mut req_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let requester = TransferSlotCoordinator::new_requester(1, req_ctrl_tx);

    let mut fut_req = Box::pin(requester.acquire_local(10, &cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fut_req)
            .await
            .is_err(),
        "fut_req must stay pending until TransferSlotGrant arrives"
    );
    assert_eq!(
        req_ctrl_rx.try_recv().expect("TransferSlotRequest emitted"),
        ControlMessage::TransferSlotRequest { transfer_id: 10 }
    );

    // Deliver grant while fut_req is suspended.
    requester.on_slot_grant(10);
    assert_eq!(
        requester.active_slots(),
        1,
        "on_slot_grant should have recorded active grant for transfer_id=10"
    );

    // Drop fut_req WITHOUT polling it again -> PendingSlotGuard must clear active_remote_grants AND emit release!
    drop(fut_req);
    assert_eq!(
        requester.active_slots(),
        0,
        "dropping granted-but-unpolled requester acquire_local future must not leak slot"
    );
    assert_eq!(
        req_ctrl_rx.try_recv().expect("TransferSlotRelease emitted on drop"),
        ControlMessage::TransferSlotRelease { transfer_id: 10 }
    );
}

#[test]
fn batch_tracker_isolates_overlapping_upload_and_download_standalone_tokens() {
    let tracker = BatchTracker::new();
    let upload_tok = CancellationToken::new();
    let download_tok = CancellationToken::new();

    tracker.register_standalone_transfer(TransferDirection::Upload, 1, upload_tok.clone());
    tracker.register_standalone_transfer(TransferDirection::Download, 1, download_tok.clone());

    assert!(tracker
        .token_for_standalone(TransferDirection::Upload, 1)
        .is_some());
    assert!(tracker
        .token_for_standalone(TransferDirection::Download, 1)
        .is_some());

    // Cancelling Upload 1 MUST cancel ONLY Upload 1 and leave Download 1 uncancelled.
    tracker.cancel_transfer_for_direction(TransferDirection::Upload, 1);
    assert!(upload_tok.is_cancelled());
    assert!(!download_tok.is_cancelled());

    // Removing Upload 1 MUST NOT remove Download 1, which remains cancellable.
    tracker.remove_standalone_transfer(TransferDirection::Upload, 1);
    assert!(tracker
        .token_for_standalone(TransferDirection::Upload, 1)
        .is_none());
    assert!(tracker
        .token_for_standalone(TransferDirection::Download, 1)
        .is_some());
    assert!(!download_tok.is_cancelled());

    tracker.cancel_transfer(1);
    assert!(download_tok.is_cancelled());

    tracker.remove_standalone_transfer(TransferDirection::Download, 1);
    assert!(tracker.token_for_transfer(1).is_none());
}

#[tokio::test]
async fn slot_coordinator_claim_incoming_slot_enforces_authority_grants_and_requester_budget() {
    // 1. Authority (Host receiving Upload): rejects ungranted ID, accepts granted ID once,
    //    rejects duplicate claim, and holds slot across early on_remote_slot_release until guard drops.
    let (auth_ctrl_tx, mut auth_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let authority = TransferSlotCoordinator::new_authority(1, auth_ctrl_tx);
    let cancel = CancellationToken::new();

    assert!(
        authority.claim_incoming_slot(42).is_none(),
        "Authority must reject ungranted incoming transfer_id"
    );

    authority.on_remote_slot_request(42);
    assert_eq!(
        auth_ctrl_rx.try_recv().expect("remote slot 42 granted"),
        ControlMessage::TransferSlotGrant { transfer_id: 42 }
    );
    assert_eq!(authority.active_slots(), 1);

    let guard_42 = authority
        .claim_incoming_slot(42)
        .expect("granted incoming transfer_id 42 must succeed");
    assert!(
        authority.claim_incoming_slot(42).is_none(),
        "duplicate incoming claim for transfer_id 42 must be rejected"
    );

    let mut fut_local = Box::pin(authority.acquire_local(44, &cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fut_local)
            .await
            .is_err(),
        "local transfer 44 must wait while claimed remote slot 42 is active"
    );

    // Early TransferSlotRelease while receive stream guard is still held MUST NOT free the slot!
    authority.on_remote_slot_release(42);
    assert_eq!(authority.active_slots(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut fut_local)
            .await
            .is_err(),
        "slot 42 must stay held until IncomingSlotClaimGuard drops"
    );

    // Re-requesting 42 while claim guard is still held must also not re-grant.
    authority.on_remote_slot_request(42);
    assert!(auth_ctrl_rx.try_recv().is_err());

    // Dropping IncomingSlotClaimGuard releases slot 42 and immediately grants queued local transfer 44.
    drop(guard_42);
    let permit_44 = tokio::time::timeout(Duration::from_millis(200), fut_local)
        .await
        .expect("queued transfer 44 must acquire promptly after IncomingSlotClaimGuard drops")
        .expect("local slot 44 acquired");
    assert_eq!(authority.active_slots(), 1);
    drop(permit_44);
    assert_eq!(authority.active_slots(), 0);

    // 2. Requester (Controller receiving Download): rejects 4th concurrent incoming stream when 3 slots active.
    let (req_ctrl_tx, mut req_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let requester = TransferSlotCoordinator::new_requester(3, req_ctrl_tx);

    let dl_2 = requester
        .claim_incoming_slot(2)
        .expect("incoming slot 2 (1/3)");
    let dl_4 = requester
        .claim_incoming_slot(4)
        .expect("incoming slot 4 (2/3)");
    let dl_6 = requester
        .claim_incoming_slot(6)
        .expect("incoming slot 6 (3/3)");
    assert_eq!(requester.active_slots(), 3);
    assert!(
        requester.claim_incoming_slot(2).is_none(),
        "duplicate claim on Requester must be rejected"
    );
    assert!(
        requester.claim_incoming_slot(8).is_none(),
        "4th concurrent incoming stream on Requester must be rejected when 3 slots active"
    );

    drop(dl_2);
    assert_eq!(
        req_ctrl_rx.try_recv().expect("TransferSlotRelease 2 on drop"),
        ControlMessage::TransferSlotRelease { transfer_id: 2 }
    );
    assert_eq!(requester.active_slots(), 2);
    let dl_8 = requester
        .claim_incoming_slot(8)
        .expect("slot 8 succeeds once slot 2 drops");
    assert_eq!(requester.active_slots(), 3);
    drop(dl_4);
    drop(dl_6);
    drop(dl_8);
    for expected_tid in [4u64, 6, 8] {
        assert_eq!(
            req_ctrl_rx.try_recv().expect("TransferSlotRelease on drop"),
            ControlMessage::TransferSlotRelease {
                transfer_id: expected_tid
            }
        );
    }
    assert_eq!(requester.active_slots(), 0);

    // Mixed direction on Requester: 1 active upload grant + 2 incoming downloads = 3 -> 4th incoming rejected.
    let mut up_fut = Box::pin(requester.acquire_local(1, &cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut up_fut)
            .await
            .is_err()
    );
    assert_eq!(
        req_ctrl_rx.try_recv().expect("TransferSlotRequest 1"),
        ControlMessage::TransferSlotRequest { transfer_id: 1 }
    );
    requester.on_slot_grant(1);
    let up_permit = up_fut.await.expect("upload permit 1");

    let dl_10 = requester
        .claim_incoming_slot(10)
        .expect("incoming slot 10 (2/3)");
    let dl_12 = requester
        .claim_incoming_slot(12)
        .expect("incoming slot 12 (3/3)");
    assert_eq!(requester.active_slots(), 3);
    assert!(
        requester.claim_incoming_slot(14).is_none(),
        "4th concurrent mixed-direction stream on Requester must be rejected"
    );

    drop(dl_10);
    drop(dl_12);
    drop(up_permit);
    assert_eq!(requester.active_slots(), 0);
}

#[tokio::test]
async fn slot_coordinator_authority_holds_download_slot_until_receiver_release_even_on_sender_abort() {
    let (auth_ctrl_tx, _auth_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let (req_ctrl_tx, mut req_ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let authority = TransferSlotCoordinator::new_authority(3, auth_ctrl_tx);
    let requester = TransferSlotCoordinator::new_requester(3, req_ctrl_tx);
    let cancel = CancellationToken::new();

    // Acquire all 3 shared slots on Authority for Downloads 2, 4, 6 and claim on Requester.
    let p2 = authority.acquire_local(2, &cancel).await.expect("p2");
    let p4 = authority.acquire_local(4, &cancel).await.expect("p4");
    let p6 = authority.acquire_local(6, &cancel).await.expect("p6");
    p2.mark_offered_to_peer();
    p4.mark_offered_to_peer();
    p6.mark_offered_to_peer();

    let g2 = requester.claim_incoming_slot(2).expect("g2");
    let g4 = requester.claim_incoming_slot(4).expect("g4");
    let g6 = requester.claim_incoming_slot(6).expect("g6");
    assert_eq!(authority.active_slots(), 3);
    assert_eq!(requester.active_slots(), 3);

    // Queue Download 8 on Authority.
    let mut fut_8 = Box::pin(authority.acquire_local(8, &cancel));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut fut_8)
            .await
            .is_err(),
        "Download 8 must queue at capacity 3"
    );

    // Sender aborts/drops TransferSlotPermit(2) BEFORE Requester drops IncomingSlotClaimGuard(2).
    drop(p2);
    assert_eq!(
        authority.active_slots(),
        3,
        "Authority MUST keep slot 2 reserved until Requester sends TransferSlotRelease(2)"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut fut_8)
            .await
            .is_err(),
        "Download 8 must NOT start before Controller retires IncomingSlotClaimGuard(2)"
    );
    assert!(req_ctrl_rx.try_recv().is_err());

    // Now Requester finishes unwinding and drops IncomingSlotClaimGuard(2) -> emits TransferSlotRelease(2).
    drop(g2);
    let rel = req_ctrl_rx
        .try_recv()
        .expect("Requester must emit TransferSlotRelease(2) on IncomingSlotClaimGuard drop");
    assert_eq!(rel, ControlMessage::TransferSlotRelease { transfer_id: 2 });
    assert_eq!(requester.active_slots(), 2);

    // Relay TransferSlotRelease(2) to Authority -> Download 8 acquires immediately and Requester claims it.
    authority.on_remote_slot_release(2);
    let p8 = tokio::time::timeout(Duration::from_millis(200), fut_8)
        .await
        .expect("Download 8 must acquire immediately after TransferSlotRelease(2)")
        .expect("p8");
    p8.mark_offered_to_peer();
    let g8 = requester
        .claim_incoming_slot(8)
        .expect("Requester must accept Download 8 cleanly without CapacityExceeded");
    assert_eq!(authority.active_slots(), 3);
    assert_eq!(requester.active_slots(), 3);

    // Verify clear_awaiting_receiver_release() frees a slot immediately when peer rejects pre-claim.
    p8.clear_awaiting_receiver_release();
    drop(g8);
    drop(p8);
    assert_eq!(authority.active_slots(), 2);

    drop(g4);
    drop(g6);
    while let Ok(ControlMessage::TransferSlotRelease { transfer_id }) = req_ctrl_rx.try_recv() {
        authority.on_remote_slot_release(transfer_id);
    }
    drop(p4);
    drop(p6);
    assert_eq!(authority.active_slots(), 0);
}
