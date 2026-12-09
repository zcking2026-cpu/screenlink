use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use sl_identity::DeviceIdentity;
use sl_protocol::{
    DiscoveryBeacon, OsKind, StreamKind, DEFAULT_QUIC_PORT, PROTOCOL_VERSION,
};
use sl_transport::{
    decode_discovery_beacon, encode_discovery_beacon, AggregateFilePacer, DiscoveredPeer,
    DiscoveryTable, LanDiscoveryService, QuicTransport, QuicTransportConfig, SharedLinkLimiter,
    DISCOVERY_INTERVAL_MS, DISCOVERY_TTL_MS, PRIORITY_CLIPBOARD, PRIORITY_CONTROL, PRIORITY_FILE,
    PRIORITY_VIDEO,
};
use tempfile::tempdir;

#[tokio::test]
async fn quic_mtls_loopback_authenticates_spki_and_typed_stream_dispatch() {
    assert_eq!(PRIORITY_CONTROL, 10);
    assert_eq!(PRIORITY_CLIPBOARD, 5);
    assert_eq!(PRIORITY_VIDEO, 3);
    assert_eq!(PRIORITY_FILE, -10);

    let default_cfg = QuicTransportConfig::default();
    assert_eq!(
        default_cfg.bind_addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_QUIC_PORT)
    );
    assert_eq!(default_cfg.shared_link_rate_limit_bps, None);

    let dir_a = tempdir().expect("tempdir a");
    let dir_b = tempdir().expect("tempdir b");
    let id_a = DeviceIdentity::load_or_generate(dir_a.path()).expect("identity a");
    let id_b = DeviceIdentity::load_or_generate(dir_b.path()).expect("identity b");
    assert_ne!(id_a.device_id, id_b.device_id);

    let loopback_cfg = QuicTransportConfig {
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        shared_link_rate_limit_bps: None,
    };

    let transport_a = QuicTransport::bind(loopback_cfg.clone(), &id_a).expect("bind a");
    let transport_b = QuicTransport::bind(loopback_cfg, &id_b).expect("bind b");

    let addr_b = transport_b.local_addr().expect("addr b");
    assert_ne!(addr_b.port(), 0);

    let accept_task = tokio::spawn({
        let transport_b = transport_b.clone();
        async move { transport_b.accept().await.expect("accepted connection on b") }
    });

    let conn_a = transport_a.connect(addr_b).await.expect("connect a -> b");
    let conn_b = accept_task.await.expect("accept task joined");

    assert_eq!(conn_a.peer_device_id(), &id_b.device_id);
    assert_eq!(conn_b.peer_device_id(), &id_a.device_id);
    assert_eq!(conn_a.remote_addr(), addr_b);
    assert!(conn_a.rtt_ms() >= 0.0);
    assert!(conn_a.shared_limiter().is_none());

    // Concurrently open Control, Clipboard, FileTransfer bi streams and VideoUni uni stream.
    let recv_bi_task = tokio::spawn({
        let conn_b = conn_b.clone();
        async move {
            let mut seen = HashSet::new();
            for _ in 0..3 {
                let (kind, mut send, mut recv) = conn_b
                    .accept_typed_bi()
                    .await
                    .expect("accept typed bi stream");
                assert!(seen.insert(kind), "duplicate stream kind accepted: {kind:?}");

                let payload = recv.read_to_end(1024).await.expect("read bi payload");
                let expected = match kind {
                    StreamKind::Control => b"control-req".as_slice(),
                    StreamKind::Clipboard => b"clipboard-req".as_slice(),
                    StreamKind::FileTransfer => b"file-req".as_slice(),
                    StreamKind::VideoUni | StreamKind::HwVideoUni => {
                        panic!("unexpected uni stream on bi stream")
                    }
                };
                assert_eq!(payload.as_slice(), expected);

                let reply = match kind {
                    StreamKind::Control => b"control-ack".as_slice(),
                    StreamKind::Clipboard => b"clipboard-ack".as_slice(),
                    StreamKind::FileTransfer => b"file-ack".as_slice(),
                    StreamKind::VideoUni | StreamKind::HwVideoUni => unreachable!(),
                };
                send.write_all(reply).await.expect("write bi reply");
                send.finish().expect("finish bi reply");
            }
            seen
        }
    });

    let recv_uni_task = tokio::spawn({
        let conn_b = conn_b.clone();
        async move {
            let (kind, mut recv) = conn_b
                .accept_typed_uni()
                .await
                .expect("accept typed uni stream");
            let payload = recv.read_to_end(1024).await.expect("read uni payload");
            (kind, payload)
        }
    });

    let open_bi = |conn: sl_transport::PeerConnection,
                   kind: StreamKind,
                   req: &'static [u8],
                   expected_ack: &'static [u8]| async move {
        let (mut send, mut recv) = conn.open_typed_bi(kind).await.expect("open typed bi");
        send.write_all(req).await.expect("write bi req");
        send.finish().expect("finish bi req");
        let ack = recv.read_to_end(1024).await.expect("read bi ack");
        assert_eq!(ack.as_slice(), expected_ack);
    };

    let open_uni = |conn: sl_transport::PeerConnection| async move {
        let mut send = conn
            .open_typed_uni(StreamKind::VideoUni)
            .await
            .expect("open typed uni");
        send.write_all(b"video-tile-frame")
            .await
            .expect("write uni frame");
        send.finish().expect("finish uni frame");
    };

    tokio::join!(
        open_bi(conn_a.clone(), StreamKind::Control, b"control-req", b"control-ack"),
        open_bi(
            conn_a.clone(),
            StreamKind::Clipboard,
            b"clipboard-req",
            b"clipboard-ack"
        ),
        open_bi(
            conn_a.clone(),
            StreamKind::FileTransfer,
            b"file-req",
            b"file-ack"
        ),
        open_uni(conn_a.clone()),
    );

    let seen_bi = recv_bi_task.await.expect("bi receiver joined");
    assert_eq!(seen_bi.len(), 3);
    assert!(seen_bi.contains(&StreamKind::Control));
    assert!(seen_bi.contains(&StreamKind::Clipboard));
    assert!(seen_bi.contains(&StreamKind::FileTransfer));

    let (uni_kind, uni_payload) = recv_uni_task.await.expect("uni receiver joined");
    assert_eq!(uni_kind, StreamKind::VideoUni);
    assert_eq!(uni_payload.as_slice(), b"video-tile-frame");

    // Exchange RFC 9221 datagrams in both directions.
    let dgram_a_to_b = Bytes::from_static(b"ptr:1280x720:seq=42");
    conn_a
        .send_datagram(dgram_a_to_b.clone())
        .expect("send datagram a -> b");
    let got_on_b = tokio::time::timeout(Duration::from_secs(2), conn_b.read_datagram())
        .await
        .expect("datagram b timeout")
        .expect("read datagram on b");
    assert_eq!(got_on_b, dgram_a_to_b);

    let dgram_b_to_a = Bytes::from_static(b"ptr-echo:ok");
    conn_b
        .send_datagram(dgram_b_to_a.clone())
        .expect("send datagram b -> a");
    let got_on_a = tokio::time::timeout(Duration::from_secs(2), conn_a.read_datagram())
        .await
        .expect("datagram a timeout")
        .expect("read datagram on a");
    assert_eq!(got_on_a, dgram_b_to_a);

    conn_a.close(0, b"done");
    tokio::time::timeout(Duration::from_secs(2), conn_b.closed())
        .await
        .expect("conn_b should observe close");

    transport_a.close();
    transport_b.close();
}

