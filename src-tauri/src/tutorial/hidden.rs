//! A public page that refuses a plain download, read in a browser view nobody sees (plan 4.1).
//!
//! Lifewire answers a non-browser reader with HTTP 402, CSDN with a 521 and a script to run first,
//! freedidi with a script redirect. WebView2 is the Edge engine, so it gets the page a person
//! opening the link would get; nothing is disguised. The view:
//! - can call nothing in Navisual: no capability names its label (`capabilities/*.json` name
//!   `panel` and `overlay` only), and Tauri refuses IPC from a remote address no capability lists.
//!   The page comes back through WebView2's own `ExecuteScript`, not through a command;
//! - is InPrivate (`incognito`): it shares no cookies with the panel and keeps nothing;
//! - opens no new windows, downloads nothing, and follows only http(s) addresses;
//! - is never shown. A verification page (`web::is_verification`) is given `VERIFY_WAIT`, in
//!   case it is a script check that passes itself; one waiting for a person is handled like a
//!   sign-in (plan 4.1, founder 2026-12-07): the user opens it in their own browser, and the
//!   view is never shown to have them pass the check in Navisual;
//! - is destroyed when the read ends, whichever way it ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use super::web::{self, ReadError};
use super::TutorialDoc;

/// The whole read, from opening the view to the page's HTML. A challenge page (CSDN's) reloads
/// within a second or two; a page still not ready after this is not going to be.
const DEADLINE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(700);
const EVAL_TIMEOUT: Duration = Duration::from_secs(5);
/// The same cap as a download, in UTF-16 units rather than bytes; close enough for a cap.
const MAX_CHARS: usize = 4_000_000;
/// How long the page may take to hand its pictures back; most come from its own cache.
const PICTURE_WAIT: Duration = Duration::from_secs(10);
/// Text a page has once it has rendered something worth waiting for; below this it is still a
/// challenge or a spinner.
const SOME_TEXT: usize = 200;
/// How long a verification page may stay up before the view gives up on it.
const VERIFY_WAIT: Duration = Duration::from_secs(8);
/// A view that has not answered once by now was never made: on a Chengdu cloud desktop
/// (2026-12-11) WebView2 refused it at once (0x80010108, logged by Tauri, not returned by
/// `build`), and the user waited the whole deadline for nothing.
const NO_ANSWER: Duration = Duration::from_secs(8);

/// What the page looks like now: its load state, how much text it shows, where it ended up, its
/// title and its HTTP status.
const PROBE: &str = concat!(
    "({s: document.readyState, n: ((document.body && document.body.innerText) || '').length, ",
    "u: location.href, t: document.title, ",
    "c: ((performance.getEntriesByType('navigation')[0] || {}).responseStatus || 0)})"
);

#[derive(serde::Deserialize, Debug)]
struct Probe {
    s: String,
    n: usize,
    u: String,
    #[serde(default)]
    t: String,
    /// The HTTP status of the page now shown (0 when the engine does not say). The view renders
    /// an error page like any other: CSDN served a 404 page after its check on 2026-12-07, and the
    /// digest was paid to call it "not a tutorial".
    #[serde(default)]
    c: u16,
}


static NEXT: AtomicU32 = AtomicU32::new(1);

/// Destroys the view however the read ends, an early `?` included.
struct Closing(WebviewWindow);

impl Drop for Closing {
    fn drop(&mut self) {
        if let Err(e) = self.0.destroy() {
            log::warn!("[tutorial] hidden reader not closed: {e}");
        }
    }
}

