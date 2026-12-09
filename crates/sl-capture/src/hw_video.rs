use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sl_protocol::{AvcProfileSpec, HwVideoModeCap, VideoCodecKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HwVideoConfig {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub target_fps: u32,
    pub bitrate_bps: u32,
    pub target_profile: AvcProfileSpec,
    pub codec: VideoCodecKind,
}

impl HwVideoConfig {
    /// Rounds coded dimensions down to even integers `>= 16` as required by 4:2:0 H.264 encoders.
    pub fn normalized_dimensions(&self) -> (u16, u16) {
        let w = (self.width & !1).max(16);
        let h = (self.height & !1).max(16);
        (w, h)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HwEncodedFrame {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub discontinuity: bool,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub codec_config: Option<Vec<u8>>,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HwVideoError {
    #[error("hardware video encoding is unsupported on this host")]
    Unsupported,
    #[error("hardware screen capture paused on secure desktop")]
    SecureDesktopPaused,
    #[error("display topology or mode changed")]
    DisplayChanged,
    #[error("screen capture permission denied: {0}")]
    PermissionDenied(String),
    #[error("hardware video encoder failed: {0}")]
    EncoderFailed(String),
    #[error("hardware video encoder session stopped")]
    Stopped,
}

pub trait HwVideoEncoderSession: Send {
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<HwEncodedFrame>, HwVideoError>;
    fn force_keyframe(&mut self) -> Result<(), HwVideoError>;
    fn update_bitrate(&mut self, bitrate_bps: u32) -> Result<(), HwVideoError>;
    fn stop(&mut self);
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub coded_width: u16,
    pub coded_height: u16,
}

/// Removes H.264 emulation prevention bytes (`0x00 0x00 0x03` -> `0x00 0x00`) from NAL payload.
pub fn strip_emulation_prevention_bytes(nal_body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal_body.len());
    let mut zeros = 0usize;
    for &b in nal_body {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0x00 {
            zeros = (zeros + 1).min(2);
        } else {
            zeros = 0;
        }
    }
    out
}

/// Inserts H.264 emulation prevention bytes (`0x00 0x00 0x00..=0x03` -> `0x00 0x00 0x03 0x0X`).
fn insert_emulation_prevention_bytes(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0usize;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0x00 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, String> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        if byte_idx >= self.data.len() {
            return Err("unexpected EOF while reading SPS RBSP".into());
        }
        let bit = (self.data[byte_idx] >> bit_idx) & 1;
        self.bit_pos += 1;
        Ok(u32::from(bit))
    }

    fn read_bits(&mut self, n: usize) -> Result<u32, String> {
        if n > 32 {
            return Err("bit read exceeds u32".into());
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Ok(val)
    }

    fn read_ue(&mut self) -> Result<u32, String> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return Err("Exp-Golomb overflow in SPS RBSP".into());
            }
        }
        if leading_zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        let base = (1u64 << leading_zeros) - 1;
        let result = base + u64::from(suffix);
        u32::try_from(result).map_err(|_| "Exp-Golomb value exceeds u32".into())
    }

    fn read_se(&mut self) -> Result<i32, String> {
        let code = self.read_ue()?;
        let signed = if code % 2 == 1 {
            i64::from(code.div_ceil(2))
        } else {
            -i64::from(code / 2)
        };
        i32::try_from(signed).map_err(|_| "signed Exp-Golomb value exceeds i32".into())
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    bits_filled: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            current: 0,
            bits_filled: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.current = (self.current << 1) | (bit & 1);
        self.bits_filled += 1;
        if self.bits_filled == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bits_filled = 0;
        }
    }

    fn write_bits(&mut self, value: u32, n: usize) {
        for i in (0..n).rev() {
            self.write_bit(((value >> i) & 1) as u8);
        }
    }

    fn write_ue(&mut self, value: u32) {
        let code_num = u64::from(value) + 1;
        let bits = 64 - code_num.leading_zeros() as usize;
        let leading_zeros = bits - 1;
        for _ in 0..leading_zeros {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code_num >> i) & 1) as u8);
        }
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        // RBSP trailing stop bit (1) followed by zero padding to byte boundary.
        self.write_bit(1);
        if self.bits_filled > 0 {
            self.current <<= 8 - self.bits_filled;
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

fn is_high_profile_idc(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Result<(), String> {
    let mut last_scale: i32 = 8;
    let mut next_scale: i32 = 8;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = reader.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Ok(())
}

fn skip_hrd_parameters(reader: &mut BitReader<'_>) -> Result<(), String> {
    let cpb_cnt_minus1 = reader.read_ue()?;
    if cpb_cnt_minus1 > 31 {
        return Err(format!("HRD cpb_cnt_minus1 exceeds 31: {cpb_cnt_minus1}"));
    }
    let _bit_rate_scale = reader.read_bits(4)?;
    let _cpb_size_scale = reader.read_bits(4)?;
    for _ in 0..=cpb_cnt_minus1 {
        let _bit_rate_value_minus1 = reader.read_ue()?;
        let _cpb_size_value_minus1 = reader.read_ue()?;
        let _cbr_flag = reader.read_bit()?;
    }
    let _initial_cpb_removal_delay_length_minus1 = reader.read_bits(5)?;
    let _cpb_removal_delay_length_minus1 = reader.read_bits(5)?;
    let _dpb_output_delay_length_minus1 = reader.read_bits(5)?;
    let _time_offset_length = reader.read_bits(5)?;
    Ok(())
}

struct ParsedSpsBeforeVui {
    info: SpsInfo,
    pic_order_cnt_type: u32,
    max_num_ref_frames: u32,
}

fn parse_sps_rbsp_before_vui(reader: &mut BitReader<'_>) -> Result<ParsedSpsBeforeVui, String> {
    let profile_idc = reader.read_bits(8)? as u8;
    let constraint_flags = reader.read_bits(8)? as u8;
    let level_idc = reader.read_bits(8)? as u8;
    let _sps_id = reader.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if is_high_profile_idc(profile_idc) {
        chroma_format_idc = reader.read_ue()?;
        if chroma_format_idc > 3 {
            return Err(format!("invalid chroma_format_idc: {chroma_format_idc}"));
        }
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = reader.read_bit()?;
        }
        let _bit_depth_luma_minus8 = reader.read_ue()?;
        let _bit_depth_chroma_minus8 = reader.read_ue()?;
        let _qpprime_y_zero_transform_bypass = reader.read_bit()?;
        let seq_scaling_matrix_present = reader.read_bit()?;
        if seq_scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if reader.read_bit()? == 1 {
                    skip_scaling_list(reader, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = reader.read_ue()?;
    let pic_order_cnt_type = reader.read_ue()?;
    match pic_order_cnt_type {
        0 => {
            let _log2_max_pic_order_cnt_lsb_minus4 = reader.read_ue()?;
        }
        1 => {
            let _delta_pic_order_always_zero = reader.read_bit()?;
            let _offset_for_non_ref_pic = reader.read_se()?;
            let _offset_for_top_to_bottom_field = reader.read_se()?;
            let num_ref_frames_in_poc = reader.read_ue()?;
            if num_ref_frames_in_poc > 256 {
                return Err("num_ref_frames_in_pic_order_cnt_cycle exceeds 256".into());
            }
            for _ in 0..num_ref_frames_in_poc {
                let _ = reader.read_se()?;
            }
        }
        2 => {}
        other => return Err(format!("invalid pic_order_cnt_type: {other}")),
    }

    let max_num_ref_frames = reader.read_ue()?;
    let _gaps_in_frame_num = reader.read_bit()?;
    let pic_width_in_mbs_minus1 = reader.read_ue()?;
    let pic_height_in_map_units_minus1 = reader.read_ue()?;
    let frame_mbs_only_flag = reader.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = reader.read_bit()?;
    }
    let _direct_8x8_inference = reader.read_bit()?;
    let frame_cropping_flag = reader.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag == 1 {
        (
            reader.read_ue()?,
            reader.read_ue()?,
            reader.read_ue()?,
            reader.read_ue()?,
        )
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 0 {
        chroma_format_idc
    } else {
        0
    };
    let (sub_width_c, sub_height_c) = match chroma_array_type {
        1 => (2u32, 2u32),
        2 => (2u32, 1u32),
        _ => (1u32, 1u32),
    };
    let crop_unit_x = if chroma_array_type == 0 {
        1u32
    } else {
        sub_width_c
    };
    let crop_unit_y = if chroma_array_type == 0 {
        2 - frame_mbs_only_flag
    } else {
        sub_height_c * (2 - frame_mbs_only_flag)
    };

    let raw_w = u64::from(pic_width_in_mbs_minus1)
        .checked_add(1)
        .and_then(|v| v.checked_mul(16))
        .ok_or_else(|| "SPS width overflow".to_string())?;
    let raw_h = u64::from(pic_height_in_map_units_minus1)
        .checked_add(1)
        .and_then(|v| v.checked_mul(u64::from(2 - frame_mbs_only_flag)))
        .and_then(|v| v.checked_mul(16))
        .ok_or_else(|| "SPS height overflow".to_string())?;

    let crop_x = u64::from(crop_left)
        .checked_add(u64::from(crop_right))
        .and_then(|v| v.checked_mul(u64::from(crop_unit_x)))
        .ok_or_else(|| "SPS crop_x overflow".to_string())?;
    let crop_y = u64::from(crop_top)
        .checked_add(u64::from(crop_bottom))
        .and_then(|v| v.checked_mul(u64::from(crop_unit_y)))
        .ok_or_else(|| "SPS crop_y overflow".to_string())?;

    let coded_w = raw_w
        .checked_sub(crop_x)
        .ok_or_else(|| "SPS horizontal crop exceeds frame width".to_string())?;
    let coded_h = raw_h
        .checked_sub(crop_y)
        .ok_or_else(|| "SPS vertical crop exceeds frame height".to_string())?;

    if coded_w == 0 || coded_h == 0 || coded_w > 16384 || coded_h > 16384 {
        return Err(format!("invalid SPS coded dimensions: {coded_w}x{coded_h}"));
    }

    Ok(ParsedSpsBeforeVui {
        info: SpsInfo {
            profile_idc,
            constraint_flags,
            level_idc,
            coded_width: coded_w as u16,
            coded_height: coded_h as u16,
        },
        pic_order_cnt_type,
        max_num_ref_frames,
    })
}

/// Advances `reader` through ITU-T H.264 Annex E `vui_parameters()` up to (just before)
/// `bitstream_restriction_flag`.
fn skip_vui_before_bitstream_restriction(reader: &mut BitReader<'_>) -> Result<(), String> {
    if reader.read_bit()? == 1 {
        let aspect_ratio_idc = reader.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            let _sar_width = reader.read_bits(16)?;
            let _sar_height = reader.read_bits(16)?;
        }
    }
    if reader.read_bit()? == 1 {
        let _overscan_appropriate_flag = reader.read_bit()?;
    }
    if reader.read_bit()? == 1 {
        let _video_format = reader.read_bits(3)?;
        let _video_full_range_flag = reader.read_bit()?;
        if reader.read_bit()? == 1 {
            let _colour_primaries = reader.read_bits(8)?;
            let _transfer_characteristics = reader.read_bits(8)?;
            let _matrix_coefficients = reader.read_bits(8)?;
        }
    }
    if reader.read_bit()? == 1 {
        let _chroma_sample_loc_type_top_field = reader.read_ue()?;
        let _chroma_sample_loc_type_bottom_field = reader.read_ue()?;
    }
    if reader.read_bit()? == 1 {
        let _num_units_in_tick = reader.read_bits(32)?;
        let _time_scale = reader.read_bits(32)?;
        let _fixed_frame_rate_flag = reader.read_bit()?;
    }
    let nal_hrd_present = reader.read_bit()?;
    if nal_hrd_present == 1 {
        skip_hrd_parameters(reader)?;
    }
    let vcl_hrd_present = reader.read_bit()?;
    if vcl_hrd_present == 1 {
        skip_hrd_parameters(reader)?;
    }
    if nal_hrd_present == 1 || vcl_hrd_present == 1 {
        let _low_delay_hrd_flag = reader.read_bit()?;
    }
    let _pic_struct_present_flag = reader.read_bit()?;
    Ok(())
}

/// Parses an H.264 SPS NAL unit (starting at the NAL header byte `0x67`/`0x27`) and extracts
/// profile, constraint flags, level, and cropped coded width/height per ISO/IEC 14496-10.
pub fn parse_sps_rbsp(sps_nal: &[u8]) -> Result<SpsInfo, String> {
    if sps_nal.len() < 4 {
        return Err("SPS NAL unit too short".into());
    }
    let nal_type = sps_nal[0] & 0x1F;
    if nal_type != 7 {
        return Err(format!("expected SPS NAL type 7, got {nal_type}"));
    }

    let rbsp = strip_emulation_prevention_bytes(&sps_nal[1..]);
    let mut reader = BitReader::new(&rbsp);
    Ok(parse_sps_rbsp_before_vui(&mut reader)?.info)
}

/// Returns `true` when the SPS guarantees zero-frame DPB reordering to hardware decoders
/// (such as Windows Chromium `D3D11VideoDecoder`): either `pic_order_cnt_type == 2` without a
/// contradicting `max_num_reorder_frames > 0`, or VUI `bitstream_restriction_flag == 1` with
/// `max_num_reorder_frames == 0`.
pub fn sps_has_zero_reorder_guarantee(sps_nal: &[u8]) -> Result<bool, String> {
    if sps_nal.len() < 4 {
        return Err("SPS NAL unit too short".into());
    }
    let nal_type = sps_nal[0] & 0x1F;
    if nal_type != 7 {
        return Err(format!("expected SPS NAL type 7, got {nal_type}"));
    }

    let rbsp = strip_emulation_prevention_bytes(&sps_nal[1..]);
    let mut reader = BitReader::new(&rbsp);
    let core = parse_sps_rbsp_before_vui(&mut reader)?;
    let vui_present = reader.read_bit()?;
    if vui_present == 0 {
        return Ok(core.pic_order_cnt_type == 2);
    }
    skip_vui_before_bitstream_restriction(&mut reader)?;
    let bsr_present = reader.read_bit()?;
    if bsr_present == 0 {
        return Ok(core.pic_order_cnt_type == 2);
    }
    let _mv_over_pic_boundaries = reader.read_bit()?;
    let _max_bytes_per_pic_denom = reader.read_ue()?;
    let _max_bits_per_mb_denom = reader.read_ue()?;
    let _log2_max_mv_h = reader.read_ue()?;
    let _log2_max_mv_v = reader.read_ue()?;
    let max_num_reorder_frames = reader.read_ue()?;
    let _max_dec_frame_buffering = reader.read_ue()?;
    Ok(max_num_reorder_frames == 0)
}

/// Ensures an H.264 SPS NAL unit signals zero DPB frame reordering (`max_num_reorder_frames = 0`)
/// per ITU-T H.264 Annex E so strict hardware decoders (notably Windows Chromium/WebView2
/// `D3D11VideoDecoder` decoding Apple VideoToolbox streams) output every frame immediately with
/// zero reorder buffering delay.
///
/// - Leaves `pic_order_cnt_type == 2` (already zero-reorder by spec) and SPSes that already signal
///   `bitstream_restriction_flag = 1, max_num_reorder_frames = 0` byte-for-byte untouched.
/// - Preserves any existing VUI fields (colorimetry, SAR, timing, HRD) verbatim when patching.
pub fn ensure_sps_zero_reorder_vui(sps_nal: &[u8]) -> Result<Vec<u8>, String> {
    if sps_nal.len() < 4 {
        return Err("SPS NAL unit too short".into());
    }
    let nal_type = sps_nal[0] & 0x1F;
    if nal_type != 7 {
        return Err(format!("expected SPS NAL type 7, got {nal_type}"));
    }

    let rbsp = strip_emulation_prevention_bytes(&sps_nal[1..]);
    let mut reader = BitReader::new(&rbsp);
    let core = parse_sps_rbsp_before_vui(&mut reader)?;
    let vui_flag_bit_pos = reader.bit_pos;
    let vui_present = reader.read_bit()?;

    let min_dpb = core.max_num_ref_frames.max(1);
    let mut bw = BitWriter::new();

    if vui_present == 0 {
        if core.pic_order_cnt_type == 2 {
            return Ok(sps_nal.to_vec());
        }
        let mut copy_reader = BitReader::new(&rbsp);
        for _ in 0..vui_flag_bit_pos {
            bw.write_bit(copy_reader.read_bit()? as u8);
        }
        bw.write_bit(1); // vui_parameters_present_flag = 1
        bw.write_bit(0); // aspect_ratio_info_present_flag
        bw.write_bit(0); // overscan_info_present_flag
        bw.write_bit(0); // video_signal_type_present_flag
        bw.write_bit(0); // chroma_loc_info_present_flag
        bw.write_bit(0); // timing_info_present_flag
        bw.write_bit(0); // nal_hrd_parameters_present_flag
        bw.write_bit(0); // vcl_hrd_parameters_present_flag
        bw.write_bit(0); // pic_struct_present_flag
        bw.write_bit(1); // bitstream_restriction_flag = 1
        bw.write_bit(1); // motion_vectors_over_pic_boundaries_flag = 1
        bw.write_ue(0); // max_bytes_per_pic_denom = 0
        bw.write_ue(0); // max_bits_per_mb_denom = 0
        bw.write_ue(16); // log2_max_mv_length_horizontal = 16
        bw.write_ue(16); // log2_max_mv_length_vertical = 16
        bw.write_ue(0); // max_num_reorder_frames = 0
        bw.write_ue(min_dpb); // max_dec_frame_buffering
    } else {
        skip_vui_before_bitstream_restriction(&mut reader)?;
        let bsr_flag_bit_pos = reader.bit_pos;
        let bsr_present = reader.read_bit()?;
        if bsr_present == 0 {
            if core.pic_order_cnt_type == 2 {
                return Ok(sps_nal.to_vec());
            }
            let mut copy_reader = BitReader::new(&rbsp);
            for _ in 0..bsr_flag_bit_pos {
                bw.write_bit(copy_reader.read_bit()? as u8);
            }
            bw.write_bit(1); // bitstream_restriction_flag = 1
            bw.write_bit(1); // motion_vectors_over_pic_boundaries_flag = 1
            bw.write_ue(0); // max_bytes_per_pic_denom = 0
            bw.write_ue(0); // max_bits_per_mb_denom = 0
            bw.write_ue(16); // log2_max_mv_length_horizontal = 16
            bw.write_ue(16); // log2_max_mv_length_vertical = 16
            bw.write_ue(0); // max_num_reorder_frames = 0
            bw.write_ue(min_dpb); // max_dec_frame_buffering
        } else {
            let mv_over_pic = reader.read_bit()?;
            let max_bytes = reader.read_ue()?;
            let max_bits = reader.read_ue()?;
            let log2_mv_h = reader.read_ue()?;
            let log2_mv_v = reader.read_ue()?;
            let max_num_reorder_frames = reader.read_ue()?;
            let max_dec_frame_buffering = reader.read_ue()?;
            if max_num_reorder_frames == 0 {
                return Ok(sps_nal.to_vec());
            }
            let mut copy_reader = BitReader::new(&rbsp);
            for _ in 0..bsr_flag_bit_pos {
                bw.write_bit(copy_reader.read_bit()? as u8);
            }
            bw.write_bit(1); // bitstream_restriction_flag = 1
            bw.write_bit(mv_over_pic as u8);
            bw.write_ue(max_bytes);
            bw.write_ue(max_bits);
            bw.write_ue(log2_mv_h);
            bw.write_ue(log2_mv_v);
            bw.write_ue(0); // max_num_reorder_frames = 0
            bw.write_ue(max_dec_frame_buffering.clamp(min_dpb, 16.max(min_dpb)));
        }
    }

    let patched_rbsp = bw.finish_rbsp();
    let escaped = insert_emulation_prevention_bytes(&patched_rbsp);
    let mut patched_nal = Vec::with_capacity(1 + escaped.len());
    patched_nal.push(sps_nal[0]);
    patched_nal.extend_from_slice(&escaped);

    // Sanity post-check: patched SPS must still parse identically and guarantee zero reorder.
    let reparsed = parse_sps_rbsp(&patched_nal)?;
    if reparsed != core.info {
        return Err("patched zero-reorder SPS altered profile/level/dimensions".into());
    }
    Ok(patched_nal)
}

/// Rewrites every SPS inside an ISO/IEC 14496-15 `avcC` configuration record with
/// [`ensure_sps_zero_reorder_vui`] (preserving 4-byte length size, all PPS entries, and any
/// trailing High-profile `avcC` extension bytes).
pub fn ensure_avcc_zero_reorder_vui(avcc: &[u8]) -> Result<Vec<u8>, String> {
    if avcc.len() < 11 {
        return Err("avcC record too short".into());
    }
    if avcc[0] != 1 {
        return Err(format!("unsupported avcC configurationVersion: {}", avcc[0]));
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    if num_sps == 0 {
        return Err("avcC contains zero SPS records".into());
    }

    let mut out = Vec::with_capacity(avcc.len() + 8);
    out.extend_from_slice(&avcc[..6]);
    out[4] = (out[4] & 0xFC) | 0x03;

    let mut pos = 6usize;
    for _ in 0..num_sps {
        if pos + 2 > avcc.len() {
            return Err("truncated SPS length in avcC".into());
        }
        let sps_len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
        pos += 2;
        if sps_len == 0 || pos + sps_len > avcc.len() {
            return Err("truncated or empty SPS payload in avcC".into());
        }
        let patched_sps = ensure_sps_zero_reorder_vui(&avcc[pos..pos + sps_len])?;
        let patched_len = u16::try_from(patched_sps.len())
            .map_err(|_| "patched SPS exceeds u16 length".to_string())?;
        out.extend_from_slice(&patched_len.to_be_bytes());
        out.extend_from_slice(&patched_sps);
        pos += sps_len;
    }

    if pos >= avcc.len() {
        return Err("missing PPS count in avcC".into());
    }
    out.extend_from_slice(&avcc[pos..]);

    let _ = parse_avcc_sps_info(&out)?;
    Ok(out)
}

/// Parses an ISO/IEC 14496-15 `avcC` configuration record, verifying header consistency and
/// parsing the embedded SPS RBSP to extract exact coded dimensions, profile, constraints, and level.
pub fn parse_avcc_sps_info(avcc: &[u8]) -> Result<SpsInfo, String> {
    if avcc.len() < 11 {
        return Err("avcC record too short".into());
    }
    if avcc[0] != 1 {
        return Err(format!("unsupported avcC configurationVersion: {}", avcc[0]));
    }
    let length_size_minus_one = avcc[4] & 0x03;
    if length_size_minus_one != 3 {
        return Err(format!(
            "avcC lengthSizeMinusOne must be 3 (4-byte AVCC), got {length_size_minus_one}"
        ));
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    if num_sps == 0 {
        return Err("avcC contains zero SPS records".into());
    }

    let mut pos = 6usize;
    let mut first_sps: Option<&[u8]> = None;
    for _ in 0..num_sps {
        if pos + 2 > avcc.len() {
            return Err("truncated SPS length in avcC".into());
        }
        let sps_len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
        pos += 2;
        if sps_len == 0 || pos + sps_len > avcc.len() {
            return Err("truncated or empty SPS payload in avcC".into());
        }
        if first_sps.is_none() {
            first_sps = Some(&avcc[pos..pos + sps_len]);
        }
        pos += sps_len;
    }

    if pos >= avcc.len() {
        return Err("missing PPS count in avcC".into());
    }
    let num_pps = avcc[pos] as usize;
    pos += 1;
    if num_pps == 0 {
        return Err("avcC contains zero PPS records".into());
    }
    for _ in 0..num_pps {
        if pos + 2 > avcc.len() {
            return Err("truncated PPS length in avcC".into());
        }
        let pps_len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
        pos += 2;
        if pps_len == 0 || pos + pps_len > avcc.len() {
            return Err("truncated or empty PPS payload in avcC".into());
        }
        pos += pps_len;
    }

    let sps_nal = first_sps.ok_or_else(|| "missing first SPS".to_string())?;
    let info = parse_sps_rbsp(sps_nal)?;
    if avcc[1] != info.profile_idc || avcc[2] != info.constraint_flags || avcc[3] != info.level_idc {
        return Err(format!(
            "avcC header ({:02x}/{:02x}/{:02x}) disagrees with SPS RBSP ({:02x}/{:02x}/{:02x})",
            avcc[1], avcc[2], avcc[3], info.profile_idc, info.constraint_flags, info.level_idc
        ));
    }
    Ok(info)
}

/// Returns true if `sps` satisfies at least one accepted `(profile_idc, constraint_flags, max_level_idc)` spec.
pub fn profile_matches_accepted(sps: &SpsInfo, accepted: &[AvcProfileSpec]) -> bool {
    accepted.iter().any(|spec| {
        spec.profile_idc == sps.profile_idc
            && sps.constraint_flags == spec.constraint_flags
            && sps.level_idc <= spec.max_level_idc
    })
}

/// Returns true if `(width, height, fps)` fits inside at least one confirmed mode cap tuple.
pub fn mode_fits_caps(width: u16, height: u16, fps: u16, caps: &[HwVideoModeCap]) -> bool {
    caps.iter().any(|cap| {
        width > 0
            && height > 0
            && width <= cap.max_width
            && height <= cap.max_height
            && fps <= cap.max_fps
    })
}

/// Validates strictly 4-byte big-endian length-prefixed AVCC access units with zero truncated or trailing bytes.
pub fn validate_avcc_payload(data: &[u8], require_idr: bool) -> Result<(), String> {
    if data.len() < 5 {
        return Err("AVCC access unit too short".into());
    }
    let mut pos = 0usize;
    let mut nal_count = 0usize;
    let mut saw_idr = false;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return Err("truncated 4-byte AVCC NAL length prefix".into());
        }
        let nal_len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if nal_len == 0 || pos + nal_len > data.len() {
            return Err(format!(
                "invalid AVCC NAL length {nal_len} at offset {pos} (payload len {})",
                data.len()
            ));
        }
        let nal_type = data[pos] & 0x1F;
        if nal_type == 5 {
            saw_idr = true;
        }
        pos += nal_len;
        nal_count += 1;
    }
    if nal_count == 0 {
        return Err("AVCC payload contains no NAL units".into());
    }
    if require_idr && !saw_idr {
        return Err("keyframe AVCC payload is missing an IDR NAL unit (type 5)".into());
    }
    Ok(())
}

/// Builds a standard 4-byte-length ISO/IEC 14496-15 `avcC` configuration record from raw SPS & PPS NALs.
pub fn build_avcc_record(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, String> {
    if sps.len() < 4 || (sps[0] & 0x1F) != 7 {
        return Err("invalid SPS NAL unit for avcC".into());
    }
    if pps.is_empty() || (pps[0] & 0x1F) != 8 {
        return Err("invalid PPS NAL unit for avcC".into());
    }
    if sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return Err("SPS or PPS exceeds u16 length".into());
    }
    let mut avcc = Vec::with_capacity(11 + sps.len() + pps.len());
    avcc.push(1); // configurationVersion
    avcc.push(sps[1]); // AVCProfileIndication
    avcc.push(sps[2]); // profile_compatibility
    avcc.push(sps[3]); // AVCLevelIndication
    avcc.push(0xFF); // reserved(6 bits 1) | lengthSizeMinusOne(3 -> 4 bytes)
    avcc.push(0xE1); // reserved(3 bits 1) | numOfSequenceParameterSets(1)
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(sps);
    avcc.push(1); // numOfPictureParameterSets
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(pps);
    Ok(avcc)
}

/// Rewrites any valid ISO `avcC` record so `lengthSizeMinusOne == 3` (4-byte AVCC NAL lengths).
pub fn normalize_avcc_length_size_to_4(avcc: &[u8]) -> Result<Vec<u8>, String> {
    if avcc.len() < 11 {
        return Err("avcC too short to normalize".into());
    }
    let mut out = avcc.to_vec();
    out[4] = (out[4] & 0xFC) | 0x03;
    // Validate the normalized record parses cleanly.
    let _ = parse_avcc_sps_info(&out)?;
    Ok(out)
}

/// Extracts the first SPS (type 7) and PPS (type 8) NAL units from a validated ISO `avcC` record.
fn extract_first_sps_pps_from_avcc(avcc: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    if avcc.len() < 11 {
        return Err("avcC record too short".into());
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    if num_sps == 0 {
        return Err("avcC contains zero SPS records".into());
    }

    let mut pos = 6usize;
    let mut first_sps: Option<&[u8]> = None;
    for _ in 0..num_sps {
        if pos + 2 > avcc.len() {
            return Err("truncated SPS length in avcC".into());
        }
        let sps_len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
        pos += 2;
        if sps_len == 0 || pos + sps_len > avcc.len() {
            return Err("truncated or empty SPS payload in avcC".into());
        }
        if first_sps.is_none() {
            first_sps = Some(&avcc[pos..pos + sps_len]);
        }
        pos += sps_len;
    }

    if pos >= avcc.len() {
        return Err("missing PPS count in avcC".into());
    }
    let num_pps = avcc[pos] as usize;
    pos += 1;
    if num_pps == 0 {
        return Err("avcC contains zero PPS records".into());
    }
    let mut first_pps: Option<&[u8]> = None;
    for _ in 0..num_pps {
        if pos + 2 > avcc.len() {
            return Err("truncated PPS length in avcC".into());
        }
        let pps_len = u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize;
        pos += 2;
        if pps_len == 0 || pos + pps_len > avcc.len() {
            return Err("truncated or empty PPS payload in avcC".into());
        }
        if first_pps.is_none() {
            first_pps = Some(&avcc[pos..pos + pps_len]);
        }
        pos += pps_len;
    }

    let sps = first_sps.ok_or_else(|| "missing first SPS in avcC".to_string())?;
    let pps = first_pps.ok_or_else(|| "missing first PPS in avcC".to_string())?;
    if sps.len() < 4 || (sps[0] & 0x1F) != 7 {
        return Err("invalid SPS NAL unit in avcC".into());
    }
    if pps.is_empty() || (pps[0] & 0x1F) != 8 {
        return Err("invalid PPS NAL unit in avcC".into());
    }
    Ok((sps.to_vec(), pps.to_vec()))
}

/// Output tuple of AVCC normalization: `(avcc_4byte_payload, is_keyframe, optional_avcc_config)`.
pub type NormalizedAvccSample = (Vec<u8>, bool, Option<Vec<u8>>);

/// Persistent SPS/PPS/`avcC` cache and Annex-B / N-byte AVCC normalizer shared by Windows & macOS backends.
#[derive(Default, Debug)]
pub struct AvccNormalizer {
    latest_sps: Option<Vec<u8>>,
    latest_pps: Option<Vec<u8>>,
    cached_avcc: Option<Vec<u8>>,
    last_external_avcc: Option<Vec<u8>>,
    enforce_zero_reorder_vui: bool,
}

impl AvccNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables or disables automatic ITU-T H.264 Annex E zero-reorder VUI rewriting on normalized
    /// SPS / `avcC` records. Callers must only enable this when the underlying encoder explicitly
    /// guarantees zero B-frame / picture reordering (e.g. VideoToolbox `AllowFrameReordering=false`
    /// or Media Foundation `AVLowLatencyMode=true` + `AVEncMPVDefaultBPictureCount=0`).
    pub fn with_zero_reorder_vui(mut self, enabled: bool) -> Self {
        self.enforce_zero_reorder_vui = enabled;
        self
    }

    pub fn set_zero_reorder_vui(&mut self, enabled: bool) {
        self.enforce_zero_reorder_vui = enabled;
    }

    pub fn cached_avcc(&self) -> Option<&[u8]> {
        self.cached_avcc.as_deref()
    }

    fn rebuild_avcc_if_ready(&mut self) -> Result<(), String> {
        if let (Some(sps), Some(pps)) = (self.latest_sps.as_deref(), self.latest_pps.as_deref()) {
            self.cached_avcc = Some(build_avcc_record(sps, pps)?);
        }
        Ok(())
    }

    /// Converts an Annex-B byte stream (3- or 4-byte start codes) into a 4-byte BE AVCC access unit,
    /// caching SPS/PPS across separate samples and returning `(avcc_payload, is_keyframe, codec_config)`.
    pub fn normalize_annex_b(&mut self, annex_b: &[u8]) -> Result<NormalizedAvccSample, String> {
        let nals = split_annex_b_nals(annex_b);
        let mut out = Vec::with_capacity(annex_b.len() + 16);
        let mut is_keyframe = false;
        let mut param_sets_updated = false;

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    let sps = if self.enforce_zero_reorder_vui {
                        ensure_sps_zero_reorder_vui(nal)?
                    } else {
                        nal.to_vec()
                    };
                    if self.latest_sps.as_deref() != Some(sps.as_slice()) {
                        self.latest_sps = Some(sps);
                        param_sets_updated = true;
                    }
                }
                8 => {
                    if self.latest_pps.as_deref() != Some(nal) {
                        self.latest_pps = Some(nal.to_vec());
                        param_sets_updated = true;
                    }
                }
                9 => {
                    // Strip Access Unit Delimiters from AVCC samples.
                }
                _ => {
                    if nal_type == 5 {
                        is_keyframe = true;
                    }
                    let len = u32::try_from(nal.len())
                        .map_err(|_| "NAL unit length exceeds u32".to_string())?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(nal);
                }
            }
        }

        if param_sets_updated {
            self.rebuild_avcc_if_ready()?;
        }

        if out.is_empty() {
            // Parameter-set-only sample (no VCL slices yet): cache updated, caller skips emit.
            return Ok((Vec::new(), false, None));
        }

        let codec_config = if is_keyframe || param_sets_updated {
            self.cached_avcc.clone()
        } else {
            None
        };
        if is_keyframe && codec_config.is_none() {
            return Err("IDR encountered before SPS/PPS were observed".into());
        }

        Ok((out, is_keyframe, codec_config))
    }

    /// Normalizes a length-prefixed AVCC buffer (1, 2, or 4 byte BE lengths) to strictly 4-byte BE AVCC,
    /// caching external or inline `avcC` parameter sets and attaching `Some(avcC)` on keyframes/changes.
    pub fn normalize_length_prefixed(
        &mut self,
        payload: &[u8],
        nal_len_size: usize,
        external_avcc: Option<&[u8]>,
    ) -> Result<NormalizedAvccSample, String> {
        if !matches!(nal_len_size, 1 | 2 | 4) {
            return Err(format!("unsupported AVCC NAL length size: {nal_len_size}"));
        }

        let mut config_updated = false;
        let mut inline_param_sets_updated = false;
        if let Some(ext) = external_avcc {
            let norm = normalize_avcc_length_size_to_4(ext)?;
            // Only re-seed parameter sets from `external_avcc` when the external record actually
            // changes, so a repeated unchanged `external_avcc` never overwrites newer inline SPS/PPS.
            if self.last_external_avcc.as_deref() != Some(norm.as_slice()) {
                let effective = if self.enforce_zero_reorder_vui {
                    ensure_avcc_zero_reorder_vui(&norm)?
                } else {
                    norm.clone()
                };
                let (ext_sps, ext_pps) = extract_first_sps_pps_from_avcc(&effective)?;
                self.last_external_avcc = Some(norm);
                self.latest_sps = Some(ext_sps);
                self.latest_pps = Some(ext_pps);
                if self.cached_avcc.as_deref() != Some(effective.as_slice()) {
                    self.cached_avcc = Some(effective);
                    config_updated = true;
                }
            }
        }

        let mut pos = 0usize;
        let mut out = Vec::with_capacity(payload.len() + 32);
        let mut is_keyframe = false;
        while pos < payload.len() {
            if pos + nal_len_size > payload.len() {
                return Err("truncated length-prefixed AVCC NAL header".into());
            }
            let nal_len = match nal_len_size {
                1 => usize::from(payload[pos]),
                2 => usize::from(u16::from_be_bytes([payload[pos], payload[pos + 1]])),
                4 => u32::from_be_bytes([
                    payload[pos],
                    payload[pos + 1],
                    payload[pos + 2],
                    payload[pos + 3],
                ]) as usize,
                _ => unreachable!(),
            };
            pos += nal_len_size;
            if nal_len == 0 || pos + nal_len > payload.len() {
                return Err("invalid or truncated length-prefixed AVCC NAL payload".into());
            }
            let nal = &payload[pos..pos + nal_len];
            pos += nal_len;

            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    let sps = if self.enforce_zero_reorder_vui {
                        ensure_sps_zero_reorder_vui(nal)?
                    } else {
                        nal.to_vec()
                    };
                    if self.latest_sps.as_deref() != Some(sps.as_slice()) {
                        self.latest_sps = Some(sps);
                        inline_param_sets_updated = true;
                        config_updated = true;
                    }
                }
                8 => {
                    if self.latest_pps.as_deref() != Some(nal) {
                        self.latest_pps = Some(nal.to_vec());
                        inline_param_sets_updated = true;
                        config_updated = true;
                    }
                }
                9 => {}
                _ => {
                    if nal_type == 5 {
                        is_keyframe = true;
                    }
                    let len = u32::try_from(nal.len())
                        .map_err(|_| "NAL unit length exceeds u32".to_string())?;
                    out.extend_from_slice(&len.to_be_bytes());
                    out.extend_from_slice(nal);
                }
            }
        }

        if inline_param_sets_updated {
            self.rebuild_avcc_if_ready()?;
        }

        if out.is_empty() {
            return Ok((Vec::new(), false, None));
        }

        let codec_config = if is_keyframe || config_updated {
            self.cached_avcc.clone()
        } else {
            None
        };
        if is_keyframe && codec_config.is_none() {
            return Err("length-prefixed IDR missing avcC configuration".into());
        }

        Ok((out, is_keyframe, codec_config))
    }
}

