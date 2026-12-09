use jpeg_encoder::{ColorType, Encoder};
use sl_codec::{
    ApplyOutcome, ClientFramebuffer, CodecError, TileEncoder, LOSSY_MOTION_RATIO_THRESHOLD,
    REFINEMENT_TILES_PER_TICK, SETTLE_DIRTY_RATIO_THRESHOLD, SETTLE_ELAPSED_MS, SETTLE_MIN_TICKS,
    TILE_SIZE,
};
use sl_protocol::{
    QualityMode, TileEncoding, VideoFramePacket, VideoTile, SLVF_FLAG_FULL_SNAPSHOT,
    SLVF_FLAG_GENERATION_CHANGED, SLVF_HEADER_BYTES, SLVF_MAGIC,
};

/// Build a synthetic crisp desktop/code-editor RGBA frame (low distinct colors per 64x64 tile:
/// solid dark background with sharp syntax-highlighted glyph bars).
fn make_crisp_text_frame(width: u16, height: u16, seed: u8) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut buf = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            // Crisp dark-mode editor background (#1E1E1E) with sharp horizontal/vertical
            // glyph-like strokes every few pixels (at most ~5 distinct colors per tile).
            let in_line = (y % 16) >= 3 && (y % 16) <= 11;
            let in_char = (x % 8) >= 1 && (x % 8) <= 5;
            let is_stroke = in_line && in_char && (((x / 8) + (y / 16) + usize::from(seed)) % 3 != 0);
            if is_stroke {
                match ((x / 32) + (y / 16)) % 3 {
                    0 => {
                        // Crisp white text
                        buf[idx] = 240;
                        buf[idx + 1] = 240;
                        buf[idx + 2] = 240;
                        buf[idx + 3] = 255;
                    }
                    1 => {
                        // Syntax blue
                        buf[idx] = 86;
                        buf[idx + 1] = 156;
                        buf[idx + 2] = 214;
                        buf[idx + 3] = 255;
                    }
                    _ => {
                        // Syntax orange
                        buf[idx] = 206;
                        buf[idx + 1] = 145;
                        buf[idx + 2] = 120;
                        buf[idx + 3] = 255;
                    }
                }
            } else {
                buf[idx] = 30;
                buf[idx + 1] = 30;
                buf[idx + 2] = 30;
                buf[idx + 3] = 255;
            }
        }
    }
    buf
}

/// Build a synthetic photographic / high-color gradient RGBA frame (> 24 distinct quantized colors
/// in every 64x64 tile).
fn make_photo_frame(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut buf = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            let lx = x % 64;
            let ly = y % 64;
            buf[idx] = ((lx * 4) & 0xFF) as u8;
            buf[idx + 1] = ((ly * 4) & 0xFF) as u8;
            buf[idx + 2] = (((lx * 3 + ly * 5) ^ (x / 64 * 17)) & 0xFF) as u8;
            buf[idx + 3] = 255;
        }
    }
    buf
}

/// Build a solid single-color RGBA frame.
fn make_solid_frame(width: u16, height: u16, rgba: [u8; 4]) -> Vec<u8> {
    let pixel_count = usize::from(width) * usize::from(height);
    let mut buf = Vec::with_capacity(pixel_count * 4);
    for _ in 0..pixel_count {
        buf.extend_from_slice(&rgba);
    }
    buf
}

/// Fill a rectangular region in an RGBA frame with a solid color.
fn fill_rect(
    buf: &mut [u8],
    frame_width: u16,
    rx: u16,
    ry: u16,
    rw: u16,
    rh: u16,
    rgba: [u8; 4],
) {
    let stride = usize::from(frame_width) * 4;
    for dy in 0..usize::from(rh) {
        for dx in 0..usize::from(rw) {
            let offset = (usize::from(ry) + dy) * stride + (usize::from(rx) + dx) * 4;
            buf[offset..offset + 4].copy_from_slice(&rgba);
        }
    }
}

struct ParsedSlvfTile<'a> {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    rgba: &'a [u8],
}

struct ParsedSlvf<'a> {
    frame_seq: u64,
    width: u16,
    height: u16,
    generation: u32,
    tile_count: u16,
    flags: u16,
    tiles: Vec<ParsedSlvfTile<'a>>,
}

fn parse_slvf(bytes: &[u8]) -> ParsedSlvf<'_> {
    assert!(bytes.len() >= SLVF_HEADER_BYTES);
    assert_eq!(&bytes[0..4], &SLVF_MAGIC);
    let frame_seq = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
    let width = u16::from_le_bytes(bytes[12..14].try_into().unwrap());
    let height = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
    let generation = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let tile_count = u16::from_le_bytes(bytes[20..22].try_into().unwrap());
    let flags = u16::from_le_bytes(bytes[22..24].try_into().unwrap());

    let mut offset = SLVF_HEADER_BYTES;
    let mut tiles = Vec::with_capacity(usize::from(tile_count));
    for _ in 0..tile_count {
        let x = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
        let y = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap());
        let w = u16::from_le_bytes(bytes[offset + 4..offset + 6].try_into().unwrap());
        let h = u16::from_le_bytes(bytes[offset + 6..offset + 8].try_into().unwrap());
        offset += 8;
        let len = usize::from(w) * usize::from(h) * 4;
        let rgba = &bytes[offset..offset + len];
        offset += len;
        tiles.push(ParsedSlvfTile { x, y, w, h, rgba });
    }
    assert_eq!(offset, bytes.len(), "SLVF packet must have no trailing bytes");

    ParsedSlvf {
        frame_seq,
        width,
        height,
        generation,
        tile_count,
        flags,
        tiles,
    }
}

