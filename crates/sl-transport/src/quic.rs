use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use sl_identity::DeviceIdentity;
use sl_protocol::{DeviceId, StreamKind, DEFAULT_QUIC_PORT};

use crate::pacer::{AggregateFilePacer, SharedLinkLimiter};
use crate::tls::{
    build_client_config, build_server_config, extract_peer_device_id, install_ring_crypto_provider,
    TLS_SERVER_NAME,
};
use crate::{stream_priority, TransportError};

const DATAGRAM_BUFFER_BYTES: usize = 64 * 1024;
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const LAN_INITIAL_RTT: Duration = Duration::from_millis(20);
const QUIC_SEND_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
const QUIC_RECV_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
const QUIC_STREAM_RECV_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const DEFAULT_FILE_PACER_RATE_BPS: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuicTransportConfig {
    pub bind_addr: SocketAddr,
    pub shared_link_rate_limit_bps: Option<u64>,
}

impl Default for QuicTransportConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_QUIC_PORT),
            shared_link_rate_limit_bps: None,
        }
    }
}

fn build_transport_config() -> Result<quinn::TransportConfig, TransportError> {
    let mut cfg = quinn::TransportConfig::default();
    cfg.initial_rtt(LAN_INITIAL_RTT);
    cfg.send_window(QUIC_SEND_WINDOW_BYTES);
    cfg.receive_window(quinn::VarInt::from_u32(QUIC_RECV_WINDOW_BYTES));
    cfg.stream_receive_window(quinn::VarInt::from_u32(QUIC_STREAM_RECV_WINDOW_BYTES));
    cfg.datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES));
    cfg.datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES);
    cfg.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
    let idle_timeout: quinn::IdleTimeout = IDLE_TIMEOUT
        .try_into()
        .map_err(|e| TransportError::InvalidConfig(format!("invalid idle timeout: {e}")))?;
    cfg.max_idle_timeout(Some(idle_timeout));
    Ok(cfg)
}

#[derive(Clone, Debug)]
pub struct QuicTransport {
    endpoint: quinn::Endpoint,
    local_device_id: DeviceId,
    shared_limiter: Option<Arc<SharedLinkLimiter>>,
}

