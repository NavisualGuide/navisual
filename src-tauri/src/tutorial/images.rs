//! A tutorial's pictures: downloaded, decoded and read on the user's machine (plan 3.2).
//!
//! Each picture gets two things the digest can use without the model having to see it: a small
//! JPEG (for the few pictures that are sent), and the text Windows OCR reads in it -- the
//! button, menu and dialog names a step is about, with where each line sits in the picture.
//!
//! Decoding goes through Windows' own `BitmapDecoder`, the same component OCR already uses, so
//! WebP and GIF pages (80 and 5 references across the test-set pages) need no new image crate
//! (design decision 6). A GIF gives its first frame; animations are phase 2 (plan 4.5).

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

use super::TutorialDoc;

/// More pictures than this are left unread: past it a page is a gallery, not a guide, and the
/// digest reads the outline first anyway.
pub(crate) const MAX_PICTURES: usize = 40;
pub(crate) const MAX_PICTURE_BYTES: usize = 6_000_000;
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);
/// At once: enough to read a 20-picture guide in a few seconds without hammering one site.
const PARALLEL: usize = 4;
/// The copy a model may see: the long side, in pixels.
const SEND_SIDE: u32 = 1024;
/// OCR reads text about 30 px tall best, and tutorial screenshots are often already shrunk
/// (Baidu Jingyan serves them 500 px wide), so small pictures are read at twice their size --
/// at 1x the inspect tool lost "File" from a menu bar -- up to this long side.
pub(crate) const OCR_SIDE: u32 = 3000;
/// Smaller than this is an icon or a decoration, whatever its markup said.
pub(crate) const MIN_W: u32 = 100;
pub(crate) const MIN_H: u32 = 60;
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Navisual";

pub struct Picture {
    /// The image's number in the document (`ImageRef::n`).
    pub n: usize,
    pub width: u32,
    pub height: u32,
    /// At most `SEND_SIDE` on the long side.
    pub jpeg: Vec<u8>,
    /// OCR lines in reading order, each `[x0,y0,x1,y1] text` with the box in the picture's
    /// 0-1000 space -- the same form the inspect tool gives a model.
    pub text: Vec<String>,
}

#[derive(Default)]
pub struct Pictures {
    pub read: Vec<Picture>,
    /// Pictures not read, and why (a log line, never shown verbatim).
    pub skipped: Vec<(usize, String)>,
}

/// Download, decode and read every picture of `doc`, in parallel. Never fails as a whole: a
/// picture that will not download or decode is skipped (plan 5).
///
/// `taken` holds pictures already in hand by address: the ones a page read in the hidden browser
/// view gave back (`hidden::read`), because a site that refuses the download of its page refuses
/// the download of its pictures too (Windows Report, 2026-12-07: HTTP 403 on all five).
pub async fn read_pictures(doc: &TutorialDoc, taken: &std::collections::HashMap<String, Vec<u8>>) -> Pictures {
    let client = match reqwest::Client::builder().timeout(PICTURE_TIMEOUT).user_agent(USER_AGENT).build() {
        Ok(c) => c,
        Err(e) => {
            let why = format!("no client: {}", e.without_url());
            return Pictures { read: Vec::new(), skipped: doc.images().map(|i| (i.n, why.clone())).collect() };
        }
    };
    // Read Chinese text with a Chinese recognizer when the page is Chinese.
    let hint: Option<String> = doc.source.title.clone().filter(|t| crate::locator::contains_cjk(t)).or_else(|| {
        doc.source.lang.as_deref().filter(|l| l.starts_with("zh") || l.starts_with("ja")).map(|_| "中文".to_string())
    });
    let referer = doc.source.url.clone();
    let jobs: Vec<(usize, String)> = doc.images().map(|i| (i.n, i.url.clone())).collect();
    let mut skipped: Vec<(usize, String)> =
        jobs.iter().skip(MAX_PICTURES).map(|(n, _)| (*n, "past the picture cap".to_string())).collect();
    let results: Vec<(usize, Result<Picture>)> = futures_util::stream::iter(jobs.into_iter().take(MAX_PICTURES))
        .map(|(n, url)| {
            let client = client.clone();
            let referer = referer.clone();
            let hint = hint.clone();
            let have = taken.get(&url).cloned();
            async move {
                let r = async {
                    let bytes = match have {
                        Some(b) => b,
                        // A picture known only by its description (a page read from the
                        // user's browser) has nothing to download.
                        None if !url.starts_with("http://") && !url.starts_with("https://") => {
                            return Err(anyhow!("no picture, only its description"));
                        }
                        None => download(&client, &url, &referer).await?,
                    };
                    tokio::task::spawn_blocking(move || prepare(n, &bytes, hint.as_deref()))
                        .await
                        .map_err(|e| anyhow!("decode task: {e}"))?
                }
                .await;
                (n, r)
            }
        })
        .buffer_unordered(PARALLEL)
        .collect()
        .await;
    let mut read = Vec::new();
    for (n, r) in results {
        match r {
            Ok(p) => read.push(p),
            Err(e) => skipped.push((n, format!("{e:#}"))),
        }
    }
    read.sort_by_key(|p| p.n);
    skipped.sort_by_key(|(n, _)| *n);
    Pictures { read, skipped }
}

