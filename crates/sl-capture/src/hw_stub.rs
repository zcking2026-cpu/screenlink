use sl_protocol::VideoCodecKind;

use crate::hw_video::{HwVideoConfig, HwVideoEncoderSession, HwVideoError};

pub fn probe_supported_hw_codecs() -> Vec<VideoCodecKind> {
    Vec::new()
}

pub fn create_hw_video_encoder(
    _config: HwVideoConfig,
) -> Result<Box<dyn HwVideoEncoderSession>, HwVideoError> {
    Err(HwVideoError::Unsupported)
}
