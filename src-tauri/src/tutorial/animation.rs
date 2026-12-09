//! A tutorial's animations (plan 4.5): the frames where something happens, as one picture.
//! GIF, animated PNG (APNG) and animated WebP, each unpacked by the `image` crate (`unpack`).
//!
//! AI providers read a GIF's first frame at most, and a click demo's first frame is the screen
//! before anything was clicked. So the animation is unpacked here (every frame composited onto
//! the last, as a browser shows it), and a frame is kept when the picture has changed from the
//! last frame kept -- a menu opened, a dialog appeared, text was typed -- and has settled (the
//! next frame barely differs). The mouse pointer moving is too small a change to count. At most
//! `MAX_KEPT` frames, the biggest changes first, laid out in order on one sheet with a number on
//! each, so the animation costs one picture.
//!
//! Each kept frame's text is read by OCR at its own size. The first frame lists all of it; a
//! later one only the text inside the part that changed, with that part's box: "Frame 2, changed
//! in [...]: File / New / Open" is what the step is about.

use anyhow::Result;
use image::{AnimationDecoder, ImageDecoder, Rgba, RgbaImage};

use super::images::{self, Picture};

/// Frames unpacked at most: a minute at ten frames a second.
const MAX_FRAMES: usize = 600;
/// A frame larger than this (in pixels) is read as a still: unpacking hundreds of them would
/// take more memory than a tutorial's picture is worth.
const MAX_CANVAS: u64 = 2_500_000;
/// Frames kept at most.
const MAX_KEPT: usize = 6;
/// Frames are compared at this width: fast, and dithering noise averages out.
const THUMB_W: u32 = 160;
/// A pixel whose channels move this much is changed. Low, because a white menu over a light grey
/// window differs by about 20; the thumbnail's averaging already smooths a GIF's dithering.
const CHANGED: i16 = 14;
/// A change is this share of the frame at least, once the pointer is left out (`POINTER`): a
/// word typed into a field on a 800x500 demo is just over; a menu opening is tens of times more.
const MIN_CHANGED_SHARE: f32 = 0.002;
/// A patch of change no wider and no taller than this (frame pixels) is the mouse pointer.
const POINTER: u32 = 32;
/// A GIF frame shown this long has settled: whatever the demo was showing, it is showing it.
/// A narrated video holds a screen for seconds and passes its own (`tutorial::video`).
const SETTLED_MS: u32 = 250;

/// A frame kept, and the change that made it worth keeping. `F` is how the frame is held: a
/// GIF's as pixels; a video's compressed, since it may keep dozens of full-screen frames.
pub(super) struct Kept<F = RgbaImage> {
    pub frame: F,
    /// The frame's width and height.
    pub size: (u32, u32),
    thumb: RgbaImage,
    /// When it is shown, from the start (ms).
    pub at_ms: u64,
    /// The box that changed since the frame kept before, in the frame's pixels.
    pub change: Option<[u32; 4]>,
    /// How much changed (thumbnail pixels): which frames stay when there are too many.
    score: usize,
}

/// The animation in `bytes`, by its first bytes: a GIF, a PNG with an animation chunk (APNG), or
/// a WebP with one. Each decoder hands over every frame composited onto the canvas, as a browser
/// shows it. `None` for anything else, a still PNG or WebP included, and for a file that does
/// not decode.
fn unpack(bytes: &[u8]) -> Option<((u32, u32), image::Frames<'_>)> {
    let cursor = || std::io::Cursor::new(bytes);
    if bytes.starts_with(b"GIF8") {
        let d = image::codecs::gif::GifDecoder::new(cursor()).ok()?;
        return Some((d.dimensions(), d.into_frames()));
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        let d = image::codecs::png::PngDecoder::new(cursor()).ok()?;
        if !d.is_apng().ok()? {
            return None;
        }
        let size = d.dimensions();
        return Some((size, d.apng().ok()?.into_frames()));
    }
    if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        let d = image::codecs::webp::WebPDecoder::new(cursor()).ok()?;
        if !d.has_animation() {
            return None;
        }
        return Some((d.dimensions(), d.into_frames()));
    }
    None
}