#[tokio::test]
async fn aggregate_file_pacer_throttles_under_rtt_inflation_and_interactive_activity() {
    let pacer = AggregateFilePacer::new(1_000_000);
    assert_eq!(pacer.effective_rate_bps(), 1_000_000);

    // Establish baseline RTT.
    pacer.update_rtt_sample(5.0);
    assert_eq!(pacer.effective_rate_bps(), 1_000_000);

    // Inflate RTT beyond base_rtt + 15ms -> budget should drop sharply.
    pacer.update_rtt_sample(25.0);
    let after_first_inflation = pacer.effective_rate_bps();
    assert!(
        after_first_inflation < 1_000_000,
        "expected RTT inflation to reduce rate, got {after_first_inflation}"
    );

    // Interactive activity cuts current ceiling to ~25% for 300ms.
    pacer.notify_interactive_activity();
    let during_interactive = pacer.effective_rate_bps();
    let expected_interactive = (after_first_inflation as f64 * 0.25).round() as u64;
    assert!(
        during_interactive.abs_diff(expected_interactive) <= 2,
        "expected interactive rate ~{expected_interactive}, got {during_interactive}"
    );

    // Wait past the 300ms interactive window -> rate returns to ceiling.
    tokio::time::sleep(Duration::from_millis(340)).await;
    let after_interactive = pacer.effective_rate_bps();
    assert_eq!(after_interactive, after_first_inflation);

    // Healthy RTT samples recover smoothly back to max rate without overshooting.
    let mut prev = after_interactive;
    for _ in 0..20 {
        pacer.update_rtt_sample(5.5);
        let cur = pacer.effective_rate_bps();
        assert!(cur >= prev, "recovery should be monotonic: {cur} < {prev}");
        assert!(cur <= 1_000_000, "recovery must not exceed max rate: {cur}");
        prev = cur;
    }
    assert_eq!(pacer.effective_rate_bps(), 1_000_000);

    // Verify async token bucket actually paces bytes according to effective rate.
    let paced = AggregateFilePacer::with_max_rate(200_000);
    let start = Instant::now();
    paced.acquire(40_000).await;
    let unthrottled_elapsed = start.elapsed();
    assert!(
        unthrottled_elapsed >= Duration::from_millis(140),
        "expected ~200ms pacing for 40KB at 200KB/s, got {unthrottled_elapsed:?}"
    );

    // Under interactive activity (rate ~50 KB/s), 15 KB should take ~300ms.
    paced.notify_interactive_activity();
    let start_interactive = Instant::now();
    paced.acquire(15_000).await;
    let interactive_elapsed = start_interactive.elapsed();
    assert!(
        interactive_elapsed >= Duration::from_millis(200),
        "expected throttled interactive acquire to take >=200ms, got {interactive_elapsed:?}"
    );
}

