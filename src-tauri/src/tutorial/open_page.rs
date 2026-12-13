//! The page open in the user's own browser, as a tutorial (plan 3.4 and 4.2 item 3).
//!
//! Read through UI Automation, the interface the locator already uses: the address bar's
//! address, and the page itself as the browser shows it -- its text, its headings and each
//! picture's description. Nothing is installed in the browser. Measured on Chrome 2026-12-08:
//! the whole text of an 11-picture guide (10,862 characters) in 4 ms once the page's
//! accessibility tree is built, which `a11y::prime` asks for (about 1.7 s the first time).
//!
//! Only Chromium browsers (Chrome, Edge and the rest), the ones measured. A window counts as a
//! browser by what it shows -- a page whose own address is a web address -- not by its program's
//! name (rule 16). Until 2026-12-11 it was any text box holding something address-like, and VS
//! Code (Electron, the same window class) was offered its page: a file name such as
//! `privacy.html` passes for `https://privacy.html` (the founder saw the offer there). A page's
//! document gives its address itself (measured: Chrome's is the `https://` address the bar shows;
//! VS Code's are `vscode-file://` and `vscode-webview://`), so an Electron app's own screens never
//! count, whatever its text boxes hold.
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

/// The web address of the page open in Chromium window `hwnd`, as the page's own document gives
/// it. `None` for a window that is not Chromium, one whose documents are none of them web pages
/// (an Electron app's screens, a new-tab or settings page), or one with no page at all. A
/// browser builds its page's accessibility tree only when asked: with no document yet the tree
/// is primed once (up to ~1.5 s, the first time for a window) and looked at again.
pub fn address_of(hwnd: usize) -> Option<String> {
    if !crate::locator::a11y::window_class_is_chromium(hwnd) {
        return None;
    }
    let automation = UIAutomation::new().ok()?;
    let root = automation
        .element_from_handle(windows::Win32::Foundation::HWND(hwnd as *mut _).into())
        .ok()?;
    match page_address(&automation, &root) {
        Documents::Web(a) => Some(a),
        Documents::NotWeb => None,
        Documents::None => {
            crate::locator::a11y::prime(hwnd);
            match page_address(&automation, &root) {
                Documents::Web(a) => Some(a),
                _ => None,
            }
        }
    }
}

enum Documents {
    /// The first document, in tree order, that gives an address is a web page: the page itself
    /// (its frames come after it).
    Web(String),
    /// The first gives another kind of address: an app's own screen (VS Code's workbench).
    NotWeb,
    None,
}

/// Only the first document that gives an address: the page in a browser, the app's own screen in
/// an Electron app. Looking through all of them took 5.6 s in VS Code (2026-12-11), and this runs
/// whenever the target window changes.
fn page_address(automation: &UIAutomation, root: &UIElement) -> Documents {
    let Ok(doc) = automation
        .create_matcher()
        .from_ref(root)
        .depth(30)
        .timeout(800)
        .control_type(ControlType::Document)
        .filter_fn(Box::new(|el: &UIElement| Ok(value_of(el).is_some_and(|v| !v.trim().is_empty()))))
        .find_first()
    else {
        return Documents::None;
    };
    value_of(&doc).and_then(|v| page_url(&v)).map_or(Documents::NotWeb, Documents::Web)
}

/// Whether the page open in browser window `hwnd` reads like a guide, so the panel offers to
/// follow it. Until 2026-12-12 every web page was offered, and the founder found the offer a
/// nuisance on a web app's own console (CrashPlan's) while being guided through it. The page's
/// title and text only, read as `read` does (a few ms once the tree is built). Blocking.
pub fn looks_like_guide(hwnd: usize, address: &str) -> bool {
    let Ok(automation) = UIAutomation::new() else { return false };
    let Ok(root) = automation.element_from_handle(windows::Win32::Foundation::HWND(hwnd as *mut _).into()) else {
        return false;
    };
    let Ok(doc_el) = automation
        .create_matcher()
        .from_ref(&root)
        .depth(30)
        .timeout(800)
        .control_type(ControlType::Document)
        .filter_fn(Box::new(|el: &UIElement| Ok(!el.get_name().unwrap_or_default().trim().is_empty())))
        .find_first()
    else {
        return false;
    };
    let title = doc_el.get_name().unwrap_or_default();
    let text = doc_el
        .get_pattern::<uiautomation::patterns::UITextPattern>()
        .and_then(|tp| tp.get_document_range())
        .and_then(|r| r.get_text(-1))
        .unwrap_or_default();
    guide_like(&title, address, &text)
}

