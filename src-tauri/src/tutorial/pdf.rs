//! A PDF attached as a tutorial (plan 4.3).
//!
//! Each page is drawn by Windows' own PDF renderer (`Windows.Data.Pdf`, on every Windows 10/11
//! machine) and read with the Windows OCR the locator already uses: no PDF library, nothing to
//! download (design decision 6). Reading the drawn page rather than the file's text layer also
//! means a scanned guide reads the same as an exported one, and text a reader cannot see (white,
//! clipped, behind a picture) is never read in the first place.
//!
//! The screenshots on a page are cut out as pictures of their own, so the digest gets them as it
//! gets a Word file's: what remains on the page once the text lines are blanked, in bands tall
//! and dense enough to be a picture rather than a rule, a bullet or a table's borders. Text
//! inside a picture is the picture's (read again when the picture is), not the page's.
//!
//! Page furniture is dropped: a line that is only a page number, and a header or footer line
//! repeated on most pages.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};

use crate::locator::ocr::{self, OcrResult};

use super::file::{numbered_line, FileDoc, FileError};
use super::{images, Block, ImageRef, Source, TutorialDoc};

/// Pages past this are not read: a guide this long is a manual, and the digest reads an outline.
pub(super) const MAX_PAGES: u32 = 30;
/// The rendered page's width in pixels: body text near the ~30 px OCR reads best.
const PAGE_WIDTH: f32 = 2000.0;
/// ... and its long side at most (a tall page, or a wide slide's height after scaling).
const PAGE_LONG: f32 = 3000.0;
/// A picture band: at least this tall and wide, in rendered pixels...
const MIN_PICTURE_H: u32 = 60;
const MIN_PICTURE_W: u32 = 100;
/// ... and this much of its rectangle inked once the text is blanked. Table borders and rules
/// stay well under it; a screenshot (a grey or coloured window) is far over.
const MIN_PICTURE_INK: f32 = 0.10;
/// A pixel this close to a paper colour on every channel is paper. Tight, because a Windows 11
/// window's grey (243 on white 255) must still count as a picture.
const PAPER_TOLERANCE: i32 = 6;
/// `ERROR_WRONG_PASSWORD`, which the loader returns for a PDF opened with a password.
const WRONG_PASSWORD: i32 = 0x8007_052B_u32 as i32;

/// One OCR line on a page, in rendered pixels.
#[derive(Debug, Clone)]
struct Line {
    text: String,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    /// Drawn in a colour rather than black or grey: Word's heading styles are blue.
    colored: bool,
}

impl Line {
    fn height(&self) -> f32 {
        self.y1 - self.y0
    }
}

enum Item {
    Line(Line),
    /// A picture's top edge and its PNG.
    Picture(f32, Vec<u8>),
}

struct Page {
    height: f32,
    items: Vec<Item>,
}

/// Read every page (up to `MAX_PAGES`).
pub(super) fn read(bytes: &[u8]) -> Result<FileDoc, FileError> {
    let started = std::time::Instant::now();
    let pdf = load(bytes)?;
    let count = pdf.PageCount().map_err(|e| FileError::Unreadable(format!("pdf: {e}")))?;
    let mut ocr = Recognizer::new().map_err(|e| FileError::Unreadable(format!("ocr: {e:#}")))?;
    let mut pages = Vec::new();
    for i in 0..count.min(MAX_PAGES) {
        match read_page(&pdf, i, &mut ocr) {
            Ok(p) => pages.push(p),
            // One page that will not draw is skipped, as a picture that will not decode is.
            Err(e) => log::info!("[tutorial] pdf page {}: {e:#}", i + 1),
        }
    }
    if pages.is_empty() && count > 0 {
        return Err(FileError::Unreadable("pdf: no page would draw".into()));
    }
    let dropped = drop_furniture(&mut pages);
    let cjk = ocr.chosen.as_deref().is_some_and(ocr::is_cjk_recognizer);
    let (doc, taken) = blocks_of(pages, cjk);
    log::info!(
        "[tutorial] pdf: {} of {count} pages read with {} in {} ms, {} pictures cut out, {} furniture lines dropped",
        count.min(MAX_PAGES),
        ocr.chosen.as_deref().unwrap_or("?"),
        started.elapsed().as_millis(),
        taken.len(),
        dropped
    );
    Ok(FileDoc { doc, taken, dropped: Vec::new() })
}

