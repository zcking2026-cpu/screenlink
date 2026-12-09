use std::path::Path;

use sl_identity::{
    spki_fingerprint_from_cert_der, DeviceIdentity, DiscoveryPinResolution, HostIdentityVerdict,
    HostSelection, IdentityError, KnownHostRecord, KnownHostStore, TrustedPeerRecord,
    TrustedPeerStore,
};
use sl_protocol::{DeviceId, OsKind};
use tempfile::tempdir;

fn assert_no_stray_tmp_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp"),
            "unexpected stray temp file left behind: {name}"
        );
    }
}

fn device_id_with_prefix(prefix: [u8; 8], fill: u8) -> DeviceId {
    let mut bytes = [fill; 32];
    bytes[..8].copy_from_slice(&prefix);
    DeviceId::from_bytes(bytes)
}

#[test]
fn generates_persists_and_reloads_ed25519_identity_with_matching_spki() {
    let dir = tempdir().expect("tempdir");
    let identity_dir = dir.path().join("identity");

    let generated = DeviceIdentity::load_or_generate(&identity_dir).expect("generate identity");
    let cert_path = identity_dir.join("identity.crt");
    let key_path = identity_dir.join("identity.key");

    assert!(cert_path.is_file(), "identity.crt must exist");
    assert!(key_path.is_file(), "identity.key must exist");
    assert_no_stray_tmp_files(&identity_dir);

    let computed_id =
        spki_fingerprint_from_cert_der(&generated.cert_der).expect("compute SPKI fingerprint");
    assert_eq!(generated.device_id, computed_id);

    // Inspect generated X.509 certificate metadata: v3, Ed25519, CN="ScreenLink Device", ~20y validity.
    let (rem, parsed) =
        x509_parser::parse_x509_certificate(&generated.cert_der).expect("parse X.509 DER");
    assert!(rem.is_empty(), "certificate DER must not have trailing bytes");
    assert_eq!(parsed.version(), x509_parser::x509::X509Version::V3);
    assert_eq!(
        parsed.subject_pki.algorithm.algorithm.to_id_string(),
        "1.3.101.112",
        "expected Ed25519 SPKI OID"
    );
    let common_names: Vec<&str> = parsed
        .subject()
        .iter_common_name()
        .filter_map(|attr| attr.as_str().ok())
        .collect();
    assert_eq!(common_names, vec!["ScreenLink Device"]);

    let validity_secs = parsed.validity().not_after.timestamp()
        - parsed.validity().not_before.timestamp();
    let nineteen_years_secs = 19 * 365 * 86_400;
    let twenty_one_years_secs = 21 * 365 * 86_400;
    assert!(
        (nineteen_years_secs..=twenty_one_years_secs).contains(&validity_secs),
        "expected ~20-year validity, got {validity_secs} seconds"
    );
    assert!(parsed.validity().is_valid(), "generated cert must be currently valid");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "identity.key must have 0600 permissions on Unix");
    }

    // Reloading from the same directory returns the exact same identity.
    let reloaded = DeviceIdentity::load_or_generate(&identity_dir).expect("reload identity");
    assert_eq!(reloaded, generated);

    // Negative cases: invalid DER, empty DER, trailing garbage.
    assert!(matches!(
        spki_fingerprint_from_cert_der(&[]),
        Err(IdentityError::CertParse(_))
    ));
    assert!(matches!(
        spki_fingerprint_from_cert_der(b"not-a-cert"),
        Err(IdentityError::CertParse(_))
    ));
    let mut with_trailing = generated.cert_der.clone();
    with_trailing.push(0x00);
    assert!(matches!(
        spki_fingerprint_from_cert_der(&with_trailing),
        Err(IdentityError::CertParse(_))
    ));

    // Mismatched key & cert on disk must fail instead of silently accepting.
    let other_dir = tempdir().expect("other tempdir");
    let other = DeviceIdentity::load_or_generate(other_dir.path()).expect("other identity");
    std::fs::write(&key_path, &other.key_pkcs8_der).expect("overwrite mismatched key");
    assert!(matches!(
        DeviceIdentity::load_or_generate(&identity_dir),
        Err(IdentityError::InvalidData(_))
    ));

    // Partial state (missing cert while key exists) must fail instead of silently regenerating.
    std::fs::remove_file(&cert_path).expect("remove cert");
    assert!(matches!(
        DeviceIdentity::load_or_generate(&identity_dir),
        Err(IdentityError::InvalidData(_))
    ));
}

