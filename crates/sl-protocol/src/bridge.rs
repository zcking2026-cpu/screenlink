use serde::{Deserialize, Serialize};

use crate::{
    MouseButton, PhysicalKeyCode, ProtocolError, MAX_CODEC_CONFIG_BYTES,
    MAX_HW_VIDEO_PAYLOAD_BYTES, MAX_TEXT_INPUT_BYTES,
};

pub const SLVF_MAGIC: [u8; 4] = *b"SLVF";
pub const SLVF_HEADER_BYTES: usize = 24;
pub const SLVF_FLAG_FULL_SNAPSHOT: u16 = 0x0001;
pub const SLVF_FLAG_GENERATION_CHANGED: u16 = 0x0002;

pub const SLHV_MAGIC: [u8; 4] = *b"SLHV";
pub const SLHV_HEADER_BYTES: usize = 40;
pub const SLHV_FLAG_KEYFRAME: u16 = 0x0001;
pub const SLHV_FLAG_GENERATION_CHANGED: u16 = 0x0002;

pub const WS_OPCODE_ACK: u8 = 0x01;
pub const WS_OPCODE_POINTER_MOVE: u8 = 0x02;
pub const WS_OPCODE_MOUSE_BUTTON: u8 = 0x03;
pub const WS_OPCODE_MOUSE_SCROLL: u8 = 0x04;
pub const WS_OPCODE_KEY_EVENT: u8 = 0x05;
pub const WS_OPCODE_TEXT_INPUT: u8 = 0x06;
pub const WS_OPCODE_RELEASE_ALL_KEYS: u8 = 0x07;
pub const WS_OPCODE_PRESENT_STATS: u8 = 0x08;
pub const WS_OPCODE_HW_ACK: u8 = 0x09;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SlhvHeader {
    pub frame_seq: u64,
    pub pts_us: u64,
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub generation: u32,
    pub flags: u16,
    pub config_len: u16,
    pub payload_len: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum WsClientPacket {
    WsAck {
        frame_seq: u64,
    },
    PointerMove {
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
    },
    MouseButton {
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        button: MouseButton,
        pressed: bool,
    },
    MouseScroll {
        display_id: u32,
        nx: f32,
        ny: f32,
        input_seq: u32,
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        code: PhysicalKeyCode,
        pressed: bool,
    },
    TextInput {
        text: String,
    },
    ReleaseAllKeys,
    PresentStats {
        submitted_draw_fps: f32,
        dropped_frames: u32,
        decode_ms: f32,
        present_ms: f32,
    },
    HwAck {
        generation: u32,
        frame_seq: u64,
    },
}

fn ensure_finite(value: f32, name: &str) -> Result<f32, ProtocolError> {
    if !value.is_finite() {
        return Err(ProtocolError::InvalidBridgePacket(format!(
            "non-finite float in {name}"
        )));
    }
    Ok(value)
}

fn ensure_exact_len(buf: &[u8], expected: usize) -> Result<(), ProtocolError> {
    if buf.len() < expected {
        return Err(ProtocolError::TruncatedFrame {
            expected,
            actual: buf.len(),
        });
    }
    if buf.len() > expected {
        return Err(ProtocolError::TrailingBytes(buf.len() - expected));
    }
    Ok(())
}

fn decode_bool_byte(byte: u8) -> Result<bool, ProtocolError> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(ProtocolError::InvalidBridgePacket(format!(
            "invalid boolean byte: {other}"
        ))),
    }
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

fn read_f32_le(buf: &[u8], offset: usize, name: &str) -> Result<f32, ProtocolError> {
    let val = f32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]);
    ensure_finite(val, name)
}