/// `None` when `bytes` is not an animation worth unpacking: not an animation (`unpack`), one
/// frame, a frame too large, or nothing but the pointer moving. The caller then reads it as a
/// still picture.
pub(super) fn read(n: usize, bytes: &[u8], ocr_hint: Option<&str>) -> Result<Option<Picture>> {
    let Some(((w, h), frames)) = unpack(bytes) else {
        return Ok(None);
    };
    if (w as u64) * (h as u64) > MAX_CANVAS || w < images::MIN_W || h < images::MIN_H {
        return Ok(None);
    }
    let mut at = 0u64;
    let frames = frames.take(MAX_FRAMES).map_while(|f| f.ok()).map(move |f| {
        let (num, den) = f.delay().numer_denom_ms();
        let ms = num / den.max(1);
        at += ms as u64;
        (f.into_buffer(), ms, at - ms as u64)
    });
    let (kept, total) = key_frames(frames, SETTLED_MS, MAX_KEPT, |f| f);
    if total < 2 || kept.len() < 2 {
        return Ok(None);
    }
    let mut kept = trim(kept, MAX_KEPT);
    rebox(&mut kept);
    let sheet = sheet(&kept);
    let mut text = vec![format!(
        "Animation of {total} frames; the {} where the picture changes are shown numbered 1-{}, left to right, then down.",
        kept.len(),
        kept.len()
    )];
    for (i, k) in kept.iter().enumerate() {
        let (fw, fh) = k.frame.dimensions();
        let to1000 = |v: u32, of: u32| ((v as f64 / of as f64) * 1000.0).round() as u32;
        match k.change {
            None => {
                text.push(format!("Frame {}:", i + 1));
                let lines = read_text(&k.frame, [0, 0, fw, fh], ocr_hint)?;
                text.extend(lines.iter().map(|l| format!("  {l}")));
            }
            Some(c) => {
                let b = [to1000(c[0], fw), to1000(c[1], fh), to1000(c[2], fw), to1000(c[3], fh)];
                text.push(format!("Frame {}, changed in [{},{},{},{}]:", i + 1, b[0], b[1], b[2], b[3]));
                // Only the part that changed is read, with a margin so a line crossing its edge
                // is read whole: OCR is most of an animation's time.
                let m = fw.max(fh) / 30;
                let area = [c[0].saturating_sub(m), c[1].saturating_sub(m), (c[2] + m).min(fw), (c[3] + m).min(fh)];
                let inside: Vec<String> = read_text(&k.frame, area, ocr_hint)?
                    .iter()
                    .filter(|l| l.b[0] < b[2] && l.b[2] > b[0] && l.b[1] < b[3] && l.b[3] > b[1])
                    .map(|l| format!("  {l}"))
                    .collect();
                if inside.is_empty() {
                    text.push("  (no text in the part that changed)".into());
                }
                text.extend(inside);
            }
        }
    }
    let (sw, sh) = sheet.dimensions();
    let jpeg = images::send_jpeg(&sheet)?;
    log::debug!("[tutorial] picture {n}: an animation, {} of {total} frames kept", kept.len());
    Ok(Some(Picture { n, width: sw, height: sh, jpeg, text }))
}