/// The recognizer a document is read with: the profile default, unless another kind is
/// installed, in which case the first page with some text is read with the CJK one and the
/// document goes to whichever suits that page's script.
struct Recognizer {
    default: String,
    other: Option<String>,
    chosen: Option<String>,
}

impl Recognizer {
    fn new() -> Result<Self> {
        let (default, other) = ocr::document_recognizers()?;
        Ok(Recognizer { default, other, chosen: None })
    }

    fn read(&mut self, png: &[u8], page: u32) -> Result<Vec<OcrResult>> {
        if let Some(tag) = &self.chosen {
            return ocr::run_ocr_in(png, tag);
        }
        let Some(other) = self.other.clone() else {
            self.chosen = Some(self.default.clone());
            return ocr::run_ocr_in(png, &self.default);
        };
        let (cjk, latin) =
            if ocr::is_cjk_recognizer(&self.default) { (self.default.clone(), other) } else { (other, self.default.clone()) };
        let by_cjk = ocr::run_ocr_in(png, &cjk)?;
        let chars: Vec<char> =
            by_cjk.iter().filter(|r| r.confidence >= 1.0).flat_map(|r| r.text.chars()).filter(|c| !c.is_whitespace()).collect();
        if chars.len() < 20 {
            // Too little to tell; the next page decides.
            return Ok(by_cjk);
        }
        let han = chars.iter().filter(|&&c| is_cjk(c)).count();
        let chinese = han * 4 >= chars.len();
        log::info!(
            "[tutorial] pdf: read with {} ({han} of {} characters on page {} are Chinese, Japanese or Korean)",
            if chinese { &cjk } else { &latin },
            chars.len(),
            page + 1
        );
        if chinese {
            self.chosen = Some(cjk);
            Ok(by_cjk)
        } else {
            let r = ocr::run_ocr_in(png, &latin);
            self.chosen = Some(latin);
            r
        }
    }
}

fn load(bytes: &[u8]) -> Result<PdfDocument, FileError> {
    let stream = stream_of(bytes).map_err(|e| FileError::Unreadable(format!("pdf: {e:#}")))?;
    let op = PdfDocument::LoadFromStreamAsync(&stream).map_err(|e| FileError::Unreadable(format!("pdf: {e}")))?;
    op.join().map_err(|e| {
        if e.code().0 == WRONG_PASSWORD {
            FileError::Locked
        } else {
            FileError::Unreadable(format!("pdf: {e}"))
        }
    })
}

fn stream_of(bytes: &[u8]) -> Result<InMemoryRandomAccessStream> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = windows::Storage::Streams::DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.FlushAsync()?.join()?;
    writer.DetachStream()?;
    stream.Seek(0)?;
    Ok(stream)
}