impl QuicTransport {
    pub fn bind(
        config: QuicTransportConfig,
        identity: &DeviceIdentity,
    ) -> Result<Self, TransportError> {
        if let Some(0) = config.shared_link_rate_limit_bps {
            return Err(TransportError::InvalidConfig(
                "shared_link_rate_limit_bps must be greater than zero".into(),
            ));
        }

        install_ring_crypto_provider();
        let transport_config = Arc::new(build_transport_config()?);
        let server_config = build_server_config(identity, Arc::clone(&transport_config))?;
        let client_config = build_client_config(identity, transport_config)?;

        let mut endpoint = quinn::Endpoint::server(server_config, config.bind_addr)?;
        endpoint.set_default_client_config(client_config);

        let shared_limiter = config
            .shared_link_rate_limit_bps
            .map(|bps| Arc::new(SharedLinkLimiter::new(bps)));

        Ok(Self {
            endpoint,
            local_device_id: identity.device_id.clone(),
            shared_limiter,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn local_device_id(&self) -> &DeviceId {
        &self.local_device_id
    }

    pub async fn accept(&self) -> Option<PeerConnection> {
        loop {
            let incoming = self.endpoint.accept().await?;
            match incoming.await {
                Ok(conn) => match PeerConnection::from_quinn(conn, self.shared_limiter.clone()) {
                    Ok(peer) => return Some(peer),
                    Err(err) => {
                        tracing::warn!(%err, "rejecting QUIC peer with invalid certificate identity");
                    }
                },
                Err(err) => {
                    tracing::debug!(%err, "incoming QUIC handshake failed");
                }
            }
        }
    }

    pub async fn connect(&self, remote: SocketAddr) -> Result<PeerConnection, TransportError> {
        let connecting = self.endpoint.connect(remote, TLS_SERVER_NAME)?;
        let conn = connecting.await?;
        PeerConnection::from_quinn(conn, self.shared_limiter.clone())
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"transport closed");
    }
}

#[derive(Clone, Debug)]
pub struct PeerConnection {
    conn: quinn::Connection,
    peer_device_id: DeviceId,
    pacer: Arc<AggregateFilePacer>,
    shared_limiter: Option<Arc<SharedLinkLimiter>>,
}

impl PeerConnection {
    fn from_quinn(
        conn: quinn::Connection,
        shared_limiter: Option<Arc<SharedLinkLimiter>>,
    ) -> Result<Self, TransportError> {
        let peer_device_id = match extract_peer_device_id(&conn) {
            Ok(id) => id,
            Err(err) => {
                conn.close(0u32.into(), b"missing peer identity");
                return Err(err);
            }
        };

        let initial_rate = shared_limiter
            .as_ref()
            .map(|limiter| limiter.rate_bps())
            .unwrap_or(DEFAULT_FILE_PACER_RATE_BPS);

        Ok(Self {
            conn,
            peer_device_id,
            pacer: Arc::new(AggregateFilePacer::new(initial_rate)),
            shared_limiter,
        })
    }

    pub fn peer_device_id(&self) -> &DeviceId {
        &self.peer_device_id
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    pub fn rtt_ms(&self) -> f64 {
        self.conn.rtt().as_secs_f64() * 1000.0
    }

    pub fn pacer(&self) -> Arc<AggregateFilePacer> {
        Arc::clone(&self.pacer)
    }

    pub fn shared_limiter(&self) -> Option<Arc<SharedLinkLimiter>> {
        self.shared_limiter.clone()
    }

    pub async fn open_typed_bi(
        &self,
        kind: StreamKind,
    ) -> Result<(quinn::SendStream, quinn::RecvStream), TransportError> {
        let (mut send, recv) = self.conn.open_bi().await?;
        send.set_priority(stream_priority(kind))?;
        send.write_all(&[kind as u8]).await?;
        Ok((send, recv))
    }

    pub async fn accept_typed_bi(
        &self,
    ) -> Result<(StreamKind, quinn::SendStream, quinn::RecvStream), TransportError> {
        let (mut send, mut recv) = self.conn.accept_bi().await?;
        let mut header = [0u8; 1];
        recv.read_exact(&mut header).await?;
        let kind = match StreamKind::try_from(header[0]) {
            Ok(kind) => kind,
            Err(err) => {
                let _ = recv.stop(0u32.into());
                let _ = send.reset(0u32.into());
                return Err(err.into());
            }
        };
        let _ = send.set_priority(stream_priority(kind));
        Ok((kind, send, recv))
    }

    pub async fn open_typed_uni(
        &self,
        kind: StreamKind,
    ) -> Result<quinn::SendStream, TransportError> {
        let mut send = self.conn.open_uni().await?;
        send.set_priority(stream_priority(kind))?;
        send.write_all(&[kind as u8]).await?;
        Ok(send)
    }

    pub async fn accept_typed_uni(
        &self,
    ) -> Result<(StreamKind, quinn::RecvStream), TransportError> {
        let mut recv = self.conn.accept_uni().await?;
        let mut header = [0u8; 1];
        recv.read_exact(&mut header).await?;
        let kind = match StreamKind::try_from(header[0]) {
            Ok(kind) => kind,
            Err(err) => {
                let _ = recv.stop(0u32.into());
                return Err(err.into());
            }
        };
        Ok((kind, recv))
    }

    pub fn send_datagram(&self, data: Bytes) -> Result<(), TransportError> {
        self.conn.send_datagram(data)?;
        Ok(())
    }

    pub async fn read_datagram(&self) -> Result<Bytes, TransportError> {
        Ok(self.conn.read_datagram().await?)
    }

    pub fn close(&self, code: u32, reason: &[u8]) {
        self.conn.close(quinn::VarInt::from_u32(code), reason);
    }

    pub async fn closed(&self) {
        let _ = self.conn.closed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sl_protocol::ProtocolError;
    use tempfile::tempdir;

    #[tokio::test]
    async fn rejects_invalid_stream_kind_prefix() {
        let dir_a = tempdir().expect("dir a");
        let dir_b = tempdir().expect("dir b");
        let id_a = DeviceIdentity::load_or_generate(dir_a.path()).expect("id a");
        let id_b = DeviceIdentity::load_or_generate(dir_b.path()).expect("id b");

        let cfg = QuicTransportConfig {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            shared_link_rate_limit_bps: None,
        };
        let ta = QuicTransport::bind(cfg.clone(), &id_a).expect("bind a");
        let tb = QuicTransport::bind(cfg, &id_b).expect("bind b");
        let addr_b = tb.local_addr().expect("addr b");

        let accept_task = tokio::spawn({
            let tb = tb.clone();
            async move { tb.accept().await.expect("accept") }
        });
        let ca = ta.connect(addr_b).await.expect("connect");
        let cb = accept_task.await.expect("accept join");

        // Send invalid 0xFF stream discriminator on a raw bi stream.
        let (mut raw_send, _raw_recv) = ca.conn.open_bi().await.expect("open raw bi");
        raw_send.write_all(&[0xFF]).await.expect("write bad prefix");
        let bi_err = cb
            .accept_typed_bi()
            .await
            .expect_err("invalid bi kind must fail");
        assert!(matches!(
            bi_err,
            TransportError::Protocol(ProtocolError::InvalidStreamKind(0xFF))
        ));

        // Send invalid 0xEE stream discriminator on a raw uni stream.
        let mut raw_uni = ca.conn.open_uni().await.expect("open raw uni");
        raw_uni.write_all(&[0xEE]).await.expect("write bad uni");
        let uni_err = cb
            .accept_typed_uni()
            .await
            .expect_err("invalid uni kind must fail");
        assert!(matches!(
            uni_err,
            TransportError::Protocol(ProtocolError::InvalidStreamKind(0xEE))
        ));

        ca.close(0, b"done");
        ta.close();
        tb.close();
    }
}
