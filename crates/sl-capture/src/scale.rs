use rayon::prelude::*;
use sl_protocol::ResolutionPreset;

const LOGICAL_1X_MAX_LONG_EDGE: u32 = 2560;
const CAP_1080P_MAX_LONG_EDGE: u32 = 1920;
const MIN_TEXTURE_SIZE: u32 = 256;

/// Compute the target capture dimensions for a display given its physical dimensions,
/// HiDPI scale factor, resolution preset, and the controller's maximum GPU texture size.
pub fn compute_target_dimensions(
    phys_w: u32,
    phys_h: u32,
    scale_factor: f32,
    preset: ResolutionPreset,
    controller_max_texture_size: u32,
) -> (u16, u16) {
    if phys_w == 0 || phys_h == 0 {
        return (1, 1);
    }

    let max_tex = controller_max_texture_size
        .max(MIN_TEXTURE_SIZE)
        .min(u16::MAX as u32);

    let (base_w, base_h, edge_cap) = match preset {
        ResolutionPreset::Logical1x => {
            let sf = if scale_factor.is_finite() && scale_factor > 1.0 {
                scale_factor as f64
            } else {
                1.0
            };
            let lw = (phys_w as f64 / sf).round().max(1.0);
            let lh = (phys_h as f64 / sf).round().max(1.0);
            (lw, lh, LOGICAL_1X_MAX_LONG_EDGE.min(max_tex))
        }
        ResolutionPreset::Cap1080p => (
            phys_w as f64,
            phys_h as f64,
            CAP_1080P_MAX_LONG_EDGE.min(max_tex),
        ),
        ResolutionPreset::Native => (phys_w as f64, phys_h as f64, max_tex),
    };

    let long_edge = base_w.max(base_h);
    let (scaled_w, scaled_h) = if long_edge > edge_cap as f64 {
        let ratio = edge_cap as f64 / long_edge;
        ((base_w * ratio).round(), (base_h * ratio).round())
    } else {
        (base_w, base_h)
    };

    let out_w = (scaled_w as u32).clamp(1, edge_cap) as u16;
    let out_h = (scaled_h as u32).clamp(1, edge_cap) as u16;
    (out_w, out_h)
}

/// Bilinear RGBA8888 resampler using fixed-point 8-bit weights for exact solid-color preservation.
pub fn downscale_rgba_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u16,
    dst_h: u16,
) -> Vec<u8> {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let dst_len = dw.saturating_mul(dh).saturating_mul(4);
    if dw == 0 || dh == 0 {
        return Vec::new();
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let expected_src = match sw.checked_mul(sh).and_then(|n| n.checked_mul(4)) {
        Some(n) if n > 0 && src.len() >= n => n,
        _ => return vec![0u8; dst_len],
    };

    if sw == dw && sh == dh {
        return src[..expected_src].to_vec();
    }

    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    let max_sx = (sw - 1) as f64;
    let max_sy = (sh - 1) as f64;

    // Precompute horizontal sampling indices and 0..=256 fixed-point weights.
    let mut x_table = Vec::with_capacity(dw);
    for dx in 0..dw {
        let sx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_sx);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(sw - 1);
        let wx = ((sx - x0 as f64) * 256.0).round() as u32;
        x_table.push((x0 * 4, x1 * 4, 256 - wx, wx));
    }

    let row_stride = sw * 4;
    let dst_stride = dw * 4;
    let mut out = vec![0u8; dst_len];

    out.par_chunks_exact_mut(dst_stride)
        .enumerate()
        .for_each(|(dy, dst_row)| {
            let sy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_sy);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = ((sy - y0 as f64) * 256.0).round() as u32;
            let inv_wy = 256 - wy;

            let row0 = &src[y0 * row_stride..(y0 + 1) * row_stride];
            let row1 = &src[y1 * row_stride..(y1 + 1) * row_stride];

            for (dx, &(x0_off, x1_off, inv_wx, wx)) in x_table.iter().enumerate() {
                let out_off = dx * 4;
                for c in 0..4 {
                    let p00 = row0[x0_off + c] as u32;
                    let p10 = row0[x1_off + c] as u32;
                    let p01 = row1[x0_off + c] as u32;
                    let p11 = row1[x1_off + c] as u32;

                    let top = p00 * inv_wx + p10 * wx;
                    let bot = p01 * inv_wx + p11 * wx;
                    let val = (top * inv_wy + bot * wy + 32768) >> 16;
                    dst_row[out_off + c] = val as u8;
                }
            }
        });

    out
}