fn encode_test_jpeg(w: u16, h: u16) -> Vec<u8> {
    let rgba = make_photo_frame(w, h);
    let mut out = Vec::new();
    let encoder = Encoder::new(&mut out, 80);
    encoder.encode(&rgba, w, h, ColorType::Rgba).unwrap();
    out
}

#[test]
fn static_frame_emits_none_when_clean_and_no_lossy_refinement_pending() {
    // Verify exported constants match spec.
    assert_eq!(TILE_SIZE, 64);
    assert!((LOSSY_MOTION_RATIO_THRESHOLD - 0.45).abs() < f32::EPSILON);
    assert!((SETTLE_DIRTY_RATIO_THRESHOLD - 0.10).abs() < f32::EPSILON);
    assert_eq!(SETTLE_ELAPSED_MS, 120);
    assert_eq!(SETTLE_MIN_TICKS, 2);
    assert_eq!(REFINEMENT_TILES_PER_TICK, 64);

    // 1) CrispText mode: keyframe encodes losslessly (Lz4Rgba), no pending refinement,
    //    subsequent unchanged frames emit Ok(None).
    let text_frame = make_crisp_text_frame(256, 128, 1);
    let mut crisp_enc = TileEncoder::new(QualityMode::CrispText);
    assert_eq!(crisp_enc.mode(), QualityMode::CrispText);
    let keyframe = crisp_enc
        .encode_frame(1, 256, 128, &text_frame, 0)
        .unwrap()
        .expect("first frame must emit keyframe");
    assert!(keyframe.is_keyframe);
    assert_eq!(keyframe.tiles.len(), 8);
    assert!(keyframe
        .tiles
        .iter()
        .all(|t| t.encoding == TileEncoding::Lz4Rgba));
    assert!(!crisp_enc.has_pending_refinement());
    assert!(crisp_enc
        .encode_frame(1, 256, 128, &text_frame, 16)
        .unwrap()
        .is_none());
    assert!(crisp_enc
        .encode_frame(1, 256, 128, &text_frame, 200)
        .unwrap()
        .is_none());

    // 2) Auto mode on photographic frame: keyframe uses Jpeg, photo tiles are NOT marked
    //    in lossy_text_mask, so unchanged frames emit Ok(None) even well past settle window.
    let photo_frame = make_photo_frame(256, 128);
    let mut auto_enc = TileEncoder::new(QualityMode::Auto);
    let photo_kf = auto_enc
        .encode_frame(1, 256, 128, &photo_frame, 0)
        .unwrap()
        .expect("first photo frame must emit keyframe");
    assert!(photo_kf.is_keyframe);
    assert!(photo_kf
        .tiles
        .iter()
        .all(|t| t.encoding == TileEncoding::Jpeg));
    assert!(!auto_enc.has_pending_refinement());
    for tick in 1..=12 {
        assert!(auto_enc
            .encode_frame(1, 256, 128, &photo_frame, tick * 33)
            .unwrap()
            .is_none());
    }

    // 3) Input validation: zero dimensions and wrong RGBA slice length return Err.
    assert!(auto_enc.encode_frame(1, 0, 128, &[], 500).is_err());
    assert!(auto_enc
        .encode_frame(1, 256, 128, &photo_frame[..100], 500)
        .is_err());
}

