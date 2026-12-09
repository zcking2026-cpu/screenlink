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
    beacon: Arc<Mutex<DiscoveryBeacon>>,
    table: Arc<Mutex<DiscoveryTable>>,
    beacon_changed: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl LanDiscoveryService {
    pub fn start(beacon: DiscoveryBeacon, port: u16) -> Result<Self, TransportError> {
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
            *guard = beacon;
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
    beacon: &Mutex<DiscoveryBeacon>,
    multicast_dest: SocketAddr,
    broadcast_dest: SocketAddr,
) {
    let snapshot = beacon.lock().unwrap_or_else(|e| e.into_inner()).clone();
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

async fn run_discovery_loop(
    socket: UdpSocket,
    multicast_ip: Ipv4Addr,
    target_port: u16,
    beacon: Arc<Mutex<DiscoveryBeacon>>,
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
                                let local_prefix = beacon
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .device_id_prefix;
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
