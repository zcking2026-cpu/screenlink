use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use sl_protocol::{TileEncoding, VideoTile};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::{CodecError, TILE_SIZE};

pub const TILE_SIZE_USIZE: usize = TILE_SIZE as usize;
const MAX_TEXT_DISTINCT_COLORS: usize = 24;

#[derive(Clone, Debug)]
pub struct DecodedTile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub pixels: Vec<u8>,
}

pub fn frame_byte_len(width: u16, height: u16) -> Result<usize, CodecError> {
    if width == 0 || height == 0 {
        return Err(CodecError::InvalidDimensions { width, height });
    }
    usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(CodecError::DimensionOverflow)
}

pub fn grid_dims(width: u16, height: u16) -> (usize, usize) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    (
        usize::from(width).div_ceil(TILE_SIZE_USIZE),
        usize::from(height).div_ceil(TILE_SIZE_USIZE),
    )
}

pub fn tile_rect(tile_idx: usize, tiles_x: usize, width: u16, height: u16) -> (u16, u16, u16, u16) {
    let tx = tile_idx % tiles_x;
    let ty = tile_idx / tiles_x;
    let x = tx * TILE_SIZE_USIZE;
    let y = ty * TILE_SIZE_USIZE;
    let w = (usize::from(width) - x).min(TILE_SIZE_USIZE);
    let h = (usize::from(height) - y).min(TILE_SIZE_USIZE);
    (x as u16, y as u16, w as u16, h as u16)
}

pub fn validate_tile_bounds(
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    frame_width: u16,
    frame_height: u16,
) -> Result<usize, CodecError> {
    let x_end_ok = x.checked_add(w).is_some_and(|end| end <= frame_width);
    let y_end_ok = y.checked_add(h).is_some_and(|end| end <= frame_height);
    if w == 0
        || h == 0
        || w as u32 > TILE_SIZE
        || h as u32 > TILE_SIZE
        || !x_end_ok
        || !y_end_ok
    {
        return Err(CodecError::TileOutOfBounds {
            x,
            y,
            w,
            h,
            frame_width,
            frame_height,
        });
    }
    usize::from(w)
        .checked_mul(usize::from(h))
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(CodecError::DimensionOverflow)
}

/// Compare a tile region between two full-frame RGBA buffers using 64-bit word loads.
pub fn is_tile_dirty(
    curr: &[u8],
    prev: &[u8],
    frame_width: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
) -> bool {
    let stride = usize::from(frame_width) * 4;
    let row_bytes = usize::from(w) * 4;
    let x_bytes = usize::from(x) * 4;
    for dy in 0..usize::from(h) {
        let start = (usize::from(y) + dy) * stride + x_bytes;
        let end = start + row_bytes;
        let row_curr = &curr[start..end];
        let row_prev = &prev[start..end];

        let (curr_chunks, curr_rem) = row_curr.as_chunks::<8>();
        let (prev_chunks, prev_rem) = row_prev.as_chunks::<8>();
        for (c, p) in curr_chunks.iter().zip(prev_chunks.iter()) {
            if u64::from_ne_bytes(*c) != u64::from_ne_bytes(*p) {
                return true;
            }
        }
        if curr_rem != prev_rem {
            return true;
        }
    }
    false
}

