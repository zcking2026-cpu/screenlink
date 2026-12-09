use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sl_protocol::{
    decode_frame, encode_frame, DiscoveryBeacon, DISCOVERY_MULTICAST_V4, PROTOCOL_VERSION,
};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use crate::{TransportError, DISCOVERY_INTERVAL_MS, DISCOVERY_TTL_MS};

pub const DISCOVERY_MAGIC: &[u8; 4] = b"SLDB";
pub const MAX_DISCOVERY_PACKET_BYTES: usize = 1024;

pub fn encode_discovery_beacon(beacon: &DiscoveryBeacon) -> Result<Vec<u8>, TransportError> {
    let frame = encode_frame(beacon, MAX_DISCOVERY_PACKET_BYTES - DISCOVERY_MAGIC.len())?;
    let mut out = Vec::with_capacity(DISCOVERY_MAGIC.len() + frame.len());
    out.extend_from_slice(DISCOVERY_MAGIC);
    out.extend_from_slice(&frame);
    Ok(out)
}

pub fn decode_discovery_beacon(buf: &[u8]) -> Result<DiscoveryBeacon, TransportError> {
    if buf.len() < DISCOVERY_MAGIC.len() {
        return Err(TransportError::InvalidDiscoveryPacket(
            "packet shorter than discovery magic header".into(),
        ));
    }
    if &buf[..DISCOVERY_MAGIC.len()] != DISCOVERY_MAGIC {
        return Err(TransportError::InvalidDiscoveryPacket(
            "invalid discovery magic header".into(),
        ));
    }
    let beacon = decode_frame::<DiscoveryBeacon>(
        &buf[DISCOVERY_MAGIC.len()..],
        MAX_DISCOVERY_PACKET_BYTES - DISCOVERY_MAGIC.len(),
    )?;
    Ok(beacon)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub beacon: DiscoveryBeacon,
    pub addr: SocketAddr,
    pub last_seen_unix_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DiscoveryTable {
    peers: BTreeMap<[u8; 8], DiscoveredPeer>,
}

impl DiscoveryTable {
    pub fn new() -> Self {
        Self {
            peers: BTreeMap::new(),
        }
    }

    pub fn upsert(&mut self, beacon: DiscoveryBeacon, addr: SocketAddr, now_ms: u64) {
        let key = beacon.device_id_prefix;
        self.peers.insert(
            key,
            DiscoveredPeer {
                beacon,
                addr,
                last_seen_unix_ms: now_ms,
            },
        );
    }

    pub fn prune_expired(&mut self, now_ms: u64, ttl_ms: u64) {
        self.peers
            .retain(|_, peer| now_ms.saturating_sub(peer.last_seen_unix_ms) < ttl_ms);
    }

    pub fn list(&self) -> Vec<DiscoveredPeer> {
        let mut peers: Vec<DiscoveredPeer> = self.peers.values().cloned().collect();
        peers.sort_by(|a, b| {
            a.beacon
                .display_name
                .cmp(&b.beacon.display_name)
                .then_with(|| a.beacon.device_id_prefix.cmp(&b.beacon.device_id_prefix))
                .then_with(|| a.addr.cmp(&b.addr))
        });
        peers
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn create_discovery_socket(port: u16, multicast_ip: Ipv4Addr) -> Result<UdpSocket, TransportError> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    socket.bind(&SockAddr::from(bind_addr))?;

    if let Err(err) = socket.join_multicast_v4(&multicast_ip, &Ipv4Addr::UNSPECIFIED) {
        tracing::debug!(%err, %multicast_ip, "unable to join LAN discovery multicast group; falling back to broadcast");
    }
    let _ = socket.set_multicast_loop_v4(true);
    let _ = socket.set_multicast_ttl_v4(1);

    let std_socket: std::net::UdpSocket = socket.into();
    Ok(UdpSocket::from_std(std_socket)?)
}

pub struct LanDiscoveryService {
    local_addr: SocketAddr,
    beacon: Arc<Mutex<Option<DiscoveryBeacon>>>,
    table: Arc<Mutex<DiscoveryTable>>,
    beacon_changed: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl LanDiscoveryService {
    pub fn start(beacon: DiscoveryBeacon, port: u16) -> Result<Self, TransportError> {
        let local_prefix = beacon.device_id_prefix;
        Self::start_internal(local_prefix, Some(beacon), port)
    }

    pub fn start_passive(
        local_device_id_prefix: [u8; 8],
        port: u16,
    ) -> Result<Self, TransportError> {
        Self::start_internal(local_device_id_prefix, None, port)
    }

    fn start_internal(
        local_prefix: [u8; 8],
        beacon: Option<DiscoveryBeacon>,
        port: u16,
    ) -> Result<Self, TransportError> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| {
            TransportError::InvalidConfig(
                "LanDiscoveryService::start requires an active Tokio runtime".into(),
            )
        })?;

        let multicast_ip: Ipv4Addr = DISCOVERY_MULTICAST_V4.parse().map_err(|e| {
            TransportError::InvalidConfig(format!("invalid multicast address: {e}"))
        })?;

        let socket = create_discovery_socket(port, multicast_ip)?;
        let local_addr = socket.local_addr()?;
        let target_port = local_addr.port();

        let beacon = Arc::new(Mutex::new(beacon));
        let table = Arc::new(Mutex::new(DiscoveryTable::new()));
        let beacon_changed = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let task = handle.spawn(run_discovery_loop(
            socket,
            multicast_ip,
            target_port,
            local_prefix,
            Arc::clone(&beacon),
            Arc::clone(&table),
            Arc::clone(&beacon_changed),
            shutdown_rx,
        ));

        Ok(Self {
            local_addr,
            beacon,
            table,
            beacon_changed,
            shutdown_tx,
            task: Mutex::new(Some(task)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn peers(&self) -> Vec<DiscoveredPeer> {
        let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
        table.prune_expired(now_unix_ms(), DISCOVERY_TTL_MS);
        table.list()
    }

    pub fn update_beacon(&self, beacon: DiscoveryBeacon) {
        {
            let mut guard = self.beacon.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(beacon);
        }
        self.beacon_changed.notify_one();
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.abort();
        }
    }
}

impl Drop for LanDiscoveryService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn send_beacon_once(
    socket: &UdpSocket,
    beacon: &Mutex<Option<DiscoveryBeacon>>,
    multicast_dest: SocketAddr,
    broadcast_dest: SocketAddr,
) {
    let Some(snapshot) = beacon.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let payload = match encode_discovery_beacon(&snapshot) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(%err, "failed to encode discovery beacon");
            return;
        }
    };

    if let Err(err) = socket.send_to(&payload, multicast_dest).await {
        tracing::trace!(%err, %multicast_dest, "multicast discovery beacon send failed");
    }
    if let Err(err) = socket.send_to(&payload, broadcast_dest).await {
        tracing::trace!(%err, %broadcast_dest, "broadcast discovery beacon send failed");
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_discovery_loop(
    socket: UdpSocket,
    multicast_ip: Ipv4Addr,
    target_port: u16,
    local_prefix: [u8; 8],
    beacon: Arc<Mutex<Option<DiscoveryBeacon>>>,
    table: Arc<Mutex<DiscoveryTable>>,
    beacon_changed: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let multicast_dest = SocketAddr::V4(SocketAddrV4::new(multicast_ip, target_port));
    let broadcast_dest = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, target_port));

    let mut interval = tokio::time::interval(Duration::from_millis(DISCOVERY_INTERVAL_MS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut recv_buf = [0u8; MAX_DISCOVERY_PACKET_BYTES + 64];

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                {
                    let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
                    guard.prune_expired(now_unix_ms(), DISCOVERY_TTL_MS);
                }
                send_beacon_once(&socket, &beacon, multicast_dest, broadcast_dest).await;
            }
            _ = beacon_changed.notified() => {
                send_beacon_once(&socket, &beacon, multicast_dest, broadcast_dest).await;
            }
            recv = socket.recv_from(&mut recv_buf) => {
                match recv {
                    Ok((len, src)) => {
                        match decode_discovery_beacon(&recv_buf[..len]) {
                            Ok(peer_beacon) => {
                                if peer_beacon.protocol_version != PROTOCOL_VERSION
                                    || peer_beacon.quic_port == 0
                                {
                                    continue;
                                }
                                if peer_beacon.device_id_prefix == local_prefix {
                                    continue;
                                }
                                let now = now_unix_ms();
                                let peer_quic_addr = SocketAddr::new(src.ip(), peer_beacon.quic_port);
                                let mut guard = table.lock().unwrap_or_else(|e| e.into_inner());
                                guard.upsert(peer_beacon, peer_quic_addr, now);
                                guard.prune_expired(now, DISCOVERY_TTL_MS);
                            }
                            Err(err) => {
                                tracing::trace!(%err, %src, "ignoring malformed LAN discovery packet");
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "UDP discovery recv_from error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sl_protocol::OsKind;

    #[tokio::test]
    async fn passive_discovery_receives_remotes_filters_self_and_never_emits_beacons() {
        let passive_prefix = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01, 0x02];
        let remote_prefix = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];

        // Phase 1: Passive listener receives remote beacons, filters local prefix.
        let passive = LanDiscoveryService::start_passive(passive_prefix, 0)
            .expect("start passive discovery");
        let port = passive.local_addr().port();
        assert_ne!(port, 0);

        let sender = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind sender");
        let target = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));

        let self_beacon = DiscoveryBeacon {
            protocol_version: PROTOCOL_VERSION,
            device_id_prefix: passive_prefix,
            display_name: "Self-Controller".to_string(),
            os_kind: OsKind::Windows,
            quic_port: 27890,
            accepting_connections: true,
        };
        let remote_beacon = DiscoveryBeacon {
            protocol_version: PROTOCOL_VERSION,
            device_id_prefix: remote_prefix,
            display_name: "Remote-Host".to_string(),
            os_kind: OsKind::MacOS,
            quic_port: 27890,
            accepting_connections: true,
        };

        sender
            .send_to(
                &encode_discovery_beacon(&self_beacon).expect("encode self"),
                target,
            )
            .await
            .expect("send self beacon");
        sender
            .send_to(
                &encode_discovery_beacon(&remote_beacon).expect("encode remote"),
                target,
            )
            .await
            .expect("send remote beacon");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let peers = loop {
            let current = passive.peers();
            if !current.is_empty() {
                break current;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for remote beacon in passive.peers()"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].beacon, remote_beacon);
        assert_eq!(peers[0].addr.port(), 27890);

        // Give a brief window to ensure self_beacon wasn't merely delayed.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let peers_after = passive.peers();
        assert_eq!(peers_after.len(), 1);
        assert_eq!(peers_after[0].beacon.device_id_prefix, remote_prefix);

        passive.shutdown();

        // Phase 2: Observer bound on port P before starting passive2 verifies zero beacons emitted over 600ms.
        let multicast_ip: Ipv4Addr = DISCOVERY_MULTICAST_V4.parse().unwrap();
        let observer = create_discovery_socket(0, multicast_ip).expect("bind observer");
        let obs_port = observer.local_addr().expect("observer addr").port();

        let passive2 = LanDiscoveryService::start_passive(passive_prefix, obs_port)
            .expect("start passive2 on observer port");

        let mut buf = [0u8; MAX_DISCOVERY_PACKET_BYTES + 64];
        let wait_until = tokio::time::Instant::now() + Duration::from_millis(600);
        loop {
            let remaining = wait_until.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, observer.recv_from(&mut buf)).await {
                Err(_) => break,
                Ok(Ok((len, _src))) => {
                    if let Ok(decoded) = decode_discovery_beacon(&buf[..len]) {
                        assert_ne!(
                            decoded.device_id_prefix, passive_prefix,
                            "passive discovery must never emit discovery beacons"
                        );
                    }
                }
                Ok(Err(err)) => panic!("observer recv_from failed: {err}"),
            }
        }

        passive2.shutdown();
    }
}