pub fn encode_ws_client_packet(packet: &WsClientPacket) -> Result<Vec<u8>, ProtocolError> {
    match packet {
        WsClientPacket::WsAck { frame_seq } => {
            let mut out = Vec::with_capacity(9);
            out.push(WS_OPCODE_ACK);
            out.extend_from_slice(&frame_seq.to_le_bytes());
            Ok(out)
        }
        WsClientPacket::PointerMove {
            display_id,
            nx,
            ny,
            input_seq,
        } => {
            let nx = ensure_finite(*nx, "nx")?;
            let ny = ensure_finite(*ny, "ny")?;
            let mut out = Vec::with_capacity(17);
            out.push(WS_OPCODE_POINTER_MOVE);
            out.extend_from_slice(&display_id.to_le_bytes());
            out.extend_from_slice(&nx.to_le_bytes());
            out.extend_from_slice(&ny.to_le_bytes());
            out.extend_from_slice(&input_seq.to_le_bytes());
            Ok(out)
        }
        WsClientPacket::MouseButton {
            display_id,
            nx,
            ny,
            input_seq,
            button,
            pressed,
        } => {
            let nx = ensure_finite(*nx, "nx")?;
            let ny = ensure_finite(*ny, "ny")?;
            let mut out = Vec::with_capacity(19);
            out.push(WS_OPCODE_MOUSE_BUTTON);
            out.extend_from_slice(&display_id.to_le_bytes());
            out.extend_from_slice(&nx.to_le_bytes());
            out.extend_from_slice(&ny.to_le_bytes());
            out.extend_from_slice(&input_seq.to_le_bytes());
            out.push(u8::from(*button));
            out.push(u8::from(*pressed));
            Ok(out)
        }
        WsClientPacket::MouseScroll {
            display_id,
            nx,
            ny,
            input_seq,
            dx,
            dy,
        } => {
            let nx = ensure_finite(*nx, "nx")?;
            let ny = ensure_finite(*ny, "ny")?;
            let dx = ensure_finite(*dx, "dx")?;
            let dy = ensure_finite(*dy, "dy")?;
            let mut out = Vec::with_capacity(25);
            out.push(WS_OPCODE_MOUSE_SCROLL);
            out.extend_from_slice(&display_id.to_le_bytes());
            out.extend_from_slice(&nx.to_le_bytes());
            out.extend_from_slice(&ny.to_le_bytes());
            out.extend_from_slice(&input_seq.to_le_bytes());
            out.extend_from_slice(&dx.to_le_bytes());
            out.extend_from_slice(&dy.to_le_bytes());
            Ok(out)
        }
        WsClientPacket::KeyEvent { code, pressed } => {
            let mut out = Vec::with_capacity(4);
            out.push(WS_OPCODE_KEY_EVENT);
            out.extend_from_slice(&code.0.to_le_bytes());
            out.push(u8::from(*pressed));
            Ok(out)
        }
        WsClientPacket::TextInput { text } => {
            let bytes = text.as_bytes();
            if bytes.len() > MAX_TEXT_INPUT_BYTES {
                return Err(ProtocolError::TextInputTooLarge {
                    size: bytes.len(),
                    max: MAX_TEXT_INPUT_BYTES,
                });
            }
            let mut out = Vec::with_capacity(5 + bytes.len());
            out.push(WS_OPCODE_TEXT_INPUT);
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
            Ok(out)
        }
        WsClientPacket::ReleaseAllKeys => Ok(vec![WS_OPCODE_RELEASE_ALL_KEYS]),
        WsClientPacket::PresentStats {
            submitted_draw_fps,
            dropped_frames,
            decode_ms,
            present_ms,
        } => {
            let submitted_draw_fps = ensure_finite(*submitted_draw_fps, "submitted_draw_fps")?;
            let decode_ms = ensure_finite(*decode_ms, "decode_ms")?;
            let present_ms = ensure_finite(*present_ms, "present_ms")?;
            let mut out = Vec::with_capacity(17);
            out.push(WS_OPCODE_PRESENT_STATS);
            out.extend_from_slice(&submitted_draw_fps.to_le_bytes());
            out.extend_from_slice(&dropped_frames.to_le_bytes());
            out.extend_from_slice(&decode_ms.to_le_bytes());
            out.extend_from_slice(&present_ms.to_le_bytes());
            Ok(out)
        }
        WsClientPacket::HwAck {
            generation,
            frame_seq,
        } => {
            let mut out = Vec::with_capacity(13);
            out.push(WS_OPCODE_HW_ACK);
            out.extend_from_slice(&generation.to_le_bytes());
            out.extend_from_slice(&frame_seq.to_le_bytes());
            Ok(out)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn encode_slhv_packet(
    frame_seq: u64,
    pts_us: u64,
    display_id: u32,
    width: u16,
    height: u16,
    generation: u32,
    flags: u16,
    codec_config: &[u8],
    payload: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    if width == 0 || height == 0 {
        return Err(ProtocolError::InvalidBridgePacket(format!(
            "invalid SLHV dimensions: {width}x{height}"
        )));
    }
    if codec_config.len() > MAX_CODEC_CONFIG_BYTES || codec_config.len() > u16::MAX as usize {
        return Err(ProtocolError::FrameTooLarge {
            size: codec_config.len(),
            max: MAX_CODEC_CONFIG_BYTES,
        });
    }
    if payload.is_empty() {
        return Err(ProtocolError::InvalidBridgePacket(
            "empty SLHV payload".into(),
        ));
    }
    if payload.len() > MAX_HW_VIDEO_PAYLOAD_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: payload.len(),
            max: MAX_HW_VIDEO_PAYLOAD_BYTES,
        });
    }

    let mut out = Vec::with_capacity(SLHV_HEADER_BYTES + codec_config.len() + payload.len());
    out.extend_from_slice(&SLHV_MAGIC);
    out.extend_from_slice(&frame_seq.to_le_bytes());
    out.extend_from_slice(&pts_us.to_le_bytes());
    out.extend_from_slice(&display_id.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&generation.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&(codec_config.len() as u16).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(codec_config);
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn decode_slhv_packet(buf: &[u8]) -> Result<(SlhvHeader, &[u8], &[u8]), ProtocolError> {
    if buf.len() < SLHV_HEADER_BYTES {
        return Err(ProtocolError::TruncatedFrame {
            expected: SLHV_HEADER_BYTES,
            actual: buf.len(),
        });
    }
    if buf[0..4] != SLHV_MAGIC {
        return Err(ProtocolError::InvalidBridgePacket(
            "invalid SLHV magic header".into(),
        ));
    }
    let header = SlhvHeader {
        frame_seq: read_u64_le(buf, 4),
        pts_us: read_u64_le(buf, 12),
        display_id: read_u32_le(buf, 20),
        width: read_u16_le(buf, 24),
        height: read_u16_le(buf, 26),
        generation: read_u32_le(buf, 28),
        flags: read_u16_le(buf, 32),
        config_len: read_u16_le(buf, 34),
        payload_len: read_u32_le(buf, 36),
    };
    if header.width == 0 || header.height == 0 {
        return Err(ProtocolError::InvalidBridgePacket(format!(
            "invalid SLHV dimensions: {}x{}",
            header.width, header.height
        )));
    }
    let config_len = usize::from(header.config_len);
    let payload_len = header.payload_len as usize;
    if config_len > MAX_CODEC_CONFIG_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: config_len,
            max: MAX_CODEC_CONFIG_BYTES,
        });
    }
    if payload_len == 0 {
        return Err(ProtocolError::InvalidBridgePacket(
            "empty SLHV payload".into(),
        ));
    }
    if payload_len > MAX_HW_VIDEO_PAYLOAD_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            size: payload_len,
            max: MAX_HW_VIDEO_PAYLOAD_BYTES,
        });
    }
    let expected = SLHV_HEADER_BYTES + config_len + payload_len;
    ensure_exact_len(buf, expected)?;
    let config_start = SLHV_HEADER_BYTES;
    let payload_start = config_start + config_len;
    Ok((
        header,
        &buf[config_start..payload_start],
        &buf[payload_start..expected],
    ))
}

