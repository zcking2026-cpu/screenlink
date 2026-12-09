use crate::ProtocolError;

const WINDOWS_RESERVED_STEMS: &[&str] = &[
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{00B9}",
    "COM\u{00B2}",
    "COM\u{00B3}",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{00B9}",
    "LPT\u{00B2}",
    "LPT\u{00B3}",
];

fn is_windows_reserved_stem(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("").trim_end_matches(' ');
    WINDOWS_RESERVED_STEMS
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

pub fn validate_relative_segments(segments: &[String]) -> Result<(), ProtocolError> {
    if segments.is_empty() {
        return Err(ProtocolError::InvalidRelativePath(
            "relative path must contain at least one segment".into(),
        ));
    }

    for segment in segments {
        if segment.is_empty() || segment.trim().is_empty() {
            return Err(ProtocolError::InvalidRelativePath(
                "segment must not be empty or whitespace-only".into(),
            ));
        }

        if segment == "." || segment == ".." {
            return Err(ProtocolError::InvalidRelativePath(format!(
                "traversal segment not allowed: {segment:?}"
            )));
        }

        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(ProtocolError::InvalidRelativePath(format!(
                "trailing dot or space not allowed: {segment:?}"
            )));
        }

        for ch in segment.chars() {
            if ch.is_control() {
                return Err(ProtocolError::InvalidRelativePath(format!(
                    "control character not allowed in segment: {segment:?}"
                )));
            }
            if matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                return Err(ProtocolError::InvalidRelativePath(format!(
                    "forbidden character {ch:?} in segment: {segment:?}"
                )));
            }
        }

        if is_windows_reserved_stem(segment) {
            return Err(ProtocolError::InvalidRelativePath(format!(
                "Windows reserved device name not allowed: {segment:?}"
            )));
        }
    }

    Ok(())
}