/// The OCR lines in `area` of `frame` (`[x0,y0,x1,y1]` in its pixels), read at up to twice
/// their size, with their boxes in the whole frame's 0-1000 space.
pub(super) fn read_text(frame: &RgbaImage, area: [u32; 4], ocr_hint: Option<&str>) -> Result<Vec<images::OcrLine>> {
    let (fw, fh) = frame.dimensions();
    let (aw, ah) = (area[2] - area[0], area[3] - area[1]);
    if aw < 8 || ah < 8 {
        return Ok(Vec::new());
    }
    let part = image::imageops::crop_imm(frame, area[0], area[1], aw, ah).to_image();
    let (bw, bh) = images::fit(aw, ah, images::OCR_SIDE, 2.0);
    let big = image::imageops::resize(&part, bw, bh, image::imageops::FilterType::CatmullRom);
    let back = |v: u32, from: u32, span: u32, of: u32| (((from as f64 + v as f64 / 1000.0 * span as f64) / of as f64) * 1000.0).round() as u32;
    Ok(images::ocr_lines(&big, ocr_hint)?
        .into_iter()
        .map(|mut l| {
            l.b = [back(l.b[0], area[0], aw, fw), back(l.b[1], area[1], ah, fh), back(l.b[2], area[0], aw, fw), back(l.b[3], area[1], ah, fh)];
            l
        })
        .collect())
}

fn thumb(frame: &RgbaImage) -> RgbaImage {
    let (w, h) = frame.dimensions();
    let th = ((h as f64 * THUMB_W as f64 / w as f64).round() as u32).max(1);
    image::imageops::thumbnail(frame, THUMB_W, th)
}

/// Changed thumbnail pixels between two thumbnails, and the box around them. A patch of change
/// no bigger than the mouse pointer (`POINTER` frame pixels each way, `per` frame pixels to a
/// thumbnail pixel) is left out: the pointer moving is not a step, and counted in, it would
/// stretch the box to wherever the pointer started.
fn diff(a: &RgbaImage, b: &RgbaImage, per: f32) -> (usize, Option<[u32; 4]>) {
    let (w, h) = a.dimensions();
    let mut changed: Vec<bool> = a
        .pixels()
        .zip(b.pixels())
        .map(|(p, q)| (0..3).any(|i| (p[i] as i16 - q[i] as i16).abs() > CHANGED))
        .collect();
    let small = (POINTER as f32 / per).ceil() as u32;
    let mut count = 0;
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    let mut stack = Vec::new();
    for start in 0..changed.len() {
        if !changed[start] {
            continue;
        }
        // One patch: the changed pixels within two of this one. At thumbnail scale the space
        // between two words is a pixel or two, and a line of text is one patch, not words the
        // size of a pointer.
        changed[start] = false;
        stack.push(start);
        let (mut bx0, mut by0, mut bx1, mut by1, mut n) = (u32::MAX, u32::MAX, 0, 0, 0);
        while let Some(i) = stack.pop() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            n += 1;
            (bx0, by0, bx1, by1) = (bx0.min(x), by0.min(y), bx1.max(x + 1), by1.max(y + 1));
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let k = ny as usize * w as usize + nx as usize;
                    if changed[k] {
                        changed[k] = false;
                        stack.push(k);
                    }
                }
            }
        }
        if bx1 - bx0 <= small && by1 - by0 <= small {
            continue;
        }
        count += n;
        (x0, y0, x1, y1) = (x0.min(bx0), y0.min(by0), x1.max(bx1), y1.max(by1));
    }
    (count, (count > 0).then_some([x0, y0, x1, y1]))
}

fn meaningful(changed: usize, thumb: &RgbaImage) -> bool {
    let (w, h) = thumb.dimensions();
    changed as f32 >= MIN_CHANGED_SHARE * (w * h) as f32
}

