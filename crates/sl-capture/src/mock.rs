use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sl_protocol::{DisplayInfo, ResolutionPreset};

use crate::{
    compute_cursor_shape_hash, compute_target_dimensions, CaptureError, CapturedFrame,
    CursorCapturer, CursorSprite, ScreenCapturer,
};

#[derive(Debug)]
pub struct MockCapturer {
    displays: Vec<DisplayInfo>,
    queue: VecDeque<Result<CapturedFrame, CaptureError>>,
    recreate_queue: VecDeque<Result<(), CaptureError>>,
    recreate_count: Arc<AtomicUsize>,
    release_count: Arc<AtomicUsize>,
    capture_count: Arc<AtomicUsize>,
    last_preset: Option<ResolutionPreset>,
}

impl MockCapturer {
    pub fn new(displays: Vec<DisplayInfo>) -> Self {
        Self {
            displays,
            queue: VecDeque::new(),
            recreate_queue: VecDeque::new(),
            recreate_count: Arc::new(AtomicUsize::new(0)),
            release_count: Arc::new(AtomicUsize::new(0)),
            capture_count: Arc::new(AtomicUsize::new(0)),
            last_preset: None,
        }
    }

    pub fn set_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.displays = displays;
    }

    pub fn push_frame(&mut self, frame: CapturedFrame) {
        self.queue.push_back(Ok(frame));
    }

    pub fn push_error(&mut self, err: CaptureError) {
        self.queue.push_back(Err(err));
    }

    pub fn push_result(&mut self, result: Result<CapturedFrame, CaptureError>) {
        self.queue.push_back(result);
    }

    pub fn push_recreate_result(&mut self, result: Result<(), CaptureError>) {
        self.recreate_queue.push_back(result);
    }

    pub fn recreate_count(&self) -> usize {
        self.recreate_count.load(Ordering::SeqCst)
    }

    pub fn capture_count(&self) -> usize {
        self.capture_count.load(Ordering::SeqCst)
    }

    pub fn recreate_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.recreate_count)
    }

    pub fn release_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.release_count)
    }

    pub fn release_count(&self) -> usize {
        self.release_count.load(Ordering::SeqCst)
    }

    pub fn capture_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.capture_count)
    }

    pub fn last_preset(&self) -> Option<ResolutionPreset> {
        self.last_preset
    }
}

impl ScreenCapturer for MockCapturer {
    fn list_displays(&mut self) -> Result<Vec<DisplayInfo>, CaptureError> {
        Ok(self.displays.clone())
    }

    fn capture_frame(
        &mut self,
        display_id: u32,
        preset: ResolutionPreset,
        controller_max_texture_size: u32,
    ) -> Result<CapturedFrame, CaptureError> {
        self.capture_count.fetch_add(1, Ordering::SeqCst);
        self.last_preset = Some(preset);

        let display = self
            .displays
            .iter()
            .find(|d| d.id == display_id)
            .cloned()
            .ok_or(CaptureError::DisplayNotFound(display_id))?;

        if let Some(scripted) = self.queue.pop_front() {
            return scripted;
        }

        let (width, height) = compute_target_dimensions(
            display.width_px,
            display.height_px,
            display.scale_factor,
            preset,
            controller_max_texture_size,
        );
        let len = (width as usize) * (height as usize) * 4;
        let fill_byte = (self.capture_count() & 0xFF) as u8;
        let mut rgba = vec![fill_byte; len];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Ok(CapturedFrame {
            display_id,
            width,
            height,
            rgba,
        })
    }

    fn recreate(&mut self) -> Result<(), CaptureError> {
        self.recreate_count.fetch_add(1, Ordering::SeqCst);
        if let Some(scripted) = self.recreate_queue.pop_front() {
            return scripted;
        }
        Ok(())
    }

    fn release_capture_resources(&mut self) {
        self.release_count.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Default)]
pub struct MockCursorCapturer {
    queue: VecDeque<CursorSprite>,
    last_emitted: Option<(bool, [u8; 32])>,
}

impl MockCursorCapturer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_cursor(&mut self, sprite: CursorSprite) {
        self.queue.push_back(sprite);
    }

    pub fn push_shape(
        &mut self,
        visible: bool,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    ) {
        let shape_hash =
            compute_cursor_shape_hash(visible, width, height, hotspot_x, hotspot_y, &rgba);
        self.queue.push_back(CursorSprite {
            shape_hash,
            visible,
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba,
        });
    }
}

impl CursorCapturer for MockCursorCapturer {
    fn poll_cursor(&mut self) -> Option<CursorSprite> {
        let sprite = self.queue.pop_front()?;
        let key = (sprite.visible, sprite.shape_hash);
        if self.last_emitted == Some(key) {
            return None;
        }
        self.last_emitted = Some(key);
        Some(sprite)
    }
}