/// Splits an Annex-B byte stream on 3-byte (`00 00 01`) or 4-byte (`00 00 00 01`) start codes.
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let nal_start = starts[idx].1;
        let nal_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if nal_start < nal_end {
            out.push(&data[nal_start..nal_end]);
        }
    }
    out
}

/// Shared native backend discontinuity gate:
/// Any dropped access unit latches `awaiting_idr = true`, suppresses all dependent non-IDR frames,
/// and tags the first emitted IDR with `discontinuity = true`.
#[derive(Debug, Default)]
pub struct DiscontinuityGate {
    awaiting_idr: bool,
}

impl DiscontinuityGate {
    pub fn new() -> Self {
        Self {
            awaiting_idr: false,
        }
    }

    pub fn mark_dropped(&mut self) {
        self.awaiting_idr = true;
    }

    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Returns `Some(discontinuity_flag)` if the frame may be emitted, or `None` if it must be skipped.
    pub fn filter_frame(&mut self, is_keyframe: bool) -> Option<bool> {
        if self.awaiting_idr {
            if is_keyframe {
                self.awaiting_idr = false;
                Some(true)
            } else {
                None
            }
        } else {
            Some(false)
        }
    }
}

/// Generates a standard-compliant H.264 SPS NAL unit (type 7) with exact `profile_idc`,
/// `constraint_flags`, `level_idc`, and coded `(width, height)` (including cropping when needed).
pub fn build_synthetic_sps_nal(
    profile_idc: u8,
    constraint_flags: u8,
    level_idc: u8,
    width: u16,
    height: u16,
) -> Vec<u8> {
    let w = u32::from(width.max(16));
    let h = u32::from(height.max(16));
    let mb_w = w.div_ceil(16);
    let mb_h = h.div_ceil(16);
    let coded_raw_w = mb_w * 16;
    let coded_raw_h = mb_h * 16;
    let crop_right = (coded_raw_w - w) / 2;
    let crop_bottom = (coded_raw_h - h) / 2;

    let mut bw = BitWriter::new();
    bw.write_bits(u32::from(profile_idc), 8);
    bw.write_bits(u32::from(constraint_flags), 8);
    bw.write_bits(u32::from(level_idc), 8);
    bw.write_ue(0); // seq_parameter_set_id

    if is_high_profile_idc(profile_idc) {
        bw.write_ue(1); // chroma_format_idc = 4:2:0
        bw.write_ue(0); // bit_depth_luma_minus8
        bw.write_ue(0); // bit_depth_chroma_minus8
        bw.write_bit(0); // qpprime_y_zero_transform_bypass_flag
        bw.write_bit(0); // seq_scaling_matrix_present_flag
    }

    bw.write_ue(0); // log2_max_frame_num_minus4
    bw.write_ue(2); // pic_order_cnt_type = 2 (zero B-frame low latency)
    bw.write_ue(1); // max_num_ref_frames
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    bw.write_ue(mb_w - 1);
    bw.write_ue(mb_h - 1);
    bw.write_bit(1); // frame_mbs_only_flag = 1
    bw.write_bit(1); // direct_8x8_inference_flag = 1

    if crop_right > 0 || crop_bottom > 0 {
        bw.write_bit(1); // frame_cropping_flag
        bw.write_ue(0); // crop_left
        bw.write_ue(crop_right);
        bw.write_ue(0); // crop_top
        bw.write_ue(crop_bottom);
    } else {
        bw.write_bit(0);
    }
    bw.write_bit(0); // vui_parameters_present_flag

    let rbsp = bw.finish_rbsp();
    let escaped = insert_emulation_prevention_bytes(&rbsp);
    let mut nal = Vec::with_capacity(1 + escaped.len());
    nal.push(0x67); // nal_ref_idc = 3, nal_unit_type = 7 (SPS)
    nal.extend_from_slice(&escaped);
    nal
}