/// The frames to keep, and how many there were. The first frame always; then, after each change
/// from the last frame kept, the frame where the picture has held still for `settled_ms`
/// (counting the frames after it that differ from it by no more than the pointer) -- the last
/// of those frames, so a word being typed is kept once it is all there. The animation's last
/// frame is kept if it changed, held still or not. Each frame comes with how long it stands for
/// (a GIF writer merges identical frames into one shown longer) and when it is shown. `store`
/// holds a frame worth keeping; past twice `cap` the list is trimmed to `cap` on the way, so a
/// long video never holds more than that.
pub(super) fn key_frames<F>(
    frames: impl Iterator<Item = (RgbaImage, u32, u64)>,
    settled_ms: u32,
    cap: usize,
    mut store: impl FnMut(RgbaImage) -> F,
) -> (Vec<Kept<F>>, usize) {
    let mut kept: Vec<Kept<F>> = Vec::new();
    let mut kept_thumb: Option<RgbaImage> = None;
    // The frame changed from the last kept, and how long the picture has held. Held as pixels:
    // most are never kept, and `store` may be costly (a video's compresses).
    let mut pending: Option<(Kept<RgbaImage>, u32)> = None;
    let mut per = 1.0;
    let mut total = 0;
    for (frame, ms, now) in frames {
        total += 1;
        let t = thumb(&frame);
        let size = frame.dimensions();
        let Some(last) = kept_thumb.as_ref() else {
            per = size.0 as f32 / t.width() as f32;
            kept_thumb = Some(t.clone());
            kept.push(Kept { frame: store(frame), size, thumb: t, at_ms: now, change: None, score: usize::MAX });
            continue;
        };
        let held = match pending.take() {
            Some((p, held)) if !meaningful(diff(&p.thumb, &t, per).0, &t) => held,
            _ => 0,
        };
        let (changed, change) = diff(last, &t, per);
        if !meaningful(changed, &t) {
            continue;
        }
        let k = Kept { change: scale(change, &t, size), frame, size, thumb: t, at_ms: now, score: changed };
        if held + ms >= settled_ms {
            kept_thumb = Some(k.thumb.clone());
            kept.push(k.map(&mut store));
            if kept.len() > cap.saturating_mul(2) {
                kept = trim(kept, cap);
            }
        } else {
            pending = Some((k, held + ms));
        }
    }
    kept.extend(pending.map(|(k, _)| k.map(&mut store)));
    (kept, total)
}

impl Kept<RgbaImage> {
    fn map<F>(self, store: &mut impl FnMut(RgbaImage) -> F) -> Kept<F> {
        Kept { frame: store(self.frame), size: self.size, thumb: self.thumb, at_ms: self.at_ms, change: self.change, score: self.score }
    }
}

/// The change from each kept frame to the next, once `trim` has dropped some between them.
pub(super) fn rebox<F>(kept: &mut [Kept<F>]) {
    let Some(first) = kept.first() else { return };
    let mut last = first.thumb.clone();
    let per = first.size.0 as f32 / last.width() as f32;
    for k in kept.iter_mut().skip(1) {
        k.change = scale(diff(&last, &k.thumb, per).1, &k.thumb, k.size);
        last = k.thumb.clone();
    }
}

/// A thumbnail box in the frame's own pixels.
fn scale(b: Option<[u32; 4]>, thumb: &RgbaImage, (fw, fh): (u32, u32)) -> Option<[u32; 4]> {
    let (tw, th) = thumb.dimensions();
    b.map(|[x0, y0, x1, y1]| [x0 * fw / tw, y0 * fh / th, (x1 * fw).div_ceil(tw).min(fw), (y1 * fh).div_ceil(th).min(fh)])
}

/// At most `max`: the first, then the biggest changes, in their order.
pub(super) fn trim<F>(mut kept: Vec<Kept<F>>, max: usize) -> Vec<Kept<F>> {
    if kept.len() <= max {
        return kept;
    }
    let mut order: Vec<usize> = (1..kept.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(kept[i].score));
    let mut keep: Vec<usize> = order.into_iter().take(max - 1).collect();
    keep.push(0);
    keep.sort();
    let mut out = Vec::new();
    for (i, k) in kept.drain(..).enumerate() {
        if keep.contains(&i) {
            out.push(k);
        }
    }
    out
}