#[tokio::test]
async fn shared_link_limiter_paces_bandwidth_and_prioritizes_control() {
    // 1. Verify steady bandwidth pacing via acquire().
    let pacing_limiter = SharedLinkLimiter::new(200_000);
    let start = Instant::now();
    pacing_limiter.acquire(50_000).await;
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(180) && elapsed < Duration::from_millis(900),
        "expected ~250ms pacing for 50KB at 200KB/s, got {elapsed:?}"
    );

    // 2. Verify high-priority control packets preempt queued bulk file chunks.
    let limiter = Arc::new(SharedLinkLimiter::new(100_000)); // 100 KB/s
    let test_start = Instant::now();

    let bulk_1 = tokio::spawn({
        let limiter = Arc::clone(&limiter);
        async move {
            limiter.acquire_priority(40_000, false).await;
            Instant::now()
        }
    });
    let bulk_2 = tokio::spawn({
        let limiter = Arc::clone(&limiter);
        async move {
            limiter.acquire_priority(40_000, false).await;
            Instant::now()
        }
    });

    // Let bulk transfers establish backlog on the limiter.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let ctrl_start = Instant::now();
    limiter.acquire_priority(64, true).await;
    let ctrl_done = Instant::now();
    let ctrl_latency = ctrl_done.duration_since(ctrl_start);

    let bulk_1_done = bulk_1.await.expect("bulk_1 joined");
    let bulk_2_done = bulk_2.await.expect("bulk_2 joined");
    let total_bulk_elapsed = bulk_1_done.max(bulk_2_done).duration_since(test_start);

    assert!(
        ctrl_latency < Duration::from_millis(120),
        "high-priority control packet stalled behind bulk traffic: {ctrl_latency:?}"
    );
    assert!(
        ctrl_done < bulk_1_done && ctrl_done < bulk_2_done,
        "control packet must complete before both bulk transfers"
    );
    assert!(
        total_bulk_elapsed >= Duration::from_millis(650),
        "80KB of bulk traffic at 100KB/s should take ~800ms, got {total_bulk_elapsed:?}"
    );
}