#[test]
fn auto_mode_lossy_keyframe_converges_to_bit_exact_lossless_text_at_30fps_and_60fps() {
    // Test both 30fps (33ms tick) and 60fps (16ms tick) on non-multiple-of-64 dimensions
    // with > 64 tiles (11 x 9 = 99 tiles) so multi-batch <= 64 tiles/tick refinement and
    // partial edge tiles are both exercised.
    for (label, tick_ms, width, height) in [
        ("30fps", 33u64, 650u16, 520u16),
        ("60fps", 16u64, 640u16, 512u16),
    ] {
        let tiles_x = usize::from(width).div_ceil(TILE_SIZE as usize);
        let tiles_y = usize::from(height).div_ceil(TILE_SIZE as usize);
        let total_tiles = tiles_x * tiles_y;
        assert!(
            total_tiles > REFINEMENT_TILES_PER_TICK,
            "{label}: need > 64 tiles to exercise batching"
        );

        let raw = make_crisp_text_frame(width, height, 7);
        let mut encoder = TileEncoder::new(QualityMode::Auto);
        let mut fb = ClientFramebuffer::new();

        // Tick 0 (t=0): full keyframe -> dirty_ratio = 1.0 > 0.45 -> Jpeg + lossy_text_mask set.
        let kf = encoder
            .encode_frame(1, width, height, &raw, 0)
            .unwrap()
            .expect("keyframe must be emitted");
        assert!(kf.is_keyframe, "{label}: first frame must be keyframe");
        assert_eq!(kf.tiles.len(), total_tiles);
        assert!(
            kf.tiles.iter().all(|t| t.encoding == TileEncoding::Jpeg),
            "{label}: full keyframe in Auto mode must use Jpeg"
        );
        assert!(
            encoder.has_pending_refinement(),
            "{label}: text tiles must be queued in lossy_text_mask"
        );
        assert_eq!(fb.apply_frame(&kf).unwrap(), ApplyOutcome::Applied);
        assert_ne!(
            fb.pixels(),
            raw.as_slice(),
            "{label}: lossy JPEG keyframe on crisp text should differ from exact raw RGBA before refinement"
        );

        // Run unchanged static frames at tick_ms cadence until refinement converges.
        let mut now_ms = 0u64;
        let mut quiet_start_ms: Option<u64> = None;
        let mut quiet_ticks_before_first_refinement = 0u32;
        let mut first_refinement_elapsed_ms: Option<u64> = None;
        let mut refinement_batches = Vec::new();

        for _ in 0..40 {
            now_ms += tick_ms;
            let quiet_start = *quiet_start_ms.get_or_insert(now_ms);
            let elapsed_ms = now_ms - quiet_start;
            let quiet_ticks_so_far = quiet_ticks_before_first_refinement + 1;
            match encoder.encode_frame(1, width, height, &raw, now_ms).unwrap() {
                None => {
                    if refinement_batches.is_empty() {
                        assert!(
                            elapsed_ms < SETTLE_ELAPSED_MS
                                || quiet_ticks_so_far < SETTLE_MIN_TICKS,
                            "{label}: expected first refinement on first eligible tick (elapsed={elapsed_ms}ms, quiet_ticks={quiet_ticks_so_far})"
                        );
                        quiet_ticks_before_first_refinement += 1;
                    } else if !encoder.has_pending_refinement() {
                        break;
                    }
                }
                Some(pkt) => {
                    if refinement_batches.is_empty() {
                        assert!(
                            elapsed_ms >= SETTLE_ELAPSED_MS
                                && quiet_ticks_so_far >= SETTLE_MIN_TICKS,
                            "{label}: refinement emitted before settle window (elapsed={elapsed_ms}ms, quiet_ticks={quiet_ticks_so_far})"
                        );
                        first_refinement_elapsed_ms = Some(elapsed_ms);
                    }
                    assert!(!pkt.is_keyframe, "{label}: refinement packet is not a keyframe");
                    assert!(
                        !pkt.tiles.is_empty() && pkt.tiles.len() <= REFINEMENT_TILES_PER_TICK,
                        "{label}: refinement batch size {} must be in 1..={REFINEMENT_TILES_PER_TICK}",
                        pkt.tiles.len()
                    );
                    assert!(
                        pkt.tiles
                            .iter()
                            .all(|t| t.encoding == TileEncoding::Lz4Rgba),
                        "{label}: refinement tiles must be lossless Lz4Rgba"
                    );
                    assert_eq!(fb.apply_frame(&pkt).unwrap(), ApplyOutcome::Applied);
                    refinement_batches.push(pkt.tiles.len());
                }
            }
        }

        // Verify settle window prevented premature refinement (< 120ms & < 2 ticks)
        // and triggered on the first eligible tick.
        assert!(
            quiet_ticks_before_first_refinement >= 2,
            "{label}: expected quiet settle ticks before refinement, got {quiet_ticks_before_first_refinement}"
        );
        let first_elapsed = first_refinement_elapsed_ms
            .unwrap_or_else(|| panic!("{label}: expected refinement to be emitted"));
        assert!(
            first_elapsed >= SETTLE_ELAPSED_MS && first_elapsed < SETTLE_ELAPSED_MS + tick_ms,
            "{label}: expected first refinement on first eligible tick (>= {SETTLE_ELAPSED_MS}ms and < {}ms), got {first_elapsed}ms",
            SETTLE_ELAPSED_MS + tick_ms
        );
        let expected_batches = total_tiles.div_ceil(REFINEMENT_TILES_PER_TICK);
        assert_eq!(
            refinement_batches.len(),
            expected_batches,
            "{label}: expected {expected_batches} refinement batches, got {refinement_batches:?}"
        );
        assert_eq!(
            refinement_batches.iter().sum::<usize>(),
            total_tiles,
            "{label}: all text tiles must be refined"
        );
        assert!(
            !encoder.has_pending_refinement(),
            "{label}: refinement mask must be empty after convergence"
        );

        // Subsequent static tick must emit None.
        now_ms += tick_ms;
        assert!(
            encoder
                .encode_frame(1, width, height, &raw, now_ms)
                .unwrap()
                .is_none(),
            "{label}: clean frame after refinement must emit None"
        );

        // Final ClientFramebuffer pixels must be 100% bit-exact lossless RGBA!
        assert_eq!(
            fb.pixels(),
            raw.as_slice(),
            "{label}: ClientFramebuffer must converge to bit-exact lossless RGBA"
        );
    }
}