/// The page's own address goes as Referer, as a browser sends it: some image hosts refuse a
/// picture asked for without it.
async fn download(client: &reqwest::Client, url: &str, referer: &str) -> Result<Vec<u8>> {
    let mut resp = client
        .get(url)
        .header("Referer", referer)
        .header("Accept", "image/avif,image/webp,image/png,image/jpeg,image/*;q=0.8")
        .send()
        .await
        .map_err(|e| anyhow!("download: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(anyhow!("download: HTTP {}", resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_PICTURE_BYTES) {
        return Err(anyhow!("larger than {MAX_PICTURE_BYTES} bytes"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| anyhow!("download: {}", e.without_url()))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_PICTURE_BYTES {
            return Err(anyhow!("larger than {MAX_PICTURE_BYTES} bytes"));
        }
    }
    Ok(bytes)
}

/// Decode, size-check, shrink a copy for sending, and read the text. Blocking (WinRT).
pub(crate) fn prepare(n: usize, bytes: &[u8], ocr_hint: Option<&str>) -> Result<Picture> {
    // An animation: the frames where something happens, as one numbered picture (plan 4.5).
    // `None` for a GIF of one frame, or one too large to unpack, which is read as a still.
    if let Some(p) = super::animation::read(n, bytes, ocr_hint)? {
        return Ok(p);
    }
    let decoder = decoder_for(bytes)?;
    let (w, h) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    if w < MIN_W || h < MIN_H {
        return Err(anyhow!("{w}x{h}: too small to be a step picture"));
    }
    let send = pixels(&decoder, fit(w, h, SEND_SIDE, 1.0))?;
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgba8(send)
        .to_rgb8()
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80))
        .context("encode jpeg")?;

    let big = pixels(&decoder, fit(w, h, OCR_SIDE, 2.0))?;
    let lines = ocr_lines(&big, ocr_hint)?;
    // The red boxes and arrows the tutorial drew, and what they mark, go first: the digest reads
    // only the first lines of a busy picture.
    let marks = super::marks::find(&big);
    if !marks.is_empty() {
        let arrows = marks.iter().filter(|m| m.shape == super::marks::Shape::Arrow).count();
        log::info!("[tutorial] picture {n}: {} red box(es), {arrows} red arrow(s)", marks.len() - arrows);
    }
    let mut text = super::marks::describe(&marks, &lines);
    text.extend(lines.iter().map(|l| l.to_string()));
    Ok(Picture { n, width: w, height: h, jpeg, text })
}

/// One OCR line of a picture, its box in the picture's 0-1000 space.
pub(crate) struct OcrLine {
    pub b: [u32; 4],
    pub text: String,
}

impl std::fmt::Display for OcrLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{},{},{},{}] {}", self.b[0], self.b[1], self.b[2], self.b[3], self.text)
    }
}

/// The text Windows OCR reads in `img` (already at the size to read it at), in reading order.
pub(crate) fn ocr_lines(img: &image::RgbaImage, ocr_hint: Option<&str>) -> Result<Vec<OcrLine>> {
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).context("encode png")?;
    let (results, _) = crate::locator::ocr::run_ocr_for(png.get_ref(), ocr_hint)?;
    let (ow, oh) = img.dimensions();
    let k = |v: i32, n: u32| ((v.max(0) as f64 / n as f64 * 1000.0).round() as u32).min(1000);
    Ok(results
        .into_iter()
        .filter(|r| r.confidence >= 1.0)
        .map(|r| {
            let (x, y, bw, bh) = r.bbox;
            OcrLine { b: [k(x, ow), k(y, oh), k(x + bw as i32, ow), k(y + bh as i32, oh)], text: r.text }
        })
        .collect())
}

/// A JPEG of `img` at most `SEND_SIDE` on the long side: the copy a model may see.
pub(crate) fn send_jpeg(img: &image::RgbaImage) -> Result<Vec<u8>> {
    let (w, h) = img.dimensions();
    let (sw, sh) = fit(w, h, SEND_SIDE, 1.0);
    let small = image::imageops::resize(img, sw, sh, image::imageops::FilterType::Triangle);
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgba8(small)
        .to_rgb8()
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80))
        .context("encode jpeg")?;
    Ok(jpeg)
}

/// The size to decode at: `scale` times the original, kept within `side` on the long edge.
pub(crate) fn fit(w: u32, h: u32, side: u32, scale: f64) -> (u32, u32) {
    let long = w.max(h) as f64;
    let s = scale.min(side as f64 / long);
    (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1))
}

