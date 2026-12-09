use std::time::Instant;

use rayon::prelude::*;
use sl_protocol::{QualityMode, TileEncoding, VideoFramePacket, VideoTile};

use crate::tile::{
    copy_tile_rgba, encode_tile_jpeg, encode_tile_lz4, extract_tile_rgba, frame_byte_len,
    grid_dims, is_solid_tile, is_text_tile, is_tile_dirty, tile_rect,
};
use crate::{
    CodecError, CRISP_TEXT_MAX_PAYLOAD_BYTES, LOSSY_MOTION_RATIO_THRESHOLD,
    REFINEMENT_TILES_PER_TICK, SETTLE_DIRTY_RATIO_THRESHOLD, SETTLE_ELAPSED_MS, SETTLE_MIN_TICKS,
};

pub struct TileEncoder {
    mode: QualityMode,
    generation: u32,
    frame_seq: u64,
    ref_width: u16,
    ref_height: u16,
    ref_frame: Vec<u8>,
    lossy_text_mask: Vec<bool>,
    lossy_text_count: usize,
    settle_start_ms: Option<u64>,
    settle_ticks: u32,
}

impl TileEncoder {
    pub fn new(mode: QualityMode) -> Self {
        Self {
            mode,
            generation: 1,
            frame_seq: 0,
            ref_width: 0,
            ref_height: 0,
            ref_frame: Vec::new(),
            lossy_text_mask: Vec::new(),
            lossy_text_count: 0,
            settle_start_ms: None,
            settle_ticks: 0,
        }
    }

    pub fn set_mode(&mut self, mode: QualityMode) {
        self.mode = mode;
        if mode == QualityMode::Smooth {
            self.lossy_text_mask.fill(false);
            self.lossy_text_count = 0;
        }
    }