#[test]
fn slvf_golden_layout_generation_change_and_reattach_full_snapshot() {
    let mut encoder = TileEncoder::new(QualityMode::CrispText);
    let mut fb = ClientFramebuffer::new();
    assert_eq!(fb.dimensions(), (0, 0));
    assert_eq!(fb.active_generation(), 0);
    assert!(fb.take_slvf_packet().is_none());

    // 1) Initial frame (generation = encoder.generation(), 128x128 = 4 tiles).
    let mut frame1 = make_solid_frame(128, 128, [10, 20, 30, 255]);
    let pkt1 = encoder
        .encode_frame(1, 128, 128, &frame1, 0)
        .unwrap()
        .unwrap();
    let gen1 = pkt1.generation;
    assert_eq!(fb.apply_frame(&pkt1).unwrap(), ApplyOutcome::Applied);
    assert_eq!(fb.dimensions(), (128, 128));
    assert_eq!(fb.active_generation(), gen1);

    let slvf1_raw = fb.take_slvf_packet().expect("first frame must emit SLVF");
    let slvf1 = parse_slvf(&slvf1_raw);
    assert_eq!(slvf1.frame_seq, pkt1.frame_seq);
    assert_eq!(slvf1.width, 128);
    assert_eq!(slvf1.height, 128);
    assert_eq!(slvf1.generation, gen1);
    assert_eq!(slvf1.tile_count, 4);
    assert_eq!(slvf1.flags, SLVF_FLAG_GENERATION_CHANGED);
    assert_eq!(slvf1.tiles.len(), 4);
    assert!(fb.take_slvf_packet().is_none());

    // 2) Normal single-tile delta in same generation -> flags == 0, tile_count == 1.
    let updated_color = [200, 100, 50, 255];
    fill_rect(&mut frame1, 128, 64, 0, 64, 64, updated_color);
    let pkt2 = encoder
        .encode_frame(1, 128, 128, &frame1, 16)
        .unwrap()
        .unwrap();
    assert!(!pkt2.is_keyframe);
    assert_eq!(pkt2.generation, gen1);
    assert!(pkt2.frame_seq > pkt1.frame_seq);
    assert_eq!(fb.apply_frame(&pkt2).unwrap(), ApplyOutcome::Applied);

    let slvf2_raw = fb.take_slvf_packet().expect("delta frame must emit SLVF");
    // Explicitly check raw golden header bytes at exact offsets.
    assert_eq!(&slvf2_raw[0..4], b"SLVF");
    assert_eq!(&slvf2_raw[4..12], &pkt2.frame_seq.to_le_bytes());
    assert_eq!(&slvf2_raw[12..14], &128u16.to_le_bytes());
    assert_eq!(&slvf2_raw[14..16], &128u16.to_le_bytes());
    assert_eq!(&slvf2_raw[16..20], &gen1.to_le_bytes());
    assert_eq!(&slvf2_raw[20..22], &1u16.to_le_bytes());
    assert_eq!(&slvf2_raw[22..24], &0u16.to_le_bytes());

    let slvf2 = parse_slvf(&slvf2_raw);
    assert_eq!(slvf2.flags, 0);
    assert_eq!(slvf2.tile_count, 1);
    assert_eq!(
        (slvf2.tiles[0].x, slvf2.tiles[0].y, slvf2.tiles[0].w, slvf2.tiles[0].h),
        (64, 0, 64, 64)
    );
    assert_eq!(slvf2.tiles[0].rgba, make_solid_frame(64, 64, updated_color).as_slice());

    // 3) Generation bump + resize (192x128 = 6 tiles) -> SLVF_FLAG_GENERATION_CHANGED.
    let gen2 = gen1 + 1;
    encoder.reset_generation(gen2);
    assert_eq!(encoder.generation(), gen2);
    assert!(!encoder.has_pending_refinement());
    let frame3 = make_crisp_text_frame(192, 128, 3);
    let pkt3 = encoder
        .encode_frame(2, 192, 128, &frame3, 32)
        .unwrap()
        .unwrap();
    assert!(pkt3.is_keyframe);
    assert_eq!(pkt3.generation, gen2);
    assert!(pkt3.frame_seq > pkt2.frame_seq);
    assert_eq!(fb.apply_frame(&pkt3).unwrap(), ApplyOutcome::Applied);
    assert_eq!(fb.dimensions(), (192, 128));
    assert_eq!(fb.active_generation(), gen2);

    let slvf3_raw = fb.take_slvf_packet().expect("generation bump must emit SLVF");
    let slvf3 = parse_slvf(&slvf3_raw);
    assert_eq!(slvf3.frame_seq, pkt3.frame_seq);
    assert_eq!(slvf3.width, 192);
    assert_eq!(slvf3.height, 128);
    assert_eq!(slvf3.generation, gen2);
    assert_eq!(slvf3.tile_count, 6);
    assert_eq!(slvf3.flags, SLVF_FLAG_GENERATION_CHANGED);
    assert!(fb.take_slvf_packet().is_none());

    // 4) WebView reattach -> mark_all_dirty() emits SLVF_FLAG_FULL_SNAPSHOT with all 6 tiles.
    fb.mark_all_dirty();
    let slvf4_raw = fb
        .take_slvf_packet()
        .expect("mark_all_dirty must emit full snapshot SLVF");
    let slvf4 = parse_slvf(&slvf4_raw);
    assert_eq!(slvf4.frame_seq, pkt3.frame_seq);
    assert_eq!(slvf4.width, 192);
    assert_eq!(slvf4.height, 128);
    assert_eq!(slvf4.generation, gen2);
    assert_eq!(slvf4.tile_count, 6);
    assert_eq!(slvf4.flags, SLVF_FLAG_FULL_SNAPSHOT);
    assert_eq!(slvf4.tiles.len(), 6);
    // Verify reconstructed snapshot matches fb.pixels() bit-for-bit.
    let mut reconstructed = vec![0u8; 192 * 128 * 4];
    for t in &slvf4.tiles {
        let stride = 192 * 4;
        let row_bytes = usize::from(t.w) * 4;
        for dy in 0..usize::from(t.h) {
            let dst = (usize::from(t.y) + dy) * stride + usize::from(t.x) * 4;
            let src = dy * row_bytes;
            reconstructed[dst..dst + row_bytes].copy_from_slice(&t.rgba[src..src + row_bytes]);
        }
    }
    assert_eq!(reconstructed, frame3);
    assert!(fb.take_slvf_packet().is_none());
}