pub(crate) fn decoder_for(bytes: &[u8]) -> Result<BitmapDecoder> {
    let stream = InMemoryRandomAccessStream::new().map_err(|e| anyhow!("stream: {e}"))?;
    let out = stream.GetOutputStreamAt(0).map_err(|e| anyhow!("output stream: {e}"))?;
    let writer = DataWriter::CreateDataWriter(&out).map_err(|e| anyhow!("writer: {e}"))?;
    writer.WriteBytes(bytes).map_err(|e| anyhow!("write: {e}"))?;
    writer.StoreAsync().map_err(|e| anyhow!("store: {e}"))?.join().map_err(|e| anyhow!("store: {e}"))?;
    writer.FlushAsync().map_err(|e| anyhow!("flush: {e}"))?.join().map_err(|e| anyhow!("flush: {e}"))?;
    writer.DetachStream().map_err(|e| anyhow!("detach: {e}"))?;
    stream.Seek(0).context("seek")?;
    BitmapDecoder::CreateAsync(&stream)
        .map_err(|e| anyhow!("not a picture Windows can decode: {e}"))?
        .join()
        .map_err(|e| anyhow!("not a picture Windows can decode: {e}"))
}

pub(crate) fn pixels(decoder: &BitmapDecoder, (w, h): (u32, u32)) -> Result<image::RgbaImage> {
    let t = BitmapTransform::new().map_err(|e| anyhow!("transform: {e}"))?;
    t.SetScaledWidth(w)?;
    t.SetScaledHeight(h)?;
    t.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    let data = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &t,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .map_err(|e| anyhow!("pixels: {e}"))?
        .join()
        .map_err(|e| anyhow!("pixels: {e}"))?
        .DetachPixelData()
        .map_err(|e| anyhow!("pixel data: {e}"))?;
    let mut rgba = image::RgbaImage::from_raw(w, h, data.to_vec()).ok_or_else(|| anyhow!("pixel buffer size"))?;
    // A transparent PNG flattens onto white, as a page shows it, not onto black.
    for p in rgba.pixels_mut() {
        let a = p[3] as u16;
        if a < 255 {
            for c in 0..3 {
                p[c] = ((p[c] as u16 * a + 255 * (255 - a)) / 255) as u8;
            }
            p[3] = 255;
        }
    }
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_upscales_small_and_caps_large() {
        assert_eq!(fit(500, 400, 3000, 2.0), (1000, 800));
        assert_eq!(fit(2560, 1440, 3000, 2.0), (3000, 1688));
        assert_eq!(fit(2560, 1440, 1024, 1.0), (1024, 576));
        assert_eq!(fit(800, 600, 1024, 1.0), (800, 600));
    }

    /// Draw a few words into a picture, encode it in each format Windows must decode, and read
    /// it back. Uses Windows OCR and a system font, so it runs on a Windows desktop only.
    /// `cargo test --lib tutorial::images::tests::reads_text_from_a_screenshot -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn reads_text_from_a_screenshot() {
        use ab_glyph::{FontRef, PxScale};
        let font_bytes = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf").expect("Segoe UI");
        let font = FontRef::try_from_slice(&font_bytes).unwrap();
        let mut img = image::RgbaImage::from_pixel(640, 200, image::Rgba([255, 255, 255, 255]));
        imageproc::drawing::draw_text_mut(&mut img, image::Rgba([0, 0, 0, 255]), 40, 40, PxScale::from(28.0), &font, "Freeze Panes");
        imageproc::drawing::draw_text_mut(&mut img, image::Rgba([0, 0, 0, 255]), 40, 120, PxScale::from(28.0), &font, "Unfreeze Panes");
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let p = prepare(1, png.get_ref(), None).expect("prepare");
        println!("{}x{} jpeg {} bytes\n{}", p.width, p.height, p.jpeg.len(), p.text.join("\n"));
        assert_eq!((p.width, p.height), (640, 200));
        assert!(p.text.iter().any(|l| l.ends_with("Freeze Panes")), "{:?}", p.text);
        assert!(p.text.iter().any(|l| l.ends_with("Unfreeze Panes")), "{:?}", p.text);
        let tiny = image::RgbaImage::from_pixel(32, 32, image::Rgba([0, 0, 0, 255]));
        let mut b = std::io::Cursor::new(Vec::new());
        tiny.write_to(&mut b, image::ImageFormat::Png).unwrap();
        assert!(prepare(2, b.get_ref(), None).is_err(), "an icon is not a step picture");
    }

    /// Live: read a page and all its pictures, print the OCR per picture.
    /// `cargo test --lib tutorial::images::tests::reads_a_live_pages_pictures -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn reads_a_live_pages_pictures() {
        let url = std::env::var("NAVISUAL_TUTORIAL_URL")
            .unwrap_or_else(|_| "https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/".into());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let doc = rt.block_on(super::super::web::read(&url)).expect("read");
        let t0 = std::time::Instant::now();
        let pics = rt.block_on(read_pictures(&doc, &Default::default()));
        println!("{} read, {} skipped in {} ms", pics.read.len(), pics.skipped.len(), t0.elapsed().as_millis());
        for p in &pics.read {
            println!("--- Image {} ({}x{}, jpeg {} KB): {} lines", p.n, p.width, p.height, p.jpeg.len() / 1024, p.text.len());
            for l in p.text.iter().take(12) {
                println!("    {l}");
            }
        }
        for (n, why) in &pics.skipped {
            println!("--- Image {n} skipped: {why}");
        }
    }
}
