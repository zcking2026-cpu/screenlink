pub mod discovery;
pub mod pacer;
pub mod quic;
pub mod tls;

pub use discovery::{
    decode_discovery_beacon, encode_discovery_beacon, DiscoveredPeer, DiscoveryTable,
    LanDiscoveryService, DISCOVERY_MAGIC, MAX_DISCOVERY_PACKET_BYTES,
};
pub use pacer::{AggregateFilePacer, SharedLinkLimiter};
pub use quic::{PeerConnection, QuicTransport, QuicTransportConfig};
pub use quinn;
pub use tls::{
    build_client_config, build_server_config, extract_peer_device_id, install_ring_crypto_provider,
    TLS_SERVER_NAME,
};

use sl_protocol::StreamKind;

pub const PRIORITY_CONTROL: i32 = 10;
pub const PRIORITY_CLIPBOARD: i32 = 5;
pub const PRIORITY_VIDEO: i32 = 3;
pub const PRIORITY_FILE: i32 = -10;

pub const DISCOVERY_INTERVAL_MS: u64 = 2000;
pub const DISCOVERY_TTL_MS: u64 = 7000;

pub const ALPN_PROTOCOL: &[u8] = b"screenlink/1";

pub fn stream_priority(kind: StreamKind) -> i32 {
    match kind {
        StreamKind::Control => PRIORITY_CONTROL,
        StreamKind::Clipboard => PRIORITY_CLIPBOARD,
        StreamKind::VideoUni | StreamKind::HwVideoUni => PRIORITY_VIDEO,
        StreamKind::FileTransfer => PRIORITY_FILE,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] sl_protocol::ProtocolError),
    #[error("identity error: {0}")]
    Identity(#[from] sl_identity::IdentityError),
    #[error("tls configuration error: {0}")]
    Tls(String),
    #[error("quic connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("quic connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("quic stream write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("quic stream read error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
    #[error("quic datagram send error: {0}")]
    SendDatagram(#[from] quinn::SendDatagramError),
    #[error("quic stream closed: {0}")]
    ClosedStream(#[from] quinn::ClosedStream),
    #[error("peer did not present a verified TLS certificate")]
    MissingPeerIdentity,
    #[error("invalid discovery packet: {0}")]
    InvalidDiscoveryPacket(String),
    #[error("invalid transport configuration: {0}")]
    InvalidConfig(String),
}