#[test]
fn client_framebuffer_coalesces_backpressure_and_ignores_stale_generation() {
    let mut encoder = TileEncoder::new(QualityMode::CrispText);
    encoder.reset_generation(2);
    let mut fb = ClientFramebuffer::new();

    // Baseline frame (generation 2, 128x128).
    let mut frame = make_solid_frame(128, 128, [15, 15, 15, 255]);
    let kf = encoder
        .encode_frame(1, 128, 128, &frame, 0)
        .unwrap()
        .unwrap();
    assert_eq!(fb.apply_frame(&kf).unwrap(), ApplyOutcome::Applied);
    assert!(fb.take_slvf_packet().is_some());

    // Simulate WebView credit starvation: apply 3 delta frames without draining SLVF.
    // Delta 1: tile (0, 0) -> color C1
    fill_rect(&mut frame, 128, 0, 0, 64, 64, [255, 0, 0, 255]);
    let d1 = encoder
        .encode_frame(1, 128, 128, &frame, 16)
        .unwrap()
        .unwrap();
    assert_eq!(fb.apply_frame(&d1).unwrap(), ApplyOutcome::Applied);

    // Delta 2: tile (64, 0) -> color C2
    fill_rect(&mut frame, 128, 64, 0, 64, 64, [0, 255, 0, 255]);
    let d2 = encoder
        .encode_frame(1, 128, 128, &frame, 32)
        .unwrap()
        .unwrap();
    assert_eq!(fb.apply_frame(&d2).unwrap(), ApplyOutcome::Applied);

    // Delta 3: tile (0, 0) overwritten again -> latest color C3
    let c3 = [0, 0, 255, 255];
    fill_rect(&mut frame, 128, 0, 0, 64, 64, c3);
    let d3 = encoder
        .encode_frame(1, 128, 128, &frame, 48)
        .unwrap()
        .unwrap();
    assert_eq!(fb.apply_frame(&d3).unwrap(), ApplyOutcome::Applied);

    // Drain ONCE after credit returns: must coalesce into 2 tiles with latest pixels and d3.frame_seq.
    let coalesced_raw = fb.take_slvf_packet().expect("coalesced SLVF must exist");
    let coalesced = parse_slvf(&coalesced_raw);
    assert_eq!(coalesced.frame_seq, d3.frame_seq);
    assert_eq!(coalesced.generation, 2);
    assert_eq!(coalesced.flags, 0);
    assert_eq!(coalesced.tile_count, 2);
    assert_eq!((coalesced.tiles[0].x, coalesced.tiles[0].y), (0, 0));
    assert_eq!(coalesced.tiles[0].rgba, make_solid_frame(64, 64, c3).as_slice());
    assert_eq!((coalesced.tiles[1].x, coalesced.tiles[1].y), (64, 0));
    assert_eq!(
        coalesced.tiles[1].rgba,
        make_solid_frame(64, 64, [0, 255, 0, 255]).as_slice()
    );
    assert!(fb.take_slvf_packet().is_none());

    // Stale generation (< 2) must be ignored without mutating pixels or marking dirty.
    let pixels_before = fb.pixels().to_vec();
    let stale_payload = lz4_flex::block::compress(&make_solid_frame(64, 64, [255, 255, 255, 255]));
    let stale_pkt = VideoFramePacket {
        generation: 1,
        frame_seq: 999,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![VideoTile {
            x: 0,
            y: 64,
            w: 64,
            h: 64,
            encoding: TileEncoding::Lz4Rgba,
            payload: stale_payload,
        }],
    };
    assert_eq!(
        fb.apply_frame(&stale_pkt).unwrap(),
        ApplyOutcome::IgnoredStaleGeneration
    );
    assert_eq!(fb.pixels(), pixels_before.as_slice());
    assert_eq!(fb.active_generation(), 2);
    assert!(fb.take_slvf_packet().is_none());
}