/// The kept frames on one sheet, two to a row (one row for two), each under a strip with its
/// number. The number stays off the frame: a demo's top-left corner is where its menus are.
fn sheet(kept: &[Kept]) -> RgbaImage {
    let (w, h) = kept[0].frame.dimensions();
    let cols: u32 = if kept.len() <= 1 { 1 } else { 2 };
    let rows = (kept.len() as u32).div_ceil(cols);
    let gap = (w / 60).clamp(6, 20);
    // About 24 pixels once the sheet is shrunk to `SEND_SIDE` for the model.
    let band = (w / 20).clamp(20, 96);
    let cell_h = band + h;
    let mut out = RgbaImage::from_pixel(cols * w + (cols + 1) * gap, rows * cell_h + (rows + 1) * gap, Rgba([96, 96, 96, 255]));
    let font = crate::session_export::caption_font();
    for (i, k) in kept.iter().enumerate() {
        let (c, r) = (i as u32 % cols, i as u32 / cols);
        let (x, y) = (gap + c * (w + gap), gap + r * (cell_h + gap));
        imageproc::drawing::draw_filled_rect_mut(
            &mut out,
            imageproc::rect::Rect::at(x as i32, y as i32).of_size(band * 2, band),
            Rgba([220, 60, 20, 255]),
        );
        image::imageops::overlay(&mut out, &k.frame, x as i64, (y + band) as i64);
        if let Some(font) = font {
            let label = (i + 1).to_string();
            let scale = ab_glyph::PxScale::from(band as f32 * 0.85);
            let (tw, th) = imageproc::drawing::text_size(scale, font, &label);
            imageproc::drawing::draw_text_mut(
                &mut out,
                Rgba([255, 255, 255, 255]),
                x as i32 + (band as i32 * 2 - tw as i32) / 2,
                y as i32 + (band as i32 - th as i32) / 2 - (band as i32 / 10),
                scale,
                font,
                &label,
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grey window; a menu at frame 8; the pointer moving all along.
    fn demo() -> Vec<RgbaImage> {
        (0..20)
            .map(|i| {
                let mut f = RgbaImage::from_pixel(400, 250, Rgba([235, 235, 235, 255]));
                let (px, py) = (200 + i * 10, 60 + i * 5);
                for y in py..py + 12 {
                    for x in px..px + 8 {
                        f.put_pixel(x, y, Rgba([0, 0, 0, 255]));
                    }
                }
                if i >= 8 {
                    // The menu opens over two frames, then stays.
                    let h = if i == 8 { 60 } else { 120 };
                    for y in 20..20 + h {
                        for x in 30..130 {
                            f.put_pixel(x, y, Rgba([255, 255, 255, 255]));
                        }
                    }
                }
                f
            })
            .collect()
    }

    #[test]
    fn keeps_the_first_frame_and_the_settled_menu_not_the_pointer() {
        let (kept, total) = key_frames(demo().into_iter().zip(0..).map(|(f, i)| (f, 100, i * 100)), SETTLED_MS, MAX_KEPT, |f| f);
        assert_eq!(total, 20);
        assert_eq!(kept.len(), 2, "{:?}", kept.iter().map(|k| k.change).collect::<Vec<_>>());
        let c = kept[1].change.expect("a change box");
        // The menu's box (30..130 x 20..140), give or take the thumbnail's rounding, and not
        // where the pointer was.
        assert!(c[0] <= 32 && c[2] >= 128 && c[1] <= 22 && c[3] >= 138, "{c:?}");
        assert!(c[0] >= 24 && c[2] <= 136 && c[1] >= 14 && c[3] <= 146, "{c:?}");
    }

    /// A GIF writer merges identical frames into one shown longer, so every frame differs from
    /// the next: a frame shown long enough has settled.
    #[test]
    fn a_frame_shown_long_has_settled() {
        let frames: Vec<(RgbaImage, u32, u64)> = (0..5)
            .map(|k| {
                let mut f = RgbaImage::from_pixel(400, 250, Rgba([235, 235, 235, 255]));
                for line in 0..k {
                    for y in 20 + line * 40..40 + line * 40 {
                        for x in 20..300 {
                            f.put_pixel(x, y, Rgba([30, 30, 30, 255]));
                        }
                    }
                }
                (f, 300, k as u64 * 300)
            })
            .collect();
        let (kept, total) = key_frames(frames.into_iter(), SETTLED_MS, MAX_KEPT, |f| f);
        assert_eq!((kept.len(), total), (5, 5));
    }

    #[test]
    fn trims_to_the_biggest_changes_in_order() {
        let kept: Vec<Kept> = (0..9)
            .map(|i| Kept { frame: RgbaImage::new(1, 1), size: (1, 1), thumb: RgbaImage::new(1, 1), at_ms: 0, change: None, score: if i == 0 { usize::MAX } else { i * 7 % 10 } })
            .collect();
        let scores: Vec<usize> = trim(kept, MAX_KEPT).iter().map(|k| k.score).collect();
        assert_eq!(scores.len(), MAX_KEPT);
        assert_eq!(scores[0], usize::MAX);
        assert!(!scores.contains(&0) && !scores.contains(&4), "{scores:?}");
    }

    /// The same demo as an APNG and an animated WebP (`testdata/`, written by Pillow): the
    /// first frame and the menu, not the pointer. A still PNG or WebP is not an animation.
    #[test]
    fn unpacks_apng_and_animated_webp() {
        for (name, bytes) in [("png", &include_bytes!("testdata/anim.png")[..]), ("webp", &include_bytes!("testdata/anim.webp")[..])] {
            let ((w, h), frames) = unpack(bytes).unwrap_or_else(|| panic!("{name}: not unpacked"));
            assert_eq!((w, h), (400, 250), "{name}");
            let mut at = 0u64;
            let frames: Vec<(RgbaImage, u32, u64)> = frames
                .map(|f| f.expect("frame"))
                .map(|f| {
                    let (num, den) = f.delay().numer_denom_ms();
                    let ms = num / den.max(1);
                    at += ms as u64;
                    (f.into_buffer(), ms, at - ms as u64)
                })
                .collect();
            assert_eq!(frames.len(), 6, "{name}");
            assert_eq!(frames[1].1, 300, "{name}: delay");
            // The menu's pixels are there from frame 3, composited over the window.
            // (Pillow's WebP writer moves a channel by one even when lossless.)
            let near = |p: [u8; 4], v: u8| p[..3].iter().all(|&c| c.abs_diff(v) <= 2);
            assert!(near(frames[3].0.get_pixel(35, 25).0, 255), "{name}: {:?}", frames[3].0.get_pixel(35, 25));
            assert!(near(frames[2].0.get_pixel(35, 25).0, 235), "{name}: {:?}", frames[2].0.get_pixel(35, 25));
            let (kept, total) = key_frames(frames.into_iter(), SETTLED_MS, MAX_KEPT, |f| f);
            assert_eq!((kept.len(), total), (2, 6), "{name}");
        }
        assert!(unpack(include_bytes!("testdata/still.png")).is_none());
        assert!(unpack(include_bytes!("testdata/still.webp")).is_none());
    }

    /// Live: unpack a GIF, APNG or animated WebP and print what the digest would get.
    /// `$env:NAVISUAL_GIF="a.gif;b.gif"; cargo test --release --lib gif_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn gif_live() {
        for path in std::env::var("NAVISUAL_GIF").expect("NAVISUAL_GIF").split(';') {
            let bytes = std::fs::read(path).expect("read");
            let t0 = std::time::Instant::now();
            match read(1, &bytes, None) {
                Ok(Some(p)) => {
                    println!("=== {path}: {}x{} sheet, jpeg {} KB, {} ms", p.width, p.height, p.jpeg.len() / 1024, t0.elapsed().as_millis());
                    for l in &p.text {
                        println!("  {l}");
                    }
                    if let Ok(dir) = std::env::var("NAVISUAL_GIF_DUMP") {
                        let name = std::path::Path::new(path).file_stem().unwrap().to_string_lossy().to_string();
                        std::fs::write(format!("{dir}/{name}-sheet.jpg"), &p.jpeg).ok();
                    }
                }
                Ok(None) => println!("=== {path}: read as a still"),
                Err(e) => println!("=== {path}: {e:#}"),
            }
        }
    }
}