/// The page as a document, and the pictures the view could hand back, by address.
pub async fn read(app: &AppHandle, address: &str) -> Result<(TutorialDoc, HashMap<String, Vec<u8>>), ReadError> {
    let url = url::Url::parse(address).map_err(|_| ReadError::NotWebPage("not an address".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ReadError::NotWebPage(url.scheme().to_string()));
    }
    let label = format!("tutorial-reader-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let started = Instant::now();
    let view = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(url))
        .title("Navisual tutorial reader")
        .visible(false)
        .focused(false)
        .skip_taskbar(true)
        .inner_size(1280.0, 900.0)
        .incognito(true)
        .devtools(false)
        .on_navigation(|u| matches!(u.scheme(), "http" | "https"))
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_download(|_, _| false)
        .build()
        .map_err(|e| ReadError::Unreachable(format!("browser view not opened: {e}")))?;
    let view = Closing(view);

    let mut last: Option<usize> = None;
    let mut verifying_since: Option<Instant> = None;
    let mut probes = 0u32;
    let mut seen: Option<Probe> = None;
    loop {
        tokio::time::sleep(POLL).await;
        probes += 1;
        match run_js::<Probe>(&view.0, PROBE).await {
            Ok(p) => {
                // Ready: loaded, some text, and the same amount as last time (still rendering
                // otherwise).
                let ready = p.s == "complete" && p.n >= SOME_TEXT && last == Some(p.n) && !web::is_verification(&p.t);
                last = Some(p.n);
                let verifying = web::is_verification(&p.t);
                seen = Some(p);
                if ready {
                    break;
                }
                // A script check passes itself within seconds; one still up after this waits for
                // a person, and the user is waiting too.
                match (verifying, verifying_since) {
                    (true, None) => verifying_since = Some(Instant::now()),
                    (true, Some(t)) if t.elapsed() > VERIFY_WAIT => break,
                    (false, _) => verifying_since = None,
                    _ => {}
                }
            }
            Err(e) => {
                log::debug!("[tutorial] hidden reader probe: {e}");
                if seen.is_none() && started.elapsed() > NO_ANSWER {
                    return Err(ReadError::Unreachable(format!(
                        "browser view never answered in {} ms: {e}",
                        started.elapsed().as_millis()
                    )));
                }
            }
        }
        if started.elapsed() > DEADLINE {
            break;
        }
    }
    if let Some(p) = seen.as_ref().filter(|p| web::is_verification(&p.t)) {
        log::info!(
            "[tutorial] hidden reader: still a verification page after {} ms ({} chars shown), not read",
            started.elapsed().as_millis(),
            p.n
        );
        return Err(ReadError::Verification);
    }
    if let Some(p) = seen.as_ref().filter(|p| p.c >= 400) {
        log::info!("[tutorial] hidden reader: the page shown is an HTTP {} page, not read", p.c);
        return Err(ReadError::Http(p.c));
    }
    let grab = format!("document.documentElement.outerHTML.slice(0, {MAX_CHARS})");
    let html: String = run_js(&view.0, &grab)
        .await
        .map_err(|e| ReadError::Unreachable(format!("browser view gave no page: {e}")))?;
    let final_url = seen
        .as_ref()
        .and_then(|p| url::Url::parse(&p.u).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .unwrap_or_else(|| url::Url::parse(address).expect("parsed above"));
    log::info!(
        "[tutorial] hidden reader: {} chars of page, {} chars of text shown, state {}, {} probes, {} ms",
        html.len(),
        seen.as_ref().map_or(0, |p| p.n),
        seen.as_ref().map_or("none", |p| p.s.as_str()),
        probes,
        started.elapsed().as_millis()
    );
    let doc = web::from_html(&html, address, &final_url)?;
    let pictures = take_pictures(&view.0, &doc).await;
    Ok((doc, pictures))
}

/// The page's pictures, from the view that already shows them, by address. The page fetches
/// each one itself (`fetch`, usually from the cache the page just filled) and hands it back as a
/// data URL; a picture the page may not read (another site's, without CORS) is left out, and
/// `images::read_pictures` downloads it as before. ExecuteScript does not wait for a promise, so
/// the fetches start, then are waited on, then are collected one at a time.
async fn take_pictures(view: &WebviewWindow, doc: &TutorialDoc) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    let urls: Vec<String> = doc
        .images()
        .take(super::images::MAX_PICTURES)
        .map(|i| i.url.clone())
        .filter(|u| u.starts_with("http"))
        .collect();
    if urls.is_empty() {
        return out;
    }
    let started = Instant::now();
    let list = serde_json::to_string(&urls).unwrap_or_else(|_| "[]".into());
    let start = format!(
        "(() => {{ const urls = {list}; const max = {max}; window.__nvPics = {{}}; \
         for (const u of urls) {{ \
           fetch(u, {{ credentials: 'include' }}) \
             .then(r => r.ok ? r.blob() : Promise.reject('HTTP ' + r.status)) \
             .then(b => b.size > max ? Promise.reject('too large') : new Promise((res, rej) => {{ \
               const f = new FileReader(); f.onload = () => res(f.result); f.onerror = () => rej('unreadable'); f.readAsDataURL(b); }})) \
             .then(d => {{ window.__nvPics[u] = d; }}, e => {{ window.__nvPics[u] = 'ERR ' + e; }}); \
         }} return urls.length; }})()",
        max = super::images::MAX_PICTURE_BYTES
    );
    if let Err(e) = run_js::<usize>(view, &start).await {
        log::info!("[tutorial] hidden reader: pictures not taken ({e})");
        return out;
    }
    let deadline = Instant::now() + PICTURE_WAIT;
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let done = run_js::<usize>(view, "Object.keys(window.__nvPics || {}).length").await.unwrap_or(0);
        if done >= urls.len() || Instant::now() > deadline {
            break;
        }
    }
    let mut refused = Vec::new();
    for u in &urls {
        let key = serde_json::to_string(u).unwrap_or_default();
        let got: String = run_js(view, &format!("(window.__nvPics || {{}})[{key}] || ''")).await.unwrap_or_default();
        match got.split_once(";base64,") {
            Some((head, data)) if head.starts_with("data:") => {
                use base64::Engine as _;
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                    out.insert(u.clone(), bytes);
                }
            }
            _ if got.starts_with("ERR ") => refused.push(got[4..].to_string()),
            _ => refused.push("not finished".into()),
        }
    }
    refused.sort();
    refused.dedup();
    log::info!(
        "[tutorial] hidden reader: {} of {} pictures taken from the page in {} ms{}",
        out.len(),
        urls.len(),
        started.elapsed().as_millis(),
        if refused.is_empty() { String::new() } else { format!(" (the rest: {})", refused.join(", ")) }
    );
    out
}