#[tokio::test]
async fn discovery_beacon_encodes_decodes_and_expires_after_ttl() {
    assert_eq!(DISCOVERY_INTERVAL_MS, 2000);
    assert_eq!(DISCOVERY_TTL_MS, 7000);

    let beacon_a = DiscoveryBeacon {
        protocol_version: PROTOCOL_VERSION,
        device_id_prefix: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
        display_name: "Studio-Mac".to_string(),
        os_kind: OsKind::MacOS,
        quic_port: DEFAULT_QUIC_PORT,
        accepting_connections: true,
    };
    let beacon_b = DiscoveryBeacon {
        protocol_version: PROTOCOL_VERSION,
        device_id_prefix: [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01, 0x02],
        display_name: "Workstation-Win".to_string(),
        os_kind: OsKind::Windows,
        quic_port: 27895,
        accepting_connections: true,
    };

    // Round-trip encode/decode verification.
    let encoded = encode_discovery_beacon(&beacon_a).expect("encode beacon");
    let decoded = decode_discovery_beacon(&encoded).expect("decode beacon");
    assert_eq!(decoded, beacon_a);

    // Reject invalid magic / corrupted payloads.
    assert!(decode_discovery_beacon(b"BAD!").is_err());
    assert!(decode_discovery_beacon(&encoded[..encoded.len() - 1]).is_err());

    // Pure DiscoveryTable 7s TTL eviction verification.
    let mut table = DiscoveryTable::new();
    let addr_a: SocketAddr = "192.168.1.10:27890".parse().unwrap();
    let addr_b: SocketAddr = "192.168.1.20:27895".parse().unwrap();

    table.upsert(beacon_a.clone(), addr_a, 1_000);
    table.upsert(beacon_b.clone(), addr_b, 3_000);
    assert_eq!(table.list().len(), 2);

    // At 6999ms after beacon_a, both peers must remain live.
    table.prune_expired(7_999, DISCOVERY_TTL_MS);
    assert_eq!(table.list().len(), 2);

    // At 7000ms after beacon_a (TTL reached), beacon_a expires while beacon_b stays.
    table.prune_expired(8_000, DISCOVERY_TTL_MS);
    let remaining: Vec<DiscoveredPeer> = table.list();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].beacon, beacon_b);
    assert_eq!(remaining[0].addr, addr_b);
    assert_eq!(remaining[0].last_seen_unix_ms, 3_000);

    // Refresh beacon_b with updated state and verify replacement without duplication.
    let mut beacon_b_updated = beacon_b.clone();
    beacon_b_updated.accepting_connections = false;
    table.upsert(beacon_b_updated.clone(), addr_b, 9_500);
    let after_refresh = table.list();
    assert_eq!(after_refresh.len(), 1);
    assert!(!after_refresh[0].beacon.accepting_connections);
    assert_eq!(after_refresh[0].last_seen_unix_ms, 9_500);

    // After another 7s from 9_500, table becomes empty.
    table.prune_expired(16_500, DISCOVERY_TTL_MS);
    assert!(table.list().is_empty());

    // Verify LanDiscoveryService lifecycle (bind with SO_REUSEADDR, multi-instance same port, update_beacon, shutdown).
    let service_a = LanDiscoveryService::start(beacon_a.clone(), 0).expect("start discovery a");
    let shared_port = service_a.local_addr().port();
    assert_ne!(shared_port, 0);
    let service_b =
        LanDiscoveryService::start(beacon_b, shared_port).expect("start discovery b on shared port");

    let mut updated = beacon_a;
    updated.accepting_connections = false;
    service_a.update_beacon(updated);
    let _ = service_a.peers();
    let _ = service_b.peers();
    service_b.shutdown();
    service_a.shutdown();
}