#[test]
fn rejects_out_of_bounds_corrupted_lz4_and_mismatched_jpeg_sizes_with_bounded_allocation() {
    let mut encoder = TileEncoder::new(QualityMode::CrispText);
    let mut fb = ClientFramebuffer::new();

    // Establish known baseline pixels in generation 1.
    let baseline = make_crisp_text_frame(128, 128, 4);
    let kf = encoder
        .encode_frame(1, 128, 128, &baseline, 0)
        .unwrap()
        .unwrap();
    let gen1 = kf.generation;
    assert_eq!(fb.apply_frame(&kf).unwrap(), ApplyOutcome::Applied);
    assert!(fb.take_slvf_packet().is_some());
    let expected_pixels = fb.pixels().to_vec();

    // A valid tile that WOULD mutate tile (0, 0) if atomic staging were broken.
    let valid_mutating_tile = VideoTile {
        x: 0,
        y: 0,
        w: 64,
        h: 64,
        encoding: TileEncoding::Lz4Rgba,
        payload: lz4_flex::block::compress(&make_solid_frame(64, 64, [250, 10, 10, 255])),
    };

    let assert_unchanged = |fb: &mut ClientFramebuffer, label: &str| {
        assert_eq!(
            fb.pixels(),
            expected_pixels.as_slice(),
            "{label}: prior pixels must remain 100% intact"
        );
        assert_eq!(fb.dimensions(), (128, 128), "{label}: dimensions intact");
        assert_eq!(fb.active_generation(), gen1, "{label}: generation intact");
        assert!(
            fb.take_slvf_packet().is_none(),
            "{label}: failed packet must not mark dirty"
        );
    };

    // 1a) Out-of-bounds x + w > width (paired with a valid tile #0 to verify atomicity).
    let pkt_oob_x = VideoFramePacket {
        generation: gen1,
        frame_seq: 10,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile.clone(),
            VideoTile {
                x: 96,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: valid_mutating_tile.payload.clone(),
            },
        ],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_oob_x),
        Err(CodecError::TileOutOfBounds { .. })
    ));
    assert_unchanged(&mut fb, "oob_x");

    // 1b) Zero width / zero height / u16 addition overflow.
    for (label, bad_tile) in [
        (
            "zero_w",
            VideoTile {
                x: 0,
                y: 0,
                w: 0,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: vec![],
            },
        ),
        (
            "zero_h",
            VideoTile {
                x: 0,
                y: 0,
                w: 64,
                h: 0,
                encoding: TileEncoding::Lz4Rgba,
                payload: vec![],
            },
        ),
        (
            "u16_overflow",
            VideoTile {
                x: u16::MAX - 10,
                y: 0,
                w: 20,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: vec![],
            },
        ),
    ] {
        let pkt = VideoFramePacket {
            generation: gen1,
            frame_seq: 11,
            display_id: 1,
            width: 128,
            height: 128,
            is_keyframe: false,
            capture_ms: 0.0,
            encode_ms: 0.0,
            tiles: vec![valid_mutating_tile.clone(), bad_tile],
        };
        assert!(
            matches!(fb.apply_frame(&pkt), Err(CodecError::TileOutOfBounds { .. })),
            "{label} must fail with TileOutOfBounds"
        );
        assert_unchanged(&mut fb, label);
    }

    // 2a) LZ4 bomb: raw LZ4 payload that decompresses to 8 MB (much larger than 64x64x4 = 16 KB).
    // Must fail cleanly via bounded decompress_into without allocating 8 MB.
    let lz4_bomb = lz4_flex::block::compress(&vec![0u8; 8 * 1024 * 1024]);
    let pkt_lz4_bomb = VideoFramePacket {
        generation: gen1,
        frame_seq: 12,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile.clone(),
            VideoTile {
                x: 64,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: lz4_bomb,
            },
        ],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_lz4_bomb),
        Err(CodecError::Lz4DecodeFailed(_))
    ));
    assert_unchanged(&mut fb, "lz4_bomb");

    // 2b) Undersized valid LZ4 payload (decompresses to 16 bytes instead of 16384 bytes).
    let pkt_lz4_short = VideoFramePacket {
        generation: gen1,
        frame_seq: 13,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile.clone(),
            VideoTile {
                x: 64,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: lz4_flex::block::compress(&[0xAA; 16]),
            },
        ],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_lz4_short),
        Err(CodecError::Lz4LengthMismatch {
            expected: 16384,
            actual: 16
        })
    ));
    assert_unchanged(&mut fb, "lz4_short");

    // 2c) Corrupted LZ4 bytes.
    let pkt_lz4_corrupt = VideoFramePacket {
        generation: gen1,
        frame_seq: 14,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![VideoTile {
            x: 64,
            y: 0,
            w: 64,
            h: 64,
            encoding: TileEncoding::Lz4Rgba,
            payload: vec![0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x01],
        }],
    };
    assert!(fb.apply_frame(&pkt_lz4_corrupt).is_err());
    assert_unchanged(&mut fb, "lz4_corrupt");

    // 3a) Valid JPEG with LARGER header dimensions (128x128) stuffed into a 64x64 tile.
    let jpeg_128 = encode_test_jpeg(128, 128);
    let pkt_jpeg_larger = VideoFramePacket {
        generation: gen1,
        frame_seq: 15,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile.clone(),
            VideoTile {
                x: 64,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Jpeg,
                payload: jpeg_128,
            },
        ],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_jpeg_larger),
        Err(CodecError::JpegDimensionMismatch {
            expected_w: 64,
            expected_h: 64,
            actual_w: 128,
            actual_h: 128
        })
    ));
    assert_unchanged(&mut fb, "jpeg_larger");

    // 3b) Valid JPEG with SMALLER header dimensions (32x32) stuffed into a 64x64 tile.
    let jpeg_32 = encode_test_jpeg(32, 32);
    let pkt_jpeg_smaller = VideoFramePacket {
        generation: gen1,
        frame_seq: 16,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile.clone(),
            VideoTile {
                x: 64,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Jpeg,
                payload: jpeg_32,
            },
        ],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_jpeg_smaller),
        Err(CodecError::JpegDimensionMismatch {
            expected_w: 64,
            expected_h: 64,
            actual_w: 32,
            actual_h: 32
        })
    ));
    assert_unchanged(&mut fb, "jpeg_smaller");

    // 4) Generation bump carrying a bad tile must NOT replace pixels or advance active_generation.
    let pkt_bad_gen_bump = VideoFramePacket {
        generation: gen1 + 1,
        frame_seq: 17,
        display_id: 1,
        width: 256,
        height: 256,
        is_keyframe: true,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![
            valid_mutating_tile,
            VideoTile {
                x: 200,
                y: 0,
                w: 64,
                h: 64,
                encoding: TileEncoding::Lz4Rgba,
                payload: vec![],
            },
        ],
    };
    assert!(fb.apply_frame(&pkt_bad_gen_bump).is_err());
    assert_unchanged(&mut fb, "bad_gen_bump");

    // 5) Oversized frame dimensions (65535x65535 -> 17 GB allocation bomb) rejected cleanly.
    let pkt_huge_dims = VideoFramePacket {
        generation: gen1 + 1,
        frame_seq: 18,
        display_id: 1,
        width: u16::MAX,
        height: u16::MAX,
        is_keyframe: true,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![],
    };
    assert!(fb.apply_frame(&pkt_huge_dims).is_err());
    assert_unchanged(&mut fb, "huge_dims");
}

