//! The marks a tutorial's author draws on a screenshot (plan 3.2): a red box or ring around the
//! control a step is about, or a red arrow pointing at it. Found here, so the digest is told
//! which of a picture's words are marked -- what a model that cannot see pictures, or a picture
//! past the ones attached, would not otherwise know, and what a model that sees one can miss in
//! a busy screen.
//!
//! Red only: the colour tutorial sites mark with (Baidu Jingyan, How-To Geek, wikiHow's
//! screenshots). Red pixels are grouped into connected shapes; a shape is a box when it closes
//! around a middle that is not itself red (a rectangle, a rounded one or an ellipse), and an
//! arrow when it is long and thin with one end much wider than its shaft (the head). Red text,
//! a red button or an underline is neither.

use image::{GrayImage, Luma, RgbaImage};
use imageproc::region_labelling::{connected_components, Connectivity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Box,
    Arrow,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    pub shape: Shape,
    /// The box, or the arrow's extent, in the picture's 0-1000 space.
    pub b: [u32; 4],
    /// Where an arrow points (its head's tip), in the same space.
    pub tip: Option<[u32; 2]>,
}

/// Marks kept at most, the largest: a screenshot with more is decoration, not marking.
const MAX_MARKS: usize = 6;

fn is_red(p: [u8; 4]) -> bool {
    let (r, g, b) = (p[0] as i16, p[1] as i16, p[2] as i16);
    r >= 150 && r - g >= 90 && r - b >= 90
}

/// One connected red shape: its bounding box (inclusive) and how many pixels it has.
#[derive(Clone, Copy)]
struct Comp {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    n: u64,
}

impl Comp {
    fn size(&self) -> (u32, u32) {
        (self.x1 - self.x0 + 1, self.y1 - self.y0 + 1)
    }
}

