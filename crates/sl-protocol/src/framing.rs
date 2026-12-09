use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::ProtocolError;

pub fn encode_frame<T: Serialize>(value: &T, max_bytes: usize) -> Result<Vec<u8>, ProtocolError> {
    let payload = postcard::to_allocvec(value)?;
    if payload.len() > max_bytes || payload.len() > u32::MAX as usize {
        return Err(ProtocolError::FrameTooLarge {
            size: payload.len(),
            max: max_bytes,
        });
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn decode_frame<T: DeserializeOwned>(
    buf: &[u8],
    max_bytes: usize,
) -> Result<T, ProtocolError> {
    if buf.len() < 4 {
        return Err(ProtocolError::TruncatedFrame {
            expected: 4,
            actual: buf.len(),
        });
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > max_bytes {
        return Err(ProtocolError::FrameTooLarge {
            size: len,
            max: max_bytes,
        });
    }
    let expected = 4usize.saturating_add(len);
    if buf.len() < expected {
        return Err(ProtocolError::TruncatedFrame {
            expected,
            actual: buf.len(),
        });
    }
    if buf.len() > expected {
        return Err(ProtocolError::TrailingBytes(buf.len() - expected));
    }
    let (value, rest) = postcard::take_from_bytes(&buf[4..expected])?;
    if !rest.is_empty() {
        return Err(ProtocolError::TrailingBytes(rest.len()));
    }
    Ok(value)
}

pub async fn write_framed_async<W, T>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let frame = encode_frame(value, max_bytes)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_framed_async<R, T>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<T, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_bytes {
        return Err(ProtocolError::FrameTooLarge {
            size: len,
            max: max_bytes,
        });
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let (value, rest) = postcard::take_from_bytes(&payload)?;
    if !rest.is_empty() {
        return Err(ProtocolError::TrailingBytes(rest.len()));
    }
    Ok(value)
}
