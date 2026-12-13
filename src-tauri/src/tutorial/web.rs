//! A web page read into a [`TutorialDoc`], on the user's machine.
//!
//! The page is downloaded by the app itself, with an honest User-Agent (no browser disguise,
//! plan 1), and parsed with `kuchikiki` (html5ever), which Tauri already carries. What a browser
//! would not show is dropped: page chrome, hidden elements, and of a group of platform tabs every
//! panel but this computer's (Microsoft Support carries Windows, macOS and Web steps in one page,
//! and a reader that keeps all three hands the model three conflicting routes).
//!
//! Images stay as references in reading order; their files are fetched later. Lazy-loaded
//! pictures (`data-src`, `srcset`, a `<noscript>` fallback) are resolved to their real address.

use std::time::Duration;

use kuchikiki::traits::*;
use kuchikiki::{NodeData, NodeRef};

use super::{Block, ImageRef, Source, TutorialDoc};

/// A page that takes longer than this is reported as unreachable rather than waited on: behind
/// the GFW a blocked site hangs instead of refusing (plan 3.5).
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// Download cap, before parsing.
const MAX_BYTES: usize = 4_000_000;
/// Less readable text than this is not a page we can guide from: a script-rendered page, a
/// consent wall, an error page.
const MIN_TEXT: usize = 200;
/// A link address longer than this is tracking or a chat deep link, not something a step needs.
const MAX_LINK: usize = 200;
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Navisual";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The site answered with an error status, often a refusal of non-browser readers.
    Http(u16),
    /// The address is not a web page (an image, a download).
    NotWebPage(String),
    TooLarge,
    /// No connection at all, or a connection that broke.
    Unreachable(String),
    /// Connected or connecting, and no answer in time (`FETCH_TIMEOUT`, `CONNECT_TIMEOUT`). Its own
    /// code because the panel says "try again" first: our own site timed out once on 2026-12-13
    /// and answered in 60 ms a minute later. Behind the GFW it is also how a block looks.
    TimedOut(String),
    /// The address led to a sign-in page.
    SignIn,
    /// The page waits for a person to pass a check (a slider, a CAPTCHA). Like a sign-in it is the
    /// user's own browser's job (plan 4.1, founder 2026-12-07): Navisual never shows the hidden
    /// reader to have the user pass it there.
    Verification,
    /// A video page on a video site (`entry::video_site`): not fetched, since no model takes its
    /// video and its text is only a title and a description.
    VideoSite,
    /// The page has almost no text without running its scripts.
    TooLittleText,
}

impl ReadError {
    /// A stable code for the panel's message table (`ERROR_CODES`), so the sentence is
    /// translated in the frontend rather than built here.
    pub fn code(&self) -> &'static str {
        match self {
            // A missing page is not a refusal: the live check of 2026-12-07 told a user "the site
            // refused" for a 404 (rule 8).
            ReadError::Http(404 | 410) => "tutorial_not_found",
            ReadError::Http(_) => "tutorial_refused",
            ReadError::NotWebPage(_) => "tutorial_not_page",
            ReadError::TooLarge => "tutorial_too_large",
            ReadError::Unreachable(_) => "tutorial_unreachable",
            ReadError::TimedOut(_) => "tutorial_timeout",
            ReadError::SignIn => "tutorial_sign_in",
            ReadError::Verification => "tutorial_verification",
            ReadError::TooLittleText => "tutorial_no_text",
            ReadError::VideoSite => "tutorial_video_site",
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Http(s) => write!(f, "HTTP {s}"),
            ReadError::NotWebPage(t) => write!(f, "not a web page ({t})"),
            ReadError::TooLarge => write!(f, "page larger than {MAX_BYTES} bytes"),
            ReadError::Unreachable(e) => write!(f, "unreachable: {e}"),
            ReadError::TimedOut(e) => write!(f, "no answer in time: {e}"),
            ReadError::SignIn => write!(f, "leads to a sign-in page"),
            ReadError::Verification => write!(f, "waits for a person to pass a verification check"),
            ReadError::TooLittleText => write!(f, "almost no readable text without running the page's scripts"),
            ReadError::VideoSite => write!(f, "a video site's video page, which no model here can watch"),
        }
    }
}

/// Download and convert. Errors never carry the address: it may hold a token, and an error can
/// reach a log or the panel (rule 20).
pub async fn read(address: &str) -> Result<TutorialDoc, ReadError> {
    let started = std::time::Instant::now();
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| unreachable(e, "setting up", started))?;
    let send = || client.get(address).header("Accept", "text/html,application/xhtml+xml;q=0.9,text/plain;q=0.8").send();
    // One retry for a quick failure (a dropped connection, seen once on Baidu Jingyan,
    // 2026-12-06), never after a timeout: a blocked site would make the user wait twice.
    let mut resp = match send().await {
        Ok(r) => r,
        Err(e) if !e.is_timeout() && started.elapsed() < Duration::from_secs(3) => {
            log::info!("[tutorial] first try failed fast ({}), retrying once", unreachable(e, WAITING, started));
            send().await.map_err(|e| unreachable(e, WAITING, started))?
        }
        Err(e) => return Err(unreachable(e, WAITING, started)),
    };
    let status = resp.status();
    if !status.is_success() {
        return Err(ReadError::Http(status.as_u16()));
    }
    let final_url = resp.url().clone();
    if final_url.as_str() != address && looks_like_sign_in(&final_url) {
        return Err(ReadError::SignIn);
    }
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !(ctype.is_empty() || ctype.contains("html") || ctype.contains("text/plain")) {
        return Err(ReadError::NotWebPage(ctype));
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
        return Err(ReadError::TooLarge);
    }
    let encoding = resp
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| unreachable(e, "reading the page", started))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_BYTES {
            return Err(ReadError::TooLarge);
        }
    }
    let bytes = uncompressed(bytes, &encoding)?;
    let html = decode(&bytes, &ctype);
    let page = if ctype.contains("text/plain") {
        Parsed {
            doc: TutorialDoc {
                source: Source { url: final_url.to_string(), title: None, lang: None },
                blocks: html
                    .split("\n\n")
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(|p| Block::Para { text: p.to_string() })
                    .collect(),
            },
            has_password_field: false,
        }
    } else {
        parse(&html, &final_url)
    };
    checked(page)
}

