use std::borrow::Cow;

use arboard::{Clipboard, Error as ArboardError, ImageData};

use crate::{ClipboardBackend, ClipboardContent, ClipboardError};

fn platform_sequence_number() -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        // Safety: `GetClipboardSequenceNumber` is a pure read-only Win32 query with no pointer args.
        let seq = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        Some(seq as u64)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

pub struct ArboardClipboard {
    inner: Clipboard,
}

impl ArboardClipboard {
    pub fn new() -> Result<Self, ClipboardError> {
        let inner = Clipboard::new()
            .map_err(|e| ClipboardError::Backend(format!("arboard init failed: {e}")))?;
        Ok(Self { inner })
    }
}

impl ClipboardBackend for ArboardClipboard {
    fn read(&mut self) -> Result<(ClipboardContent, Option<u64>), ClipboardError> {
        let seq = platform_sequence_number();

        match self.inner.get_text() {
            Ok(text) => {
                if !text.is_empty() {
                    return Ok((ClipboardContent::Text(text), seq));
                }
            }
            Err(ArboardError::ContentNotAvailable) => {}
            Err(err) => {
                // Some clipboard owners fail text conversion when holding image-only data;
                // fall through to try image before reporting an error.
                if let Ok(img) = self.inner.get_image() {
                    return Ok((
                        ClipboardContent::ImageRgba {
                            width: img.width as u32,
                            height: img.height as u32,
                            rgba: img.bytes.into_owned(),
                        },
                        seq,
                    ));
                }
                return Err(ClipboardError::Backend(format!(
                    "clipboard read failed: {err}"
                )));
            }
        }

        match self.inner.get_image() {
            Ok(img) => Ok((
                ClipboardContent::ImageRgba {
                    width: img.width as u32,
                    height: img.height as u32,
                    rgba: img.bytes.into_owned(),
                },
                seq,
            )),
            Err(ArboardError::ContentNotAvailable) => Ok((ClipboardContent::Empty, seq)),
            Err(err) => Err(ClipboardError::Backend(format!(
                "clipboard image read failed: {err}"
            ))),
        }
    }

    fn write(&mut self, content: &ClipboardContent) -> Result<Option<u64>, ClipboardError> {
        match content {
            ClipboardContent::Empty => self
                .inner
                .clear()
                .map_err(|e| ClipboardError::Backend(format!("clipboard clear failed: {e}")))?,
            ClipboardContent::Text(text) => self
                .inner
                .set_text(text.as_str())
                .map_err(|e| ClipboardError::Backend(format!("clipboard set_text failed: {e}")))?,
            ClipboardContent::ImageRgba {
                width,
                height,
                rgba,
            } => {
                let image = ImageData {
                    width: *width as usize,
                    height: *height as usize,
                    bytes: Cow::Borrowed(rgba.as_slice()),
                };
                self.inner.set_image(image).map_err(|e| {
                    ClipboardError::Backend(format!("clipboard set_image failed: {e}"))
                })?;
            }
        }
        Ok(platform_sequence_number())
    }
}