/// Draw page `i` as PNG, read its lines, cut out its pictures.
fn read_page(pdf: &PdfDocument, i: u32, ocr: &mut Recognizer) -> Result<Page> {
    let page = pdf.GetPage(i)?;
    let size = page.Size()?;
    let (w, h) = (size.Width.max(1.0), size.Height.max(1.0));
    let width = PAGE_WIDTH.min(PAGE_LONG * w / h.max(w)).round() as u32;
    let options = PdfPageRenderOptions::new()?;
    options.SetDestinationWidth(width)?;
    let out = InMemoryRandomAccessStream::new()?;
    page.RenderWithOptionsToStreamAsync(&out, &options)?.join()?;
    let len = out.Size()? as u32;
    let reader = DataReader::CreateDataReader(&out.GetInputStreamAt(0)?)?;
    reader.LoadAsync(len)?.join()?;
    let mut png = vec![0u8; len as usize];
    reader.ReadBytes(&mut png)?;

    #[cfg(test)]
    if let Ok(dir) = std::env::var("NAVISUAL_PDF_DUMP") {
        std::fs::write(format!("{dir}/render-{}-{}.png", pdf.PageCount().unwrap_or(0), i + 1), &png).ok();
    }
    let decoder = images::decoder_for(&png)?;
    let size = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    let rgba = images::pixels(&decoder, size)?;
    let results = ocr.read(&png, i)?;
    let lines: Vec<Line> = results
        .into_iter()
        .filter(|r| r.confidence >= 1.0)
        .map(|r| {
            let (x, y, bw, bh) = r.bbox;
            let (x, y) = (x.max(0) as f32, y.max(0) as f32);
            Line { text: r.text, x0: x, x1: x + bw as f32, y0: y, y1: y + bh as f32, colored: false }
        })
        .collect();
    let paper = Paper::of(&rgba);
    let lines: Vec<Line> = lines.into_iter().map(|l| Line { colored: colored(&rgba, &l, &paper), ..l }).collect();
    let lines = same_row(lines);
    let pictures = find_pictures(&rgba, &lines, &paper);
    let mut items = Vec::new();
    for l in lines {
        let (cx, cy) = (l.x0 + 1.0, (l.y0 + l.y1) / 2.0);
        let inside = pictures.iter().any(|&(x0, y0, x1, y1)| {
            cy >= y0 as f32 && cy <= y1 as f32 && cx >= x0 as f32 && cx <= x1 as f32
        });
        if !inside {
            items.push(Item::Line(l));
        }
    }
    for (x0, y0, x1, y1) in pictures {
        let crop = image::imageops::crop_imm(&rgba, x0, y0, x1 - x0, y1 - y0).to_image();
        let mut bytes = std::io::Cursor::new(Vec::new());
        crop.write_to(&mut bytes, image::ImageFormat::Png).map_err(|e| anyhow!("encode picture: {e}"))?;
        items.push(Item::Picture(y0 as f32, bytes.into_inner()));
    }
    items.sort_by(|a, b| top(a).total_cmp(&top(b)));
    Ok(Page { height: size.1 as f32, items })
}

/// OCR reads a list's number apart from its text when a tab separates them, and may give it
/// after the text. A short piece (a number or a bullet) on the same row just left of a line, or
/// a piece close beside it, is joined to it, left to right. Columns further apart stay apart.
fn same_row(mut lines: Vec<Line>) -> Vec<Line> {
    lines.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    let mut out: Vec<Line> = Vec::new();
    for l in lines {
        let found = out.iter_mut().find(|o| {
            let overlap = o.y1.min(l.y1) - o.y0.max(l.y0);
            let h = o.height().min(l.height());
            let gap = l.x0 - o.x1;
            overlap >= 0.5 * h && gap >= -h && (gap <= 1.5 * h || (o.text.chars().count() <= 4 && gap <= 8.0 * h))
        });
        match found {
            Some(o) => {
                join(&mut o.text, &l.text);
                o.x1 = o.x1.max(l.x1);
                o.y0 = o.y0.min(l.y0);
                o.y1 = o.y1.max(l.y1);
            }
            None => out.push(l),
        }
    }
    out.sort_by(|a, b| a.y0.total_cmp(&b.y0));
    out
}

/// The page's background colours: the commonest colour on the page and the commonest in its
/// outer frame. White for a printed document; for a web page printed with its dark theme, the
/// theme's colour inside white margins.
struct Paper(Vec<[u8; 3]>);