#[test]
fn trusted_peer_store_persists_touches_and_revokes_atomically() {
    let dir = tempdir().expect("tempdir");
    let store_path = dir.path().join("cfg").join("trusted_peers.json");

    let mut store = TrustedPeerStore::load(store_path.clone()).expect("load empty store");
    let peer_a = device_id_with_prefix([0xAA; 8], 0x10);
    let peer_b = device_id_with_prefix([0xBB; 8], 0x20);
    let unknown = device_id_with_prefix([0xFF; 8], 0x99);

    assert!(!store.is_trusted(&peer_a));
    assert_eq!(store.get(&peer_a), None);
    assert!(store.list().is_empty());

    let rec_a = TrustedPeerRecord {
        device_id: peer_a.clone(),
        display_name: "Alice MacBook".to_string(),
        os_kind: OsKind::MacOS,
        trusted_at_unix: 1_700_000_000,
        last_connected_at_unix: 1_700_000_000,
        last_ip: "192.168.1.15".to_string(),
    };
    let rec_b = TrustedPeerRecord {
        device_id: peer_b.clone(),
        display_name: "Bob Workstation".to_string(),
        os_kind: OsKind::Windows,
        trusted_at_unix: 1_700_000_100,
        last_connected_at_unix: 1_700_000_100,
        last_ip: "192.168.1.25".to_string(),
    };

    store.trust(rec_a.clone()).expect("trust peer_a");
    store.trust(rec_b.clone()).expect("trust peer_b");
    assert!(store.is_trusted(&peer_a));
    assert_eq!(store.get(&peer_a), Some(&rec_a));
    assert_eq!(store.list().len(), 2);
    assert_no_stray_tmp_files(store_path.parent().expect("parent"));

    // Reload and verify persistence.
    let mut reloaded = TrustedPeerStore::load(store_path.clone()).expect("reload trusted store");
    assert!(reloaded.is_trusted(&peer_a));
    assert!(reloaded.is_trusted(&peer_b));
    assert_eq!(reloaded.get(&peer_a), Some(&rec_a));
    assert_eq!(reloaded.get(&peer_b), Some(&rec_b));

    // Touch connected updates last_ip and last_connected_at_unix atomically.
    assert!(reloaded
        .touch_connected(&peer_a, "192.168.1.77", 1_700_009_999)
        .expect("touch existing peer"));
    assert!(!reloaded
        .touch_connected(&unknown, "192.168.1.88", 1_700_009_999)
        .expect("touch unknown peer"));
    assert_no_stray_tmp_files(store_path.parent().expect("parent"));

    let mut after_touch = TrustedPeerStore::load(store_path.clone()).expect("reload after touch");
    let updated_a = after_touch.get(&peer_a).expect("peer_a still present");
    assert_eq!(updated_a.last_ip, "192.168.1.77");
    assert_eq!(updated_a.last_connected_at_unix, 1_700_009_999);
    assert_eq!(updated_a.trusted_at_unix, 1_700_000_000);

    // Revoke removes peer_a atomically, leaves peer_b intact, and returns false on unknown.
    assert!(!after_touch.revoke(&unknown).expect("revoke unknown"));
    assert!(after_touch.revoke(&peer_a).expect("revoke peer_a"));
    assert!(!after_touch.is_trusted(&peer_a));
    assert!(after_touch.is_trusted(&peer_b));
    assert_no_stray_tmp_files(store_path.parent().expect("parent"));

    let after_revoke = TrustedPeerStore::load(store_path.clone()).expect("reload after revoke");
    assert!(!after_revoke.is_trusted(&peer_a));
    assert_eq!(after_revoke.get(&peer_a), None);
    assert_eq!(after_revoke.list(), vec![rec_b]);
    assert_no_stray_tmp_files(store_path.parent().expect("parent"));
}