/// Fused multi-threaded BGRA8888 (with arbitrary `bytes_per_row` stride) -> RGBA8888
/// converter and bilinear downscaler. Eliminates full-resolution intermediate copies on
/// Retina macOS and HiDPI Windows displays.
pub fn bgra_to_rgba_and_downscale(
    raw_bgra: &[u8],
    bytes_per_row: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u16,
    dst_h: u16,
) -> Vec<u8> {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let dst_len = dw.saturating_mul(dh).saturating_mul(4);
    if dw == 0 || dh == 0 {
        return Vec::new();
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let min_row_bytes = sw.saturating_mul(4);
    if sw == 0 || sh == 0 || bytes_per_row < min_row_bytes {
        return vec![0u8; dst_len];
    }
    let required_src = (sh - 1)
        .saturating_mul(bytes_per_row)
        .saturating_add(min_row_bytes);
    if raw_bgra.len() < required_src {
        return vec![0u8; dst_len];
    }

    let dst_stride = dw * 4;
    let mut out = vec![0u8; dst_len];

    if sw == dw && sh == dh {
        out.par_chunks_exact_mut(dst_stride)
            .enumerate()
            .for_each(|(y, dst_row)| {
                let src_row = &raw_bgra[y * bytes_per_row..y * bytes_per_row + min_row_bytes];
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst_px[0] = src_px[2]; // R
                    dst_px[1] = src_px[1]; // G
                    dst_px[2] = src_px[0]; // B
                    dst_px[3] = 255; // A
                }
            });
        return out;
    }

    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    let max_sx = (sw - 1) as f64;
    let max_sy = (sh - 1) as f64;

    let mut x_table = Vec::with_capacity(dw);
    for dx in 0..dw {
        let sx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_sx);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(sw - 1);
        let wx = ((sx - x0 as f64) * 256.0).round() as u32;
        x_table.push((x0 * 4, x1 * 4, 256 - wx, wx));
    }

    out.par_chunks_exact_mut(dst_stride)
        .enumerate()
        .for_each(|(dy, dst_row)| {
            let sy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_sy);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(sh - 1);
            let wy = ((sy - y0 as f64) * 256.0).round() as u32;
            let inv_wy = 256 - wy;

            let row0 = &raw_bgra[y0 * bytes_per_row..y0 * bytes_per_row + min_row_bytes];
            let row1 = &raw_bgra[y1 * bytes_per_row..y1 * bytes_per_row + min_row_bytes];

            for (dx, &(x0_off, x1_off, inv_wx, wx)) in x_table.iter().enumerate() {
                let out_off = dx * 4;
                // BGRA -> RGBA channel map: R=src[2], G=src[1], B=src[0], A=255
                for &(src_c, dst_c) in &[(2usize, 0usize), (1, 1), (0, 2)] {
                    let p00 = row0[x0_off + src_c] as u32;
                    let p10 = row0[x1_off + src_c] as u32;
                    let p01 = row1[x0_off + src_c] as u32;
                    let p11 = row1[x1_off + src_c] as u32;

                    let top = p00 * inv_wx + p10 * wx;
                    let bot = p01 * inv_wx + p11 * wx;
                    let val = (top * inv_wy + bot * wy + 32768) >> 16;
                    dst_row[out_off + dst_c] = val as u8;
                }
                dst_row[out_off + 3] = 255;
            }
        });

    out
}
