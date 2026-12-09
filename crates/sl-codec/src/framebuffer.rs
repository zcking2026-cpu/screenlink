use rayon::prelude::*;
use sl_protocol::{
    VideoFramePacket, SLVF_FLAG_FULL_SNAPSHOT, SLVF_FLAG_GENERATION_CHANGED, SLVF_HEADER_BYTES,
    SLVF_MAGIC,
};

use crate::tile::{
    blit_tile_rgba, decode_tile, frame_byte_len, grid_dims, tile_rect, validate_tile_bounds,
    DecodedTile, TILE_SIZE_USIZE,
};
use crate::{CodecError, MAX_FRAMEBUFFER_BYTES};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    IgnoredStaleGeneration,
}

pub struct ClientFramebuffer {
    width: u16,
    height: u16,
    tiles_x: usize,
    tiles_y: usize,
    pixels: Vec<u8>,
    dirty_mask: Vec<bool>,
    active_generation: u32,
    last_frame_seq: u64,
    generation_changed: bool,
    full_snapshot_pending: bool,
}

impl Default for ClientFramebuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientFramebuffer {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            tiles_x: 0,
            tiles_y: 0,
            pixels: Vec::new(),
            dirty_mask: Vec::new(),
            active_generation: 0,
            last_frame_seq: 0,
            generation_changed: false,
            full_snapshot_pending: false,
        }
    }

    pub fn apply_frame(&mut self, packet: &VideoFramePacket) -> Result<ApplyOutcome, CodecError> {
        if packet.generation < self.active_generation {
            return Ok(ApplyOutcome::IgnoredStaleGeneration);
        }

        // Validate frame dimensions and bounded memory limits before allocating or decoding.
        let frame_bytes = frame_byte_len(packet.width, packet.height)?;
        if frame_bytes > MAX_FRAMEBUFFER_BYTES {
            return Err(CodecError::FrameTooLarge {
                bytes: frame_bytes,
                max: MAX_FRAMEBUFFER_BYTES,
            });
        }

        let gen_or_dims_changed = self.pixels.is_empty()
            || packet.generation > self.active_generation
            || self.width != packet.width
            || self.height != packet.height;
        if gen_or_dims_changed && !packet.is_keyframe {
            return Err(CodecError::KeyframeRequired {
                generation: packet.generation,
                width: packet.width,
                height: packet.height,
            });
        }

        let (tiles_x, tiles_y) = grid_dims(packet.width, packet.height);
        let total_tiles = tiles_x
            .checked_mul(tiles_y)
            .ok_or(CodecError::DimensionOverflow)?;
        if total_tiles > usize::from(u16::MAX) {
            return Err(CodecError::TooManyTiles {
                count: total_tiles,
                max: usize::from(u16::MAX),
            });
        }
        if packet.tiles.len() > usize::from(u16::MAX) {
            return Err(CodecError::TooManyTiles {
                count: packet.tiles.len(),
                max: usize::from(u16::MAX),
            });
        }

        // Pre-validate every tile rectangle and bound total staged decoded bytes before decoding.
        let mut staged_total_bytes = 0usize;
        for tile in &packet.tiles {
            let tile_bytes =
                validate_tile_bounds(tile.x, tile.y, tile.w, tile.h, packet.width, packet.height)?;
            staged_total_bytes = staged_total_bytes
                .checked_add(tile_bytes)
                .ok_or(CodecError::DimensionOverflow)?;
            if staged_total_bytes > MAX_FRAMEBUFFER_BYTES {
                return Err(CodecError::FrameTooLarge {
                    bytes: staged_total_bytes,
                    max: MAX_FRAMEBUFFER_BYTES,
                });
            }
        }

        // Decode all tiles in parallel into staged buffers before touching self.pixels.
        let staged: Vec<DecodedTile> = packet
            .tiles
            .par_iter()
            .map(|tile| decode_tile(tile, packet.width, packet.height))
            .collect::<Result<Vec<_>, CodecError>>()?;

        // Commit phase: every tile decoded cleanly, now update framebuffer state atomically.
        if gen_or_dims_changed {
            self.pixels = vec![0u8; frame_bytes];
            self.width = packet.width;
            self.height = packet.height;
            self.tiles_x = tiles_x;
            self.tiles_y = tiles_y;
            self.dirty_mask = vec![self.full_snapshot_pending; total_tiles];
            self.active_generation = packet.generation;
            self.generation_changed = true;
        }

        for tile in &staged {
            blit_tile_rgba(
                &mut self.pixels,
                self.width,
                tile.x,
                tile.y,
                tile.w,
                tile.h,
                &tile.pixels,
            );

            let tx_start = usize::from(tile.x) / TILE_SIZE_USIZE;
            let tx_end = (usize::from(tile.x) + usize::from(tile.w) - 1) / TILE_SIZE_USIZE;
            let ty_start = usize::from(tile.y) / TILE_SIZE_USIZE;
            let ty_end = (usize::from(tile.y) + usize::from(tile.h) - 1) / TILE_SIZE_USIZE;
            for ty in ty_start..=ty_end {
                for tx in tx_start..=tx_end {
                    self.dirty_mask[ty * self.tiles_x + tx] = true;
                }
            }
        }

        self.last_frame_seq = packet.frame_seq;
        Ok(ApplyOutcome::Applied)
    }

    pub fn mark_all_dirty(&mut self) {
        self.dirty_mask.fill(true);
        self.full_snapshot_pending = true;
    }

    pub fn take_slvf_packet(&mut self) -> Option<Vec<u8>> {
        if self.width == 0 || self.height == 0 {
            return None;
        }

        let dirty_indices: Vec<usize> = self
            .dirty_mask
            .iter()
            .enumerate()
            .filter_map(|(idx, &dirty)| dirty.then_some(idx))
            .collect();

        if dirty_indices.is_empty() && !self.generation_changed && !self.full_snapshot_pending {
            return None;
        }

        let tile_count = u16::try_from(dirty_indices.len()).ok()?;
        let mut flags = 0u16;
        if self.full_snapshot_pending {
            flags |= SLVF_FLAG_FULL_SNAPSHOT;
        }
        if self.generation_changed {
            flags |= SLVF_FLAG_GENERATION_CHANGED;
        }

        let mut total_bytes = SLVF_HEADER_BYTES;
        for &idx in &dirty_indices {
            let (_, _, w, h) = tile_rect(idx, self.tiles_x, self.width, self.height);
            total_bytes += 8 + usize::from(w) * usize::from(h) * 4;
        }

        let mut out = Vec::with_capacity(total_bytes);
        out.extend_from_slice(&SLVF_MAGIC);
        out.extend_from_slice(&self.last_frame_seq.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.active_generation.to_le_bytes());
        out.extend_from_slice(&tile_count.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        debug_assert_eq!(out.len(), SLVF_HEADER_BYTES);

        let stride = usize::from(self.width) * 4;
        for &idx in &dirty_indices {
            let (x, y, w, h) = tile_rect(idx, self.tiles_x, self.width, self.height);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());

            let row_bytes = usize::from(w) * 4;
            let x_bytes = usize::from(x) * 4;
            for dy in 0..usize::from(h) {
                let start = (usize::from(y) + dy) * stride + x_bytes;
                out.extend_from_slice(&self.pixels[start..start + row_bytes]);
            }
        }

        self.dirty_mask.fill(false);
        self.generation_changed = false;
        self.full_snapshot_pending = false;

        Some(out)
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    pub fn active_generation(&self) -> u32 {
        self.active_generation
    }
}
