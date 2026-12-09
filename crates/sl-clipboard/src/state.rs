use sha2::{Digest, Sha256};
use sl_protocol::{
    ClipboardKind, ClipboardPacket, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES,
};
use tracing::debug;

use crate::{ClipboardBackend, ClipboardContent, ClipboardError};

pub fn compute_clipboard_sha256(payload: &[u8]) -> [u8; 32] {
    Sha256::digest(payload).into()
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PendingRemoteWrite {
    pub sha256: [u8; 32],
    pub post_write_seq: Option<u64>,
}

/// Echo-safe clipboard synchronization engine using one-shot remote-write suppression.
///
/// Supports intentional `X -> Y -> X` re-copies without feedback loops and handles
/// `ClipboardContent::Empty` cleanly without panicking or emitting empty packets.
#[derive(Clone, Debug, Default)]
pub struct ClipboardSyncEngine {
    last_observed_hash: Option<[u8; 32]>,
    pending_remote_suppression: Option<PendingRemoteWrite>,
}

impl ClipboardSyncEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_observed_hash(&self) -> Option<[u8; 32]> {
        self.last_observed_hash
    }

    pub fn pending_remote_suppression(&self) -> Option<PendingRemoteWrite> {
        self.pending_remote_suppression
    }

    /// Polls the local clipboard backend and returns `Ok(Some(ClipboardPacket))` only when
    /// genuine new local content within size limits is observed.
    pub fn poll_local(
        &mut self,
        backend: &mut dyn ClipboardBackend,
    ) -> Result<Option<ClipboardPacket>, ClipboardError> {
        let (content, seq) = backend.read()?;

        let (kind, payload) = match content {
            ClipboardContent::Empty => {
                self.pending_remote_suppression = None;
                self.last_observed_hash = None;
                return Ok(None);
            }
            ClipboardContent::Text(text) => {
                let bytes = text.into_bytes();
                if bytes.len() > MAX_CLIPBOARD_TEXT_BYTES {
                    debug!(
                        size = bytes.len(),
                        max = MAX_CLIPBOARD_TEXT_BYTES,
                        "skipping oversized local clipboard text"
                    );
                    self.pending_remote_suppression = None;
                    self.last_observed_hash = None;
                    return Ok(None);
                }
                (ClipboardKind::Text, bytes)
            }
            ClipboardContent::ImageRgba {
                width,
                height,
                rgba,
            } => {
                let expected = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4));
                if width == 0
                    || height == 0
                    || expected != Some(rgba.len())
                    || rgba.len() > MAX_CLIPBOARD_IMAGE_BYTES
                {
                    debug!(
                        width,
                        height,
                        size = rgba.len(),
                        max = MAX_CLIPBOARD_IMAGE_BYTES,
                        "skipping invalid or oversized local clipboard RGBA image"
                    );
                    self.pending_remote_suppression = None;
                    self.last_observed_hash = None;
                    return Ok(None);
                }
                (ClipboardKind::ImageRgba { width, height }, rgba)
            }
        };

        let cur_hash = compute_clipboard_sha256(&payload);

        if let Some(pending) = self.pending_remote_suppression {
            let seq_matches = match (pending.post_write_seq, seq) {
                (Some(expected), Some(actual)) => expected == actual,
                _ => true,
            };
            if cur_hash == pending.sha256 && seq_matches {
                self.last_observed_hash = Some(cur_hash);
                self.pending_remote_suppression = None;
                return Ok(None);
            }
            // Stale suppression no longer applies (local content diverged or seq moved on).
            self.pending_remote_suppression = None;
        }

        if self.last_observed_hash == Some(cur_hash) {
            return Ok(None);
        }

        self.last_observed_hash = Some(cur_hash);
        Ok(Some(ClipboardPacket {
            kind,
            sha256: cur_hash,
            payload,
        }))
    }

    /// Validates a remote [`ClipboardPacket`] (size caps, image bounds, UTF-8, and SHA-256),
    /// writes it to `backend`, and arms one-shot suppression for the written value.
    pub fn apply_remote(
        &mut self,
        packet: &ClipboardPacket,
        backend: &mut dyn ClipboardBackend,
    ) -> Result<bool, ClipboardError> {
        let content = match packet.kind {
            ClipboardKind::Text => {
                if packet.payload.len() > MAX_CLIPBOARD_TEXT_BYTES {
                    return Err(ClipboardError::TextTooLarge {
                        size: packet.payload.len(),
                        max: MAX_CLIPBOARD_TEXT_BYTES,
                    });
                }
                let computed = compute_clipboard_sha256(&packet.payload);
                if computed != packet.sha256 {
                    return Err(ClipboardError::HashMismatch);
                }
                let text = std::str::from_utf8(&packet.payload)
                    .map_err(|e| ClipboardError::InvalidUtf8(e.to_string()))?
                    .to_string();
                ClipboardContent::Text(text)
            }
            ClipboardKind::ImageRgba { width, height } => {
                if packet.payload.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return Err(ClipboardError::ImageTooLarge {
                        size: packet.payload.len(),
                        max: MAX_CLIPBOARD_IMAGE_BYTES,
                    });
                }
                let expected = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4));
                if width == 0 || height == 0 || expected != Some(packet.payload.len()) {
                    return Err(ClipboardError::InvalidImageDimensions {
                        width,
                        height,
                        actual: packet.payload.len(),
                    });
                }
                let computed = compute_clipboard_sha256(&packet.payload);
                if computed != packet.sha256 {
                    return Err(ClipboardError::HashMismatch);
                }
                ClipboardContent::ImageRgba {
                    width,
                    height,
                    rgba: packet.payload.clone(),
                }
            }
        };

        let post_write_seq = backend.write(&content)?;
        self.last_observed_hash = Some(packet.sha256);
        self.pending_remote_suppression = Some(PendingRemoteWrite {
            sha256: packet.sha256,
            post_write_seq,
        });
        Ok(true)
    }
}

#[derive(Clone, Debug)]
pub struct MockClipboard {
    content: ClipboardContent,
    seq: u64,
    emit_sequence: bool,
    write_count: usize,
}

impl Default for MockClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl MockClipboard {
    pub fn new() -> Self {
        Self {
            content: ClipboardContent::Empty,
            seq: 0,
            emit_sequence: true,
            write_count: 0,
        }
    }

    pub fn with_content(content: ClipboardContent) -> Self {
        Self {
            content,
            seq: 1,
            emit_sequence: true,
            write_count: 0,
        }
    }

    pub fn with_no_sequence_counter(mut self) -> Self {
        self.emit_sequence = false;
        self
    }

    pub fn set_local(&mut self, content: ClipboardContent) -> u64 {
        self.content = content;
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    pub fn current(&self) -> &ClipboardContent {
        &self.content
    }

    pub fn sequence(&self) -> u64 {
        self.seq
    }

    pub fn write_count(&self) -> usize {
        self.write_count
    }
}

impl ClipboardBackend for MockClipboard {
    fn read(&mut self) -> Result<(ClipboardContent, Option<u64>), ClipboardError> {
        let seq = self.emit_sequence.then_some(self.seq);
        Ok((self.content.clone(), seq))
    }

    fn write(&mut self, content: &ClipboardContent) -> Result<Option<u64>, ClipboardError> {
        self.content = content.clone();
        self.seq = self.seq.saturating_add(1);
        self.write_count += 1;
        Ok(self.emit_sequence.then_some(self.seq))
    }
}
