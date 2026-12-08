//! The page open in the user's own browser, as a tutorial (plan 3.4 and 4.2 item 3).
//!
//! Read through UI Automation, the interface the locator already uses: the address bar's
//! address, and the page itself as the browser shows it -- its text, its headings and each
//! picture's description. Nothing is installed in the browser. Measured on Chrome 2026-12-08:
//! the whole text of an 11-picture guide (10,862 characters) in 4 ms once the page's
//! accessibility tree is built, which `a11y::prime` asks for (about 1.7 s the first time).
//!
//! Only Chromium browsers (Chrome, Edge and the rest), the ones measured. A window counts as a
//! browser by what it shows -- an address bar holding a web address -- not by its program's name
//! (rule 16), so an Electron app without one gets no offer.
//!
//! The pictures themselves are not in the tree, only their descriptions. `read_open_page` in
//! `lib.rs` therefore downloads the address too, when that is safe, and keeps the download (with
//! its pictures) unless it has much less text than the user is looking at.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use uiautomation::types::{ControlType, UIProperty};
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

use super::file::numbered_line;
use super::{Block, ImageRef, Source, TutorialDoc};

/// Elements read inside the page: a long page has a few thousand.
const MAX_ELEMENTS: usize = 8000;
const WALK_BUDGET: Duration = Duration::from_secs(4);
/// `HeadingLevel1`; levels 1-9 follow it.
const HEADING_LEVEL_1: i32 = 80051;

/// The web address a browser window's address bar shows, `https://` added when the bar hides
/// it. `None` for a window that is not a Chromium browser, or shows no web address (a new-tab
/// or settings page).
pub fn address_of(hwnd: usize) -> Option<String> {
    if !crate::locator::a11y::window_class_is_chromium(hwnd) {
        return None;
    }
    let automation = UIAutomation::new().ok()?;
    let root = automation
        .element_from_handle(windows::Win32::Foundation::HWND(hwnd as *mut _).into())
        .ok()?;
    let bar = automation
        .create_matcher()
        .from_ref(&root)
        .depth(20)
        .timeout(800)
        .control_type(ControlType::Edit)
        .filter_fn(Box::new(|el: &UIElement| Ok(value_of(el).and_then(|v| web_address(&v)).is_some())))
        .find_first()
        .ok()?;
    value_of(&bar).and_then(|v| web_address(&v))
}

fn value_of(el: &UIElement) -> Option<String> {
    el.get_pattern::<uiautomation::patterns::UIValuePattern>().and_then(|v| v.get_value()).ok()
}

/// A web address as an address bar shows it: "example.com/a" or "https://example.com/a".
/// Search text, an empty bar and the browser's own pages (chrome://, edge://) are not.
pub(crate) fn web_address(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.contains(char::is_whitespace) {
        return None;
    }
    let full = if v.starts_with("http://") || v.starts_with("https://") {
        v.to_string()
    } else if v.contains("://") {
        return None;
    } else {
        format!("https://{v}")
    };
    let u = url::Url::parse(&full).ok()?;
    let host = u.host_str()?;
    (host.contains('.') || host == "localhost").then(|| u.to_string())
}

/// What the page shows: its title, its text and the pictures' descriptions.
pub struct Shown {
    pub title: String,
    pub doc: TutorialDoc,
    pub elements: usize,
    pub millis: u128,
}

/// Read the page open in browser window `hwnd`. Blocking (UI Automation); run it off the async
/// runtime. `address` is what `address_of` gave, for the document's source.
pub fn read(hwnd: usize, address: &str) -> Result<Shown, String> {
    let started = Instant::now();
    crate::locator::a11y::prime(hwnd);
    let automation = UIAutomation::new().map_err(|e| format!("automation: {e}"))?;
    let root = automation
        .element_from_handle(windows::Win32::Foundation::HWND(hwnd as *mut _).into())
        .map_err(|e| format!("window: {e}"))?;
    // The page's document has the page's title for a name; the browser's own panels are
    // documents with none.
    let doc_el = automation
        .create_matcher()
        .from_ref(&root)
        .depth(30)
        .timeout(3000)
        .control_type(ControlType::Document)
        .filter_fn(Box::new(|el: &UIElement| Ok(!el.get_name().unwrap_or_default().trim().is_empty())))
        .find_first()
        .map_err(|e| format!("no page document: {e}"))?;
    let title = doc_el.get_name().unwrap_or_default().trim().to_string();
    let text = doc_el
        .get_pattern::<uiautomation::patterns::UITextPattern>()
        .and_then(|tp| tp.get_document_range())
        .and_then(|r| r.get_text(-1))
        .map_err(|e| format!("page text: {e}"))?;
    let walker = automation.get_raw_view_walker().map_err(|e| format!("walker: {e}"))?;
    let mut parts = Parts::default();
    let deadline = Instant::now() + WALK_BUDGET;
    walk(&walker, &doc_el, 0, deadline, &mut parts);
    let blocks = blocks_from(&text, &parts.headings, &parts.images);
    let lang = crate::locator::contains_cjk(&text).then(|| "zh".to_string());
    let doc = TutorialDoc { source: Source { url: address.to_string(), title: Some(title.clone()), lang }, blocks };
    Ok(Shown { title, doc, elements: parts.visited, millis: started.elapsed().as_millis() })
}

#[derive(Default)]
struct Parts {
    /// Heading text by its level.
    headings: HashMap<String, u8>,
    /// Picture descriptions in page order ("" for a picture with none).
    images: Vec<String>,
    visited: usize,
}