/// Words a how-to's title or address carries.
const GUIDE_WORDS: &[&str] = &[
    "how to", "how-to", "howto", "tutorial", "guide", "step by step", "step-by-step", "walkthrough",
    "instructions", "ways to", "教程", "如何", "怎么", "怎样", "步骤", "指南", "攻略", "教学", "手把手",
    "种方法",
];

/// A guide has numbered steps (1, 2 and 3 all present), or names itself a how-to in its title or
/// its address's path. A search results page names the query in its title, so a title or path
/// counts only on a page whose address carries no search query.
pub(crate) fn guide_like(title: &str, address: &str, text: &str) -> bool {
    let mut seen = [false; 3];
    for line in text.lines() {
        if let Some((n @ 1..=3, _)) = numbered_line(line.trim()) {
            seen[n as usize - 1] = true;
        }
    }
    if seen.iter().all(|s| *s) || bare_numbered_steps(text) {
        return true;
    }
    let Ok(url) = url::Url::parse(address) else { return false };
    let searched =
        url.query_pairs().any(|(k, v)| ["q", "wd", "query", "search_query", "keyword"].contains(&k.as_ref()) && !v.is_empty());
    if searched {
        return false;
    }
    let path = url.path().to_lowercase().replace(['-', '_', '/'], " ");
    let title = title.to_lowercase();
    GUIDE_WORDS.iter().any(|w| title.contains(w) || path.contains(&w.replace('-', " ")))
}

/// Steps whose number stands on a line of its own, the step's text on the next (wikiHow's
/// layout, the founder's case of 2026-12-13): a 1, a 2 and a 3 in that order, each followed by a
/// sentence. In order and each with a sentence after it, so a table's counts are not steps.
fn bare_numbered_steps(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut next = 1;
    for (i, line) in lines.iter().enumerate() {
        let sentence = lines.get(i + 1).is_some_and(|t| t.chars().count() >= 12 && t.chars().any(char::is_alphabetic));
        match line.parse::<u32>() {
            Ok(1) if sentence => next = 2,
            Ok(n) if n == next && n > 1 && sentence => {
                if n == 3 {
                    return true;
                }
                next = n + 1;
            }
            _ => {}
        }
    }
    false
}

fn value_of(el: &UIElement) -> Option<String> {
    el.get_pattern::<uiautomation::patterns::UIValuePattern>().and_then(|v| v.get_value()).ok()
}