#[test]
fn discovery_pin_resolution_handles_changed_ip_mismatch_prefix_ambiguity_and_endpoint_conflict() {
    let dir = tempdir().expect("tempdir");
    let store_path = dir.path().join("known_hosts.json");
    let mut store = KnownHostStore::load(store_path.clone()).expect("load empty known hosts");

    let h1 = device_id_with_prefix([0x11; 8], 0x01);
    let h1_same_prefix = device_id_with_prefix([0x11; 8], 0x02);
    let h2 = device_id_with_prefix([0x22; 8], 0x03);
    let h3 = device_id_with_prefix([0x33; 8], 0x04);

    // 0) Unknown host before recording -> Unknown / FirstUse.
    assert_eq!(
        store.resolve_discovery_pin(h1.prefix8(), "192.168.1.10:27890"),
        DiscoveryPinResolution::Unknown
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: Some(h1.prefix8()),
                addr: "192.168.1.10:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::FirstUse { actual: h1.clone() }
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.10:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::FirstUse { actual: h1.clone() }
    );

    // 1) Record known host H1 at 192.168.1.10:27890.
    let rec_h1 = KnownHostRecord {
        host_device_id: h1.clone(),
        display_name: "Studio Mac".to_string(),
        last_ip: "192.168.1.10".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 1_700_000_000,
        last_connected_at_unix: 1_700_000_000,
    };
    store.record_or_update(rec_h1.clone()).expect("record H1");
    assert_no_stray_tmp_files(dir.path());

    // Reload to ensure persistence of hosts + addr_index.
    let mut store = KnownHostStore::load(store_path.clone()).expect("reload known hosts");
    assert_eq!(store.list(), vec![rec_h1.clone()]);

    // 2) H1 appears in discovery at a CHANGED IP 192.168.1.44:27890 with H1.prefix8():
    assert_eq!(
        store.resolve_discovery_pin(h1.prefix8(), "192.168.1.44:27890"),
        DiscoveryPinResolution::UniqueKnown(rec_h1.clone())
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: Some(h1.prefix8()),
                addr: "192.168.1.44:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::KnownMatch(rec_h1.clone())
    );
    // Impostor with same 8-byte prefix at changed IP -> KeyMismatch.
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: Some(h1.prefix8()),
                addr: "192.168.1.44:27890".to_string(),
            },
            &h1_same_prefix,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: h1.clone(),
            actual: h1_same_prefix.clone(),
            last_display_name: "Studio Mac".to_string(),
        }
    );
    // Explicit expected_device_id mismatch -> KeyMismatch.
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: Some(h1.clone()),
                discovery_prefix: None,
                addr: "192.168.1.44:27890".to_string(),
            },
            &h2,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: h1.clone(),
            actual: h2.clone(),
            last_display_name: "Studio Mac".to_string(),
        }
    );

    // 3) Known-address unmatched-prefix discovery falls back to address pin -> KeyMismatch!
    assert_eq!(
        store.resolve_discovery_pin(h3.prefix8(), "192.168.1.10:27890"),
        DiscoveryPinResolution::UniqueKnown(rec_h1.clone())
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: Some(h3.prefix8()),
                addr: "192.168.1.10:27890".to_string(),
            },
            &h3,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: h1.clone(),
            actual: h3.clone(),
            last_display_name: "Studio Mac".to_string(),
        }
    );

    // Manual IP connection to 192.168.1.10:27890 presenting H2 -> KeyMismatch; presenting H1 -> KnownMatch.
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.10:27890".to_string(),
            },
            &h2,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: h1.clone(),
            actual: h2.clone(),
            last_display_name: "Studio Mac".to_string(),
        }
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.10:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::KnownMatch(rec_h1.clone())
    );

    // 4) EndpointConflict: H2 recorded at 192.168.1.20:27890, discovery claims H1 prefix at H2's addr.
    let rec_h2 = KnownHostRecord {
        host_device_id: h2.clone(),
        display_name: "Office Win".to_string(),
        last_ip: "192.168.1.20".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 1_700_000_200,
        last_connected_at_unix: 1_700_000_200,
    };
    store.record_or_update(rec_h2.clone()).expect("record H2");

    assert_eq!(
        store.resolve_discovery_pin(h1.prefix8(), "192.168.1.20:27890"),
        DiscoveryPinResolution::EndpointConflict {
            by_prefix: rec_h1.clone(),
            by_addr: rec_h2.clone(),
        }
    );
    // Must NEVER auto-match on EndpointConflict (whether peer proves H1 or H2!).
    for candidate_actual in [&h1, &h2, &h3] {
        assert_eq!(
            store.verify_host(
                &HostSelection {
                    expected_device_id: None,
                    discovery_prefix: Some(h1.prefix8()),
                    addr: "192.168.1.20:27890".to_string(),
                },
                candidate_actual,
            ),
            HostIdentityVerdict::EndpointConflict {
                by_prefix: rec_h1.clone(),
                by_addr: rec_h2.clone(),
                actual: candidate_actual.clone(),
            }
        );
    }

    // 5) Ambiguous: two stored known hosts sharing the same 8-byte prefix.
    let rec_h1_twin = KnownHostRecord {
        host_device_id: h1_same_prefix.clone(),
        display_name: "Studio Mac Twin".to_string(),
        last_ip: "192.168.1.30".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 1_700_000_300,
        last_connected_at_unix: 1_700_000_300,
    };
    store
        .record_or_update(rec_h1_twin.clone())
        .expect("record twin with colliding prefix");

    let mut expected_candidates = vec![rec_h1.clone(), rec_h1_twin.clone()];
    expected_candidates.sort_by(|a, b| a.host_device_id.cmp(&b.host_device_id));

    assert_eq!(
        store.resolve_discovery_pin(h1.prefix8(), "192.168.1.55:27890"),
        DiscoveryPinResolution::Ambiguous(expected_candidates.clone())
    );
    // Even if addr matches one of the colliding hosts, >1 prefix match MUST stay Ambiguous.
    assert_eq!(
        store.resolve_discovery_pin(h1.prefix8(), "192.168.1.10:27890"),
        DiscoveryPinResolution::Ambiguous(expected_candidates.clone())
    );
    assert_eq!(
        store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: Some(h1.prefix8()),
                addr: "192.168.1.10:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::AmbiguousPin {
            candidates: expected_candidates,
            actual: h1.clone(),
        }
    );

    // 6) Explicit re-pair via replace_pin_for_addr updates hosts & addr_index atomically.
    let rec_h3 = KnownHostRecord {
        host_device_id: h3.clone(),
        display_name: "Reinstalled Studio".to_string(),
        last_ip: "192.168.1.10".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 1_700_001_000,
        last_connected_at_unix: 1_700_001_000,
    };
    store
        .replace_pin_for_addr("192.168.1.10:27890", rec_h3.clone())
        .expect("replace pin for 192.168.1.10:27890");
    assert_no_stray_tmp_files(dir.path());

    // Reload from disk and verify replacement took effect atomically.
    let mut reloaded = KnownHostStore::load(store_path.clone()).expect("reload after replace");
    assert_eq!(
        reloaded.resolve_discovery_pin(h3.prefix8(), "192.168.1.10:27890"),
        DiscoveryPinResolution::UniqueKnown(rec_h3.clone())
    );
    assert_eq!(
        reloaded.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.10:27890".to_string(),
            },
            &h3,
        ),
        HostIdentityVerdict::KnownMatch(rec_h3.clone())
    );
    assert_eq!(
        reloaded.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.10:27890".to_string(),
            },
            &h1,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: h3.clone(),
            actual: h1.clone(),
            last_display_name: "Reinstalled Studio".to_string(),
        }
    );
    // H1 was replaced at 192.168.1.10:27890, so prefix [0x11; 8] now uniquely resolves to H1_twin.
    assert_eq!(
        reloaded.resolve_discovery_pin(h1_same_prefix.prefix8(), "192.168.1.30:27890"),
        DiscoveryPinResolution::UniqueKnown(rec_h1_twin.clone())
    );

    // 7) record_or_update moving H3 to a new IP clears H3's stale old address entry atomically.
    let rec_h3_moved = KnownHostRecord {
        host_device_id: h3.clone(),
        display_name: "Reinstalled Studio".to_string(),
        last_ip: "192.168.1.88".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 1_700_001_000,
        last_connected_at_unix: 1_700_002_000,
    };
    reloaded
        .record_or_update(rec_h3_moved.clone())
        .expect("move H3 to new IP");
    let reloaded2 = KnownHostStore::load(store_path).expect("reload after move");
    assert_eq!(
        reloaded2.resolve_discovery_pin(h3.prefix8(), "192.168.1.88:27890"),
        DiscoveryPinResolution::UniqueKnown(rec_h3_moved)
    );
    // Stale old IP 192.168.1.10:27890 should no longer pin to H3.
    let h4 = device_id_with_prefix([0x44; 8], 0x05);
    assert_eq!(
        reloaded2.resolve_discovery_pin(h4.prefix8(), "192.168.1.10:27890"),
        DiscoveryPinResolution::Unknown
    );
    assert_no_stray_tmp_files(dir.path());
}