/// The marks in `img`, in reading order.
pub fn find(img: &RgbaImage) -> Vec<Mark> {
    let (w, h) = img.dimensions();
    if w < 40 || h < 40 {
        return Vec::new();
    }
    let mask = GrayImage::from_fn(w, h, |x, y| Luma([if is_red(img.get_pixel(x, y).0) { 255 } else { 0 }]));
    let labels = connected_components(&mask, Connectivity::Eight, Luma([0u8]));
    let mut comps: Vec<Comp> = Vec::new();
    for (x, y, l) in labels.enumerate_pixels() {
        let l = l.0[0];
        if l == 0 {
            continue;
        }
        let i = l as usize - 1;
        if i >= comps.len() {
            comps.resize(i + 1, Comp { x0: u32::MAX, y0: u32::MAX, x1: 0, y1: 0, n: 0 });
        }
        let c = &mut comps[i];
        c.x0 = c.x0.min(x);
        c.y0 = c.y0.min(y);
        c.x1 = c.x1.max(x);
        c.y1 = c.y1.max(y);
        c.n += 1;
    }
    let side = w.max(h);
    let min_box = (side / 50).max(12);
    let min_arrow = (side / 12).max(40);
    let to1000 = |v: f64, of: u32| ((v / of as f64) * 1000.0).round().clamp(0.0, 1000.0) as u32;
    let mut found: Vec<(u64, Mark)> = Vec::new();
    for (i, c) in comps.iter().enumerate() {
        if c.n == 0 {
            continue;
        }
        let id = i as u32 + 1;
        let at = |x: u32, y: u32| labels.get_pixel(x, y).0[0] == id;
        let (cw, ch) = c.size();
        let b = [to1000(c.x0 as f64, w), to1000(c.y0 as f64, h), to1000(c.x1 as f64 + 1.0, w), to1000(c.y1 as f64 + 1.0, h)];
        if cw >= min_box && ch >= min_box && encloses(&at, c) {
            found.push((cw as u64 * ch as u64, Mark { shape: Shape::Box, b, tip: None }));
        } else if cw.max(ch) >= min_arrow {
            if let Some((x, y)) = arrow_tip(&at, c, min_arrow) {
                found.push((cw as u64 * ch as u64, Mark { shape: Shape::Arrow, b, tip: Some([to1000(x, w), to1000(y, h)]) }));
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found.truncate(MAX_MARKS);
    let mut marks: Vec<Mark> = found.into_iter().map(|(_, m)| m).collect();
    marks.sort_by_key(|m| (m.b[1], m.b[0]));
    marks
}

/// A shape that closes around its middle: in the middle half of its rows, red near both its left
/// and its right edge; in the middle half of its columns, near both top and bottom; and the
/// middle itself (the central half each way) all but free of it.
fn encloses(at: &impl Fn(u32, u32) -> bool, c: &Comp) -> bool {
    let (cw, ch) = c.size();
    if c.n as f64 / (cw as f64 * ch as f64) > 0.5 {
        return false;
    }
    let (bx, by) = ((cw / 5).max(2), (ch / 5).max(2));
    let (mut rows, mut rows_closed) = (0u32, 0u32);
    for y in (c.y0 + ch / 4)..=(c.y1 - ch / 4) {
        rows += 1;
        let left = (c.x0..c.x0 + bx).any(|x| at(x, y));
        let right = (c.x1 + 1 - bx..=c.x1).any(|x| at(x, y));
        if left && right {
            rows_closed += 1;
        }
    }
    let (mut cols, mut cols_closed) = (0u32, 0u32);
    for x in (c.x0 + cw / 4)..=(c.x1 - cw / 4) {
        cols += 1;
        let top = (c.y0..c.y0 + by).any(|y| at(x, y));
        let bottom = (c.y1 + 1 - by..=c.y1).any(|y| at(x, y));
        if top && bottom {
            cols_closed += 1;
        }
    }
    let (mut inner, mut red) = (0u64, 0u64);
    for y in (c.y0 + ch / 4)..=(c.y1 - ch / 4) {
        for x in (c.x0 + cw / 4)..=(c.x1 - cw / 4) {
            inner += 1;
            if at(x, y) {
                red += 1;
            }
        }
    }
    rows > 0 && cols > 0 && rows_closed * 10 >= rows * 8 && cols_closed * 10 >= cols * 8 && red * 20 <= inner
}

/// Where an arrow points: the shape's long axis (its pixels' principal direction), its width
/// along that axis in 20 slices, and a head -- somewhere in the last quarter of one end, at least
/// 1.8 times the shaft's (median) width and 1.6 times the other end's (a tapered arrow's head sits
/// back from its tip), out on BOTH sides of the shaft, evenly, and coming to a point. Something red in the picture that
/// touches the line sticks out on one side only (the GIMP screenshot's orange brush, 2026-12-08,
/// read as a head 8 times the shaft, pointing the arrow backwards). The tip is the pixel furthest
/// out at the head's end. None for anything else: a line, a blob, a letter.
fn arrow_tip(at: &impl Fn(u32, u32) -> bool, c: &Comp, min_len: u32) -> Option<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = Vec::with_capacity(c.n as usize);
    for y in c.y0..=c.y1 {
        for x in c.x0..=c.x1 {
            if at(x, y) {
                pts.push((x as f64, y as f64));
            }
        }
    }
    let n = pts.len() as f64;
    let (mx, my) = pts.iter().fold((0.0, 0.0), |(a, b), p| (a + p.0, b + p.1));
    let (mx, my) = (mx / n, my / n);
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for &(x, y) in &pts {
        sxx += (x - mx) * (x - mx);
        syy += (y - my) * (y - my);
        sxy += (x - mx) * (y - my);
    }
    let theta = 0.5 * (2.0 * sxy).atan2(sxx - syy);
    let (ux, uy) = (theta.cos(), theta.sin());
    let along: Vec<(f64, f64)> = pts.iter().map(|&(x, y)| ((x - mx) * ux + (y - my) * uy, -(x - mx) * uy + (y - my) * ux)).collect();
    let (tmin, tmax) = along.iter().fold((f64::MAX, f64::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
    let len = tmax - tmin;
    if len < min_len as f64 {
        return None;
    }
    const SLICES: usize = 20;
    let mut lo = [f64::MAX; SLICES];
    let mut hi = [f64::MIN; SLICES];
    for &(t, s) in &along {
        let i = (((t - tmin) / len) * SLICES as f64).min(SLICES as f64 - 1.0) as usize;
        lo[i] = lo[i].min(s);
        hi[i] = hi[i].max(s);
    }
    if lo.contains(&f64::MAX) {
        return None; // broken: not one stroke
    }
    let widths: Vec<f64> = (0..SLICES).map(|i| hi[i] - lo[i] + 1.0).collect();
    let mut sorted = widths.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let shaft = sorted[SLICES / 2];
    if len / shaft < 5.0 {
        return None;
    }
    // The shaft's centre line, fitted robustly through the slices' centres (the median slope of
    // every pair, Theil-Sen) so a red thing beside the line tilts neither it nor the axis's use;
    // a head reaches out from it on both sides, each further than most of the shaft's whole width
    // (0.9) and evenly (the nearer side at least half the further: 8 and 57 px is a thing beside
    // the line, 8 and 8 a head).
    let centre: Vec<f64> = (0..SLICES).map(|i| (lo[i] + hi[i]) / 2.0).collect();
    let mut slopes: Vec<f64> = Vec::new();
    for i in 0..SLICES {
        for j in i + 1..SLICES {
            slopes.push((centre[j] - centre[i]) / (j - i) as f64);
        }
    }
    slopes.sort_by(|a, b| a.total_cmp(b));
    let slope = slopes[slopes.len() / 2];
    let mut offs: Vec<f64> = (0..SLICES).map(|i| centre[i] - slope * i as f64).collect();
    offs.sort_by(|a, b| a.total_cmp(b));
    let line = |i: usize| offs[SLICES / 2] + slope * i as f64;
    #[cfg(test)]
    if std::env::var("NAVISUAL_MARKS_DEBUG").is_ok() {
        println!(
            "    arrow? {:?} len {len:.0} shaft {shaft:.1} reach {:?}",
            (c.x0, c.y0, c.x1, c.y1),
            (0..SLICES).map(|i| ((line(i) - lo[i]) as i32, (hi[i] - line(i)) as i32)).collect::<Vec<_>>()
        );
    }
    let head = |i: usize| {
        let (a, b) = (line(i) - lo[i], hi[i] - line(i));
        if a.min(b) >= 0.9 * shaft && a.min(b) >= 0.5 * a.max(b) {
            widths[i]
        } else {
            0.0
        }
    };
    let start = (0..SLICES / 4).map(head).fold(0.0, f64::max);
    let end = (SLICES - SLICES / 4..SLICES).map(head).fold(0.0, f64::max);
    let (at_end, head_w) = if end >= 1.8 * shaft && end >= 1.6 * start {
        (true, end)
    } else if start >= 1.8 * shaft && start >= 1.6 * end {
        (false, start)
    } else {
        return None;
    };
    // And the head comes to a point: within a quarter of its width of the very end, the shape is
    // narrow (a triangle is about a quarter as wide there), where a stalk swelling to a rounded
    // end is still nearly its full width (the GIMP page's red maple leaf, whose stem read as an
    // arrow pointing down it).
    let tip_t = if at_end { tmax } else { tmin };
    let (mut a, mut b) = (f64::MAX, f64::MIN);
    for &(t, s) in &along {
        if (t - tip_t).abs() <= 0.25 * head_w {
            a = a.min(s);
            b = b.max(s);
        }
    }
    #[cfg(test)]
    if std::env::var("NAVISUAL_MARKS_DEBUG").is_ok() {
        println!("    point {:.1} of head {head_w:.1}", b - a + 1.0);
    }
    if b - a + 1.0 > 0.6 * head_w {
        return None;
    }
    pts.iter()
        .zip(&along)
        .max_by(|a, b| {
            let (ta, tb) = if at_end { (a.1 .0, b.1 .0) } else { (-a.1 .0, -b.1 .0) };
            ta.total_cmp(&tb)
        })
        .map(|(p, _)| *p)
}

/// The lines the digest reads about `marks`, with the OCR text each marks: the lines inside a
/// box (by their middle); for an arrow ending on a red box (GIMP's Canvas Size arrow ends at the
/// Resize box's corner, nearer the Reset beside it), that box's; else the line under its tip or
/// nearest it.
pub fn describe(marks: &[Mark], lines: &[super::images::OcrLine]) -> Vec<String> {
    let quote = |v: Vec<&str>| v.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(", ");
    let inside = |b: [u32; 4]| -> Vec<&str> {
        lines
            .iter()
            .filter(|l| {
                let (cx, cy) = ((l.b[0] + l.b[2]) / 2, (l.b[1] + l.b[3]) / 2);
                cx >= b[0] && cx <= b[2] && cy >= b[1] && cy <= b[3]
            })
            .map(|l| l.text.as_str())
            .collect()
    };
    marks
        .iter()
        .map(|m| {
            let b = m.b;
            match (m.shape, m.tip) {
                (Shape::Arrow, Some([tx, ty])) => {
                    const ON: u32 = 15;
                    let on_box = marks
                        .iter()
                        .filter(|o| o.shape == Shape::Box)
                        .find(|o| tx + ON >= o.b[0] && tx <= o.b[2] + ON && ty + ON >= o.b[1] && ty <= o.b[3] + ON)
                        .map(|o| inside(o.b))
                        .filter(|t| !t.is_empty());
                    if let Some(t) = on_box {
                        return format!("Marked by the tutorial: a red arrow pointing at [{tx},{ty}], at the red box around {}", quote(t));
                    }
                    let near = lines
                        .iter()
                        .map(|l| {
                            let dx = if tx < l.b[0] { l.b[0] - tx } else { tx.saturating_sub(l.b[2]) };
                            let dy = if ty < l.b[1] { l.b[1] - ty } else { ty.saturating_sub(l.b[3]) };
                            (dx.max(dy), l)
                        })
                        .filter(|(d, _)| *d <= 60)
                        .min_by_key(|(d, _)| *d)
                        .map(|(_, l)| format!(": \"{}\"", l.text))
                        .unwrap_or_default();
                    format!("Marked by the tutorial: a red arrow pointing at [{tx},{ty}]{near}")
                }
                _ => {
                    let inside = inside(b);
                    let what = if inside.is_empty() { " (no text inside)".to_string() } else { format!(": {}", quote(inside)) };
                    format!("Marked by the tutorial: a red box [{},{},{},{}]{what}", b[0], b[1], b[2], b[3])
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    /// Live: the marks in picture files (NAVISUAL_MARK_FILES, `;`-separated), read at twice their
    /// size as the app reads a small picture; NAVISUAL_MARKS_DEBUG=1 prints every arrow tried.
    #[test]
    #[ignore]
    fn marks_files_live() {
        for f in std::env::var("NAVISUAL_MARK_FILES").expect("NAVISUAL_MARK_FILES").split(';') {
            let img = image::open(f).expect("open").to_rgba8();
            let (w, h) = img.dimensions();
            let img = image::imageops::resize(&img, w * 2, h * 2, image::imageops::FilterType::Triangle);
            println!("{f}:");
            for m in find(&img) {
                println!("  {m:?}");
            }
        }
    }

    const RED: Rgba<u8> = Rgba([229, 57, 53, 255]);

    fn fill(img: &mut RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, c: Rgba<u8>) {
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, c);
            }
        }
    }

    /// A light window with a red frame around a button, red text, a filled red button, a red
    /// underline and a red arrow pointing right.
    fn screen() -> RgbaImage {
        let mut img = RgbaImage::from_pixel(800, 500, Rgba([240, 240, 240, 255]));
        // The marked button, grey, inside a 3 px red frame.
        fill(&mut img, 110, 110, 190, 140, Rgba([200, 200, 200, 255]));
        fill(&mut img, 100, 100, 200, 103, RED);
        fill(&mut img, 100, 147, 200, 150, RED);
        fill(&mut img, 100, 100, 103, 150, RED);
        fill(&mut img, 197, 100, 200, 150, RED);
        // Red "text": small letters.
        for k in 0..6 {
            fill(&mut img, 300 + k * 12, 100, 308 + k * 12, 114, RED);
        }
        // A filled red button.
        fill(&mut img, 300, 200, 380, 230, RED);
        // An underline.
        fill(&mut img, 450, 120, 650, 123, RED);
        // An arrow: a shaft from x=420 to 600 at y=300, a head to x=630.
        fill(&mut img, 420, 297, 600, 303, RED);
        for x in 600..630u32 {
            let half = (630 - x) * 18 / 30;
            fill(&mut img, x, 300 - half, x + 1, 301 + half, RED);
        }
        img
    }

    #[test]
    fn a_frame_and_an_arrow_are_marks_and_text_buttons_lines_are_not() {
        let marks = find(&screen());
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(marks[0].shape, Shape::Box);
        assert_eq!(marks[0].b, [125, 200, 250, 300]);
        assert_eq!(marks[1].shape, Shape::Arrow);
        let tip = marks[1].tip.expect("a tip");
        assert!(tip[0] >= 785 && tip[0] <= 790 && tip[1] >= 595 && tip[1] <= 605, "{tip:?}");
    }

    #[test]
    fn an_ellipse_is_a_box_and_an_arrow_points_either_way() {
        let mut img = RgbaImage::from_pixel(600, 400, Rgba([255, 255, 255, 255]));
        // A ring, 4 px thick, around (300, 200), 120 x 60.
        for y in 0..400u32 {
            for x in 0..600u32 {
                let (dx, dy) = ((x as f64 - 300.0) / 120.0, (y as f64 - 200.0) / 60.0);
                let r = (dx * dx + dy * dy).sqrt();
                if (0.95..=1.0).contains(&r) {
                    img.put_pixel(x, y, RED);
                }
            }
        }
        // An arrow pointing left: head at x=40.
        fill(&mut img, 70, 347, 250, 353, RED);
        for x in 40..70u32 {
            let half = (x - 40) * 18 / 30;
            fill(&mut img, x, 350 - half, x + 1, 351 + half, RED);
        }
        let marks = find(&img);
        assert_eq!(marks.iter().map(|m| m.shape).collect::<Vec<_>>(), vec![Shape::Box, Shape::Arrow], "{marks:?}");
        let tip = marks[1].tip.unwrap();
        assert!(tip[0] <= 70, "{tip:?}");
    }

    /// The GIMP screenshot's shape (alphr, 2026-12-08): something red in the picture touches the
    /// arrow near its start, on one side, far wider than its small head. It still points ahead.
    #[test]
    fn a_red_thing_beside_an_arrow_is_not_its_head() {
        let mut img = RgbaImage::from_pixel(800, 500, Rgba([240, 240, 240, 255]));
        // The shaft from x=310; a red object under it near the start; a small head at x=635.
        fill(&mut img, 310, 145, 620, 150, RED);
        fill(&mut img, 340, 150, 370, 185, RED);
        for x in 620..635u32 {
            let half = (635 - x) * 6 / 15;
            fill(&mut img, x, 147 - half, x + 1, 148 + half, RED);
        }
        let marks = find(&img);
        let arrow = marks.iter().find(|m| m.shape == Shape::Arrow).expect("an arrow");
        let tip = arrow.tip.unwrap();
        assert!(tip[0] >= 780, "{marks:?}");
    }

    #[test]
    fn the_digest_is_told_what_each_mark_marks() {
        let line = |b: [u32; 4], t: &str| super::super::images::OcrLine { b, text: t.into() };
        let lines = vec![line([130, 220, 240, 280], "Save As"), line([400, 220, 500, 280], "Cancel"), line([800, 580, 900, 620], "Next")];
        let marks = vec![
            Mark { shape: Shape::Box, b: [125, 200, 250, 300], tip: None },
            Mark { shape: Shape::Arrow, b: [520, 560, 790, 640], tip: Some([788, 600]) },
            Mark { shape: Shape::Box, b: [0, 900, 100, 1000], tip: None },
        ];
        assert_eq!(
            describe(&marks, &lines),
            vec![
                "Marked by the tutorial: a red box [125,200,250,300]: \"Save As\"",
                "Marked by the tutorial: a red arrow pointing at [788,600]: \"Next\"",
                "Marked by the tutorial: a red box [0,900,100,1000] (no text inside)",
            ]
        );
        // An arrow ending at a box's corner, a line beside it nearer: the box is what it marks.
        let lines = vec![line([560, 760, 670, 790], "Reset"), line([700, 765, 740, 790], "Resize")];
        let marks = vec![
            Mark { shape: Shape::Arrow, b: [337, 282, 678, 759], tip: Some([678, 758]) },
            Mark { shape: Shape::Box, b: [680, 761, 755, 796], tip: None },
        ];
        assert_eq!(
            describe(&marks, &lines)[0],
            "Marked by the tutorial: a red arrow pointing at [678,758], at the red box around \"Resize\""
        );
    }
}