/// A page's own address when it is a web page's: http or https with a host. An app's own
/// screens (`vscode-file://`, `vscode-webview://`), the browser's (`chrome://`), `file://` and
/// anything without a scheme are not.
pub(crate) fn page_url(value: &str) -> Option<String> {
    let v = value.trim();
    if !(v.starts_with("http://") || v.starts_with("https://")) {
        return None;
    }
    let u = url::Url::parse(v).ok()?;
    u.host_str().filter(|h| !h.is_empty())?;
    Some(u.to_string())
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
    fn only_a_web_pages_own_address_counts() {
        assert_eq!(
            page_url("https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/").as_deref(),
            Some("https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/")
        );
        assert_eq!(page_url("http://192.168.0.1/").as_deref(), Some("http://192.168.0.1/"));
        assert_eq!(page_url("https://example.com").as_deref(), Some("https://example.com/"));
        // What VS Code's documents give (measured 2026-12-11), and a file name in one of its
        // text boxes, which the old address-bar rule read as https://privacy.html.
        assert_eq!(page_url("vscode-file://vscode-app/c:/Program%20Files/x/workbench.html"), None);
        assert_eq!(page_url("vscode-webview://0a1b/index.html?id=1"), None);
        assert_eq!(page_url("privacy.html"), None);
        assert_eq!(page_url("navisualguide.com/guides/x/"), None);
        assert_eq!(page_url("chrome://newtab/"), None);
        assert_eq!(page_url("file:///C:/a.html"), None);
        assert_eq!(page_url(""), None);
    }

    #[test]
    fn only_a_page_that_reads_like_a_guide_is_offered() {
        // Numbered steps, whatever the title.
        let steps = "Before you start\n1. Open Settings.\n2. Click Display.\n3. Turn on Night light.\n";
        assert!(guide_like("Display settings", "https://support.example.com/article/123", steps));
        // A how-to by its title or its address, in either language.
        assert!(guide_like("How to change the retention period", "https://example.com/a/1", "text"));
        assert!(guide_like("如何更改保留期限？ - 知乎", "https://www.zhihu.com/question/1", "text"));
        assert!(guide_like("Navisual", "https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/", ""));
        assert!(guide_like("x", "https://example.com/step-by-step/setup", ""));
        // A web app's own console (the founder's case, 2026-12-12), and a page with only a 1 and a 2.
        let console = "CrashPlan\nADMINISTRATION\nOrganizations\nFDEng\nUsers 1 Devices 1\n1. Backup\n2. Restore\n";
        assert!(!guide_like("CrashPlan", "https://console.us2.crashplan.com/app/#/console/organization/1", console));
        // A search for a how-to is not one.
        assert!(!guide_like("how to change retention - Google Search", "https://www.google.com/search?q=how+to+change", ""));
        assert!(!guide_like("如何 - 百度搜索", "https://www.baidu.com/s?wd=%E5%A6%82%E4%BD%95", ""));
        // wikiHow (2026-12-13): "5 Ways to ..." in the title, each step's number on its own line.
        let wikihow = "Method\n1\nChecking Windows 10\nDownload PDF\n1\nType in the \"Control Panel\" search box.\n2\nClick \"Control Panel\". Next, press \"System & Security\".\n3\nPress \"System\" and read the results.\nMethod\n2\nChecking Windows 11\n";
        assert!(guide_like("5 Ways to Check if Your Computer Is 64 Bit - wikiHow", "https://www.wikihow.com/x", ""));
        assert!(guide_like("x", "https://www.wikihow.com/x", wikihow));
        assert!(guide_like("查看系统位数的3种方法", "https://example.com/a", ""));
        // A table's counts, one per line, are not steps.
        assert!(!guide_like("x", "https://example.com/a", "Users\n1\nDevices\n2\nRestores\n3\n"));
        // A date or a year is not a step.
        assert!(!guide_like("News", "https://example.com/news", "2026. A year\n1. One\n2) Two\n"));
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
        if let (Ok(a), true) = (UIAutomation::new(), std::env::var("NAVISUAL_ADDRESS_ONLY").is_ok()) {
            let root = a.element_from_handle(windows::Win32::Foundation::HWND(hwnd as *mut _).into()).unwrap();
            let found = match page_address(&a, &root) {
                Documents::Web(_) => "web",
                Documents::NotWeb => "not web",
                Documents::None => "none",
            };
            println!("documents alone: {found} in {} ms", t0.elapsed().as_millis());
        }
        let t0 = Instant::now();
        let address = address_of(hwnd);
        println!("address: {address:?} in {} ms", t0.elapsed().as_millis());
        // What the offer costs after the address: the guide check, three times.
        for _ in 0..3 {
            let t0 = Instant::now();
            let guide = looks_like_guide(hwnd, address.as_deref().unwrap_or(""));
            println!("reads like a guide: {guide} in {} ms", t0.elapsed().as_millis());
        }
        // Only whether the window is offered (e.g. an app that is not a browser, whose text
        // should not be printed).
        if std::env::var("NAVISUAL_ADDRESS_ONLY").is_ok() {
            return;
        }
        let shown = read(hwnd, address.as_deref().unwrap_or("")).expect("read");
        println!("{:?}: {} elements, {} ms, {} chars", shown.title, shown.elements, shown.millis, shown.doc.text_len());
        for b in &shown.doc.blocks {
            let s = format!("{b:?}");
            println!("  {}", s.chars().take(160).collect::<String>());
        }
    }
}