impl Paper {
    fn of(img: &image::RgbaImage) -> Paper {
        let (w, h) = img.dimensions();
        let (mx, my) = (w * 3 / 100, h * 2 / 100);
        let bin_of = |p: &image::Rgba<u8>| ((p[0] as usize >> 3) << 10) | ((p[1] as usize >> 3) << 5) | (p[2] as usize >> 3);
        let in_frame = |x: u32, y: u32| x < mx || x >= w - mx || y < my || y >= h - my;
        let mut all = vec![0u32; 1 << 15];
        let mut frame = vec![0u32; 1 << 15];
        for (x, y, p) in img.enumerate_pixels() {
            all[bin_of(p)] += 1;
            if in_frame(x, y) {
                frame[bin_of(p)] += 1;
            }
        }
        // The commonest bin, then the mean colour of the pixels in it (white stays 255).
        let colour = |bins: &[u32], frame_only: bool| {
            let b = (0..bins.len()).max_by_key(|&i| bins[i]).unwrap_or(0);
            let (mut sum, mut n) = ([0u64; 3], 0u64);
            for (x, y, p) in img.enumerate_pixels() {
                if bin_of(p) == b && (!frame_only || in_frame(x, y)) {
                    (0..3).for_each(|i| sum[i] += p[i] as u64);
                    n += 1;
                }
            }
            let n = n.max(1);
            [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]
        };
        let mut colours = vec![colour(&all, false), colour(&frame, true)];
        colours.dedup();
        Paper(colours)
    }

    /// How far `p` is from the nearest paper colour, on its furthest channel.
    fn distance(&self, p: &image::Rgba<u8>) -> i32 {
        self.0
            .iter()
            .map(|c| (0..3).map(|i| (p[i] as i32 - c[i] as i32).abs()).max().unwrap_or(0))
            .min()
            .unwrap_or(255)
    }
}

/// Whether a line's ink is a colour: the mean spread between the channels of its pixels that
/// stand well off the paper.
fn colored(img: &image::RgbaImage, l: &Line, paper: &Paper) -> bool {
    let (w, h) = img.dimensions();
    let (x0, x1) = (l.x0 as u32, (l.x1 as u32).min(w));
    let (y0, y1) = (l.y0 as u32, (l.y1 as u32).min(h));
    let (mut n, mut spread) = (0u32, 0u32);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = img.get_pixel(x, y);
            let (lo, hi) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
            if paper.distance(p) > 90 {
                n += 1;
                spread += (hi - lo) as u32;
            }
        }
    }
    n >= 20 && spread / n >= 50
}

fn top(i: &Item) -> f32 {
    match i {
        Item::Line(l) => l.y0,
        Item::Picture(y, _) => *y,
    }
}

/// Rectangles `(x0, y0, x1, y1)` on the page that are pictures: what is inked once every text
/// line is blanked, in bands of rows at least `MIN_PICTURE_H` tall, cut to their inked columns,
/// kept when at least `MIN_PICTURE_INK` of the rectangle is ink.
fn find_pictures(img: &image::RgbaImage, lines: &[Line], paper: &Paper) -> Vec<(u32, u32, u32, u32)> {
    let (w, h) = img.dimensions();
    let mut ink: Vec<bool> = img.pixels().map(|p| paper.distance(p) > PAPER_TOLERANCE).collect();
    for l in lines {
        // Padded: descenders, underlines and anti-aliasing reach past OCR's box.
        let pad = (l.height() * 0.3).max(2.0);
        let (x0, x1) = ((l.x0 - pad).max(0.0) as u32, ((l.x1 + pad) as u32).min(w));
        let (y0, y1) = ((l.y0 - pad).max(0.0) as u32, ((l.y1 + pad) as u32).min(h));
        for y in y0..y1 {
            let row = (y * w) as usize;
            ink[row + x0 as usize..row + x1 as usize].fill(false);
        }
    }
    let row_ink: Vec<u32> = (0..h).map(|y| ink[(y * w) as usize..((y + 1) * w) as usize].iter().filter(|&&b| b).count() as u32).collect();
    let mut bands: Vec<(u32, u32)> = Vec::new();
    for (y, &n) in row_ink.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let y = y as u32;
        match bands.last_mut() {
            // A short gap inside a picture (a blank strip of a dialog) does not split it.
            Some((_, end)) if y <= *end + 8 => *end = y + 1,
            _ => bands.push((y, y + 1)),
        }
    }
    let mut out = Vec::new();
    for (y0, y1) in bands.into_iter().filter(|(a, b)| b - a >= MIN_PICTURE_H) {
        let mut cols = vec![0u32; w as usize];
        for y in y0..y1 {
            let row = (y * w) as usize;
            for (x, c) in cols.iter_mut().enumerate() {
                *c += ink[row + x] as u32;
            }
        }
        let (Some(x0), Some(x1)) = (cols.iter().position(|&c| c > 0), cols.iter().rposition(|&c| c > 0)) else {
            continue;
        };
        let x1 = x1 as u32 + 1;
        let x0 = x0 as u32;
        let area = ((x1 - x0) * (y1 - y0)) as f32;
        let inked: u32 = cols.iter().sum();
        let share = inked as f32 / area;
        log::debug!("[tutorial] pdf band {x0},{y0}-{x1},{y1}: {:.0}% ink", share * 100.0);
        if x1 - x0 >= MIN_PICTURE_W && share >= MIN_PICTURE_INK {
            out.push((x0, y0, x1, y1));
        }
    }
    out
}