/// A page a browser view already ran (`tutorial::hidden`), through the same parser and the same
/// checks as a download, so the model sees one kind of document whichever way it was read.
pub fn from_html(html: &str, address: &str, final_url: &url::Url) -> Result<TutorialDoc, ReadError> {
    if final_url.as_str() != address && looks_like_sign_in(final_url) {
        return Err(ReadError::SignIn);
    }
    checked(parse(html, final_url))
}

/// Worth a second try in a browser view: a refusal of non-browser readers, or a page that has
/// its text only after its scripts run. Not a missing page, a sign-in, or a timeout -- behind the
/// GFW a blocked site hangs, and trying again would make the user wait twice.
pub fn browser_might_read(e: &ReadError) -> bool {
    match e {
        ReadError::Http(404 | 410 | 401) => false,
        ReadError::Http(s) => *s >= 400,
        ReadError::TooLittleText => true,
        _ => false,
    }
}

/// A page that waits for a person: a slider or a CAPTCHA. CSDN showed the view one on
/// 2026-12-07 after its script check passed ("请进行安全验证(Security Verification)", 208
/// characters); the digest then called it "not a tutorial", which is the wrong reason and a paid
/// request. Read by the title, which these pages share across vendors.
pub fn is_verification(title: &str) -> bool {
    let t = title.to_lowercase();
    ["安全验证", "人机验证", "security verification", "captcha", "verify you are human", "are you a robot", "just a moment", "attention required"]
        .iter()
        .any(|k| t.contains(k))
}

fn checked(page: Parsed) -> Result<TutorialDoc, ReadError> {
    let len = page.doc.text_len();
    if page.has_password_field && len < 1500 {
        return Err(ReadError::SignIn);
    }
    if len < MIN_TEXT {
        return Err(ReadError::TooLittleText);
    }
    Ok(page.doc)
}

/// Where a request was when it failed, past connecting: sent, no answer yet.
const WAITING: &str = "waiting for the answer";

/// A transport error with its causes ("error sending request" alone says nothing), where it
/// failed and how long it had taken, and without the address, which reqwest otherwise prints in
/// full. The stage tells a site that never connected (a block, a dead route: `connecting`) from
/// one that connected and then stalled (rule 1: the timeout of 2026-12-13 could not say which).
fn unreachable(e: reqwest::Error, stage: &str, started: std::time::Instant) -> ReadError {
    let timeout = e.is_timeout();
    let stage = if e.is_connect() { "connecting" } else { stage };
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg.push_str(": ");
        msg.push_str(&s.to_string());
        src = s.source();
    }
    msg.push_str(&format!(" ({stage}, after {:.1} s)", started.elapsed().as_secs_f64()));
    if timeout {
        ReadError::TimedOut(msg)
    } else {
        ReadError::Unreachable(msg)
    }
}

fn looks_like_sign_in(u: &url::Url) -> bool {
    let p = u.path().to_ascii_lowercase();
    ["/login", "/signin", "/sign-in", "/sign_in", "/logon", "/passport", "/oauth", "/sso", "/auth/"]
        .iter()
        .any(|k| p.contains(k))
        || u.host_str().is_some_and(|h| h.starts_with("login.") || h.starts_with("signin.") || h.starts_with("passport."))
}

/// Bytes to text by the declared charset: the header, else a `<meta>` in the first few KB,
/// else UTF-8. Chinese sites still serve GBK.
/// The body as sent before compression. Some sites compress a page they were never asked to
/// (Bilibili sends gzip to a request with no Accept-Encoding, 2026-12-11), and this client asks for
/// none, so reqwest hands the bytes over as they came: the founder's test sent 40,891 characters of
/// gzip to the digest, which called them "unreadable binary data" and charged a part. gzip and
/// deflate are undone here, within `MAX_BYTES` (a small body can unpack to a huge one); anything
/// else that is not plain is refused rather than read as text.
fn uncompressed(bytes: Vec<u8>, encoding: &str) -> Result<Vec<u8>, ReadError> {
    use std::io::Read;
    let gzip = encoding.contains("gzip") || bytes.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read + '_> = if gzip {
        Box::new(flate2::read::GzDecoder::new(&bytes[..]))
    } else if encoding.contains("deflate") {
        Box::new(flate2::read::ZlibDecoder::new(&bytes[..]))
    } else if encoding.is_empty() || encoding == "identity" {
        return Ok(bytes);
    } else {
        return Err(ReadError::NotWebPage(format!("sent as {encoding}")));
    };
    let mut out = Vec::new();
    reader
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| ReadError::NotWebPage(format!("compressed and unreadable: {e}")))?;
    if out.len() > MAX_BYTES {
        return Err(ReadError::TooLarge);
    }
    log::info!("[tutorial] page sent compressed ({}): {} bytes became {}", if gzip { "gzip" } else { "deflate" }, bytes.len(), out.len());
    Ok(out)
}