fn walk(walker: &UITreeWalker, el: &UIElement, depth: usize, deadline: Instant, p: &mut Parts) {
    if depth > 60 || p.visited >= MAX_ELEMENTS || Instant::now() > deadline {
        return;
    }
    p.visited += 1;
    match el.get_control_type() {
        Ok(ControlType::Image) => p.images.push(el.get_name().unwrap_or_default().trim().to_string()),
        _ => {
            // The level property does not depend on the interface language; the localized
            // type ("heading", "标题") does.
            let level = el
                .get_property_value(UIProperty::HeadingLevel)
                .ok()
                .and_then(|v| TryInto::<i32>::try_into(&v).ok())
                .filter(|v| (HEADING_LEVEL_1..HEADING_LEVEL_1 + 9).contains(v));
            if let Some(level) = level {
                let name = el.get_name().unwrap_or_default();
                let name = name.trim();
                if !name.is_empty() {
                    p.headings.entry(name.to_string()).or_insert(((level - HEADING_LEVEL_1) + 1).min(6) as u8);
                }
            }
        }
    }
    let mut child = walker.get_first_child(el).ok();
    while let Some(c) = child {
        walk(walker, &c, depth + 1, deadline, p);
        child = walker.get_next_sibling(&c).ok();
    }
}

/// The page's text as blocks: one per line, as the browser lays block elements out. A line that
/// is a heading in the page is a heading; a numbered or bulleted line an item; each object
/// replacement character (U+FFFC) is the next picture, kept when it has a description. Lines of glyphs
/// alone (an "expand" icon) are dropped.
pub(crate) fn blocks_from(text: &str, headings: &HashMap<String, u8>, images: &[String]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut next_image = 0;
    for raw in text.lines() {
        let mut line = String::new();
        for c in raw.chars() {
            if c == '\u{fffc}' {
                flush(&mut line, headings, &mut blocks);
                let alt = images.get(next_image).cloned().filter(|a| !a.is_empty());
                next_image += 1;
                // A picture with no description carries nothing: its pixels are not here.
                // (Icons and decorations are most of them.)
                if let Some(alt) = alt {
                    let n = blocks.iter().filter(|b| matches!(b, Block::Image(_))).count() + 1;
                    blocks.push(Block::Image(ImageRef { n, url: format!("browser:image{n}"), alt: Some(alt), caption: None }));
                }
            } else {
                line.push(c);
            }
        }
        flush(&mut line, headings, &mut blocks);
    }
    blocks
}

fn flush(line: &mut String, headings: &HashMap<String, u8>, blocks: &mut Vec<Block>) {
    let text = line.trim().to_string();
    line.clear();
    if !text.chars().any(char::is_alphanumeric) {
        return;
    }
    if let Some(&level) = headings.get(&text) {
        blocks.push(Block::Heading { level, text });
    } else if let Some((n, rest)) = numbered_line(&text) {
        blocks.push(Block::Item { depth: 0, number: Some(n), text: rest.to_string() });
    } else if let Some(rest) = text.strip_prefix(['•', '◦', '▪', '–']).map(str::trim).filter(|r| !r.is_empty()) {
        blocks.push(Block::Item { depth: 0, number: None, text: rest.to_string() });
    } else {
        blocks.push(Block::Para { text });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_addresses_as_a_bar_shows_them() {
        assert_eq!(web_address("navisualguide.com/guides/x/").as_deref(), Some("https://navisualguide.com/guides/x/"));
        assert_eq!(web_address("http://192.168.0.1/").as_deref(), Some("http://192.168.0.1/"));
        assert_eq!(web_address("https://example.com").as_deref(), Some("https://example.com/"));
        assert_eq!(web_address("how to zip files"), None);
        assert_eq!(web_address(""), None);
        assert_eq!(web_address("chrome://settings"), None);
        assert_eq!(web_address("orcaslicer"), None);
    }

    #[test]
    fn page_text_becomes_blocks() {
        let text = "← All posts\nConnect the printer\nIntro text here.\n\u{fffc}\n⤢\nBefore you start\n• Windows 10 or 11.\n1. Download the installer. Then run it.\n\u{fffc}";
        let headings: HashMap<String, u8> =
            [("Connect the printer".to_string(), 1), ("Before you start".to_string(), 2)].into_iter().collect();
        let images = vec!["The releases page".to_string(), String::new()];
        assert_eq!(
            blocks_from(text, &headings, &images),
            vec![
                Block::Para { text: "← All posts".into() },
                Block::Heading { level: 1, text: "Connect the printer".into() },
                Block::Para { text: "Intro text here.".into() },
                Block::Image(ImageRef { n: 1, url: "browser:image1".into(), alt: Some("The releases page".into()), caption: None }),
                Block::Heading { level: 2, text: "Before you start".into() },
                Block::Item { depth: 0, number: None, text: "Windows 10 or 11.".into() },
                Block::Item { depth: 0, number: Some(1), text: "Download the installer. Then run it.".into() },
            ]
        );
    }

    /// Live: read the page open in a browser window.
    /// `$env:NAVISUAL_BROWSER_HWND=<decimal hwnd>; cargo test --release --lib open_page_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn open_page_live() {
        let hwnd: usize = std::env::var("NAVISUAL_BROWSER_HWND").expect("NAVISUAL_BROWSER_HWND").parse().unwrap();
        let t0 = Instant::now();
        let address = address_of(hwnd);
        println!("address: {address:?} in {} ms", t0.elapsed().as_millis());
        let shown = read(hwnd, address.as_deref().unwrap_or("")).expect("read");
        println!("{:?}: {} elements, {} ms, {} chars", shown.title, shown.elements, shown.millis, shown.doc.text_len());
        for b in &shown.doc.blocks {
            let s = format!("{b:?}");
            println!("  {}", s.chars().take(160).collect::<String>());
        }
    }
}