/// Builds a valid minimal synthetic `avcC` record matching `(profile, width, height)`.
pub fn build_synthetic_avcc(profile: AvcProfileSpec, width: u16, height: u16) -> Vec<u8> {
    let sps = build_synthetic_sps_nal(
        profile.profile_idc,
        profile.constraint_flags,
        profile.max_level_idc,
        width,
        height,
    );
    let pps = [0x68u8, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    build_avcc_record(&sps, &pps).expect("synthetic SPS/PPS build valid avcC")
}

/// Builds a valid 4-byte BE AVCC payload containing an IDR (type 5) or non-IDR slice (type 1).
pub fn build_synthetic_avcc_frame(is_keyframe: bool, body_bytes: usize) -> Vec<u8> {
    let nal_len = body_bytes.max(4);
    let mut out = Vec::with_capacity(4 + nal_len);
    out.extend_from_slice(&(nal_len as u32).to_be_bytes());
    out.push(if is_keyframe { 0x65 } else { 0x41 });
    out.resize(4 + nal_len, if is_keyframe { 0x88 } else { 0x9A });
    out
}

#[derive(Clone, Debug)]
pub enum MockHwAction {
    EmitFrame {
        is_keyframe: bool,
        discontinuity: bool,
        payload_bytes: usize,
        override_profile: Option<AvcProfileSpec>,
        override_dims: Option<(u16, u16)>,
        corrupt_payload: bool,
    },
    Error(HwVideoError),
    Stall,
}

#[derive(Clone, Debug)]
pub struct MockHwVideoHandle {
    actions: Arc<Mutex<VecDeque<MockHwAction>>>,
    force_keyframe_count: Arc<AtomicU32>,
    last_bitrate_bps: Arc<AtomicU32>,
    stopped: Arc<AtomicBool>,
    static_mode: Arc<AtomicBool>,
    stalled: Arc<AtomicBool>,
}

impl MockHwVideoHandle {
    pub fn push_action(&self, action: MockHwAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    pub fn force_keyframe_count(&self) -> u32 {
        self.force_keyframe_count.load(Ordering::SeqCst)
    }

    pub fn last_bitrate_bps(&self) -> u32 {
        self.last_bitrate_bps.load(Ordering::SeqCst)
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn set_static_mode(&self, enabled: bool) {
        self.static_mode.store(enabled, Ordering::SeqCst);
    }

    pub fn set_stalled(&self, enabled: bool) {
        self.stalled.store(enabled, Ordering::SeqCst);
    }
}

/// Deterministic mock hardware H.264 encoder for `sl-capture` & `sl-core` E2E tests.
pub struct MockHwVideoEncoder {
    config: HwVideoConfig,
    handle: MockHwVideoHandle,
    next_pts_us: u64,
    pending_keyframe: bool,
    emitted_first_idr: bool,
    frame_interval: Duration,
    last_emit: Option<Instant>,
    payload_bytes: usize,
}

impl MockHwVideoEncoder {
    pub fn new(config: HwVideoConfig) -> (Self, MockHwVideoHandle) {
        let interval_us = 1_000_000u64 / u64::from(config.target_fps.max(1));
        let handle = MockHwVideoHandle {
            actions: Arc::new(Mutex::new(VecDeque::new())),
            force_keyframe_count: Arc::new(AtomicU32::new(0)),
            last_bitrate_bps: Arc::new(AtomicU32::new(config.bitrate_bps)),
            stopped: Arc::new(AtomicBool::new(false)),
            static_mode: Arc::new(AtomicBool::new(false)),
            stalled: Arc::new(AtomicBool::new(false)),
        };
        let encoder = Self {
            config,
            handle: handle.clone(),
            next_pts_us: 0,
            pending_keyframe: true,
            emitted_first_idr: false,
            frame_interval: Duration::from_micros(interval_us.max(500)),
            last_emit: None,
            payload_bytes: 512,
        };
        (encoder, handle)
    }

    pub fn with_payload_bytes(mut self, bytes: usize) -> Self {
        self.payload_bytes = bytes.max(8);
        self
    }

    fn build_frame(
        &mut self,
        is_keyframe: bool,
        discontinuity: bool,
        payload_bytes: usize,
        override_profile: Option<AvcProfileSpec>,
        override_dims: Option<(u16, u16)>,
        corrupt_payload: bool,
    ) -> HwEncodedFrame {
        let (norm_w, norm_h) = self.config.normalized_dimensions();
        let (w, h) = override_dims.unwrap_or((norm_w, norm_h));
        let profile = override_profile.unwrap_or(self.config.target_profile);
        let pts_us = self.next_pts_us;
        self.next_pts_us = self
            .next_pts_us
            .saturating_add(self.frame_interval.as_micros() as u64);
        let codec_config = if is_keyframe {
            Some(build_synthetic_avcc(profile, w, h))
        } else {
            None
        };
        let data = if corrupt_payload {
            vec![0xFF, 0xFF, 0xFF, 0xFF, 0x00]
        } else {
            build_synthetic_avcc_frame(is_keyframe, payload_bytes)
        };
        if is_keyframe {
            self.emitted_first_idr = true;
            self.pending_keyframe = false;
        }
        self.last_emit = Some(Instant::now());
        HwEncodedFrame {
            display_id: self.config.display_id,
            width: w,
            height: h,
            pts_us,
            is_keyframe,
            discontinuity,
            capture_ms: 0.4,
            encode_ms: 0.8,
            codec_config,
            data,
        }
    }
}

impl HwVideoEncoderSession for MockHwVideoEncoder {
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<HwEncodedFrame>, HwVideoError> {
        if self.handle.stopped.load(Ordering::SeqCst) {
            return Err(HwVideoError::Stopped);
        }

        let next_action = self.handle.actions.lock().unwrap().pop_front();
        if let Some(action) = next_action {
            return match action {
                MockHwAction::EmitFrame {
                    is_keyframe,
                    discontinuity,
                    payload_bytes,
                    override_profile,
                    override_dims,
                    corrupt_payload,
                } => Ok(Some(self.build_frame(
                    is_keyframe,
                    discontinuity,
                    payload_bytes,
                    override_profile,
                    override_dims,
                    corrupt_payload,
                ))),
                MockHwAction::Error(err) => Err(err),
                MockHwAction::Stall => {
                    std::thread::sleep(timeout.min(Duration::from_millis(20)));
                    Ok(None)
                }
            };
        }

        if self.handle.stalled.load(Ordering::SeqCst) {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
            return Ok(None);
        }

        if self.handle.static_mode.load(Ordering::SeqCst) {
            if self.pending_keyframe {
                return Ok(Some(self.build_frame(
                    true,
                    false,
                    self.payload_bytes,
                    None,
                    None,
                    false,
                )));
            }
            std::thread::sleep(timeout.min(Duration::from_millis(15)));
            return Ok(None);
        }

        if let Some(last) = self.last_emit {
            let elapsed = last.elapsed();
            if elapsed < self.frame_interval {
                let wait = (self.frame_interval - elapsed).min(timeout);
                if wait > Duration::ZERO {
                    std::thread::sleep(wait);
                }
                if last.elapsed() < self.frame_interval {
                    return Ok(None);
                }
            }
        }

        let is_keyframe = self.pending_keyframe || !self.emitted_first_idr;
        Ok(Some(self.build_frame(
            is_keyframe,
            false,
            self.payload_bytes,
            None,
            None,
            false,
        )))
    }

    fn force_keyframe(&mut self) -> Result<(), HwVideoError> {
        if self.handle.stopped.load(Ordering::SeqCst) {
            return Err(HwVideoError::Stopped);
        }
        self.handle
            .force_keyframe_count
            .fetch_add(1, Ordering::SeqCst);
        self.pending_keyframe = true;
        Ok(())
    }

    fn update_bitrate(&mut self, bitrate_bps: u32) -> Result<(), HwVideoError> {
        if self.handle.stopped.load(Ordering::SeqCst) {
            return Err(HwVideoError::Stopped);
        }
        self.config.bitrate_bps = bitrate_bps;
        self.handle
            .last_bitrate_bps
            .store(bitrate_bps, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&mut self) {
        self.handle.stopped.store(true, Ordering::SeqCst);
    }
}