#[test]
fn smooth_mode_and_crisp_text_payload_fallback_rules() {
    // 1) Smooth mode: solid 1-color tiles use Lz4Rgba, non-solid tiles use Jpeg (Q=78).
    let mut frame = make_solid_frame(128, 64, [42, 42, 42, 255]);
    // Make tile (64, 0) non-solid by painting a single differing pixel.
    fill_rect(&mut frame, 128, 70, 10, 4, 4, [255, 255, 255, 255]);

    let mut enc = TileEncoder::new(QualityMode::Smooth);
    let pkt = enc
        .encode_frame(1, 128, 64, &frame, 0)
        .unwrap()
        .expect("smooth keyframe");
    assert_eq!(pkt.tiles.len(), 2);
    assert_eq!(pkt.tiles[0].encoding, TileEncoding::Lz4Rgba);
    assert_eq!(pkt.tiles[1].encoding, TileEncoding::Jpeg);
    assert!(!enc.has_pending_refinement());

    // 2) CrispText mode > 2 MB fallback: incompressible noisy RGBA frame of 1024x1024
    //    (4 MB raw RGBA, pseudo-random noise does not compress under 2 MB with LZ4)
    //    plus a crisp text tile at (0, 0) -> falls back to JPEG Q=82 and marks text tile
    //    in lossy_text_mask for lossless refinement.
    let w = 1024u16;
    let h = 1024u16;
    let mut noisy = vec![0u8; usize::from(w) * usize::from(h) * 4];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let (chunks, _) = noisy.as_chunks_mut::<8>();
    for chunk in chunks {
        // xorshift64* for incompressible noise
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        *chunk = v.to_le_bytes();
    }
    // Overwrite tile (0, 0) with crisp text so we can verify it is queued in lossy_text_mask.
    let text_tile = make_crisp_text_frame(64, 64, 2);
    for row in 0..64 {
        let dst = row * usize::from(w) * 4;
        let src = row * 64 * 4;
        noisy[dst..dst + 64 * 4].copy_from_slice(&text_tile[src..src + 64 * 4]);
    }

    enc.set_mode(QualityMode::CrispText);
    enc.reset_generation(5);
    let fallback_pkt = enc
        .encode_frame(1, w, h, &noisy, 0)
        .unwrap()
        .expect("fallback keyframe");
    assert_eq!(fallback_pkt.generation, 5);
    assert!(fallback_pkt
        .tiles
        .iter()
        .all(|t| t.encoding == TileEncoding::Jpeg));
    assert!(
        enc.has_pending_refinement(),
        "crisp text tile (0,0) must be marked in lossy_text_mask after >2MB fallback"
    );

    // Switching mode to Smooth clears pending refinement.
    enc.set_mode(QualityMode::Smooth);
    assert!(!enc.has_pending_refinement());
}