pub fn decode(bytes: &[u8], content_type: &str) -> String {
    fn label_in(s: &str) -> Option<String> {
        let i = s.find("charset")?;
        let rest = s[i + 7..].trim_start().strip_prefix('=')?.trim_start();
        let rest = rest.trim_start_matches(['"', '\'']);
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap_or(rest.len());
        (end > 0).then(|| rest[..end].to_string())
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    let label = label_in(content_type).or_else(|| {
        head.match_indices("<meta").find_map(|(i, _)| {
            let tag = &head[i..head[i..].find('>').map_or(head.len(), |e| i + e)];
            label_in(tag)
        })
    });
    let enc = label
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode(bytes).0.into_owned()
}

pub struct Parsed {
    pub doc: TutorialDoc,
    /// The page asks for a password: with little else on it, a sign-in wall.
    pub has_password_field: bool,
}

pub fn parse(html: &str, base: &url::Url) -> Parsed {
    parse_dom(dom_of(html), base)
}

fn dom_of(html: &str) -> NodeRef {
    // Invisible characters a page puts inside words (Microsoft's Chinese support pages write
    // "汇总行\u{200B}\u{200B}") would ride into a control name and never match the screen. Zero-width
    // joiners stay: emoji sequences and some scripts need them.
    let html: String = html.chars().filter(|c| !matches!(c, '\u{200B}' | '\u{2060}' | '\u{FEFF}')).collect();
    kuchikiki::parse_html().one(html).document_node
}

/// What the user copied in their own browser (plan 4.2), through the same parser. A browser puts
/// the styles it applied on each copied element, so text hidden from the reader can be seen and
/// dropped first (`drop_hidden_text`); a page that hides words from people and shows them to a
/// model is the usual way to slip in instructions. Returns the text dropped, for the log.
pub fn parse_pasted(html: &str, base: &url::Url) -> (Parsed, Vec<String>) {
    let dom = dom_of(html);
    let dropped = super::paste::drop_hidden_text(&dom);
    let mut parsed = parse_dom(dom, base);
    // A fragment has no <title>: the page's own name is its top heading. A site banner can carry
    // one too (blender.org: "December 7: Pay it forward." above "Modeling"), so of the headings
    // at the top level take the one with the most text under it.
    if parsed.doc.source.title.is_none() {
        parsed.doc.source.title = pasted_title(&parsed.doc.blocks);
    }
    (parsed, dropped)
}

fn pasted_title(blocks: &[Block]) -> Option<String> {
    let top = blocks.iter().filter_map(|b| match b {
        Block::Heading { level, .. } => Some(*level),
        _ => None,
    }).min()?;
    let mut best: Option<(&str, usize)> = None;
    let mut current: Option<(&str, usize)> = None;
    for b in blocks {
        match b {
            Block::Heading { level, text } if *level == top => {
                if let Some(c) = current.take().filter(|c| best.is_none_or(|b| c.1 > b.1)) {
                    best = Some(c);
                }
                current = Some((text.as_str(), 0));
            }
            Block::Heading { text, .. } | Block::Para { text } | Block::Item { text, .. } | Block::Code { text } => {
                if let Some(c) = current.as_mut() {
                    c.1 += text.chars().count();
                }
            }
            _ => {}
        }
    }
    if let Some(c) = current.filter(|c| best.is_none_or(|b| c.1 > b.1)) {
        best = Some(c);
    }
    best.map(|(t, _)| t.chars().take(120).collect())
}

/// Checked as a download is: too little text is not a page.
pub fn checked_pasted(parsed: Parsed) -> Result<TutorialDoc, ReadError> {
    checked(parsed)
}

fn parse_dom(dom: NodeRef, base: &url::Url) -> Parsed {
    let title = dom
        .select_first("title")
        .ok()
        .map(|t| collapse(&t.text_contents()))
        .filter(|t| !t.is_empty());
    let lang = dom
        .select_first("html")
        .ok()
        .and_then(|h| h.attributes.borrow().get("lang").map(str::to_string))
        .filter(|l| !l.is_empty());
    let has_password_field = dom.select("input[type=password]").is_ok_and(|mut s| s.next().is_some());

    lift_noscript_images(&dom);
    mark_videos(&dom, base);
    remove_all(
        &dom,
        "script, style, noscript, svg, nav, header, footer, form, iframe, template, button, select, \
         dialog, aside, [role=navigation], [role=banner], [role=contentinfo], [role=complementary], \
         [role=search]",
    );
    choose_platform_tabs(&dom);
    remove_all(&dom, "[role=tablist], [hidden], [style*=\"display:none\"], [style*=\"display: none\"]");

    let root = main_region(&dom);
    drop_page_furniture(&root);

    let mut w = Walker { base, out: Vec::new(), inline: String::new(), item: None, lists: Vec::new(), pictures: Vec::new() };
    w.walk(&root);
    w.flush();
    let mut blocks = w.out;
    tidy_images(&mut blocks, title.as_deref());

    Parsed {
        doc: TutorialDoc { source: Source { url: base.to_string(), title, lang }, blocks },
        has_password_field,
    }
}

fn remove_all(dom: &NodeRef, selector: &str) {
    if let Ok(sel) = dom.select(selector) {
        let found: Vec<_> = sel.collect();
        for n in found {
            n.as_node().detach();
        }
    }
}

/// With scripting on, html5ever keeps `<noscript>` as text. A lazy-loading page puts the real
/// `<img>` there; parse it and put it in front of the `<noscript>`, which is dropped later.
fn lift_noscript_images(dom: &NodeRef) {
    let Ok(sel) = dom.select("noscript") else { return };
    let found: Vec<_> = sel.collect();
    for ns in found {
        let text = ns.text_contents();
        if !text.contains("<img") {
            continue;
        }
        let frag = kuchikiki::parse_html().one(text).document_node;
        if let Ok(imgs) = frag.select("img") {
            let imgs: Vec<_> = imgs.collect();
            for img in imgs {
                let node = img.as_node().clone();
                node.detach();
                ns.as_node().insert_before(node);
            }
        }
    }
}

/// The tag a page's YouTube player is replaced by before frames are dropped: the walker turns it
/// into a [`Block::Video`] where it stands, so a player in a sidebar or footer goes with them.
const VIDEO_MARK: &str = "navisual-video";

/// Mark every YouTube player the page embeds: an `<iframe>` (its `src`, or the `data-src` a
/// lazy-loading page leaves until it scrolls into view) and the `<lite-youtube videoid>` element
/// that many blogs use in place of the iframe. Plan 4.4: an embedded player counts as its link.
fn mark_videos(dom: &NodeRef, base: &url::Url) {
    let Ok(sel) = dom.select("iframe, lite-youtube") else { return };
    let found: Vec<_> = sel.collect();
    for el in found {
        let address = {
            let a = el.attributes.borrow();
            match el.name.local.as_ref() {
                "lite-youtube" => a.get("videoid").map(|id| format!("https://www.youtube.com/watch?v={id}")),
                _ => ["src", "data-src", "data-lazy-src"]
                    .iter()
                    .filter_map(|k| a.get(*k))
                    .find_map(|v| base.join(v.trim()).ok())
                    .map(|u| u.to_string()),
            }
        };
        let Some(video) = address.as_deref().and_then(super::watch::youtube_address) else { continue };
        let frag = kuchikiki::parse_html().one(format!("<{VIDEO_MARK} data-url=\"{video}\"></{VIDEO_MARK}>")).document_node;
        if let Ok(mark) = frag.select_first(VIDEO_MARK) {
            let node = mark.as_node().clone();
            node.detach();
            el.as_node().insert_before(node);
        }
    }
}

/// Of each group of sibling tab panels keep one: the panel labelled for Windows (the only
/// platform Navisual runs on), else the one the page shows by default.
fn choose_platform_tabs(dom: &NodeRef) {
    let Ok(sel) = dom.select("[role=tabpanel]") else { return };
    let panels: Vec<_> = sel.collect();
    let mut groups: Vec<(NodeRef, Vec<kuchikiki::NodeDataRef<kuchikiki::ElementData>>)> = Vec::new();
    for p in panels {
        let Some(parent) = p.as_node().parent() else { continue };
        match groups.iter_mut().find(|(g, _)| *g == parent) {
            Some((_, v)) => v.push(p),
            None => groups.push((parent, vec![p])),
        }
    }
    for (_, panels) in groups {
        if panels.len() < 2 {
            continue;
        }
        let label = |p: &kuchikiki::NodeDataRef<kuchikiki::ElementData>| -> String {
            let a = p.attributes.borrow();
            let mut l = a.get("data-tab").unwrap_or("").to_string();
            if let Some(id) = a.get("id") {
                l.push(' ');
                l.push_str(id);
                if let Ok(tab) = dom.select_first(&format!("[aria-controls=\"{id}\"]")) {
                    l.push(' ');
                    l.push_str(&tab.text_contents());
                }
            }
            if let Some(by) = a.get("aria-labelledby") {
                if let Ok(t) = dom.select_first(&format!("#{by}")) {
                    l.push(' ');
                    l.push_str(&t.text_contents());
                }
            }
            l.to_lowercase()
        };
        let keep = panels
            .iter()
            .position(|p| label(p).contains("windows"))
            .or_else(|| panels.iter().position(|p| !p.attributes.borrow().contains("hidden")))
            .unwrap_or(0);
        for (i, p) in panels.iter().enumerate() {
            if i == keep {
                let mut a = p.attributes.borrow_mut();
                a.remove("hidden");
                a.remove("aria-hidden");
            } else {
                p.as_node().detach();
            }
        }
    }
}

/// The article: the `<article>`/`<main>` holding the most text, else `<body>`.
fn main_region(dom: &NodeRef) -> NodeRef {
    let best = dom
        .select("article, main, [role=main], [itemprop=articleBody]")
        .ok()
        .and_then(|s| s.map(|e| (e.text_contents().chars().count(), e.as_node().clone())).max_by_key(|(n, _)| *n));
    match best {
        Some((n, node)) if n >= 300 => node,
        _ => dom.select_first("body").map(|b| b.as_node().clone()).unwrap_or_else(|_| dom.clone()),
    }
}

/// Comments, related posts, share bars and the like, recognised by their class or id. Only
/// containers holding less than half the article's text go, so a site that happens to call its
/// article "comment-body" keeps it.
fn drop_page_furniture(root: &NodeRef) {
    const WORDS: &[&str] = &[
        "comment", "comments", "related", "share", "sharing", "social", "sidebar", "breadcrumb",
        "breadcrumbs", "newsletter", "advert", "advertisement", "ads", "ad", "promo", "subscribe",
        "cookie", "popup", "modal", "recommend", "recommended", "toc", "author", "byline",
    ];
    let total = root.text_contents().chars().count().max(1);
    let doomed: Vec<NodeRef> = root
        .descendants()
        .filter_map(|n| {
            let el = n.as_element()?;
            let a = el.attributes.borrow();
            let names = format!("{} {}", a.get("class").unwrap_or(""), a.get("id").unwrap_or("")).to_ascii_lowercase();
            let hit = names
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| WORDS.contains(&w));
            (hit && n.text_contents().chars().count() * 2 < total).then(|| n.clone())
        })
        .collect();
    for n in doomed {
        n.detach();
    }
}