/// A line that is only a page number: "3", "- 3 -", "Page 3", "Page 3 of 9", "3 / 9", "第3页".
fn is_page_number(text: &str) -> bool {
    let t: String = text.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    let t = t.strip_prefix("page").unwrap_or(&t);
    let t = t.replace("of", "/").replace(['共'], "/").replace(['第', '页', '頁'], "");
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().all(|c| c.is_ascii_digit() || matches!(c, '/' | '-' | '–' | '—' | '|'))
}

/// Drop page numbers in a page's top or bottom tenth, and a line in either that recurs (digits
/// aside) on at least half the pages of a document of three or more. Returns how many went.
fn drop_furniture(pages: &mut [Page]) -> usize {
    let edge = |l: &Line, h: f32| l.y1 < h * 0.1 || l.y0 > h * 0.9;
    let key = |t: &str| t.chars().filter(|c| !c.is_ascii_digit() && !c.is_whitespace()).collect::<String>();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for p in pages.iter() {
        let mut on_page: Vec<String> = p
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Line(l) if edge(l, p.height) => Some(key(&l.text)),
                _ => None,
            })
            .filter(|k| !k.is_empty())
            .collect();
        on_page.sort();
        on_page.dedup();
        for k in on_page {
            *seen.entry(k).or_default() += 1;
        }
    }
    let count = pages.len();
    let repeats = |k: &str| count >= 3 && seen.get(k).is_some_and(|&n| n * 2 >= count);
    let mut dropped = 0;
    for p in pages.iter_mut() {
        let h = p.height;
        let before = p.items.len();
        p.items.retain(|i| match i {
            Item::Line(l) if edge(l, h) => !(is_page_number(&l.text) || repeats(&key(&l.text))),
            _ => true,
        });
        dropped += before - p.items.len();
    }
    dropped
}

fn is_cjk(c: char) -> bool {
    crate::locator::contains_cjk(c.encode_utf8(&mut [0; 4]))
}

/// Join a line to the text it continues: no space between two Chinese characters, a hyphen
/// that only broke a word removed.
fn join(text: &mut String, next: &str) {
    let last = text.chars().last();
    let first = next.chars().next();
    match (last, first) {
        (Some(a), Some(b)) if is_cjk(a) && is_cjk(b) => {}
        (Some('-'), Some(b)) if b.is_lowercase() && text.chars().rev().nth(1).is_some_and(char::is_alphabetic) => {
            text.pop();
        }
        _ => text.push(' '),
    }
    text.push_str(next);
}

/// "1 ． Open" as OCR spaces a number out, written "1. Open" so `numbered_line` knows it. A
/// number followed by a digit ("2.5 GHz") is left alone.
fn step_number(text: &str) -> String {
    let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    if digits == 0 || digits > 3 {
        return text.to_string();
    }
    let rest = text[digits..].trim_start();
    let Some(after) = rest.strip_prefix(['．', '.', '、', ')', '）']) else {
        return text.to_string();
    };
    let after = after.trim_start();
    if after.is_empty() || after.starts_with(|c: char| c.is_ascii_digit()) {
        return text.to_string();
    }
    format!("{}. {after}", &text[..digits])
}