#[tokio::test]
async fn quic_mtls_rejects_unauthenticated_client_and_wires_shared_limiter() {
    let dir_server = tempdir().expect("tempdir server");
    let dir_client = tempdir().expect("tempdir client");
    let id_server = DeviceIdentity::load_or_generate(dir_server.path()).expect("server id");
    let id_client = DeviceIdentity::load_or_generate(dir_client.path()).expect("client id");

    // 1. Bind server with configured shared_link_rate_limit_bps and confirm it rejects invalid 0.
    assert!(QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps: Some(0),
        },
        &id_server,
    )
    .is_err());

    let server = QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps: Some(6_250_000),
        },
        &id_server,
    )
    .expect("bind server");
    let server_addr = server.local_addr().expect("server addr");

    // 2. Connect a valid mTLS client, verify shared_limiter is wired, and confirm invalid StreamKind fails cleanly.
    let client = QuicTransport::bind(
        QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps: Some(6_250_000),
        },
        &id_client,
    )
    .expect("bind client");

    let accept_task = tokio::spawn({
        let server = server.clone();
        async move { server.accept().await.expect("accept client") }
    });

    let client_conn = client.connect(server_addr).await.expect("connect");
    let server_conn = accept_task.await.expect("accept joined");

    assert_eq!(
        client_conn
            .shared_limiter()
            .expect("client shared limiter")
            .rate_bps(),
        6_250_000
    );
    assert_eq!(
        server_conn
            .shared_limiter()
            .expect("server shared limiter")
            .rate_bps(),
        6_250_000
    );
    assert_eq!(server_conn.pacer().effective_rate_bps(), 6_250_000);

    // 3. Also test that an unauthenticated QUIC client (no client cert) fails handshake against mTLS server.
    // Spawn a server accept that should NOT yield a connection from the unauthenticated client.
    let mut no_auth_endpoint =
        sl_transport::quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("raw client endpoint");

    #[derive(Debug)]
    struct AcceptAnyServerCert;
    impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
        fn verify_server_cert(
            &self,
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("no tls12".into()))
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &rustls::pki_types::CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &provider.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            #[allow(deprecated)]
            let provider = rustls::crypto::ring::default_provider();
            provider.signature_verification_algorithms.supported_schemes()
        }
    }

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut raw_tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
        .with_no_client_auth();
    raw_tls.alpn_protocols = vec![sl_transport::ALPN_PROTOCOL.to_vec()];

    let raw_quic_cfg = sl_transport::quinn::ClientConfig::new(Arc::new(
        sl_transport::quinn::crypto::rustls::QuicClientConfig::try_from(raw_tls)
            .expect("raw quic client cfg"),
    ));
    no_auth_endpoint.set_default_client_config(raw_quic_cfg);

    let unauth_accept = tokio::spawn({
        let server = server.clone();
        async move {
            tokio::time::timeout(Duration::from_millis(500), server.accept()).await
        }
    });

    let connect_res = no_auth_endpoint
        .connect(server_addr, sl_transport::TLS_SERVER_NAME)
        .expect("start raw connect")
        .await;
    match connect_res {
        Err(_) => {}
        Ok(raw_conn) => {
            // In QUIC/TLS 1.3, the client reaches 1-RTT upon receiving server Finished,
            // then the server rejects the empty client Certificate with CRYPTO_ERROR
            // (TLS alert CertificateRequired) before sending HANDSHAKE_DONE.
            let close_reason = tokio::time::timeout(Duration::from_secs(2), raw_conn.closed())
                .await
                .expect("server must promptly close unauthenticated client");
            assert!(
                matches!(
                    close_reason,
                    sl_transport::quinn::ConnectionError::ConnectionClosed(_)
                ),
                "expected TLS handshake rejection close error, got {close_reason:?}"
            );
        }
    }

    // Server accept loop must not return a PeerConnection for the rejected handshake.
    let accept_timeout_res = unauth_accept.await.expect("unauth accept task joined");
    assert!(
        accept_timeout_res.is_err(),
        "mTLS server must keep waiting rather than accepting unauthenticated peer"
    );

    client_conn.close(0, b"done");
    client.close();
    server.close();
}