/// Run `js` in the view and read back its JSON-encoded result.
async fn run_js<T: serde::de::DeserializeOwned>(view: &WebviewWindow, js: &str) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
    let js = js.to_string();
    view.with_webview(move |wv| {
        use webview2_com::{CoTaskMemPWSTR, ExecuteScriptCompletedHandler};
        // Runs on the UI thread, where WebView2 wants every call; the completion comes back there.
        let core = match unsafe { wv.controller().CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(Err(format!("no webview: {e}")));
                return;
            }
        };
        let script = CoTaskMemPWSTR::from(js.as_str());
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |hr, result| {
            let _ = tx.send(hr.map(|_| result).map_err(|e| e.to_string()));
            Ok(())
        }));
        if let Err(e) = unsafe { core.ExecuteScript(*script.as_ref().as_pcwstr(), &handler) } {
            log::debug!("[tutorial] hidden reader ExecuteScript: {e}");
        }
    })
    .map_err(|e| e.to_string())?;
    let json = tokio::time::timeout(EVAL_TIMEOUT, rx)
        .await
        .map_err(|_| "no answer from the page".to_string())?
        .map_err(|_| "the page went away".to_string())??;
    serde_json::from_str(&json).map_err(|e| format!("unreadable answer ({} chars): {e}", json.len()))
}