/// The text after a bullet: a bullet glyph, or a dash or star followed by a space.
fn bulleted(text: &str) -> Option<&str> {
    let glyph = text.strip_prefix(['•', '●', '▪', '◦', '■', '□', '➢', '►', '▶']);
    // OCR reads a round bullet as an apostrophe or a full stop now and then.
    let ascii = text.strip_prefix(['-', '*', '·', '\'', '’', '.']).filter(|r| r.starts_with(' '));
    glyph.or(ascii).map(str::trim).filter(|r| !r.is_empty())
}

/// Windows' Chinese recognizer reads a full stop at the end of a line as a zero.
fn tidy_cjk(text: &str) -> String {
    let t = text.trim();
    if let Some(head) = t.strip_suffix(['0', 'o', 'O']) {
        let head = head.trim_end();
        if head.is_empty() || head.chars().last().is_some_and(|c| is_cjk(c) || matches!(c, '"' | '\'' | '”' | '’' | '）' | ')')) {
            return format!("{head}。");
        }
    }
    t.to_string()
}

/// A line that is only a heading: short, standing alone, and taller than the body or coloured,
/// with no full stop or colon at its end.
fn heading_like(text: &str, h: f32, body: f32, colored: bool) -> Option<u8> {
    if text.chars().count() > 100 {
        return None;
    }
    if h >= 1.35 * body {
        return Some(if h >= 1.8 * body { 1 } else { 2 });
    }
    let ends = text.ends_with(['.', '。', ':', '：', ',', '，', ';', '；']);
    (!ends && text.chars().count() <= 80 && (colored || h >= 1.15 * body)).then_some(2)
}