    pub fn mode(&self) -> QualityMode {
        self.mode
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    pub fn reset_generation(&mut self, new_generation: u32) {
        self.generation = new_generation;
        self.ref_width = 0;
        self.ref_height = 0;
        self.ref_frame.clear();
        self.lossy_text_mask.clear();
        self.lossy_text_count = 0;
        self.settle_start_ms = None;
        self.settle_ticks = 0;
    }

    pub fn has_pending_refinement(&self) -> bool {
        self.lossy_text_count > 0
    }

    fn set_lossy_bit(&mut self, idx: usize, pending: bool) {
        let prev = self.lossy_text_mask[idx];
        if prev != pending {
            self.lossy_text_mask[idx] = pending;
            if pending {
                self.lossy_text_count += 1;
            } else {
                self.lossy_text_count -= 1;
            }
        }
    }

    pub fn encode_frame(
        &mut self,
        display_id: u32,
        width: u16,
        height: u16,
        rgba: &[u8],
        now_ms: u64,
    ) -> Result<Option<VideoFramePacket>, CodecError> {
        let expected_len = frame_byte_len(width, height)?;
        if rgba.len() != expected_len {
            return Err(CodecError::InvalidBufferLength {
                expected: expected_len,
                actual: rgba.len(),
            });
        }

        let (tiles_x, tiles_y) = grid_dims(width, height);
        let total_tiles = tiles_x
            .checked_mul(tiles_y)
            .ok_or(CodecError::DimensionOverflow)?;
        if total_tiles > usize::from(u16::MAX) {
            return Err(CodecError::TooManyTiles {
                count: total_tiles,
                max: usize::from(u16::MAX),
            });
        }

        let start = Instant::now();
        let is_keyframe =
            self.ref_frame.is_empty() || self.ref_width != width || self.ref_height != height;

        let dirty_indices: Vec<usize> = if is_keyframe {
            (0..total_tiles).collect()
        } else {
            let ref_frame = &self.ref_frame;
            (0..total_tiles)
                .into_par_iter()
                .filter(|&idx| {
                    let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                    is_tile_dirty(rgba, ref_frame, width, x, y, w, h)
                })
                .collect()
        };

        let dirty_ratio = dirty_indices.len() as f32 / total_tiles as f32;

        // Compute prospective settle state (applied cleanly alongside encoding).
        let (next_settle_start, next_settle_ticks) =
            if is_keyframe || dirty_ratio >= SETTLE_DIRTY_RATIO_THRESHOLD {
                (None, 0)
            } else {
                match self.settle_start_ms {
                    None => (Some(now_ms), 1),
                    Some(start_ms) => (Some(start_ms), self.settle_ticks.saturating_add(1)),
                }
            };

        let settled = next_settle_start
            .is_some_and(|start_ms| now_ms.saturating_sub(start_ms) >= SETTLE_ELAPSED_MS)
            && next_settle_ticks >= SETTLE_MIN_TICKS;

        // Encode dirty tiles in parallel according to QualityMode.
        let mut tiles = Vec::new();
        let mut mask_updates: Vec<(usize, bool)> = Vec::new();

        if !dirty_indices.is_empty() {
            match self.mode {
                QualityMode::Auto => {
                    let jpeg_quality = if dirty_ratio > 0.75 { 72 } else { 82 };
                    let encoded: Vec<(usize, VideoTile, bool)> = dirty_indices
                        .par_iter()
                        .map(|&idx| -> Result<(usize, VideoTile, bool), CodecError> {
                            let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                            let tile_rgba = extract_tile_rgba(rgba, width, x, y, w, h);
                            if is_solid_tile(&tile_rgba) {
                                let payload = encode_tile_lz4(&tile_rgba);
                                return Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Lz4Rgba,
                                        payload,
                                    },
                                    false,
                                ));
                            }
                            let text = is_text_tile(&tile_rgba, w, h);
                            if dirty_ratio <= LOSSY_MOTION_RATIO_THRESHOLD && text {
                                let payload = encode_tile_lz4(&tile_rgba);
                                Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Lz4Rgba,
                                        payload,
                                    },
                                    false,
                                ))
                            } else {
                                let payload = encode_tile_jpeg(&tile_rgba, w, h, jpeg_quality)?;
                                Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Jpeg,
                                        payload,
                                    },
                                    text,
                                ))
                            }
                        })
                        .collect::<Result<Vec<_>, CodecError>>()?;

                    tiles.reserve(encoded.len());
                    mask_updates.reserve(encoded.len());
                    for (idx, tile, pending) in encoded {
                        tiles.push(tile);
                        mask_updates.push((idx, pending));
                    }
                }
                QualityMode::CrispText => {
                    let lz4_tiles: Vec<(usize, VideoTile)> = dirty_indices
                        .par_iter()
                        .map(|&idx| {
                            let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                            let tile_rgba = extract_tile_rgba(rgba, width, x, y, w, h);
                            let payload = encode_tile_lz4(&tile_rgba);
                            (
                                idx,
                                VideoTile {
                                    x,
                                    y,
                                    w,
                                    h,
                                    encoding: TileEncoding::Lz4Rgba,
                                    payload,
                                },
                            )
                        })
                        .collect();

                    let total_payload: usize =
                        lz4_tiles.iter().map(|(_, t)| t.payload.len()).sum();
                    if total_payload <= CRISP_TEXT_MAX_PAYLOAD_BYTES {
                        tiles.reserve(lz4_tiles.len());
                        mask_updates.reserve(lz4_tiles.len());
                        for (idx, tile) in lz4_tiles {
                            tiles.push(tile);
                            mask_updates.push((idx, false));
                        }
                    } else {
                        let fallback: Vec<(usize, VideoTile, bool)> = dirty_indices
                            .par_iter()
                            .map(|&idx| -> Result<(usize, VideoTile, bool), CodecError> {
                                let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                                let tile_rgba = extract_tile_rgba(rgba, width, x, y, w, h);
                                let text = is_text_tile(&tile_rgba, w, h);
                                let payload = encode_tile_jpeg(&tile_rgba, w, h, 82)?;
                                Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Jpeg,
                                        payload,
                                    },
                                    text,
                                ))
                            })
                            .collect::<Result<Vec<_>, CodecError>>()?;

                        tiles.reserve(fallback.len());
                        mask_updates.reserve(fallback.len());
                        for (idx, tile, pending) in fallback {
                            tiles.push(tile);
                            mask_updates.push((idx, pending));
                        }
                    }
                }
                QualityMode::Smooth => {
                    let smooth_tiles: Vec<(usize, VideoTile)> = dirty_indices
                        .par_iter()
                        .map(|&idx| -> Result<(usize, VideoTile), CodecError> {
                            let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                            let tile_rgba = extract_tile_rgba(rgba, width, x, y, w, h);
                            if is_solid_tile(&tile_rgba) {
                                let payload = encode_tile_lz4(&tile_rgba);
                                Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Lz4Rgba,
                                        payload,
                                    },
                                ))
                            } else {
                                let payload = encode_tile_jpeg(&tile_rgba, w, h, 78)?;
                                Ok((
                                    idx,
                                    VideoTile {
                                        x,
                                        y,
                                        w,
                                        h,
                                        encoding: TileEncoding::Jpeg,
                                        payload,
                                    },
                                ))
                            }
                        })
                        .collect::<Result<Vec<_>, CodecError>>()?;

                    tiles.reserve(smooth_tiles.len());
                    mask_updates.reserve(smooth_tiles.len());
                    for (idx, tile) in smooth_tiles {
                        tiles.push(tile);
                        mask_updates.push((idx, false));
                    }
                }
            }
        }

        // Commit state updates now that fallible dirty-tile encoding succeeded.
        self.settle_start_ms = next_settle_start;
        self.settle_ticks = next_settle_ticks;

        if is_keyframe {
            self.lossy_text_mask = vec![false; total_tiles];
            self.lossy_text_count = 0;
        }
        for (idx, pending) in mask_updates {
            self.set_lossy_bit(idx, pending);
        }

        // Static lossless text refinement: explicitly bypasses the 0-dirty skip once settled.
        if settled && self.lossy_text_count > 0 && self.mode != QualityMode::Smooth {
            let refinement_indices: Vec<usize> = self
                .lossy_text_mask
                .iter()
                .enumerate()
                .filter_map(|(idx, &pending)| {
                    (pending && dirty_indices.binary_search(&idx).is_err()).then_some(idx)
                })
                .take(REFINEMENT_TILES_PER_TICK)
                .collect();

            if !refinement_indices.is_empty() {
                let refined_tiles: Vec<VideoTile> = refinement_indices
                    .par_iter()
                    .map(|&idx| {
                        let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                        let tile_rgba = extract_tile_rgba(rgba, width, x, y, w, h);
                        let payload = encode_tile_lz4(&tile_rgba);
                        VideoTile {
                            x,
                            y,
                            w,
                            h,
                            encoding: TileEncoding::Lz4Rgba,
                            payload,
                        }
                    })
                    .collect();

                for idx in refinement_indices {
                    self.set_lossy_bit(idx, false);
                }
                tiles.extend(refined_tiles);
            }
        }

        if tiles.is_empty() {
            return Ok(None);
        }

        if is_keyframe {
            self.ref_width = width;
            self.ref_height = height;
            self.ref_frame.clear();
            self.ref_frame.extend_from_slice(rgba);
        } else if !dirty_indices.is_empty() {
            if dirty_indices.len() * 2 >= total_tiles {
                self.ref_frame.copy_from_slice(rgba);
            } else {
                for &idx in &dirty_indices {
                    let (x, y, w, h) = tile_rect(idx, tiles_x, width, height);
                    copy_tile_rgba(&mut self.ref_frame, rgba, width, x, y, w, h);
                }
            }
        }

        self.frame_seq += 1;
        let encode_ms = start.elapsed().as_secs_f32() * 1000.0;

        Ok(Some(VideoFramePacket {
            generation: self.generation,
            frame_seq: self.frame_seq,
            display_id,
            width,
            height,
            is_keyframe,
            capture_ms: 0.0,
            encode_ms,
            tiles,
        }))
    }
}