struct Walker<'a> {
    base: &'a url::Url,
    out: Vec<Block>,
    inline: String,
    /// Set while inside a list item: (depth, number).
    item: Option<(u8, Option<u32>)>,
    /// One per open list: the next number of an `<ol>`, `None` for a `<ul>`.
    lists: Vec<Option<u32>>,
    /// Images met inside the block being gathered: they follow its text, so an icon in the
    /// middle of a sentence does not cut the step in two.
    pictures: Vec<ImageRef>,
}

impl Walker<'_> {
    fn walk(&mut self, node: &NodeRef) {
        for child in node.children() {
            match child.data() {
                NodeData::Text(t) => {
                    let t = t.borrow();
                    self.push_text(&t);
                }
                NodeData::Element(el) => {
                    let name = el.name.local.to_string();
                    self.element(&child, &name, el);
                }
                _ => {}
            }
        }
    }

    fn push_text(&mut self, t: &str) {
        let t = t.replace(['\n', '\r', '\t'], " ");
        if t.trim().is_empty() {
            if !t.is_empty() && !self.inline.ends_with([' ', '\n']) && !self.inline.is_empty() {
                self.inline.push(' ');
            }
            return;
        }
        self.inline.push_str(&t);
    }

    fn element(&mut self, node: &NodeRef, name: &str, el: &kuchikiki::ElementData) {
        let in_item = self.item.is_some();
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush();
                let text = collapse(&node.text_contents());
                if !text.is_empty() {
                    let level = name[1..].parse().unwrap_or(2);
                    self.out.push(Block::Heading { level, text });
                }
            }
            "ol" | "ul" => {
                self.flush();
                let start = if name == "ol" {
                    Some(el.attributes.borrow().get("start").and_then(|s| s.trim().parse().ok()).unwrap_or(1))
                } else {
                    None
                };
                // The flush above closed the enclosing item's own text; anything after a nested
                // list inside that item comes out as a paragraph.
                self.lists.push(start);
                self.walk(node);
                self.flush();
                self.lists.pop();
            }
            "li" => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1).min(8) as u8;
                let number = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let v = *n;
                        *n += 1;
                        Some(v)
                    }
                    _ => None,
                };
                self.item = Some((depth, number));
                self.walk(node);
                self.flush();
                self.item = None;
            }
            "pre" => {
                self.flush();
                let text = node.text_contents();
                if !text.trim().is_empty() {
                    self.out.push(Block::Code { text: text.trim_matches('\n').to_string() });
                }
            }
            "br" => self.inline.push('\n'),
            "img" => self.image(el),
            VIDEO_MARK => {
                let Some(url) = el.attributes.borrow().get("data-url").map(str::to_string) else { return };
                // A page that plays the same video twice (a player and its no-script copy) has one.
                if !self.out.iter().any(|b| matches!(b, Block::Video { url: u } if *u == url)) {
                    self.flush();
                    self.out.push(Block::Video { url });
                }
            }
            "figcaption" => {
                self.flush();
                let text = collapse(&node.text_contents());
                if text.is_empty() {
                    return;
                }
                match self.out.last_mut() {
                    Some(Block::Image(i)) if i.caption.is_none() => i.caption = Some(text),
                    _ => self.out.push(Block::Para { text }),
                }
            }
            "a" => {
                let href = el.attributes.borrow().get("href").map(str::to_string);
                let before = self.inline.len();
                self.walk(node);
                if let Some(h) = href.filter(|h| (h.starts_with("http://") || h.starts_with("https://")) && h.len() <= MAX_LINK) {
                    let shown = self.inline.get(before..).unwrap_or("");
                    if !shown.trim().is_empty() && !shown.contains(h.as_str()) {
                        self.inline.push_str(&format!(" ({h})"));
                    }
                }
            }
            "tr" => {
                self.flush();
                self.walk(node);
                let row = self.inline.trim_end().trim_end_matches('|').trim_end().to_string();
                self.inline = row;
                self.flush();
            }
            "td" | "th" => {
                self.walk(node);
                self.inline.push_str(" | ");
            }
            // Block containers: inside a list item they only separate words, so a step whose
            // number, text and picture sit in three <div>s stays one step.
            "p" | "div" | "section" | "blockquote" | "figure" | "table" | "dl" | "dt" | "dd" | "details"
            | "summary" | "center" | "hr" => {
                if in_item {
                    self.inline.push(' ');
                    self.walk(node);
                    self.inline.push(' ');
                } else {
                    self.flush();
                    self.walk(node);
                    self.flush();
                }
            }
            _ => self.walk(node),
        }
    }

    fn image(&mut self, el: &kuchikiki::ElementData) {
        let a = el.attributes.borrow();
        let get = |k: &str| a.get(k).map(str::trim).filter(|v| !v.is_empty());
        let usable = |v: &str| !v.starts_with("data:") && !v.contains("placeholder") && !v.contains("blank.gif") && !v.contains("spacer");
        let src = ["data-src", "data-lazy-src", "data-original", "data-actualsrc", "data-url"]
            .iter()
            .find_map(|k| get(k).filter(|v| usable(v)))
            .map(str::to_string)
            .or_else(|| get("data-srcset").or_else(|| get("srcset")).and_then(largest_in_srcset))
            .or_else(|| get("src").filter(|v| usable(v)).map(str::to_string));
        let Some(src) = src else { return };
        let Ok(url) = self.base.join(&src) else { return };
        // A picture on disk only for a file read from disk (`file`), which reads it from its own
        // folder; a page from the web never names one.
        let local = url.scheme() == "file" && self.base.scheme() == "file";
        if !(matches!(url.scheme(), "http" | "https") || local) || url.path().to_ascii_lowercase().ends_with(".svg") {
            return;
        }
        let dim = |k: &str, dk: &str| get(k).or_else(|| get(dk)).and_then(|v| v.trim_end_matches("px").parse::<u32>().ok());
        let (w, h) = (dim("width", "data-width"), dim("height", "data-height"));
        if w.is_some_and(|w| w < 64) || h.is_some_and(|h| h < 48) {
            return;
        }
        let marks = format!("{} {} {}", get("class").unwrap_or(""), get("alt").unwrap_or(""), url.path()).to_ascii_lowercase();
        if ["avatar", "logo", "emoji", "badge", "sprite", "gravatar", "pixel", "tracking"].iter().any(|k| marks.contains(k)) {
            return;
        }
        let alt = get("alt").map(collapse).filter(|s| !s.is_empty());
        // Numbered later, once repeats are gone.
        self.pictures.push(ImageRef { n: 0, url: url.to_string(), alt, caption: None });
    }

    /// Emit what has been gathered as one block.
    fn flush(&mut self) {
        let lines: Vec<String> = self.inline.split('\n').map(collapse).filter(|l| !l.is_empty()).collect();
        self.inline.clear();
        let pictures = std::mem::take(&mut self.pictures);
        if !lines.is_empty() {
            self.emit_text(lines.join("\n"));
        }
        self.out.extend(pictures.into_iter().map(Block::Image));
    }

    fn emit_text(&mut self, mut text: String) {
        match self.item.take() {
            Some((depth, number)) => {
                // A step number drawn in its own element ("1" then the text) is not text.
                if let Some(n) = number {
                    let lead = n.to_string();
                    if let Some(rest) = text.strip_prefix(&lead) {
                        if rest.starts_with([' ', '\n', '.', '、']) {
                            text = rest.trim_start_matches(['.', '、']).trim_start().to_string();
                        }
                    }
                }
                if !text.is_empty() {
                    self.out.push(Block::Item { depth, number, text });
                }
            }
            None => self.out.push(Block::Para { text }),
        }
    }
}