/// The pages' lines and pictures as blocks: a line much taller than the body, or a short
/// coloured one, is a heading; a line that starts like a step or a bullet starts an item; and a
/// line close under the one before continues it.
fn blocks_of(pages: Vec<Page>, cjk: bool) -> (TutorialDoc, HashMap<String, Vec<u8>>) {
    let mut heights: Vec<f32> = pages
        .iter()
        .flat_map(|p| p.items.iter())
        .filter_map(|i| match i {
            Item::Line(l) => Some(l.height()),
            _ => None,
        })
        .collect();
    heights.sort_by(f32::total_cmp);
    let body = heights.get(heights.len() / 2).copied().unwrap_or(30.0).max(1.0);
    let mut blocks: Vec<Block> = Vec::new();
    let mut taken = HashMap::new();
    // The first heading on page 1 (its block, read once a heading over two lines is joined),
    // which the chip and the session show.
    let mut title_at: Option<usize> = None;
    for (pi, page) in pages.into_iter().enumerate() {
        // Whether the next line may continue the last block, and where that block's line ended.
        let mut open: Option<(f32, f32)> = None; // (bottom, height)
        let mut k = 0;
        for item in page.items {
            let l = match item {
                Item::Picture(_, png) => {
                    k += 1;
                    let url = format!("pdf:page{}-{k}", pi + 1);
                    let n = blocks.iter().filter(|b| matches!(b, Block::Image(_))).count() + 1;
                    blocks.push(Block::Image(ImageRef { n, url: url.clone(), alt: None, caption: None }));
                    taken.insert(url, png);
                    open = None;
                    continue;
                }
                Item::Line(l) => l,
            };
            let tidied = if cjk { tidy_cjk(&l.text) } else { l.text.trim().to_string() };
            let text = tidied.as_str();
            if text.is_empty() {
                continue;
            }
            // Punctuation alone (a wrapped full stop) ends the block before it.
            if !text.chars().any(char::is_alphanumeric) {
                if let Some(Block::Para { text: t } | Block::Item { text: t, .. } | Block::Heading { text: t, .. }) = blocks.last_mut() {
                    t.push_str(text);
                }
                continue;
            }
            let h = l.height();
            // A line with no descenders has a shorter box than one with them, and web pages set
            // lines far apart: within 1.1 line heights and of a similar size continues.
            let close = open.is_some_and(|(bottom, ph)| {
                let ratio = h / ph.max(1.0);
                l.y0 - bottom < 1.1 * ph.max(h) && (0.6..=1.67).contains(&ratio)
            });
            let numbered = numbered_line(&step_number(text)).is_some() || bulleted(text).is_some();
            if let Some(level) = heading_like(text, h, body, l.colored).filter(|_| !numbered) {
                match blocks.last_mut() {
                    Some(Block::Heading { level: lv, text: t }) if close && *lv == level => join(t, text),
                    _ => blocks.push(Block::Heading { level, text: text.to_string() }),
                }
                if pi == 0 && title_at.is_none() {
                    title_at = Some(blocks.len() - 1);
                }
            } else if let Some((n, rest)) = numbered_line(&step_number(text)) {
                blocks.push(Block::Item { depth: 0, number: Some(n), text: rest.to_string() });
            } else if let Some(rest) = bulleted(text) {
                blocks.push(Block::Item { depth: 0, number: None, text: rest.to_string() });
            } else {
                match blocks.last_mut() {
                    Some(Block::Para { text: t } | Block::Item { text: t, .. }) if close => join(t, text),
                    _ => blocks.push(Block::Para { text: text.to_string() }),
                }
            }
            open = Some((l.y1, h));
        }
    }
    let title = title_at.and_then(|i| match &blocks[i] {
        Block::Heading { text, .. } => Some(text.clone()),
        _ => None,
    });
    let doc = TutorialDoc { source: Source { url: String::new(), title, lang: None }, blocks };
    (doc, taken)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, y0: f32, h: f32) -> Line {
        Line { text: text.into(), x0: 100.0, x1: 900.0, y0, y1: y0 + h, colored: false }
    }

    #[test]
    fn a_chinese_full_stop_read_as_zero() {
        assert_eq!(tidy_cjk("点击左侧的“系统\" 0"), "点击左侧的“系统\"。");
        assert_eq!(tidy_cjk("打开设置 0"), "打开设置。");
        assert_eq!(tidy_cjk("0"), "。");
        assert_eq!(tidy_cjk("Windows 10"), "Windows 10");
    }

    #[test]
    fn spaced_step_numbers() {
        assert_eq!(step_number("1 ． 按 Windows + I"), "1. 按 Windows + I");
        assert_eq!(step_number("3、点击"), "3. 点击");
        assert_eq!(step_number("2.5 GHz"), "2.5 GHz");
        assert_eq!(step_number("Windows 11"), "Windows 11");
    }

    #[test]
    fn page_numbers() {
        for t in ["3", "- 3 -", "Page 3", "Page 3 of 9", "3 / 9", "第3页", "第 3 页 共 9 页"] {
            assert!(is_page_number(t), "{t}");
        }
        for t in ["Step 3", "3. Open Settings", "Windows 11", "Page setup"] {
            assert!(!is_page_number(t), "{t}");
        }
    }

    #[test]
    fn lines_become_headings_steps_and_paragraphs() {
        let page = Page {
            height: 2600.0,
            items: vec![
                Item::Line(line("Turn on Night", 100.0, 60.0)),
                Item::Line(line("light", 165.0, 60.0)),
                Item::Line(line("Night light makes the screen warmer in the", 260.0, 30.0)),
                Item::Line(line("evening. It takes a minute.", 296.0, 30.0)),
                Item::Line(line("1. Open Settings.", 320.0, 30.0)),
                Item::Line(line("It is on the Start menu.", 360.0, 30.0)),
                Item::Picture(420.0, vec![1, 2, 3]),
                Item::Line(line("2. Click Display.", 900.0, 30.0)),
                Item::Line(line("打开设置，然后点", 1000.0, 30.0)),
                Item::Line(line("显示。", 1040.0, 30.0)),
            ],
        };
        let (doc, taken) = blocks_of(vec![page], false);
        assert_eq!(doc.source.title.as_deref(), Some("Turn on Night light"));
        assert_eq!(
            doc.blocks,
            vec![
                Block::Heading { level: 1, text: "Turn on Night light".into() },
                Block::Para { text: "Night light makes the screen warmer in the evening. It takes a minute.".into() },
                Block::Item { depth: 0, number: Some(1), text: "Open Settings. It is on the Start menu.".into() },
                Block::Image(ImageRef { n: 1, url: "pdf:page1-1".into(), alt: None, caption: None }),
                Block::Item { depth: 0, number: Some(2), text: "Click Display.".into() },
                Block::Para { text: "打开设置，然后点显示。".into() },
            ]
        );
        assert_eq!(taken.len(), 1);
    }

    #[test]
    fn furniture_repeated_on_most_pages_goes() {
        let page = |n: u32| Page {
            height: 2600.0,
            items: vec![
                Item::Line(line("Contoso Help Guide", 40.0, 30.0)),
                Item::Line(line(&format!("Body text of page {n}"), 1000.0, 30.0)),
                Item::Line(line(&format!("{n}"), 2500.0, 30.0)),
            ],
        };
        let mut pages = vec![page(1), page(2), page(3)];
        assert_eq!(drop_furniture(&mut pages), 6);
        assert!(pages.iter().all(|p| p.items.len() == 1));
    }

    #[test]
    fn a_picture_is_found_and_text_and_rules_are_not() {
        let mut img = image::RgbaImage::from_pixel(1000, 1200, image::Rgba([255, 255, 255, 255]));
        // A text line (blanked by its OCR box), a thin rule, a table's borders, a screenshot.
        for x in 100..800 {
            for y in 100..130 {
                if x % 3 == 0 {
                    img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
                }
            }
            img.put_pixel(x, 200, image::Rgba([0, 0, 0, 255]));
        }
        for y in 300..500 {
            for x in [100, 400, 800] {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
        for x in 100..900 {
            for y in [300, 400, 499] {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
        for x in 150..850 {
            for y in 600..1000 {
                img.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        let lines = vec![line("Some text", 100.0, 30.0)];
        assert_eq!(find_pictures(&img, &lines, &Paper::of(&img)), vec![(150, 600, 850, 1000)]);
        // The same on a dark page inside white margins.
        let mut dark = image::RgbaImage::from_pixel(1000, 1200, image::Rgba([255, 255, 255, 255]));
        for (x, y, p) in dark.enumerate_pixels_mut() {
            if (50..950).contains(&x) && (40..1160).contains(&y) {
                *p = image::Rgba([12, 12, 14, 255]);
            }
        }
        for x in 150..850 {
            for y in 600..1000 {
                dark.put_pixel(x, y, image::Rgba([230, 230, 230, 255]));
            }
        }
        assert_eq!(find_pictures(&dark, &[], &Paper::of(&dark)), vec![(150, 600, 850, 1000)]);
    }

    /// Live: read PDFs and print their blocks and timing.
    /// `$env:NAVISUAL_PDF="a.pdf;b.pdf"; cargo test --release --lib tutorial::pdf::tests::pdf_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pdf_live() {
        let paths = std::env::var("NAVISUAL_PDF").expect("NAVISUAL_PDF");
        for path in paths.split(';') {
            let bytes = std::fs::read(path).expect("read");
            let t0 = std::time::Instant::now();
            let f = match read(&bytes) {
                Ok(f) => f,
                Err(e) => {
                    println!("=== {path}: {e} ({})", e.code());
                    continue;
                }
            };
            let hint = f.doc.source.title.clone().filter(|t| crate::locator::contains_cjk(t));
            println!("=== {path}: {} ms, title {:?}", t0.elapsed().as_millis(), f.doc.source.title);
            for b in &f.doc.blocks {
                println!("  {b:?}");
            }
            for (k, png) in &f.taken {
                let p = images::prepare(0, png, hint.as_deref());
                match p {
                    Ok(p) => println!("  {k}: {}x{}, {} lines: {:?}", p.width, p.height, p.text.len(), p.text.iter().take(6).collect::<Vec<_>>()),
                    Err(e) => println!("  {k}: {e:#}"),
                }
                if let Ok(dir) = std::env::var("NAVISUAL_PDF_DUMP") {
                    std::fs::write(format!("{dir}/{}.png", k.replace(':', "_")), png).ok();
                }
            }
        }
    }
}