pub fn extract_tile_rgba(
    rgba: &[u8],
    frame_width: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
) -> Vec<u8> {
    let stride = usize::from(frame_width) * 4;
    let row_bytes = usize::from(w) * 4;
    let x_bytes = usize::from(x) * 4;
    let mut out = Vec::with_capacity(row_bytes * usize::from(h));
    for dy in 0..usize::from(h) {
        let start = (usize::from(y) + dy) * stride + x_bytes;
        out.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    out
}

pub fn copy_tile_rgba(
    dst: &mut [u8],
    src: &[u8],
    frame_width: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
) {
    let stride = usize::from(frame_width) * 4;
    let row_bytes = usize::from(w) * 4;
    let x_bytes = usize::from(x) * 4;
    for dy in 0..usize::from(h) {
        let start = (usize::from(y) + dy) * stride + x_bytes;
        let end = start + row_bytes;
        dst[start..end].copy_from_slice(&src[start..end]);
    }
}

pub fn blit_tile_rgba(
    dst: &mut [u8],
    frame_width: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    tile_rgba: &[u8],
) {
    let stride = usize::from(frame_width) * 4;
    let row_bytes = usize::from(w) * 4;
    let x_bytes = usize::from(x) * 4;
    for dy in 0..usize::from(h) {
        let dst_start = (usize::from(y) + dy) * stride + x_bytes;
        let src_start = dy * row_bytes;
        dst[dst_start..dst_start + row_bytes]
            .copy_from_slice(&tile_rgba[src_start..src_start + row_bytes]);
    }
}

/// Strided 64-pixel probe counting distinct 5-bit-per-channel quantized RGB colors.
/// Tiles with `<= 24` distinct colors are classified as crisp text / flat UI.
pub fn is_text_tile(tile_rgba: &[u8], w: u16, h: u16) -> bool {
    let width = usize::from(w);
    let height = usize::from(h);
    let pixel_count = width * height;
    if pixel_count == 0 {
        return false;
    }

    let mut seen = [0u16; MAX_TEXT_DISTINCT_COLORS];
    let mut count = 0usize;

    let mut record = |offset: usize| -> bool {
        let r = u16::from(tile_rgba[offset] >> 3);
        let g = u16::from(tile_rgba[offset + 1] >> 3);
        let b = u16::from(tile_rgba[offset + 2] >> 3);
        let quantized = (r << 10) | (g << 5) | b;
        if seen[..count].contains(&quantized) {
            return true;
        }
        if count >= MAX_TEXT_DISTINCT_COLORS {
            return false;
        }
        seen[count] = quantized;
        count += 1;
        true
    };

    if pixel_count <= 64 {
        for i in 0..pixel_count {
            if !record(i * 4) {
                return false;
            }
        }
        return true;
    }

    let (rows, cols) = if height <= width {
        let r = height.min(8);
        let c = (64 / r).min(width);
        (r, c)
    } else {
        let c = width.min(8);
        let r = (64 / c).min(height);
        (r, c)
    };

    for gy in 0..rows {
        let py = (gy * height) / rows;
        for gx in 0..cols {
            let px = (gx * width) / cols;
            let offset = (py * width + px) * 4;
            if !record(offset) {
                return false;
            }
        }
    }

    true
}

/// Returns `true` if every pixel in `tile_rgba` has the exact same RGBA value.
pub fn is_solid_tile(tile_rgba: &[u8]) -> bool {
    let (pixels, _) = tile_rgba.as_chunks::<4>();
    let Some((first, rest)) = pixels.split_first() else {
        return false;
    };
    rest.iter().all(|px| px == first)
}

/// Raw LZ4 block compression with NO prepended uncompressed-size header.
pub fn encode_tile_lz4(tile_rgba: &[u8]) -> Vec<u8> {
    lz4_flex::block::compress(tile_rgba)
}

pub fn encode_tile_jpeg(
    tile_rgba: &[u8],
    w: u16,
    h: u16,
    quality: u8,
) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new(&mut out, quality);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode(tile_rgba, w, h, ColorType::Rgba)
        .map_err(|e| CodecError::JpegEncodeFailed(e.to_string()))?;
    Ok(out)
}

/// Strictly bounded tile decoding (F-011):
/// - Validates tile bounds & checked byte size first.
/// - For `Lz4Rgba`, decompresses into a buffer sized strictly to `w * h * 4` via `decompress_into`
///   and verifies exact returned length.
/// - For `Jpeg`, decodes headers first and verifies `dimensions() == Some((w, h))` before
///   allocating or decoding pixel data.
pub fn decode_tile(
    tile: &VideoTile,
    frame_width: u16,
    frame_height: u16,
) -> Result<DecodedTile, CodecError> {
    let expected_len =
        validate_tile_bounds(tile.x, tile.y, tile.w, tile.h, frame_width, frame_height)?;

    let pixels = match tile.encoding {
        TileEncoding::Lz4Rgba => {
            let mut buf = vec![0u8; expected_len];
            let written = lz4_flex::block::decompress_into(&tile.payload, &mut buf)
                .map_err(|e| CodecError::Lz4DecodeFailed(e.to_string()))?;
            if written != expected_len {
                return Err(CodecError::Lz4LengthMismatch {
                    expected: expected_len,
                    actual: written,
                });
            }
            buf
        }
        TileEncoding::Jpeg => {
            let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
            let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&tile.payload), options);
            decoder
                .decode_headers()
                .map_err(|e| CodecError::JpegDecodeFailed(e.to_string()))?;

            let actual_dims = decoder.dimensions().ok_or_else(|| {
                CodecError::JpegDecodeFailed("missing JPEG dimensions after decode_headers".into())
            })?;
            let expected_dims = (usize::from(tile.w), usize::from(tile.h));
            if actual_dims != expected_dims {
                return Err(CodecError::JpegDimensionMismatch {
                    expected_w: tile.w,
                    expected_h: tile.h,
                    actual_w: actual_dims.0,
                    actual_h: actual_dims.1,
                });
            }

            let required_buf = decoder.output_buffer_size().ok_or_else(|| {
                CodecError::JpegDecodeFailed("unable to compute JPEG output buffer size".into())
            })?;
            if required_buf != expected_len {
                return Err(CodecError::JpegDecodeFailed(format!(
                    "unexpected JPEG RGBA output size: expected {expected_len}, got {required_buf}"
                )));
            }

            let bounded_options = decoder
                .options()
                .set_max_width(expected_dims.0)
                .set_max_height(expected_dims.1);
            decoder.set_options(bounded_options);

            let mut buf = vec![0u8; expected_len];
            decoder
                .decode_into(&mut buf)
                .map_err(|e| CodecError::JpegDecodeFailed(e.to_string()))?;
            buf
        }
    };

    Ok(DecodedTile {
        x: tile.x,
        y: tile.y,
        w: tile.w,
        h: tile.h,
        pixels,
    })
}