fn largest_in_srcset(set: &str) -> Option<String> {
    set.split(',')
        .filter_map(|c| {
            let mut it = c.split_whitespace();
            let u = it.next()?;
            let size = it
                .next()
                .and_then(|d| d.trim_end_matches(['w', 'x']).parse::<f32>().ok())
                .unwrap_or(1.0);
            Some((size, u.to_string()))
        })
        .filter(|(_, u)| !u.starts_with("data:"))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, u)| u)
}

/// Number images in order, drop repeats (compared without the query string, which may only carry
/// a size or a signature), list items with no words, and image descriptions that describe
/// nothing: one equal to the page title, or one shared by three or more pictures.
fn tidy_images(blocks: &mut Vec<Block>, title: Option<&str>) {
    // Of repeated pictures keep the last: a preview strip of thumbnails comes before the steps
    // that carry the same pictures (Baidu Jingyan's 分步阅读), and a lightbox copy sits next to
    // its original either way.
    let key = |u: &str| u.split('?').next().unwrap_or(u).to_string();
    let mut seen = std::collections::HashSet::new();
    let mut keep: Vec<bool> = blocks
        .iter()
        .rev()
        .map(|b| match b {
            Block::Image(i) => seen.insert(key(&i.url)),
            _ => true,
        })
        .collect();
    keep.reverse();
    let mut keep = keep.into_iter();
    blocks.retain(|_| keep.next().unwrap_or(true));
    // List items with no words: the numbers of a thumbnail strip, a "|" separator.
    blocks.retain(|b| match b {
        Block::Item { text, .. } => text.chars().any(char::is_alphabetic),
        _ => true,
    });
    let mut counts = std::collections::HashMap::<String, usize>::new();
    for b in blocks.iter() {
        if let Block::Image(ImageRef { alt: Some(a), .. }) = b {
            *counts.entry(a.clone()).or_default() += 1;
        }
    }
    let title_norm = title.map(|t| t.to_lowercase());
    let mut n = 0;
    for b in blocks.iter_mut() {
        if let Block::Image(i) = b {
            n += 1;
            i.n = n;
            if let Some(a) = &i.alt {
                let a_l = a.to_lowercase();
                let echoes_title = title_norm.as_ref().is_some_and(|t| t.starts_with(&a_l) || a_l == *t);
                if counts.get(a).copied().unwrap_or(0) >= 3 || echoes_title {
                    i.alt = None;
                }
            }
        }
    }
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_sent_compressed_unasked_is_read_uncompressed() {
        use std::io::Write;
        let page = "<html><title>数据透视表</title><p>第一步</p></html>".repeat(50).into_bytes();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&page).unwrap();
        let packed = gz.finish().unwrap();
        // Named in the header, and not named (the bytes say gzip) alike.
        assert_eq!(uncompressed(packed.clone(), "gzip").ok(), Some(page.clone()));
        assert_eq!(uncompressed(packed, "").ok(), Some(page.clone()));
        assert_eq!(uncompressed(page.clone(), "").ok(), Some(page.clone()));
        assert_eq!(uncompressed(page.clone(), "identity").ok(), Some(page.clone()));
        assert!(matches!(uncompressed(page, "br"), Err(ReadError::NotWebPage(_))));
    }

    fn base() -> url::Url {
        url::Url::parse("https://site.example/guides/page.html").unwrap()
    }

    fn text_of(html: &str) -> (String, TutorialDoc) {
        let p = parse(html, &base());
        (p.doc.to_text(), p.doc)
    }

    #[test]
    fn a_pasted_page_is_named_by_its_main_heading_not_a_banner() {
        let body = concat!(
            "<h1>December 7: Pay it forward.</h1><h2>Donate, just once</h2><p>Short.</p>",
            "<h1>Modeling</h1><h2>Design and Model</h2><p>Blender's modeling tools include keyboard ",
            "shortcuts for a fast workflow, and many more words about modeling than the banner has.</p>",
        );
        let (p, _) = parse_pasted(&format!("<html><body>{body}</body></html>"), &base());
        assert_eq!(p.doc.source.title.as_deref(), Some("Modeling"));
    }

    #[test]
    fn keeps_steps_numbering_and_drops_page_chrome() {
        let (text, doc) = text_of(
            r#"<html lang="en"><head><title>How &amp; why</title><script>var x=1;</script></head>
<body><nav><a href="/">Home</a></nav><main><h1>Connect it</h1>
<p>First, open <a href="https://github.com/o/r/releases">the releases page</a> &ldquo;now&rdquo;.</p>
<ol start="4"><li>Click <b>Next</b>.</li><li>Pick the printer<ul><li>search icon</li></ul></li></ol>
<pre>ip a
ping 1.2.3.4</pre><p>A long enough paragraph so the main element is chosen as the article for this
test, with some more words to pass the three hundred character floor that decides between the main
element and the body of the page, which this sentence is here to cross comfortably.</p></main>
<footer>© 2026</footer></body></html>"#,
        );
        assert_eq!(doc.source.title.as_deref(), Some("How & why"));
        assert_eq!(doc.source.lang.as_deref(), Some("en"));
        assert!(text.contains("# Connect it"), "{text}");
        assert!(text.contains("the releases page (https://github.com/o/r/releases) \u{201c}now\u{201d}."), "{text}");
        assert!(text.contains("4. Click Next."), "{text}");
        assert!(text.contains("5. Pick the printer\n  - search icon"), "{text}");
        assert!(text.contains("```\nip a\nping 1.2.3.4\n```"), "{text}");
        assert!(!text.contains("Home") && !text.contains("var x") && !text.contains("© 2026"), "{text}");
    }

    #[test]
    fn an_embedded_youtube_player_stands_where_the_page_plays_it() {
        let (text, doc) = text_of(
            r#"<html><body><main><h1>Set the default browser</h1>
<p>Watch the short video first, or read the steps below it. A long enough paragraph so the main
element is chosen as the article for this test, with more words to pass the three hundred character
floor that decides between the main element and the body, which this sentence crosses.</p>
<iframe data-src="//www.youtube-nocookie.com/embed/rZKBgV9a41A?rel=0" title="video"></iframe>
<noscript><iframe src="https://www.youtube.com/embed/rZKBgV9a41A"></iframe></noscript>
<ol><li>Open Settings.</li><li>Click Apps.</li></ol>
<lite-youtube videoid="bwLhc1Bb2hk"></lite-youtube>
<iframe src="https://player.vimeo.com/video/1"></iframe>
</main><aside><iframe src="https://www.youtube.com/embed/AAAAAAAAAAA"></iframe></aside></body></html>"#,
        );
        let videos: Vec<&str> = doc.videos().collect();
        assert_eq!(
            videos,
            ["https://www.youtube.com/watch?v=rZKBgV9a41A", "https://www.youtube.com/watch?v=bwLhc1Bb2hk"],
            "one each, the sidebar's and the other site's left out"
        );
        let first = text.find("[Video: https://www.youtube.com/watch?v=rZKBgV9a41A]").expect(&text);
        assert!(first < text.find("1. Open Settings.").expect(&text), "{text}");
    }

    #[test]
    fn keeps_only_the_windows_tab_of_a_platform_switch() {
        let (text, _) = text_of(
            r##"<body><article>
<div role="tablist"><a role="tab" aria-controls="p_win" href="#p_win">Windows</a>
<a role="tab" aria-controls="p_mac" href="#p_mac">macOS</a><a role="tab" aria-controls="p_web" href="#p_web">Web</a></div>
<section id="p_mac" role="tabpanel" data-tab="macos"><ol><li>Choose Format &gt; Document.</li></ol></section>
<section id="p_win" role="tabpanel" data-tab="windows" hidden="hidden"><ol><li>Go to Layout &gt; Breaks &gt; Next Page.</li></ol></section>
<section id="p_web" role="tabpanel" data-tab="web" hidden="hidden"><ol><li>Not available on the web.</li></ol></section>
<p>Some shared text after the tabs that every platform reads, long enough to make this the article
element rather than the body, so the region test does not decide this case by accident at all.</p>
</article></body>"##,
        );
        assert!(text.contains("1. Go to Layout > Breaks > Next Page."), "{text}");
        assert!(!text.contains("Format > Document") && !text.contains("web."), "{text}");
        assert!(!text.contains("macOS"), "the tab labels are chrome: {text}");
        assert!(text.contains("shared text"), "{text}");
    }

    #[test]
    fn a_step_number_drawn_in_its_own_element_is_not_text() {
        // Baidu Jingyan: the number, the text and the picture of a step are three <div>s.
        let (text, doc) = text_of(
            r#"<html><head><title>怎么把图片尺寸按百分比缩小百分之五十-百度经验</title></head><body>
<h2>方法/步骤</h2><ol>
<li><div class="list-icon">1</div><div class="content-list-text"><p>首先，打开图片。</p></div>
<div class="content-list-media"><img alt="怎么把图片尺寸按百分比缩小百分之五十" data-src="http://bj.bcebos.com/exp/a.jpg?authorization=x1&amp;p=2" data-width="773" data-height="699"></div></li>
<li><div class="list-icon">2</div><div class="content-list-text"><p>接下来切换到主页选项卡。</p></div>
<div class="content-list-media"><img alt="怎么把图片尺寸按百分比缩小百分之五十" data-src="http://bj.bcebos.com/exp/b.jpg?authorization=x2"></div></li>
<li><div class="list-icon">3</div><p>最后点击保存。</p>
<img alt="怎么把图片尺寸按百分比缩小百分之五十" src="http://bj.bcebos.com/exp/c.jpg"></li>
</ol></body></html>"#,
        );
        assert!(text.contains("1. 首先，打开图片。\n[Image 1]\n2. 接下来切换到主页选项卡。\n[Image 2]\n3. 最后点击保存。\n[Image 3]"), "{text}");
        let first = doc.images().next().unwrap();
        assert_eq!(first.url, "http://bj.bcebos.com/exp/a.jpg?authorization=x1&p=2", "signed address kept whole");
        assert_eq!(first.alt, None, "an alt that repeats the title describes nothing");
    }

    #[test]
    fn pictures_stay_with_their_steps_not_a_preview_strip() {
        // A strip of the step pictures as thumbnails comes first; the steps carry them again.
        let (text, _) = text_of(
            r#"<html><head><title>T</title></head><body>
<ul class="thumbs"><li><img data-src="http://cdn.example/a.jpg?w=60" alt="x"> 1</li><li><img data-src="http://cdn.example/b.jpg?w=60" alt="y"> 2</li><li>|</li></ul>
<ol><li><p>Open the picture.</p><img data-src="http://cdn.example/a.jpg?w=500" alt="x"></li>
<li><p>Select all.</p><img data-src="http://cdn.example/b.jpg?w=500" alt="y"></li></ol></body></html>"#,
        );
        assert_eq!(text, "1. Open the picture.\n[Image 1: x]\n2. Select all.\n[Image 2: y]");
    }

    #[test]
    fn an_icon_inside_a_sentence_does_not_split_the_step() {
        let (text, _) = text_of(
            r#"<body><ol><li>选择工具栏远端附近的“幻灯片大小<img src="/i/size.png" alt="">”。</li><li>选择 标准 (4:3)。</li></ol></body>"#,
        );
        assert_eq!(text, "1. 选择工具栏远端附近的“幻灯片大小”。\n[Image 1]\n2. 选择 标准 (4:3)。");
    }

    #[test]
    fn resolves_lazy_images_and_skips_decoration() {
        let (_, doc) = text_of(
            r#"<body><article><p>Intro text that is long enough to make this the article region of the page
for the purpose of this test, with a few more words added to clear the three hundred character
threshold comfortably, so nothing about the region choice depends on luck in this case here.</p>
<img src="data:image/gif;base64,R0lGOD" data-srcset="/img/s1-480.png 480w, /img/s1-1200.png 1200w" alt="Step one dialog">
<a class="lightbox" href="/img/s1-1200.png"><img src="/img/s1-1200.png" alt="Step one dialog"></a>
<img src="/img/placeholder.png" data-lazy-src="/img/s2.png" alt="Step two">
<noscript><img src="/img/s3.png" alt="Step three"></noscript>
<img src="/img/avatar-42.png" alt="Author">
<img src="/img/icon.png" width="16" height="16" alt="">
<img src="/img/diagram.svg" alt="A diagram">
<figure><img src="/img/s4.png" alt="Save"><figcaption>Click Save</figcaption></figure>
</article></body>"#,
        );
        let imgs: Vec<_> = doc.images().map(|i| (i.n, i.url.as_str(), i.alt.as_deref(), i.caption.as_deref())).collect();
        assert_eq!(
            imgs,
            vec![
                (1, "https://site.example/img/s1-1200.png", Some("Step one dialog"), None),
                (2, "https://site.example/img/s2.png", Some("Step two"), None),
                (3, "https://site.example/img/s3.png", Some("Step three"), None),
                (4, "https://site.example/img/s4.png", Some("Save"), Some("Click Save")),
            ]
        );
    }

    #[test]
    fn drops_hidden_parts_furniture_and_long_links() {
        let long = format!("https://m365.cloud.microsoft/chat/{}", "x".repeat(300));
        let (text, _) = text_of(&format!(
            r#"<body><article><p>Ask <a href="{long}">Copilot</a> or read the steps below, which are long
enough to make this element the article for the purpose of this test and to pass the floor of three
hundred characters that separates an article element from a stray card somewhere else on a page.</p>
<ol><li>Select View.</li></ol>
<div style="display: none"><p>Hidden promo text</p></div>
<div class="related-posts"><p>You may also like</p></div>
<section id="comments"><p>Great article!</p></section>
</article></body>"#
        ));
        assert!(text.contains("Ask Copilot or read"), "{text}");
        assert!(!text.contains("m365"), "{text}");
        assert!(text.contains("1. Select View."), "{text}");
        for gone in ["Hidden promo", "You may also like", "Great article"] {
            assert!(!text.contains(gone), "{gone}: {text}");
        }
    }

    #[test]
    fn notices_a_sign_in_page() {
        let p = parse(
            r#"<body><main><h1>Sign in</h1><form><input type="email"><input type="password"></form></main></body>"#,
            &base(),
        );
        assert!(p.has_password_field);
        assert!(p.doc.text_len() < MIN_TEXT);
    }

    #[test]
    fn decodes_a_gbk_page_by_its_meta_charset() {
        let html = "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=gbk\"></head><body><p>步骤一：打开画图</p></body></html>";
        let (bytes, _, _) = encoding_rs::GBK.encode(html);
        assert!(decode(&bytes, "text/html").contains("步骤一：打开画图"));
        assert!(decode("<p>ünïcode</p>".as_bytes(), "text/html; charset=utf-8").contains("ünïcode"));
    }

    #[test]
    fn drops_invisible_characters_inside_words() {
        let html = "<html><body><p>启用\u{201C}汇总行\u{200B}\u{200B}\u{201D}选项，\u{FEFF}然后求和 👩\u{200D}💻</p></body></html>";
        let p = parse(html, &url::Url::parse("https://support.example/zh-cn/a").unwrap());
        let text = p.doc.to_text();
        assert!(text.contains("\u{201C}汇总行\u{201D}"), "{text:?}");
        assert!(!text.contains('\u{200B}') && !text.contains('\u{FEFF}'));
        assert!(text.contains("👩\u{200D}💻"), "a joiner inside an emoji stays");
    }

    #[test]
    fn errors_name_no_address() {
        for e in [ReadError::Http(403), ReadError::Unreachable("reset".into()), ReadError::TimedOut("timed out".into()), ReadError::SignIn] {
            assert!(!e.to_string().contains("http"), "{e}");
            assert!(e.code().starts_with("tutorial_"));
        }
        assert_eq!(ReadError::Http(404).code(), "tutorial_not_found");
        assert_eq!(ReadError::Http(403).code(), "tutorial_refused");
        assert_eq!(ReadError::TimedOut("x".into()).code(), "tutorial_timeout");
    }

    #[test]
    fn a_browser_view_is_tried_only_where_a_browser_could_get_further() {
        // Lifewire's 402, CSDN's 521, a 403; and freedidi's script-only page (too little text).
        for e in [ReadError::Http(402), ReadError::Http(521), ReadError::Http(403), ReadError::TooLittleText] {
            assert!(browser_might_read(&e), "{e}");
        }
        // A missing page stays missing; a sign-in is the user's browser's job (plan 4.1); a
        // timeout would make the user wait twice.
        for e in [
            ReadError::Http(404),
            ReadError::Http(410),
            ReadError::Http(401),
            ReadError::SignIn,
            ReadError::Verification,
            ReadError::Unreachable("reset".into()),
            ReadError::TimedOut("timed out".into()),
            ReadError::TooLarge,
            ReadError::NotWebPage("application/zip".into()),
        ] {
            assert!(!browser_might_read(&e), "{e}");
        }
    }

    #[test]
    fn a_verification_page_is_known_by_its_title() {
        for t in ["请进行安全验证(Security Verification)", "Just a moment...", "Attention Required! | Cloudflare", "hCaptcha"] {
            assert!(is_verification(t), "{t}");
        }
        for t in ["电脑上文件夹如何压缩_CSDN博客", "How to Zip and Unzip Files on Windows 11", ""] {
            assert!(!is_verification(t), "{t}");
        }
    }

    #[test]
    fn a_page_the_browser_view_ran_is_checked_like_a_download() {
        let base = url::Url::parse("https://example.com/a").unwrap();
        let body = "<html><body><main><h1>Zip files</h1><p>".to_string() + &"Right-click the file. ".repeat(20) + "</p></main></body></html>";
        assert!(from_html(&body, "https://example.com/a", &base).is_ok());
        assert_eq!(from_html("<html><body><p>Loading</p></body></html>", "https://example.com/a", &base).err(), Some(ReadError::TooLittleText));
        let login = url::Url::parse("https://example.com/login?next=/a").unwrap();
        assert_eq!(from_html(&body, "https://example.com/a", &login).err(), Some(ReadError::SignIn));
    }

    /// Reads every saved page in NAVISUAL_TUTORIAL_PAGES (a folder of `.html` files, e.g. the
    /// test set's) and prints what the reader made of it.
    /// `cargo test --lib tutorial::web::tests::reads_saved_pages -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn reads_saved_pages() {
        let dir = std::env::var("NAVISUAL_TUTORIAL_PAGES").expect("NAVISUAL_TUTORIAL_PAGES");
        let show = std::env::var("NAVISUAL_TUTORIAL_SHOW").ok();
        let mut entries: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries.into_iter().filter(|p| p.extension().is_some_and(|e| e == "html")) {
            let bytes = std::fs::read(&p).unwrap();
            let html = decode(&bytes, "");
            let parsed = parse(&html, &base());
            let d = &parsed.doc;
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            let with_alt = d.images().filter(|i| i.alt.is_some()).count();
            println!(
                "{name:14} text {:6} | blocks {:4} | images {:3} ({with_alt} described) | password {} | title {:?}",
                d.text_len(),
                d.blocks.len(),
                d.images().count(),
                parsed.has_password_field,
                d.source.title.as_deref().map(|t| t.chars().take(50).collect::<String>())
            );
            if show.as_deref() == Some(name.as_str()) {
                println!("-----\n{}\n-----", d.to_text());
            }
        }
    }

    /// Live: `cargo test --lib tutorial::web::tests::reads_a_live_page -- --ignored --nocapture`
    /// with NAVISUAL_TUTORIAL_URL set.
    #[test]
    #[ignore]
    fn reads_a_live_page() {
        let url = std::env::var("NAVISUAL_TUTORIAL_URL")
            .unwrap_or_else(|_| "https://navisualguide.com/guides/orcaslicer-connect-printer-wifi/".into());
        let rt = tokio::runtime::Runtime::new().unwrap();
        match rt.block_on(read(&url)) {
            Ok(d) => println!(
                "title: {:?}\ntext: {} images: {}\n-----\n{}",
                d.source.title,
                d.text_len(),
                d.images().count(),
                d.to_text()
            ),
            Err(e) => println!("error: {e} ({})", e.code()),
        }
    }
}