#[test]
fn validates_corrupt_stores_ipv6_endpoints_and_redacts_key_debug() {
    let dir = tempdir().expect("tempdir");

    // 1) DeviceIdentity Debug output redacts private key bytes.
    let id_dir = dir.path().join("id");
    let identity = DeviceIdentity::load_or_generate(&id_dir).expect("generate identity");
    let debug_text = format!("{identity:?}");
    assert!(debug_text.contains("<redacted>"));
    assert!(debug_text.contains(identity.device_id.as_str()));

    // 2) Corrupt identity.crt and identity.key fail cleanly on reload.
    std::fs::write(id_dir.join("identity.crt"), b"corrupt-cert").expect("corrupt cert");
    assert!(matches!(
        DeviceIdentity::load_or_generate(&id_dir),
        Err(IdentityError::CertParse(_))
    ));
    std::fs::write(id_dir.join("identity.crt"), &identity.cert_der).expect("restore cert");
    std::fs::write(id_dir.join("identity.key"), b"corrupt-key").expect("corrupt key");
    assert!(matches!(
        DeviceIdentity::load_or_generate(&id_dir),
        Err(IdentityError::InvalidData(_))
    ));

    // 3) TrustedPeerStore rejects mismatched map keys and malformed JSON.
    let peer_a = device_id_with_prefix([0xA1; 8], 0x01);
    let peer_b = device_id_with_prefix([0xB2; 8], 0x02);
    let bad_trust_path = dir.path().join("bad_trusted.json");
    let mismatched_json = format!(
        r#"{{ "{}": {{ "device_id": "{}", "display_name": "X", "os_kind": "Linux", "trusted_at_unix": 1, "last_connected_at_unix": 1, "last_ip": "127.0.0.1" }} }}"#,
        peer_a.as_str(),
        peer_b.as_str()
    );
    std::fs::write(&bad_trust_path, mismatched_json).expect("write mismatched trusted json");
    assert!(matches!(
        TrustedPeerStore::load(bad_trust_path.clone()),
        Err(IdentityError::InvalidData(_))
    ));
    std::fs::write(&bad_trust_path, b"{not json").expect("write broken json");
    assert!(matches!(
        TrustedPeerStore::load(bad_trust_path),
        Err(IdentityError::Json(_))
    ));

    // 4) KnownHostStore rejects dangling addr_index references and handles IPv6 endpoint normalization.
    let bad_known_path = dir.path().join("bad_known.json");
    let dangling_json = format!(
        r#"{{ "hosts": {{}}, "addr_index": {{ "127.0.0.1:27890": "{}" }} }}"#,
        peer_a.as_str()
    );
    std::fs::write(&bad_known_path, dangling_json).expect("write dangling addr_index");
    assert!(matches!(
        KnownHostStore::load(bad_known_path),
        Err(IdentityError::InvalidData(_))
    ));

    let v6_path = dir.path().join("v6_known.json");
    let mut v6_store = KnownHostStore::load(v6_path.clone()).expect("load v6 store");
    let v6_rec = KnownHostRecord {
        host_device_id: peer_a.clone(),
        display_name: "IPv6 Host".to_string(),
        last_ip: "[0:0::1]".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 10,
        last_connected_at_unix: 20,
    };
    v6_store.record_or_update(v6_rec.clone()).expect("record v6 host");
    // Must normalize immediately in-memory (before reload) as well as after reload.
    assert_eq!(
        v6_store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "[::1]:27890".to_string(),
            },
            &peer_b,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: peer_a.clone(),
            actual: peer_b.clone(),
            last_display_name: "IPv6 Host".to_string(),
        }
    );
    let v6_reloaded = KnownHostStore::load(v6_path).expect("reload v6 store");
    assert_eq!(
        v6_reloaded.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "[::1]:27890".to_string(),
            },
            &peer_a,
        ),
        HostIdentityVerdict::KnownMatch(v6_rec.clone())
    );
    assert_eq!(
        v6_reloaded.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "[::1]:27890".to_string(),
            },
            &peer_b,
        ),
        HostIdentityVerdict::KeyMismatch {
            expected: peer_a.clone(),
            actual: peer_b.clone(),
            last_display_name: "IPv6 Host".to_string(),
        }
    );

    // 5) Manual IP to a new unpinned address where actual is an already-known host -> KnownMatch;
    //    and expected_device_id matching actual while addr belongs to another known host -> EndpointConflict.
    let mut v6_store = v6_reloaded;
    let rec_b = KnownHostRecord {
        host_device_id: peer_b.clone(),
        display_name: "Second Host".to_string(),
        last_ip: "192.168.1.50".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 30,
        last_connected_at_unix: 30,
    };
    v6_store.record_or_update(rec_b.clone()).expect("record peer_b");
    assert_eq!(
        v6_store.verify_host(
            &HostSelection {
                expected_device_id: None,
                discovery_prefix: None,
                addr: "192.168.1.99:27890".to_string(),
            },
            &peer_a,
        ),
        HostIdentityVerdict::KnownMatch(v6_rec.clone())
    );
    assert_eq!(
        v6_store.verify_host(
            &HostSelection {
                expected_device_id: Some(peer_a.clone()),
                discovery_prefix: None,
                addr: "192.168.1.50:27890".to_string(),
            },
            &peer_a,
        ),
        HostIdentityVerdict::EndpointConflict {
            by_prefix: v6_rec,
            by_addr: rec_b,
            actual: peer_a,
        }
    );
}