pub fn decode_ws_client_packet(buf: &[u8]) -> Result<WsClientPacket, ProtocolError> {
    let Some(&opcode) = buf.first() else {
        return Err(ProtocolError::InvalidBridgePacket("empty packet".into()));
    };

    match opcode {
        WS_OPCODE_ACK => {
            ensure_exact_len(buf, 9)?;
            Ok(WsClientPacket::WsAck {
                frame_seq: read_u64_le(buf, 1),
            })
        }
        WS_OPCODE_POINTER_MOVE => {
            ensure_exact_len(buf, 17)?;
            Ok(WsClientPacket::PointerMove {
                display_id: read_u32_le(buf, 1),
                nx: read_f32_le(buf, 5, "nx")?,
                ny: read_f32_le(buf, 9, "ny")?,
                input_seq: read_u32_le(buf, 13),
            })
        }
        WS_OPCODE_MOUSE_BUTTON => {
            ensure_exact_len(buf, 19)?;
            let button = MouseButton::try_from(buf[17])?;
            let pressed = decode_bool_byte(buf[18])?;
            Ok(WsClientPacket::MouseButton {
                display_id: read_u32_le(buf, 1),
                nx: read_f32_le(buf, 5, "nx")?,
                ny: read_f32_le(buf, 9, "ny")?,
                input_seq: read_u32_le(buf, 13),
                button,
                pressed,
            })
        }
        WS_OPCODE_MOUSE_SCROLL => {
            ensure_exact_len(buf, 25)?;
            Ok(WsClientPacket::MouseScroll {
                display_id: read_u32_le(buf, 1),
                nx: read_f32_le(buf, 5, "nx")?,
                ny: read_f32_le(buf, 9, "ny")?,
                input_seq: read_u32_le(buf, 13),
                dx: read_f32_le(buf, 17, "dx")?,
                dy: read_f32_le(buf, 21, "dy")?,
            })
        }
        WS_OPCODE_KEY_EVENT => {
            ensure_exact_len(buf, 4)?;
            let code = PhysicalKeyCode(read_u16_le(buf, 1));
            let pressed = decode_bool_byte(buf[3])?;
            Ok(WsClientPacket::KeyEvent { code, pressed })
        }
        WS_OPCODE_TEXT_INPUT => {
            if buf.len() < 5 {
                return Err(ProtocolError::TruncatedFrame {
                    expected: 5,
                    actual: buf.len(),
                });
            }
            let byte_len = read_u32_le(buf, 1) as usize;
            if byte_len > MAX_TEXT_INPUT_BYTES {
                return Err(ProtocolError::TextInputTooLarge {
                    size: byte_len,
                    max: MAX_TEXT_INPUT_BYTES,
                });
            }
            let expected = 5 + byte_len;
            ensure_exact_len(buf, expected)?;
            let text = std::str::from_utf8(&buf[5..expected])?.to_owned();
            Ok(WsClientPacket::TextInput { text })
        }
        WS_OPCODE_RELEASE_ALL_KEYS => {
            ensure_exact_len(buf, 1)?;
            Ok(WsClientPacket::ReleaseAllKeys)
        }
        WS_OPCODE_PRESENT_STATS => {
            ensure_exact_len(buf, 17)?;
            Ok(WsClientPacket::PresentStats {
                submitted_draw_fps: read_f32_le(buf, 1, "submitted_draw_fps")?,
                dropped_frames: read_u32_le(buf, 5),
                decode_ms: read_f32_le(buf, 9, "decode_ms")?,
                present_ms: read_f32_le(buf, 13, "present_ms")?,
            })
        }
        WS_OPCODE_HW_ACK => {
            ensure_exact_len(buf, 13)?;
            Ok(WsClientPacket::HwAck {
                generation: read_u32_le(buf, 1),
                frame_seq: read_u64_le(buf, 5),
            })
        }
        other => Err(ProtocolError::InvalidBridgeOpcode(other)),
    }
}