#[test]
fn rejects_oversized_in_frame_tile_and_preserves_state() {
    let mut encoder = TileEncoder::new(QualityMode::CrispText);
    let mut fb = ClientFramebuffer::new();

    // Establish 128x128 baseline and drain initial SLVF.
    let mut frame = make_solid_frame(128, 128, [10, 20, 30, 255]);
    let kf = encoder.encode_frame(1, 128, 128, &frame, 0).unwrap().unwrap();
    let gen1 = kf.generation;
    assert_eq!(fb.apply_frame(&kf).unwrap(), ApplyOutcome::Applied);
    assert!(fb.take_slvf_packet().is_some());

    // Apply a valid 64x64 delta without draining SLVF so dirty_mask has a pending tile.
    let delta_color = [40, 80, 120, 255];
    fill_rect(&mut frame, 128, 0, 64, 64, 64, delta_color);
    let delta = encoder.encode_frame(1, 128, 128, &frame, 16).unwrap().unwrap();
    assert_eq!(fb.apply_frame(&delta).unwrap(), ApplyOutcome::Applied);
    let expected_pixels = fb.pixels().to_vec();

    // Valid LZ4 128x64 tile fits within 128x128 frame bounds, but exceeds TILE_SIZE (64).
    let oversized_payload = lz4_flex::block::compress(&make_solid_frame(128, 64, [255, 0, 0, 255]));
    let pkt_oversized = VideoFramePacket {
        generation: gen1,
        frame_seq: 99,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![VideoTile {
            x: 0,
            y: 0,
            w: 128,
            h: 64,
            encoding: TileEncoding::Lz4Rgba,
            payload: oversized_payload,
        }],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_oversized),
        Err(CodecError::TileOutOfBounds { w: 128, h: 64, .. })
    ));

    // Prior pixels and pending dirty_mask must remain intact.
    assert_eq!(fb.pixels(), expected_pixels.as_slice());
    assert_eq!(fb.dimensions(), (128, 128));
    assert_eq!(fb.active_generation(), gen1);
    let slvf_raw = fb
        .take_slvf_packet()
        .expect("prior pending dirty tile must remain intact");
    let slvf = parse_slvf(&slvf_raw);
    assert_eq!(slvf.frame_seq, delta.frame_seq);
    assert_eq!(slvf.tile_count, 1);
    assert_eq!((slvf.tiles[0].x, slvf.tiles[0].y, slvf.tiles[0].w, slvf.tiles[0].h), (0, 64, 64, 64));
    assert_eq!(slvf.tiles[0].rgba, make_solid_frame(64, 64, delta_color).as_slice());
    assert!(fb.take_slvf_packet().is_none());
}

#[test]
fn rejects_non_keyframe_generation_bump_and_empty_init() {
    let valid_tile = VideoTile {
        x: 0,
        y: 0,
        w: 64,
        h: 64,
        encoding: TileEncoding::Lz4Rgba,
        payload: lz4_flex::block::compress(&make_solid_frame(64, 64, [200, 10, 10, 255])),
    };

    // 1) Empty framebuffer rejects non-keyframe packet without mutating state.
    let mut fb = ClientFramebuffer::new();
    let pkt_empty_non_kf = VideoFramePacket {
        generation: 1,
        frame_seq: 1,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![valid_tile.clone()],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_empty_non_kf),
        Err(CodecError::KeyframeRequired {
            generation: 1,
            width: 128,
            height: 128,
        })
    ));
    assert!(fb.pixels().is_empty());
    assert_eq!(fb.dimensions(), (0, 0));
    assert_eq!(fb.active_generation(), 0);
    assert!(fb.take_slvf_packet().is_none());

    // 2) Initialized framebuffer rejects non-keyframe generation bump without mutating state.
    let mut encoder = TileEncoder::new(QualityMode::CrispText);
    let baseline = make_crisp_text_frame(128, 128, 2);
    let kf = encoder.encode_frame(1, 128, 128, &baseline, 0).unwrap().unwrap();
    let gen1 = kf.generation;
    assert_eq!(fb.apply_frame(&kf).unwrap(), ApplyOutcome::Applied);
    assert!(fb.take_slvf_packet().is_some());
    let expected_pixels = fb.pixels().to_vec();

    let pkt_gen_bump_non_kf = VideoFramePacket {
        generation: gen1 + 1,
        frame_seq: 50,
        display_id: 1,
        width: 128,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![valid_tile.clone()],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_gen_bump_non_kf),
        Err(CodecError::KeyframeRequired { .. })
    ));
    assert_eq!(fb.pixels(), expected_pixels.as_slice());
    assert_eq!(fb.dimensions(), (128, 128));
    assert_eq!(fb.active_generation(), gen1);
    assert!(fb.take_slvf_packet().is_none());

    // 3) Same-generation dimension change with non-keyframe is also rejected without mutating state.
    let pkt_resize_non_kf = VideoFramePacket {
        generation: gen1,
        frame_seq: 51,
        display_id: 1,
        width: 256,
        height: 128,
        is_keyframe: false,
        capture_ms: 0.0,
        encode_ms: 0.0,
        tiles: vec![valid_tile],
    };
    assert!(matches!(
        fb.apply_frame(&pkt_resize_non_kf),
        Err(CodecError::KeyframeRequired { .. })
    ));
    assert_eq!(fb.pixels(), expected_pixels.as_slice());
    assert_eq!(fb.dimensions(), (128, 128));
    assert_eq!(fb.active_generation(), gen1);
    assert!(fb.take_slvf_packet().is_none());
}