#[test]
fn replace_pin_for_addr_rejects_overwriting_different_occupied_endpoint() {
    let dir = tempdir().expect("tempdir");
    let store_path = dir.path().join("known_hosts.json");
    let mut store = KnownHostStore::load(store_path.clone()).expect("load empty known hosts");

    let host_a = device_id_with_prefix([0xA1; 8], 0x01);
    let host_b = device_id_with_prefix([0xB2; 8], 0x02);
    let host_c = device_id_with_prefix([0xC3; 8], 0x03);

    let rec_a = KnownHostRecord {
        host_device_id: host_a.clone(),
        display_name: "Host A".to_string(),
        last_ip: "192.168.1.10".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 100,
        last_connected_at_unix: 100,
    };
    let rec_b = KnownHostRecord {
        host_device_id: host_b.clone(),
        display_name: "Host B".to_string(),
        last_ip: "192.168.1.20".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 200,
        last_connected_at_unix: 200,
    };

    store.record_or_update(rec_a.clone()).expect("record host A");
    store.record_or_update(rec_b.clone()).expect("record host B");

    // Replacing pin at 192.168.1.10:27890 with a record claiming 192.168.1.20:27890 (occupied by host_b) must fail.
    let rec_c_at_b = KnownHostRecord {
        host_device_id: host_c.clone(),
        display_name: "Host C".to_string(),
        last_ip: "192.168.1.20".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 300,
        last_connected_at_unix: 300,
    };
    assert!(matches!(
        store.replace_pin_for_addr("192.168.1.10:27890", rec_c_at_b),
        Err(IdentityError::InvalidData(_))
    ));

    // Replacing pin at 192.168.1.10:27890 with host_a moved onto host_b's occupied endpoint must also fail.
    let rec_a_at_b = KnownHostRecord {
        host_device_id: host_a.clone(),
        display_name: "Host A Moved".to_string(),
        last_ip: "192.168.1.20".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 100,
        last_connected_at_unix: 350,
    };
    assert!(matches!(
        store.replace_pin_for_addr("192.168.1.10:27890", rec_a_at_b),
        Err(IdentityError::InvalidData(_))
    ));

    // Both existing pins must remain untouched in-memory and on disk.
    for candidate in [&store, &KnownHostStore::load(store_path.clone()).expect("reload store")] {
        assert_eq!(candidate.get(&host_a), Some(&rec_a));
        assert_eq!(candidate.get(&host_b), Some(&rec_b));
        assert_eq!(candidate.get(&host_c), None);
        assert_eq!(
            candidate.resolve_discovery_pin(host_a.prefix8(), "192.168.1.10:27890"),
            DiscoveryPinResolution::UniqueKnown(rec_a.clone())
        );
        assert_eq!(
            candidate.resolve_discovery_pin(host_b.prefix8(), "192.168.1.20:27890"),
            DiscoveryPinResolution::UniqueKnown(rec_b.clone())
        );
    }

    // Moving to an unoccupied endpoint still works cleanly.
    let rec_c_unoccupied = KnownHostRecord {
        host_device_id: host_c.clone(),
        display_name: "Host C".to_string(),
        last_ip: "192.168.1.30".to_string(),
        quic_port: 27890,
        first_seen_at_unix: 400,
        last_connected_at_unix: 400,
    };
    store
        .replace_pin_for_addr("192.168.1.10:27890", rec_c_unoccupied.clone())
        .expect("replace pin to unoccupied endpoint");
    assert_eq!(store.get(&host_a), None);
    assert_eq!(store.get(&host_b), Some(&rec_b));
    assert_eq!(store.get(&host_c), Some(&rec_c_unoccupied));
    assert_no_stray_tmp_files(dir.path());
}

