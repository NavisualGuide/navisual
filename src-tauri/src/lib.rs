// Copyright (c) 2024-2026 Jin Fu
// Licensed under the Functional Source License, Version 1.1 (Apache 2.0).
// See the LICENSE file in the root of this repository for complete details.

//! Navisual — Rust/Tauri backend entry point.

mod ai;
mod capture;
mod credvault;
mod held_keys;
mod jsonl_log;
mod last_click;
mod recycle;
mod locator;
mod overlay;
mod packs;
mod prompt_log;
mod server;
mod session_html;
mod session_export;
mod track;
mod tts;
mod tutorial;
// Replay harness for the reasoning-harness study. Test-only, and every entry point is
// #[ignore]d: a run spends real money on BYOK keys.
#[cfg(test)]
mod eval;

use ai::config::Config;
use ai::cost_tracker::CostTracker;
use ai::router::AiRouter;
use ai::session::{Session, SessionManager, SessionSummary, SESSION_HISTORY_KEEP};
use ai::types::{GuidanceStep};

use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex;
use tokio::time::Duration;

pub static APP_HANDLE: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

#[derive(serde::Serialize)]
struct CaptureResult {
    jpeg_base64: String,
    width: u32,
    height: u32,
    crop_rect: Option<capture::Rect>,
    bytes: usize,
    elapsed_ms: u128,
}

#[derive(Debug, Default)]
struct GuidanceState {
    session_id: Option<String>,
    steps: Vec<GuidanceStep>,
    state_summary: String,
    needs_input: bool,
    provider: String,
    /// Capture rect from the most recent guide() call — stored so next_step()
    /// can confine the visual grid overlay to the same app window.
    capture_rect: Option<capture::Rect>,
    /// The pointer each step of the current answer got, by its index in `steps` (None: missed,
    /// or not shown yet). A step reads the one before it as where the work is when a dialog is
    /// in front and the model gave it no box (`LocateOptions::prev_pointer`).
    step_pointers: Vec<Option<capture::Rect>>,
    /// Raw HWND (as usize) of the target app window discovered on first guide().
    /// Reused on every subsequent call so the program never loses track of the
    /// target even after git dialogs, credential prompts, or other transient
    /// windows pop above it in z-order.
    target_hwnd: Option<usize>,
    /// User-explicitly pinned window (via the target-picker dropdown). Survives
    /// new tasks; only cleared by `unpin_target_window` or when the window closes.
    pinned_hwnd: Option<usize>,
    /// The hwnd most recently announced with a boundary flash, from ANY of the
    /// four call sites (auto-detect refresh, guide, correction, explicit pin) —
    /// lets `refresh_active_window` flash only when the auto-followed target
    /// actually changes, not on every passive z-order/foreground event.
    last_announced_hwnd: Option<usize>,
    /// User-selected "Entire desktop" target (via the target-picker dropdown).
    /// When true, every capture path (guide / correction) grabs the whole virtual
    /// desktop instead of a single window. A deliberate, sticky user choice —
    /// the AI can no longer request full-screen on its own. Mutually exclusive
    /// with `pinned_hwnd`; survives new tasks like a pin.
    full_screen_mode: bool,
    /// When `full_screen_mode` is set, the specific monitor the user chose to share
    /// (its virtual-desktop rect). `None` = the whole stitched virtual desktop — used
    /// only on single-monitor systems; with 2+ monitors the picker requires choosing a
    /// single screen (a stitched multi-monitor capture is downscaled to uselessness).
    full_screen_monitor: Option<capture::Rect>,
    /// v0.7 Workstream S — the Structured-Context element snapshot enumerated at the
    /// most recent AI-capture (the [Screen Elements] list the AI saw). Stored beside
    /// the capture state so `next_step`'s locates resolve `target_element_id` against
    /// the SAME list; replaced (or cleared) on every guide/correction capture.
    context_elements: Option<std::sync::Arc<Vec<locator::ContextElement>>>,
    /// Training-data join key (llm-finetuning-eval.md §5b): the UUID of the most
    /// recent AI request. `next_step` attributes its locate traces to this (the
    /// request whose response produced the steps it's advancing through); each new
    /// guide/correction request reads it as `prev_request_id` (chaining
    /// rejected→chosen correction pairs) before replacing it with its own.
    request_id: Option<String>,
    /// ✗ Wrong on the screen the user is stuck on: every step rejected since the session last
    /// moved on. Quoted in the next correction and checked against its answer, so a rejected
    /// step is not offered again. Cleared when the user advances, on a new task and on a new
    /// session.
    rejected_steps: Vec<crate::ai::prompts::RejectedStep>,
    /// Flow A: candidate boxes currently on screen awaiting state-readback
    /// resolution (the user's next click in the app is the answer). Armed by
    /// `retry_locate` when it shows 2+ candidates; resolved (label banked to the
    /// local training mirror) or expired at the next backend event.
    pending_candidates: Option<locator::candidates::PendingCandidates>,
    /// Session-sticky language SAMPLE — the user's last substantial message (see
    /// `prompts::is_language_sample`), persisted across machine `[User completed:]` turns so the
    /// reply language follows what the user last wrote, in EITHER direction: into a non-Latin
    /// language ("请说中文") and back out again ("please speak English."). Recomputed on each new
    /// task; updated on any reply that is itself a language sample; a short ack ("ok") leaves it
    /// unchanged. `None` → defer to the current request text (`prompts::reply_language_directive`).
    reply_lang_sample: Option<String>,
}

/// S.1 — enumerate the Structured-Context element snapshot for the captured window.
/// Runs on a blocking thread right after the AI capture (same freshness contract as
/// the screenshot); every skip (framework `Other`, over-cap, over-budget, zero
/// elements) is logged with its reason and yields `None` → no prompt block, no
/// Pass 0.5 (Decision 4: skip the whole block, never truncate).
/// Diagnostic prefix for every `[context]` line — the fields needed to root-cause the
/// intermittent enumeration timeouts (locator-testing.md item 0b). The trigger is unexplained:
/// cold start, Navigation-pane thumbnails and document state are all disproved, while the same
/// Word flips between 346-513 ms and >1500 ms across sessions. The leading hypothesis is COM
/// **apartment poisoning of tokio's pooled blocking threads** — `enumerate_context_snapshot`
/// runs under `spawn_blocking`, `UIAutomation::new()` requires MTA, and the Office COM adapter
/// (which Word requests exercise) treats a "wrong mode" `CoInitializeEx` as benign without
/// verifying the pre-existing apartment actually *is* MTA. If the thread is STA, every UIA call
/// on it is cross-apartment marshalled — and which pooled thread a task lands on is arbitrary,
/// which is exactly the observed intermittency. This class already bit this code once
/// (2026-07-18 STA bug, `58b9f8f`).
///
/// So: log the app (attribution — the old lines never said *which* window was skipped), the
/// thread id and its apartment (tests the hypothesis directly), and whether keep-warm holds a
/// live AT subscription on the same window (the secondary hypothesis — an AT subscription can
/// itself slow the provider it is attached to). Cheap: three trivial Win32/COM calls, off the
/// per-frame path.
#[cfg(windows)]
fn context_diag(hwnd: usize) -> String {
    use windows::Win32::System::Com::{CoGetApartmentType, APTTYPE, APTTYPEQUALIFIER};
    use windows::Win32::System::Threading::GetCurrentThreadId;

    let app = crate::capture::exe_stem_for_hwnd(hwnd).unwrap_or_else(|| "?".into());
    let tid = unsafe { GetCurrentThreadId() };
    let apt = unsafe {
        let mut t = APTTYPE::default();
        let mut q = APTTYPEQUALIFIER::default();
        match CoGetApartmentType(&mut t, &mut q) {
            Ok(()) => match t.0 {
                0 => "STA",
                1 => "MTA",
                2 => "NA",
                3 => "MAINSTA",
                _ => "?",
            },
            // CO_E_NOTINITIALIZED — this thread has no apartment yet, which is itself
            // interesting: the enumeration is about to initialize one.
            Err(_) => "none",
        }
    };
    let warm = match locator::keepwarm::warmed_hwnd() {
        Some(w) if w == hwnd => "warm:self",
        Some(_) => "warm:other",
        None => "warm:no",
    };
    format!("app={app} tid={tid} apt={apt} {warm}")
}

#[cfg(windows)]
fn enumerate_context_snapshot(hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    let started = std::time::Instant::now();
    let diag = context_diag(hwnd);
    match locator::a11y::enumerate_context_elements(hwnd) {
        Ok(els) if els.is_empty() => {
            log::info!(
                "[context] skipped: zero elements after {} ms | {diag}",
                started.elapsed().as_millis()
            );
            None
        }
        Ok(els) => {
            log::info!(
                "[context] {} elements enumerated in {} ms | {diag}",
                els.len(),
                started.elapsed().as_millis()
            );
            Some(els)
        }
        Err(reason) => {
            log::info!(
                "[context] skipped: {reason} after {} ms | {diag}",
                started.elapsed().as_millis()
            );
            None
        }
    }
}

#[cfg(not(windows))]
fn enumerate_context_snapshot(_hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    None
}

// ---------------------------------------------------------------------------------------
// Snapshot cache (locator-testing.md §I.5 item 0c)
// ---------------------------------------------------------------------------------------
//
// Enumeration is not slow so much as *unreliably* slow: on one Word window the identical query
// returned an identical 148-element result in anywhere from 452 ms to 3,731 ms, roughly half the
// attempts past any budget a request can afford. Tuning the budget cannot fix a spread like that
// (measured bimodal, with a gap around 1.5-2.1 s), so this moves the cost off the critical path
// instead of trying to shrink it.
//
// The cache does NOT make an update cheaper — a refresh costs exactly what a build costs. It buys
// **availability**: the ~50% of requests that currently burn 2-3.7 s and then ship no element list
// at all now ship one. The comparison is a slightly-old list versus *no* list, not versus a
// perfect one, and the floor is the status quo: a stale entry fails Pass 0.5's positional
// verification and falls through to the four-pass pipeline exactly as an absent block does.
//
// Sized against real usage (774 consecutive request pairs, 212 sessions): the 5th-percentile gap
// between requests is 10.1 s and **no** gap is under 4 s, while the worst enumeration ever
// measured is 3.7 s — so a background refresh always lands before it is needed.
//
// Staleness is real and is why invalidation is load-bearing rather than a nicety: across 593
// consecutive pairs the previous snapshot was *identical* 40.8% of the time and 0.934 overlapping
// at the median, but about a quarter of pairs differed by more than half. Those large changes are
// mostly caused by the user performing the step we just asked for, which is why the post-step
// trigger matters most, and why the block-signature check below exists as a content-based
// backstop that needs no cooperation from the provider.
#[cfg(windows)]
mod context_cache {
    use super::locator::ContextElement;
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

    /// Backstop only. With a background refresh on every serve, entries stay fresh on their own;
    /// this bounds the first request after a long idle, where the world may have moved on.
    const TTL: Duration = Duration::from_secs(120);
    /// Windows kept. Small on purpose — a session works in one or two apps, and a stale entry for
    /// an app the user left is worth nothing.
    const MAX_ENTRIES: usize = 4;

    pub(super) struct Cached {
        pub elements: Arc<Vec<ContextElement>>,
        pub captured_at: Instant,
        /// Autopilot block signature of the target window at capture time, when one could be
        /// taken. `None` disables the content check for that entry (fail-open to the TTL).
        pub sig: Option<Vec<u8>>,
        /// What the enumeration that produced this entry actually cost. Serving is gated on
        /// it: see `CACHE_MIN_COST_MS`.
        pub cost_ms: u128,
        /// (pid, class name) of the window when the snapshot was taken.
        ///
        /// An `HWND` is a **reusable** OS handle: close a window and Windows may hand the same
        /// value to an unrelated one. Keyed on hwnd alone, this cache could then answer with a
        /// different application's element list — and that is worse than a wrong pointer,
        /// because the list also feeds the *prompt*, so the model would describe an app the
        /// user is not looking at. Two cheap syscalls make the entry self-identifying.
        pub identity: (u32, String),
    }

    fn map() -> &'static parking_lot::Mutex<HashMap<usize, Cached>> {
        static M: OnceLock<parking_lot::Mutex<HashMap<usize, Cached>>> = OnceLock::new();
        M.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
    }

    /// (pid, class) for a window, or `None` if it has gone away. Cheap: two syscalls, no COM.
    pub(super) fn identity_of(hwnd: usize) -> Option<(u32, String)> {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetWindowThreadProcessId, IsWindow,
        };
        let h = HWND(hwnd as *mut std::ffi::c_void);
        unsafe {
            if !IsWindow(Some(h)).as_bool() {
                return None;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let mut buf = [0u16; 64];
            let n = GetClassNameW(h, &mut buf);
            let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            Some((pid, class))
        }
    }

    pub(super) fn store(
        hwnd: usize,
        elements: Vec<ContextElement>,
        sig: Option<Vec<u8>>,
        cost_ms: u128,
    ) {
        let mut m = map().lock();
        if m.len() >= MAX_ENTRIES && !m.contains_key(&hwnd) {
            // Evict the oldest rather than clearing: two-app workflows are common.
            let oldest = m.iter().min_by_key(|(_, c)| c.captured_at).map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                m.remove(&oldest);
            }
        }
        let Some(identity) = identity_of(hwnd) else {
            return; // window already gone — nothing worth banking
        };
        // Starved-read guard (2026-08-15 evening, from a live session): Word's lazy tree makes
        // the materialising walk itself intermittent — the same window yielded 107 elements at
        // one read and 20 at the next, and the 20 OVERWROTE the 107, so the only cache hit of
        // the session served the starved list. A read less than half the size of a still-fresh
        // richer bank for the same window identity is treated as a failed read, not a real UI
        // collapse: real collapses replace the window (identity guard) or drift the signature
        // past the serve gates. The richer entry keeps its own honest age and signature.
        if let Some(old) = m.get(&hwnd) {
            if old.identity == identity
                && old.captured_at.elapsed() <= TTL
                && elements.len() * 2 < old.elements.len()
            {
                log::info!(
                    "[context] bank kept: new read has {} elements vs {} banked — keeping the richer one",
                    elements.len(),
                    old.elements.len()
                );
                return;
            }
        }
        m.insert(
            hwnd,
            Cached {
                elements: Arc::new(elements),
                captured_at: Instant::now(),
                sig,
                cost_ms,
                identity,
            },
        );
    }

    /// (elements, signature at capture, age in seconds, what the enumeration cost).
    pub(super) type Peeked = (Arc<Vec<ContextElement>>, Option<Vec<u8>>, u64, u128);

    /// Returns the entry only if it is still within TTL **and still describes the same window**.
    /// The caller applies the content check, because taking a fresh signature costs a capture
    /// and is not worth doing under this lock.
    pub(super) fn peek(hwnd: usize) -> Option<Peeked> {
        let mut m = map().lock();
        let c = m.get(&hwnd)?;
        let age = c.captured_at.elapsed();
        if age > TTL {
            return None;
        }
        // Handle reuse: the window this entry was taken from may have closed, and the value may
        // now belong to something else entirely. Drop rather than merely refuse, so a recycled
        // handle cannot keep answering until its TTL runs out.
        match identity_of(hwnd) {
            Some(now) if now == c.identity => {}
            _ => {
                log::info!("[context] cache dropped: hwnd {hwnd:#x} is no longer the same window");
                m.remove(&hwnd);
                return None;
            }
        }
        let c = m.get(&hwnd)?;
        Some((c.elements.clone(), c.sig.clone(), age.as_secs(), c.cost_ms))
    }

    /// Whether the user clicked in the guided app after this window's list was taken. A click
    /// can flip a control's state while hardly moving a pixel: L1, 2026-10-12, Word's "Link to
    /// Previous" was switched off, five cells changed, and the cached list -- 11 s old -- told
    /// the model it was still ON, three runs in a row.
    pub(super) fn clicked_since_capture(hwnd: usize) -> bool {
        let m = map().lock();
        match (m.get(&hwnd), crate::last_click::last_click_at()) {
            (Some(c), Some(at)) => at > c.captured_at,
            _ => false,
        }
    }

    /// Drop a window's entry — the UI is known to have moved (a step was executed, the window
    /// was resized, the structure changed).
    pub(super) fn invalidate(hwnd: usize) {
        map().lock().remove(&hwnd);
    }

    pub(super) fn invalidate_all() {
        map().lock().clear();
    }

    #[cfg(test)]
    pub(super) fn len() -> usize {
        map().lock().len()
    }

    /// Store under an arbitrary key while borrowing a live window's identity, so the eviction
    /// policy can be tested without the identity guard rejecting synthetic handles.
    #[cfg(test)]
    pub(super) fn store_for_test(
        key: usize,
        elements: Vec<ContextElement>,
        cost_ms: u128,
        identity_from: usize,
    ) {
        let Some(identity) = identity_of(identity_from) else {
            return;
        };
        let mut m = map().lock();
        if m.len() >= MAX_ENTRIES && !m.contains_key(&key) {
            let oldest = m.iter().min_by_key(|(_, c)| c.captured_at).map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                m.remove(&oldest);
            }
        }
        m.insert(
            key,
            Cached {
                elements: Arc::new(elements),
                captured_at: Instant::now(),
                sig: None,
                cost_ms,
                identity,
            },
        );
    }
}

/// How far the target window's block signature may drift before a cached snapshot is refused.
/// Deliberately tighter than `AUTOPILOT_MIN_CELLS` (which asks "did something happen worth
/// re-querying the AI about?"): here the question is "is this element list still a fair
/// description of the screen?", and the cost of being wrong is a list that describes a UI the
/// user is no longer looking at.
///
/// 8 → 12 (2026-08-16): a live session logged refusals at 9/9/9/10 cells — caret-blink and
/// cursor-churn scale, each costing a full fresh enumeration for a list the 593-pair overlap
/// measurement (0.934 median at any drift) says would have served fine. Real state changes in
/// the same log measured 18–120 cells, comfortably above 12.
#[cfg(windows)]
const CACHE_SIG_MAX_CELLS: u32 = 12;

// Autopilot asks "did something happen worth re-querying the AI about?"; the cache asks "is this
// element list still a fair description of the screen?". The second question must stay the more
// conservative of the two — otherwise we would serve a cached list for a screen that Autopilot
// already considers changed. Enforced at compile time so the two cannot drift apart silently.
#[cfg(windows)]
const _: () = assert!(CACHE_SIG_MAX_CELLS < AUTOPILOT_MIN_CELLS);

/// Only cache windows where enumerating is expensive enough to be worth avoiding.
///
/// Serving a cached list is **not free**: the content check below costs a downscaled capture,
/// measured live at ~300 ms. On a window that enumerates in 66 ms (VS Code) or 129 ms
/// (Notepad++) the cache would therefore make things *worse* — a slower, staler answer than
/// simply asking. The production log agrees about where the problem is: every app measured
/// except Word already gets its element list on 100 % of requests, at a p90 under 350 ms.
///
/// 300 ms sits above every healthy app measured and far below Word's bad mode (2–3.7 s).
#[cfg(windows)]
const CACHE_MIN_COST_MS: u128 = 300;

/// Invalidate any cached element list for a window whose UI we have reason to believe moved.
#[cfg(windows)]
fn context_cache_invalidate(hwnd: usize) {
    context_cache::invalidate(hwnd);
}

#[cfg(not(windows))]
fn context_cache_invalidate(_hwnd: usize) {}

/// Take a snapshot for `hwnd` in the background and bank it, without anyone waiting on it.
/// Used to warm on focus change and to refresh behind a cache hit. Never stacks: the drain
/// flag refuses a second enumeration while one is outstanding.
///
/// **Plain `std::thread`, deliberately — NOT `tokio::task::spawn_blocking`.** The focus-warm
/// caller is `refresh_active_window`, which runs on the win-tracker thread: an ordinary OS
/// thread pumping Win32 messages, with no Tokio runtime entered. `spawn_blocking` there panics
/// with "there is no reactor running", and because it happens inside a `SetWinEventHook`
/// callback that cannot unwind, the panic **aborts the process** (`STATUS_STACK_BUFFER_OVERRUN`)
/// rather than being caught — a hard startup crash, and exactly the same shape as the
/// `try_state` bug fixed in v0.7.6. A one-shot blocking COM enumeration needs no runtime, so a
/// plain thread is both correct and sufficient here. (`enumerate_context_snapshot_bounded` still
/// uses `spawn_blocking`: it is `async`, so it always has a runtime.)
#[cfg(windows)]
fn context_cache_refresh_in_background(hwnd: usize) {
    if locator::a11y::context_is_inflight(hwnd) {
        return;
    }
    std::thread::spawn(move || {
        let drain = locator::a11y::context_begin_inflight(hwnd);
        let _drain = drain;
        let started = std::time::Instant::now();
        match enumerate_context_snapshot(hwnd) {
            Some(els) => {
                let cost = started.elapsed().as_millis();
                let sig = screen_sig_of_screen(Some(hwnd));
                log::info!(
                    "[context] background refresh banked {} elements ({cost} ms)",
                    els.len()
                );
                context_cache::store(hwnd, els, sig, cost);
                locator::a11y::context_window_mark_fast(hwnd);
            }
            None => locator::a11y::context_window_mark_slow(hwnd),
        }
    });
}

#[cfg(not(windows))]
fn context_cache_refresh_in_background(_hwnd: usize) {}

/// Loose drift gate for the TIMEOUT-fallback serve only. The strict gate
/// (`CACHE_SIG_MAX_CELLS` = 8) answers "is the screen identical enough to skip enumerating at
/// all?"; this one answers "we already failed to enumerate — is the banked list still worth
/// more than nothing?". Measured drifts from a live session: a menu closing moved 14 cells, a
/// ribbon-tab switch 86–126. 64 serves through menu-scale churn while still refusing a
/// tab-switch, whose element set genuinely differs.
#[cfg(windows)]
const CACHE_TIMEOUT_SIG_MAX_CELLS: u32 = 64;

/// Timeout fallback: serve the banked list under the loose gate. Runs only after a full
/// enumeration attempt already burned the outer net, so its ~300 ms signature capture is
/// noise by the time it is paid.
#[cfg(windows)]
fn context_cache_take_on_timeout(hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    let (elements, stored_sig, age_secs, _cost) = context_cache::peek(hwnd)?;
    let stored_sig = stored_sig?;
    let now_sig = screen_sig_of_screen(Some(hwnd))?;
    let moved = changed_cells(&stored_sig, &now_sig);
    if moved > CACHE_TIMEOUT_SIG_MAX_CELLS {
        log::info!(
            "[context] timeout fallback refused: screen moved {moved} cells since capture \
             (max {CACHE_TIMEOUT_SIG_MAX_CELLS}) | {}",
            context_diag(hwnd)
        );
        return None;
    }
    let mut elements = (*elements).clone();
    // A click since the list was taken may have changed what the states say. The positions
    // are still worth serving after a timeout; a state that may be wrong is not -- none at all
    // tells the model to look, a stale one tells it the opposite of the screen.
    let stale_states = context_cache::clicked_since_capture(hwnd);
    if stale_states {
        for e in &mut elements {
            e.state = None;
        }
    }
    log::info!(
        "[context] timeout fallback served: {} elements, {age_secs}s old, {moved} cells moved{} | {}",
        elements.len(),
        if stale_states { ", states dropped (clicked since)" } else { "" },
        context_diag(hwnd)
    );
    Some(elements)
}

#[cfg(not(windows))]
fn context_cache_take_on_timeout(_hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    None
}

/// A cached list is served only if it is both recent enough (TTL, inside `peek`) and still a
/// fair description of what is on screen.
///
/// The content check is the load-bearing half. `StructureChanged` cannot be trusted on its own —
/// provider unreliability on exactly that event is the reason `keepwarm` exists — so this
/// compares the target window's current block signature against the one taken when the snapshot
/// was captured. It costs one downscaled capture (the same machinery Autopilot already runs at
/// 2 Hz) against an enumeration that may cost seconds.
///
/// Fails **open to enumerating**, never open to serving: if no signature can be taken now, or
/// none was stored, the entry is refused and the normal path runs. A wrong refusal costs the
/// status quo; a wrong acceptance ships a list describing a screen the user has left.
#[cfg(windows)]
fn context_cache_take_if_valid(hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    let (elements, stored_sig, age_secs, cost_ms) = context_cache::peek(hwnd)?;
    // Only windows where enumerating actually hurts. Serving the cache is not free — the
    // content check costs a downscaled capture, measured at ~300 ms — so on a window that
    // enumerates in 66 ms (VS Code) or 129 ms (Notepad++) the cache would be a *regression*,
    // trading a fast fresh answer for a slower stale one. Measured availability says the same
    // thing: every app in the log except Word already gets its list 100 % of the time.
    //
    // Behavioural and self-tuning, like every other gate here: the threshold is compared
    // against what this window's own last enumeration cost, so no app is named anywhere.
    if cost_ms < CACHE_MIN_COST_MS {
        return None;
    }
    let stored_sig = stored_sig?;
    let now_sig = screen_sig_of_screen(Some(hwnd))?;
    let moved = changed_cells(&stored_sig, &now_sig);
    if moved > CACHE_SIG_MAX_CELLS {
        log::info!(
            "[context] cache refused: screen moved {moved} cells since capture (max {CACHE_SIG_MAX_CELLS}), \
             re-enumerating | {}",
            context_diag(hwnd)
        );
        context_cache::invalidate(hwnd);
        return None;
    }
    // Kept, not invalidated: if the fresh enumeration times out, the fallback still serves the
    // positions, without the states.
    if context_cache::clicked_since_capture(hwnd) {
        log::info!(
            "[context] cache refused: the user clicked in the app after this list was taken ({moved} cells moved), re-enumerating | {}",
            context_diag(hwnd)
        );
        return None;
    }
    log::info!(
        "[context] cache hit: {} elements, {age_secs}s old, {moved} cells moved | {}",
        elements.len(),
        context_diag(hwnd)
    );
    Some((*elements).clone())
}

#[cfg(not(windows))]
fn context_cache_take_if_valid(_hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    None
}

/// S.1 adaptive skip (2026-07-07) — wraps `enumerate_context_snapshot` with a real
/// wall-clock bound. `CONTEXT_BUDGET_MS` alone can't do this: it's checked only after the
/// blocking `find_all_build_cache` call already returned, so on a window like Lightroom
/// Classic (measured 2.2-5.7s per call — see `locator-testing.md` §0) every request pays
/// the full cost regardless of what that constant is set to. This wraps the call in a
/// timeout matching the same budget, so the *caller* never waits longer than that; if a
/// window trips the timeout enough times in a row, `context_window_is_slow` skips it
/// outright on later calls — no window class, no app identity, purely behavioural, so it
/// adapts to any app with this pathology instead of needing a per-app hardcoded check.
/// The abandoned blocking task keeps running to completion on its own thread regardless
/// (COM calls can't be cancelled) — accepted cost, paid once or twice per window per
/// session rather than on every single request.
#[cfg(windows)]
async fn enumerate_context_snapshot_bounded(hwnd: usize) -> Option<Vec<locator::ContextElement>> {
    // Gated windows are RETRIED periodically rather than written off. The old code returned
    // here unconditionally, which meant `context_window_mark_fast` below was unreachable and a
    // window that timed out twice could never be re-measured — so a *transiently* slow window
    // (Word, measured) lost Structured-Context for the entire session. See `context_window_gate`.
    // Never stack enumerations on the same window. An abandoned call keeps running, and a
    // running call measurably slows the next one (1.9x with 3 outstanding) — which is what
    // turns a single timeout into a cascade that only ends when the process dies. Checked
    // BEFORE the strike gate, because the gate's own recovery probes were adding to the pile.
    // Serve a still-valid cached list immediately and refresh behind it. This is the whole
    // point of the cache: not a faster update (there isn't one) but paying the cost off the
    // critical path, so a request that would have shipped nothing ships a list.
    if let Some(cached) = context_cache_take_if_valid(hwnd) {
        context_cache_refresh_in_background(hwnd);
        return Some(cached);
    }

    if locator::a11y::context_is_inflight(hwnd) {
        // No usable cache AND a call already outstanding. Still refuse to stack — an abandoned
        // enumeration keeps running and measurably slows the next one (1.9x with 3 in flight),
        // which is the cascade that made Word unusable for days.
        log::info!(
            "[context] skipped: a previous enumeration is still running — starting another \
             would queue behind it and make both slower | {}",
            context_diag(hwnd)
        );
        return None;
    }
    match locator::a11y::context_window_gate(hwnd) {
        locator::a11y::ContextGate::Enumerate => {}
        locator::a11y::ContextGate::Probe => {
            log::info!("[context] gated window — letting one probe through to test recovery");
        }
        locator::a11y::ContextGate::Skip { next_probe_in } => {
            log::info!(
                "[context] skipped: window gated as slow (next probe in {next_probe_in} requests) | {}",
                context_diag(hwnd)
            );
            return None;
        }
    }
    // This outer timeout is only the uninterruptible-COM safety net — the inner
    // `enumerate_context_elements` enforces its own per-pass budget, but can only check it
    // *after* a blocking COM call returns, so a call that never returns needs this.
    //
    // The net is deliberately LARGER than the inner budget (changed 2026-08-15, evening). A
    // lazy-tree window needs bulk + the materialising walk rescue, measured live at
    // 2.4–3.5 s end to end — and with the net at the old 1,500 ms, every one of those
    // enumerations completed *after* the caller stopped waiting: an 80–107-element list was
    // built, banked, and never sent, request after request ("it was better initially but
    // after several steps no more hit selection"). Waiting ~3 s for selection-grade grounding
    // is the right trade against the multi-second AI call that follows; fast windows are
    // unaffected (they return in well under a second), and a genuinely hung window still
    // falls through here and is handled by the strike gate on unproductive completions.
    let budget = std::time::Duration::from_millis(CONTEXT_NET_BUDGET_MS);
    // The guard moves INTO the closure, so the flag clears when the COM call really returns —
    // not when the timeout below stops waiting for it. That distinction is the entire point.
    let drain = locator::a11y::context_begin_inflight(hwnd);
    match tokio::time::timeout(
        budget,
        tokio::task::spawn_blocking(move || {
            let _drain = drain;
            // Bank EVERY completed enumeration, including one whose caller has already given
            // up waiting. The closure has to do this itself: on timeout the `JoinHandle` is
            // dropped and the task's return value is lost, so a value returned from here after
            // the deadline would simply vanish — which is what used to happen, and is why a
            // 3 s enumeration produced nothing at all.
            let started = std::time::Instant::now();
            let got = enumerate_context_snapshot(hwnd);
            match got.as_ref() {
                Some(els) => {
                    let cost = started.elapsed().as_millis();
                    let sig = screen_sig_of_screen(Some(hwnd));
                    context_cache::store(hwnd, els.clone(), sig, cost);
                    // Productive, however long it took — clear any strikes. See the gate note
                    // below for why duration is no longer what the gate judges.
                    locator::a11y::context_window_mark_fast(hwnd);
                }
                None => locator::a11y::context_window_mark_slow(hwnd),
            }
            got
        }),
    )
    .await
    {
        // Strike bookkeeping now happens inside the closure, where the *outcome* is known.
        Ok(Ok(result)) => result,
        Ok(Err(_join_error)) => None,
        Err(_timed_out) => {
            // `context_diag` here runs on the *caller's* thread, not the abandoned blocking
            // one, so `tid`/`apt` describe the waiter rather than the worker. That is still
            // the useful pairing: compare it against the `tid`/`apt` logged from inside
            // `enumerate_context_snapshot` on the requests that DID complete.
            // NO strike here (changed 2026-08-15). A timeout says the call was slow; it says
            // nothing about whether this window can produce a usable list, and those are the
            // two cases the gate must not confuse.
            //
            // The gate exists for Lightroom Classic, whose ~370 nodes are all `Pane` — the
            // control-view filter can only ever return EMPTY, so enumerating is pure cost
            // forever. Word is the opposite: 147 elements every time, just slowly (452-3,731 ms
            // for an identical result). Striking on duration gated Word after two slow calls
            // even though every one of them was productive, and being gated then blocked the
            // very enumeration the cache needed to refill — so one hit was followed by nothing.
            // Reported from a live session: "only 1 hit_selection, then Word was gated".
            //
            // The abandoned call is still running and still banks its result on completion, and
            // *that* is where the strike decision now lives: productive clears, unproductive
            // strikes. Slow-but-productive is exactly what the cache was built to absorb.
            log::info!(
                "[context] skipped: enumeration exceeded {} ms wall-clock, abandoning (still finishing in the background, will bank its result) | {}",
                budget.as_millis(),
                context_diag(hwnd)
            );
            // Timeout fallback: a recent banked list under the LOOSE drift gate. This is the
            // user's original design — "send the structured context at budget timeout, partial
            // or full" — and by this point the choice is between a slightly-old list and no
            // list at all, which the 593-pair overlap measurement already settled (0.934 median
            // overlap; a stale entry fails positional verification and falls through, so the
            // floor is the status quo). The strict 8-cell gate stays on the serve-AHEAD path;
            // it exists to answer a different question ("is this identical enough to skip
            // enumerating fresh?").
            context_cache_take_on_timeout(hwnd)
        }
    }
}

/// Outer wall-clock net for one enumeration attempt, covering bulk + the walk rescue.
/// Sized from live measurement: rescue-complete enumerations on a lazy Word run 2.4–3.5 s,
/// so 4 s captures effectively all of them; the old 1,500 ms net abandoned every single one
/// after the work was already done. Bounded worst case: a hung window costs one wait of this
/// length per attempt until the strike gate (unproductive completions) removes it.
#[cfg(windows)]
const CONTEXT_NET_BUDGET_MS: u64 = 4_000;

#[cfg(not(windows))]
async fn enumerate_context_snapshot_bounded(
    _hwnd: usize,
) -> Option<Vec<locator::ContextElement>> {
    None
}

/// Shared app state.
struct AppState {
    ai_router: Mutex<AiRouter>,
    guidance: parking_lot::Mutex<GuidanceState>,
    tts: tts::TtsEngine,
    tracker: track::WindowTracker,
    /// Last non-None overlay emitted — used by restore_overlay to bring it back after Clear.
    last_overlay: parking_lot::Mutex<Option<LastOverlay>>,
    /// Resolved path to the .env settings file — always writable (app data dir).
    env_path: PathBuf,
    /// Path to the Supabase session JSON file.
    supabase_session_path: PathBuf,
    /// Provider-independent Supabase session for account management (sign in,
    /// sign out, get_account_info, etc.). Lives here — not inside the AI
    /// client — so account commands work regardless of which `API_PROVIDER`
    /// is active.  The `ManagedClient`'s own session is kept in sync for
    /// relay requests.
    supabase_session: Mutex<Option<server::SupabaseSession>>,
    /// Anchored block-diff signature (SIG_DIM×SIG_DIM luma) for Autopilot screen-change polling —
    /// the screen the AI last guided against. Compared per-cell against each poll; not the drifting
    /// per-poll baseline of the pre-anchor design.
    screen_sig: parking_lot::Mutex<Option<Vec<u8>>>,
    /// The AI-image JPEG of each recent request in this task, keyed by request id, newest
    /// last, at most `FULL_SHOTS_KEPT`. Held in RAM only — never written to disk — so a
    /// thumbnail in the panel opens ITS OWN screenshot. It used to be one slot that every
    /// request overwrote, so any earlier thumbnail enlarged to the newest picture (founder,
    /// 2026-10-25). Cleared on new task / on quit.
    chat_full_jpegs: parking_lot::Mutex<std::collections::VecDeque<(String, Vec<u8>)>>,
    /// Nav-Packs loaded at startup (bundled + user). Read-only after load; the active pack
    /// for the focused window injects app-specific guidance + shortcuts into the prompt.
    packs: packs::PackRegistry,
    /// H7b: the learned per-app guides, kept current from what the user is guided through
    /// (`packs::learn`). Written back to `packs\learned\<exe>\guide.md` on every change.
    learned: parking_lot::Mutex<packs::learn::Learned>,
    /// The newest click (`last_click` gen) the learned guide has been shown.
    learned_click_gen: std::sync::atomic::AtomicU64,
    /// Session-export ring buffer (`session-export-design.md` §3.1) — the last 30
    /// steps of conversation, held in memory and never written unless the user
    /// exports. Always on, so "that one was worth keeping" stays a decision you can
    /// make afterwards instead of one you have to predict.
    export: parking_lot::Mutex<session_export::ExportBuffer>,
    /// Where the last export was written. §9.0: start from a default, then remember
    /// — deliberately internal state rather than a user-facing setting, because a
    /// save dialog puts an explicit choice in front of the user every time
    /// screenshots of their real screen go to disk.
    export_dest: parking_lot::Mutex<Option<PathBuf>>,
    /// A page the user pasted into the task box (`paste_tutorial`), waiting for the message it
    /// goes with. Taken by the next typed request; cleared by its ✕ and by a new task.
    pasted_page: parking_lot::Mutex<Option<tutorial::Attached>>,
    /// Set by the panel's ✕ while a video is read (`cancel_video_read`); cleared when one starts.
    video_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Snapshot of the most recent non-clear overlay. Stored so `restore_overlay`
/// can re-emit after the user clears the screen guide.
#[derive(Clone)]
struct LastOverlay {
    kind: overlay::OverlayKind,
    bbox: Option<capture::Rect>,
    text: Option<String>,
    ai_bbox: Option<capture::Rect>,
    /// Target app window — so restore_overlay can re-arm the tracker (anchored to the
    /// right app) and auto-hide/redraw keeps working after Clear → Show.
    target_hwnd: Option<usize>,
}

/// The caption's clipboard sentence, with a `{text}` slot, in the interface language. The
/// dictionary lives in the frontend, so the panel hands it over (`set_clipboard_note`) at start
/// and on every language change; empty until then, and an empty template adds nothing.
static CLIPBOARD_NOTE: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());

#[tauri::command]
fn set_clipboard_note(template: String) {
    *CLIPBOARD_NOTE.lock() = template;
}

/// Longest clipboard value quoted in full in the caption; a longer one is cut with an ellipsis
/// (a URL or a paragraph would otherwise crowd out the instruction under the 3-line clamp).
const CLIP_NOTE_MAX_CHARS: usize = 32;

fn clipboard_caption_note(clip: &str) -> Option<String> {
    clipboard_note_from(&CLIPBOARD_NOTE.lock(), clip)
}

fn clipboard_note_from(template: &str, clip: &str) -> Option<String> {
    if template.trim().is_empty() || !template.contains("{text}") {
        return None;
    }
    let one_line = clip.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown = if one_line.chars().count() > CLIP_NOTE_MAX_CHARS {
        let cut: String = one_line.chars().take(CLIP_NOTE_MAX_CHARS - 1).collect();
        format!("{}\u{2026}", cut.trim_end())
    } else {
        one_line
    };
    Some(template.replace("{text}", &shown))
}

/// Return true when `text` looks like a keyboard shortcut (e.g. "Ctrl+A",
/// "Alt+Tab", "Win+D"). These are button combos — pasting them does nothing.
pub(crate) fn looks_like_shortcut(text: &str) -> bool {
    let t = text.trim();
    // Any token sequence joined by '+' where at least one token is a known
    // modifier key is almost certainly a keyboard shortcut.
    let modifier_keys = [
        "ctrl", "control", "alt", "shift", "win", "cmd", "super", "meta", "fn", "hyper",
    ];
    let parts: Vec<&str> = t.split('+').map(str::trim).collect();
    if parts.len() < 2 {
        return false;
    }
    parts
        .iter()
        .any(|p| modifier_keys.contains(&p.to_ascii_lowercase().as_str()))
}

/// Whether a step that names no target may still get the hint ring at the model's box. An
/// icon with no text gets no `target_text` from some models (gpt-6-luna on OrcaSlicer's
/// Filament icons, 2026-12-06: eight steps, a box on every one, nothing drawn; one run asked
/// for the same click three times). The ring is drawn only for a control (`target_role` names
/// one) at a box of control size: a wait or scroll step says `other` and gives no box or an
/// empty one, and a box a quarter of the window wide marks a region, not a thing to click.
fn nameless_hint_allowed(
    role: Option<&ai::types::TargetRole>,
    ai: capture::Rect,
    capture_rect: Option<capture::Rect>,
) -> bool {
    use ai::types::TargetRole;
    if matches!(role, None | Some(TargetRole::Other | TargetRole::Heading)) {
        return false;
    }
    if ai.width < 4 || ai.height < 4 {
        return false;
    }
    match capture_rect {
        Some(c) => ai.width <= c.width / 4 && ai.height <= c.height / 4,
        None => false,
    }
}

/// Slightly enlarge the AI bbox so the hint pointer reads as a thin collar
/// around the element, not a tight fit. The "approximate" feel is conveyed by
/// the dashed bracket styling in `drawMark`, not by size — so this is just a
/// small 1.1× collar with a 60 px minimum to ensure very small bboxes still
/// have visible brackets. Result is clamped to `capture_rect`.
fn inflate_hint_bbox(
    ai_bbox: capture::Rect,
    capture_rect: Option<capture::Rect>,
) -> Option<capture::Rect> {
    let rect = capture_rect?;
    let scale = 1.1f32;
    let new_w = (ai_bbox.width as f32 * scale).max(60.0) as i32;
    let new_h = (ai_bbox.height as f32 * scale).max(60.0) as i32;
    let cx = ai_bbox.x + ai_bbox.width as i32 / 2;
    let cy = ai_bbox.y + ai_bbox.height as i32 / 2;
    let mut x = cx - new_w / 2;
    let mut y = cy - new_h / 2;
    let max_x = rect.x + rect.width as i32;
    let max_y = rect.y + rect.height as i32;
    x = x.max(rect.x).min(max_x.saturating_sub(1));
    y = y.max(rect.y).min(max_y.saturating_sub(1));
    let w = (new_w).min(max_x - x).max(1) as u32;
    let h = (new_h).min(max_y - y).max(1) as u32;
    log::info!(
        "hint fallback: ai_bbox={:?}, inflated to ({}, {}, {}, {})",
        ai_bbox,
        x,
        y,
        w,
        h
    );
    Some(capture::Rect {
        x,
        y,
        width: w,
        height: h,
    })
}

/// Convert the AI's raw `target_bbox` from a step into a screen-coord Rect,
/// applying the per-provider coordinate-system conversion. Returns `None`
/// if the AI didn't return a bbox or we don't have a capture rect.
fn compute_ai_bbox_for_step(
    step: &GuidanceStep,
    capture_rect: Option<capture::Rect>,
    provider: &str,
) -> Option<capture::Rect> {
    let raw = step.target_bbox?;
    let rect = capture_rect?;
    let (ai_w, ai_h) = capture::ai_image_dims(rect.width, rect.height);
    let format = ai::bbox::bbox_format_for_provider(provider);
    // Boundary unwrap: the VdRect (virtual-desktop physical pixels) feeds the
    // overlay + locator options, which consume exactly that space.
    ai::bbox::ai_bbox_to_screen_rect(raw, format, ai_w, ai_h, rect).map(|vd| vd.into_inner())
}

/// The locate half of `execute_step` — target-text validation, pack hints, option
/// building, and the orchestrator call, with no drawing. Extracted (Flow A) so
/// `retry_locate`'s candidate collection can run additional locates without
/// re-drawing or duplicating the primary's work.
#[allow(clippy::too_many_arguments)]
fn locate_for_step(
    step: &GuidanceStep,
    target_hwnd: Option<usize>,
    debug_ocr_path: Option<std::path::PathBuf>,
    ai_bbox: Option<capture::Rect>,
    bbox_decisive: bool,
    avoid_bboxes: Vec<capture::Rect>,
    packs: &packs::PackRegistry,
    context_elements: Option<std::sync::Arc<Vec<locator::ContextElement>>>,
    pre_ocr: Option<(&[u8], capture::Rect)>,
    prev_pointer: Option<capture::Rect>,
) -> (
    Option<locator::LocateResult>,
    Option<locator::trace::LocateTrace>,
) {
    // Treat an empty/whitespace target_text as "no target". The Ollama schema now
    // *requires* target_text (so small local models can't silently omit it and leave
    // the locator with nothing), and genuine no-target steps (scroll, press a key)
    // emit an empty string — those must not trigger a bogus locate.
    if let Some(text) = step.target_text.as_ref().filter(|t| !t.trim().is_empty()) {
        #[cfg(windows)]
        {
            let (icon_templates, icon_region, icon_authoring_scale, icon_named) =
                pack_locate_hints(packs, target_hwnd, text);
            // A target that names a pack icon in full ⇒ a known icon-only element → A11y skips
            // its expensive dead-end fallbacks + the bbox probe (it can't name a glyph), runs only
            // a tight matcher pass, then template matching takes over. 150 ms vs 500 ms. A target
            // that is only part of an icon's name ("Add" for add_cube) keeps the template as the
            // fallback after OCR and is not an icon target (packs::icon_stem_named_by_target).
            let icon_target = icon_named && !icon_templates.is_empty();
            // S.4 skip condition: an icon target with a pack template never uses
            // selection — the template is already the authority for glyphs.
            let selected_element_id = if icon_target {
                None
            } else {
                step.target_element_id
            };
            // A capture that produced NO window handle was a whole-screen capture --
            // full-screen mode is the only path that yields one -- and `pre_ocr` carries
            // the region it covered. That pair is what tells A11y to admit the shell's
            // own surfaces (taskbar, desktop, tray, gadgets) and to confine the search to
            // the screen actually shared. Derived here rather than threaded through
            // three call sites that would each have to re-derive it from these same two.
            let screen_scope = if target_hwnd.is_none() {
                pre_ocr.map(|(_, rect)| rect)
            } else {
                None
            };
            let opts = locator::orchestrator::LocateOptions {
                role: step
                    .target_role
                    .as_ref()
                    .map(|r| format!("{:?}", r).to_lowercase()),
                nearby_text: step.target_nearby_text.clone(),
                ai_bbox,
                bbox_decisive,
                avoid_bboxes,
                a11y_timeout_ms: if icon_target { 150 } else { 500 },
                min_confidence: 0.5,
                target_hwnd,
                debug_ocr_image_path: debug_ocr_path,
                icon_templates,
                icon_region,
                icon_target,
                screen_scope,
                icon_authoring_scale,
                context_elements: context_elements.clone(),
                selected_element_id,
                app_windows: None,
                prev_pointer,
            };
            let text_owned = text.clone();
            match locator::orchestrator::locate(&text_owned, &opts, pre_ocr) {
                Ok((result, trace)) => (result, Some(trace)),
                Err(e) => {
                    log::warn!("locate failed for {:?}: {e}", text);
                    (None, None)
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (
                text,
                target_hwnd,
                debug_ocr_path,
                avoid_bboxes,
                &pre_ocr,
                &context_elements,
                prev_pointer,
            );
            (None, None)
        }
    } else {
        (None, None)
    }
}

/// What `execute_step` produced, in order: the verified locate result (None on a
/// miss), the trace, whether the diffuse AI-bbox hint ring was drawn (the frontend's
/// third ✗ Wrong picker state — a visible hint IS rejectable), the candidate boxes
/// actually drawn (Flow A collection, or a Flow B ambiguity set on a miss — callers
/// populate `GuideResponse.candidates` and arm the state-readback from it; empty when
/// a single pointer was drawn), and the rect that was drawn, if any.
///
/// The last one is what the overlay ACTUALLY drew — the located rect, the first candidate,
/// or the hint ring — which `located` alone cannot distinguish (a hint beside a miss looks
/// the same from outside). A stored session needs it to redraw the same mark; nothing else
/// should read it.
type StepOutcome = (
    Option<locator::LocateResult>,
    Option<locator::trace::LocateTrace>,
    bool,
    Vec<capture::Rect>,
    Option<capture::Rect>,
);

/// The pointer step `step_index - 1` of the current answer got, if it got one.
fn last_pointer_before(state: &AppState, step_index: usize) -> Option<capture::Rect> {
    let i = step_index.checked_sub(1)?;
    state.guidance.lock().step_pointers.get(i).copied().flatten()
}

/// Remembers where step `step_index` was pointed at (None after a miss), for the next step. Step
/// 0 is a new answer, so it forgets the last one's.
fn remember_pointer(state: &AppState, step_index: usize, located: Option<&locator::LocateResult>) {
    let mut g = state.guidance.lock();
    if step_index == 0 {
        g.step_pointers.clear();
    }
    if g.step_pointers.len() <= step_index {
        g.step_pointers.resize(step_index + 1, None);
    }
    g.step_pointers[step_index] = located.map(|r| r.bbox);
}

/// Do two screen-space rects overlap at all? (Used to tell when the AI's target region sits under
/// our own panel — see the "behind-our-own-panel" cue in `execute_step`.)
fn rects_overlap(a: &capture::Rect, b: &capture::Rect) -> bool {
    a.x < b.x + b.width as i32
        && b.x < a.x + a.width as i32
        && a.y < b.y + b.height as i32
        && b.y < a.y + a.height as i32
}

#[allow(clippy::too_many_arguments)]
fn execute_step(
    app: &AppHandle,
    step: &GuidanceStep,
    target_hwnd: Option<usize>,
    debug_ocr_path: Option<std::path::PathBuf>,
    tracker: &track::WindowTracker,
    last_overlay: &parking_lot::Mutex<Option<LastOverlay>>,
    ai_bbox: Option<capture::Rect>,
    // Whether the answering model is a strong grounder, so its ai_bbox may corroborate
    // a borderline OCR match (`ai::bbox::bbox_is_decisive`). Weak grounders' bboxes get
    // no corroboration vote.
    bbox_decisive: bool,
    // "Wrong spot" memory: every bbox a pointer occupied that the user rejected
    // this step (accumulates across B5 local retries). The locator excludes
    // candidates there so a retry can't repeat a rejected pick. Empty for
    // guide()/next_step; set by retry_locate and the correction path.
    avoid_bboxes: Vec<capture::Rect>,
    capture_rect: Option<capture::Rect>,
    // Native-res OCR image captured at AI-capture time (overlay cleared, before the streamed
    // subtitle). When present the locator's OCR uses it instead of re-capturing — so it never
    // reads our own caption and there's no clear/redraw flicker. None → locator re-captures.
    pre_ocr: Option<(Vec<u8>, capture::Rect)>,
    // Loaded nav-packs — when the focused window matches a pack with icon crops for this
    // target, those crops feed the locator's Pass-3 template matching (Workstream B).
    packs: &packs::PackRegistry,
    // v0.7 Workstream S — the Structured-Context snapshot from the most recent AI
    // capture (the [Screen Elements] list the AI saw). With the step's
    // target_element_id it drives Pass 0.5; None → byte-identical v0.6 behaviour.
    context_elements: Option<std::sync::Arc<Vec<locator::ContextElement>>>,
    // Flow A: a locate result the caller already computed (retry_locate's candidate
    // collection runs the locator itself) — Some(..) skips the locate here entirely.
    precomputed: Option<(
        Option<locator::LocateResult>,
        Option<locator::trace::LocateTrace>,
    )>,
    // Flow A: ranked candidate boxes to draw INSTEAD of the single pointer when 2+
    // (the primary must equal `located`'s bbox). Empty for every normal call.
    candidates_abs: &[capture::Rect],
    // Session export (`session-export-design.md`): which step of the most recent
    // turn this call is rendering, so the ring buffer can attach the frame and the
    // pointer outcome to the right entry. `None` disables recording for this call —
    // used by paths that re-render a step that is already recorded.
    export_step_index: Option<usize>,
    // Export frame already captured at AI-capture time, where the overlay is clear and
    // the streamed caption does not yet exist. Some(..) means do NOT clear and capture
    // here. None is the local-advance path, which has no AI capture to piggyback on and
    // where the PREVIOUS step's pointer really is still on screen.
    pre_export: Option<(Vec<u8>, capture::Rect)>,
    // The pointer the previous step of this answer got (`last_pointer_before`), for the front
    // window's rule 2 only. None for an answer's first step.
    prev_pointer: Option<capture::Rect>,
) -> Result<StepOutcome, String> {
    // §0.4 — capture the export frame BEFORE anything is drawn.
    //
    // The pointer is composited at export time from a clean frame, never burned in
    // here. A pointer drawn into the pixels cannot be moved or removed later, which
    // would make the wrong-pointer step — the one that most needs rescuing — the
    // only unfixable one.
    //
    // Clearing first matters on a local advance, where the PREVIOUS step's pointer
    // is still on screen and would otherwise be captured as though it belonged to
    // this step. On the AI paths the overlay is already clear, so this is a no-op.
    let export_frame = export_step_index.and_then(|_| {
        // Prefer the frame taken at AI-capture time. Capturing here instead meant a
        // SECOND overlay clear, and by this point the streamed caption is on screen and
        // being read — so it blanked, stayed blank for a whole-monitor capture, and came
        // back with the pointer. Reported live; the trace showed emit(Subtitle) →
        // emit(None) → emit(Box). Note this block runs for EVERY user: the ring buffer is
        // deliberately always-on and only the export UI is gated, so the flicker was not
        // limited to people who had turned session export on.
        if let Some(frame) = pre_export.clone() {
            return Some(frame);
        }
        // Local advance: no AI capture happened, so there is nothing to piggyback on and
        // the previous step's pointer IS still on screen — it would otherwise be captured
        // as though it belonged to this step. No streamed caption exists on this path.
        tracker.clear();
        if let Ok(u) = overlay::make_update(overlay::OverlayKind::None, None, None) {
            let _ = overlay::emit_update(app, u);
        }
        // Same settle the AI-capture path uses — one DWM composite, so the cleared
        // overlay is actually gone from the framebuffer before the BitBlt.
        std::thread::sleep(std::time::Duration::from_millis(33));
        // capture_rect is the target app's own rect; capture_frame widens from it
        // to the whole monitor so the Navisual panel is in shot. None falls back to
        // the primary monitor.
        session_export::capture_frame(capture_rect)
    });
    let (located, trace) = match precomputed {
        Some(pre) => pre,
        None => locate_for_step(
            step,
            target_hwnd,
            debug_ocr_path,
            ai_bbox,
            bbox_decisive,
            avoid_bboxes,
            packs,
            context_elements,
            pre_ocr.as_ref().map(|(p, r)| (p.as_slice(), *r)),
            prev_pointer,
        ),
    };

    // The mark is chosen HERE, from what the locate actually established, not by the
    // model. `overlay_type` was retired on 2026-09-11: measured over 1,517 logged
    // steps, a model's choice tracked the vocabulary its provider was handed and
    // nothing about the step -- schema providers emitted no `subtitle` (absent from
    // their enum), prompt providers emitted no `highlight`/`circle` (absent from
    // their prompt), and `highlight`/`circle` rendered identically anyway. Choosing
    // the mark depends on the resolved rect, which the model never sees; it is a
    // positioning decision, and positioning is the local side's job.
    let mut kind = if located.is_some() {
        overlay::OverlayKind::Box
    } else {
        overlay::OverlayKind::None
    };
    let mut bbox = located.as_ref().map(|r| r.bbox);

    // Hint fallback: when A11y *and* OCR both missed but the AI returned a
    // target_bbox, emit a diffuse highlight at the inflated AI bbox so the
    // user gets a "search this region" cue instead of nothing. The
    // "pointer unavailable" caption in the panel still tells them it's
    // approximate.
    //
    // Gated on bbox_decisive (audit 2026-07-12 C6): a distrusted model's bbox is,
    // by the same definition that keeps it from corroborating an OCR match, an
    // unreliable region — drawing "look here" at it points the user at a spot the
    // model likely got wrong, which is worse than an honest "pointer unavailable"
    // with no region. Trusted grounders (the default for all but the weak free
    // chain) still get the hint.
    // Flow B: a pass recorded a KNOWN tie during the run. The firing rule
    // (candidates::flow_b_boxes) is information-based, not miss-based: the set fires
    // on a miss, AND on an OCR hit that lands INSIDE a set member — such a hit isn't
    // new information, it merely resolved the recorded ground-truth tie with weaker
    // evidence (live: PPT's two "Click to add text" placeholders — OCR picked one by
    // AI-bbox proximity; the honest outcome is both boxes with that pick as ①). A hit
    // OUTSIDE the set, or from any stronger pass, is new information and stands alone
    // (the Save/QAT case — A11y's button beat the adapter's 4 prose occurrences).
    let flow_b_set: Vec<capture::Rect> = if candidates_abs.is_empty() {
        let final_is_hit_ocr = trace
            .as_ref()
            .map(|t| {
                matches!(
                    t.final_decision,
                    locator::trace::FinalDecision::HitOcr
                )
            })
            .unwrap_or(false);
        locator::candidates::flow_b_boxes(
            located.as_ref().map(|r| &r.bbox),
            final_is_hit_ocr,
            trace
                .as_ref()
                .and_then(|t| t.ambiguity_set.as_ref())
                .map(|s| s.boxes.as_slice()),
        )
    } else {
        Vec::new()
    };
    // Flow A (explicit collection from retry_locate) takes precedence; either way the
    // user is never asked to choose — their next real click resolves it (readback).
    let shown_candidates: Vec<capture::Rect> = if candidates_abs.len() >= 2 {
        candidates_abs.to_vec()
    } else {
        flow_b_set
    };
    let candidate_mode = shown_candidates.len() >= 2;
    if candidate_mode {
        kind = overlay::OverlayKind::Candidates;
        // Flow B has no verified primary — ① anchors the overlay/tracker instead.
        if bbox.is_none() {
            bbox = Some(shown_candidates[0]);
        }
    }

    // A target that has left the screen gets no hint: the ring would mark where it used to be
    // (`orchestrator::target_left_the_tree`); the panel says it may have closed instead.
    let target_gone = trace
        .as_ref()
        .is_some_and(|t| matches!(t.final_decision, locator::trace::FinalDecision::Gone));
    let mut hint_shown = false;
    let named = step
        .target_text
        .as_ref()
        .is_some_and(|t| !t.trim().is_empty());
    let nameless_control = !named
        && ai_bbox.is_some_and(|ai| {
            nameless_hint_allowed(step.target_role.as_ref(), ai, capture_rect)
        });
    if nameless_control {
        log::info!(
            "[hint] no target_text; hint ring from the model's box for a {:?}",
            step.target_role
        );
    }
    if !candidate_mode
        && !target_gone
        && located.is_none()
        && bbox_decisive
        && (named || nameless_control)
    {
        if let Some(ai) = ai_bbox {
            if let Some(hint) = inflate_hint_bbox(ai, capture_rect) {
                kind = overlay::OverlayKind::Hint;
                bbox = Some(hint);
                hint_shown = true;
            }
        }
    }

    // Behind-our-own-panel cue (3.c, no-move design): when the hint landed on a spot OUR panel
    // covers, the target is most likely hidden BEHIND the panel (opaque apps where OCR can't read
    // through it — live 2026-07-24 Photoshop "Remove background"). We deliberately do NOT move the
    // panel (the user stays in control). The hint ring already draws OVER the panel to show roughly
    // where it is; we additionally tell the panel to suggest sliding itself aside. Fires only when
    // a hint is showing AND the trusted bbox actually overlaps a panel rect.
    if hint_shown {
        if let Some(ai) = ai_bbox {
            let behind = capture::get_panel_rects().iter().any(|p| rects_overlap(p, &ai));
            if behind {
                let _ = app.emit("pointer_behind_panel", ());
            }
        }
    }
    // A located pointer under the panel: the accessibility tree reads through it, a person does
    // not (OrcaSlicer's long dialog put its Cancel under the panel, 2026-12). The pointer stays,
    // the panel is never moved (rule 15), and the panel asks to be dragged aside. A dialog of the
    // target app covering it is the locator's business (`locator::front`), not this.
    if let Some(r) = located.as_ref() {
        if locator::front::panel_covers(&r.bbox, &capture::get_panel_rects()) {
            log::info!("[front] the pointer at {:?} is under the Navisual panel; asking to drag it aside", r.bbox);
            let _ = app.emit("pointer_behind_panel", ());
        }
    }

    // The caption says what is on the clipboard: the panel's small "copied" badge went unseen
    // in the founder's own test (2026-12-06), and a user who misses it types the value by hand
    // or never pastes. Appended, not left to the model, so it is there on every step that
    // carries one.
    let clip_for_step = step
        .clipboard
        .as_deref()
        .filter(|c| !c.trim().is_empty() && !looks_like_shortcut(c));
    let text_for_overlay = Some(match clip_for_step.and_then(clipboard_caption_note) {
        Some(note) => format!("{} {note}", step.instruction.trim_end()),
        None => step.instruction.clone(),
    });

    // Is the target area visible right now? Drives the initial draw; the window tracker
    // (started below) then keeps it in sync — auto-hiding the pointer if the target gets
    // covered by another app and auto-redrawing it when the target is visible again.
    // When hidden we don't draw the pointer onto the wrong window, and we tell the UI so
    // it can offer a re-analyse.
    let visible = match (target_hwnd, bbox) {
        (Some(th), Some(b)) => {
            capture::target_visible_in_rect(b.x, b.y, b.width as i32, b.height as i32, th)
        }
        _ => true,
    };

    // Persist for restore_overlay — the AI bbox alone is a valid state too. Candidate
    // boxes are transient by design (resolved by the user's next click), so a later
    // restore brings back only the primary as a plain box, not the whole set.
    if !matches!(kind, overlay::OverlayKind::None) || ai_bbox.is_some() {
        *last_overlay.lock() = Some(LastOverlay {
            kind: if candidate_mode {
                overlay::OverlayKind::Box
            } else {
                kind
            },
            bbox,
            text: text_for_overlay.clone(),
            ai_bbox,
            target_hwnd,
        });
    }
    if visible {
        match overlay::make_update_full(
            kind,
            bbox,
            text_for_overlay.clone(),
            ai_bbox,
            if candidate_mode {
                shown_candidates.clone()
            } else {
                Vec::new()
            },
        ) {
            Ok(mut update) => {
                // A new pointing: the overlay flies from the panel's goldfish to it.
                // The tracker's later emits for the same step leave this false.
                update.arrive = true;
                if let Err(e) = overlay::emit_update(app, update) {
                    log::warn!("overlay emit failed: {e}");
                }
            }
            Err(e) => log::warn!("overlay make_update failed: {e}"),
        }
    } else {
        // Target covered by another app — hide the pointer and tell the UI so it can
        // offer a re-analyse. The tracker auto-redraws it the moment the target shows.
        if let Ok(update) =
            overlay::make_update_with_ai_bbox(overlay::OverlayKind::None, None, None, None)
        {
            let _ = overlay::emit_update(app, update);
        }
        let _ = app.emit("pointer_occluded", ());
    }

    // E.4 — Clipboard: if the AI supplied text to copy, write it now so
    // it's in the clipboard before the user acts on the instruction.
    // Guard: skip values that look like keyboard shortcuts (e.g. "Ctrl+A",
    // "Alt+Tab") — pressing a shortcut cannot be assisted by clipboard paste.
    if let Some(clip_text) = step.clipboard.as_deref().filter(|c| !c.trim().is_empty()) {
        if !looks_like_shortcut(clip_text) {
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(clip_text.to_string())) {
                Ok(()) => log::info!("clipboard: wrote {} chars", clip_text.len()),
                Err(e) => log::warn!("clipboard write failed: {e}"),
            }
        } else {
            log::info!("clipboard: skipped shortcut-like value '{clip_text}'");
        }
    }

    // Start tracking the window so the overlay follows it and auto-hides/redraws with
    // the target's visibility — anchored to the target app (target_hwnd) so the pointer
    // only ever moves with the right window, never another app overlapping the spot.
    if let Some(ref b) = bbox {
        tracker.start_with_candidates(
            b,
            kind,
            text_for_overlay,
            app.clone(),
            target_hwnd,
            visible,
            if candidate_mode { &shown_candidates } else { &[] },
        );
    } else if text_for_overlay.is_some() {
        // No pointer, but there IS a caption — a completion or summary answer, or a
        // locate that missed. The caption is drawn either way (Overlay.svelte renders
        // one whenever the update carries text), so it needs the same lifecycle a
        // pointer gets: `clear()` here left it unmanaged, and since `recompute` returns
        // immediately with no tracking state, minimizing the target app never reached
        // the hide path and the text stayed on screen over an app that was gone.
        // Reported live, and intermittent exactly because it needs a pointerless step.
        tracker.start_caption_only(text_for_overlay, app.clone(), target_hwnd, visible);
    } else {
        tracker.clear();
    }

    // Session export: bank the clean frame and the pointer OUTCOME for this step.
    // Everything needed is settled by here — which pass won, whether the hint ring
    // stood in for a real hit, and the rect that was actually drawn.
    if let (Some(idx), Some((jpeg, frame_rect))) = (export_step_index, export_frame) {
        record_export_step(
            app,
            idx,
            jpeg,
            frame_rect,
            capture_rect,
            bbox,
            hint_shown,
            trace.as_ref(),
            // The RESOLVED kind, not the model's overlay_type: highlight and circle
            // both collapse to box, none is promoted to arrow once a target is
            // located, and hint/candidates are decided here. Only this tells a
            // re-annotator what to draw.
            kind,
        );
    }

    // `bbox` is what the overlay actually DREW (located rect, first candidate, or the
    // hint ring) — returned so a stored session can redraw the same mark against its own
    // frame instead of guessing from `located`, which cannot tell a hit from a hint.
    Ok((located, trace, hint_shown, shown_candidates, bbox))
}

/// Classify what the user actually did, for the export conversation model (§0.7).
///
/// **The `[User completed:]` check is the whole point of this function.** That
/// string is composed by the app for a → Next re-query, not typed by anyone. The
/// session-memory work hit exactly this and mis-pinned 18 of 36 turns because it
/// could not tell a machine continuation string from real input; an exporter making
/// the same mistake would print the app's own words in an article as if the reader
/// had said them.
fn classify_user_input(
    task: &str,
    is_reply: bool,
    is_next_requery: bool,
) -> session_export::UserInput {
    use session_export::{UserInput, UserInputKind};
    if is_next_requery {
        // Deliberately no text: the synthesized string is not something a person
        // wrote, and storing it would invite exactly the confusion above.
        return UserInput::new(UserInputKind::Next, None);
    }
    let text = (!task.trim().is_empty()).then(|| task.to_string());
    if is_reply {
        return UserInput::new(UserInputKind::Reply, text);
    }
    UserInput::new(UserInputKind::Task, text)
}

/// Push one completed exchange into the export ring buffer.
///
/// Called after the AI response is parsed and before the locate runs, so
/// `execute_step` has a turn to attach its frame and pointer outcome to.
fn push_export_turn(
    state: &State<'_, AppState>,
    user: session_export::UserInput,
    steps: &[ai::types::GuidanceStep],
    needs_input: bool,
) {
    let assistant = session_export::AssistantTurn {
        instruction: steps.first().map(|s| s.instruction.clone()).unwrap_or_default(),
        state_summary: state.guidance.lock().state_summary.clone(),
        goal: session_goal(state),
        plan_outline: session_plan_outline(state),
        plan_completed_count: session_plan_completed_count(state),
        needs_input,
        steps: steps
            .iter()
            .map(|s| {
                let mut es = session_export::ExportStep::new(s.instruction.clone());
                es.target_text = s.target_text.clone();
                es.target_role = s.target_role.as_ref().map(|r| format!("{r:?}"));
                es.clipboard = s.clipboard.clone();
                es.checkpoint = s.checkpoint;
                es
            })
            .collect(),
    };

    let mut buf = state.export.lock();
    // App identity is captured once, from the first turn that knows it — the target
    // can change mid-session, and the first app is the one the session is about.
    if buf.app_name.is_none() {
        let g = state.guidance.lock();
        if let Some(hwnd) = g.pinned_hwnd.or(g.target_hwnd) {
            // The friendly display name the target picker shows, NOT
            // `get_window_info` — that is a debug dump, and using it put
            // "Title: 'steps - File Explorer'\nRect: [-1927, 0, -475, 1087]" into
            // an exported record's `app.name` field on 2026-09-04.
            let listed = capture::list_target_windows()
                .into_iter()
                .find(|w| w.hwnd == hwnd);
            buf.app_exe = listed.as_ref().map(|w| w.exe_stem.clone());
            buf.app_name = listed
                .map(|w| w.display_name)
                .or_else(|| capture::get_window_title(hwnd).into());
            buf.window_title = Some(capture::get_window_title(hwnd));
        }
        buf.provider = Some(g.provider.clone());
    }
    buf.push(user, assistant);
}

/// Where the pointer ended up for one step, in THIS frame's pixels, plus the factor its
/// fixed-size parts need.
///
/// Split out of `record_export_step` when stored sessions began keeping frames of their
/// own: the export ring's frame and a session's frame describe the same pointer, and
/// deriving it twice is exactly how the exporter and a replay would come to disagree about
/// a step. Both callers pass their own frame rect and pixel size; the arithmetic is shared.
fn pointer_for_frame(
    drawn: Option<capture::Rect>,
    hint_shown: bool,
    frame_rect: capture::Rect,
    width: u32,
    height: u32,
) -> (session_export::PointerState, f32) {
    // Frame-relative pixels, never virtual-desktop coordinates — §4.3's portability
    // rule. A rect that converts to None sat outside this frame (another monitor),
    // and drawing it clamped would put a confident marker on the wrong control.
    //
    // The None case splits in two, and conflating them corrupts the record: if
    // there was no rect at all the locator genuinely missed, but if there WAS one
    // and it simply fell outside this frame, the locator succeeded and the
    // screenshot just cannot show it. Live 2026-09-04 produced exactly the second
    // case — `pointer: miss` beside `locator: HitA11y`, a flat contradiction.
    let pointer = match drawn {
        Some(r) => match session_export::to_frame_coords(r, frame_rect, width, height) {
            Some(rect) if hint_shown => session_export::PointerState::Hint { rect },
            Some(rect) => session_export::PointerState::Hit { rect },
            None => session_export::PointerState::OffFrame,
        },
        None => session_export::PointerState::Miss,
    };

    // Frame pixels per logical pixel, so a redraw can size the mark as it was on screen.
    // Two factors, and both are needed: the monitor's scale (the overlay draws in logical
    // px, the frame is physical) and any downscale on the way to disk. The located rect
    // needs neither — `to_frame_coords` already carried it. For a stored session's frame
    // the downscale factor is exactly 1.0 (native resolution, §4.2), which leaves the
    // monitor scale — the factor that must never be assumed away (§4.4).
    let mark_scale = capture::monitor_scale_for_rect(&frame_rect)
        * (width as f32 / frame_rect.width.max(1) as f32);

    (pointer, mark_scale)
}

/// Attach one step's clean frame and pointer state to the export ring buffer.
///
/// Split out of `execute_step` because it is the only part that reaches for
/// `AppState`, and it does so with `try_state`: this runs on paths that can be
/// reached before `handle.manage()` has completed during a cold start, and an
/// unwrap there is the shape that aborted the process in v0.7.6.
#[allow(clippy::too_many_arguments)]
fn record_export_step(
    app: &AppHandle,
    step_index: usize,
    jpeg: Vec<u8>,
    frame_rect: capture::Rect,
    app_rect: Option<capture::Rect>,
    drawn: Option<capture::Rect>,
    hint_shown: bool,
    trace: Option<&locator::trace::LocateTrace>,
    overlay_kind: overlay::OverlayKind,
) {
    let Some(state) = app.try_state::<AppState>() else { return };

    let (w, h) = match image::load_from_memory(&jpeg) {
        Ok(img) => (img.width(), img.height()),
        Err(e) => {
            log::warn!("[export] could not read back frame dims: {e}");
            return;
        }
    };

    let frame = session_export::Frame {
        jpeg,
        width: w,
        height: h,
        // Lets the export preview crop the panel out of this one frame instead of
        // needing a second, tighter capture (§0.4).
        app_rect: app_rect.and_then(|r| session_export::to_frame_coords(r, frame_rect, w, h)),
    };

    let decision = trace.map(|t| format!("{:?}", t.final_decision));
    let ms = trace.map(|t| t.elapsed_ms as u64);
    let (pointer, mark_scale) = pointer_for_frame(drawn, hint_shown, frame_rect, w, h);

    // How much of the bottom of this frame is taskbar. The overlay anchors the
    // caption to the monitor's WORK AREA so it sits above the taskbar rather than
    // across its icons; a frame is the whole monitor, so the exporter needs telling
    // where that work area ended or it draws the strip over the taskbar -- which is
    // precisely the defect the app was fixed for on 2026-09-07.
    let caption_bottom_inset = capture::work_area_containing(
        frame_rect.x + frame_rect.width as i32 / 2,
        frame_rect.y + frame_rect.height as i32 / 2,
    )
    .map(|wa| {
        let frame_bottom = frame_rect.y + frame_rect.height as i32;
        let work_bottom = wa.y + wa.height as i32;
        let px = (frame_bottom - work_bottom).max(0) as f32;
        // frame_rect is screen pixels; the saved image may be downscaled.
        (px * (h as f32 / frame_rect.height.max(1) as f32)).round() as u32
    })
    .unwrap_or(0);

    state
        .export
        .lock()
        .set_step_outcome(
            step_index,
            Some(frame),
            pointer,
            decision,
            ms,
            session_export::DrawnAs {
                overlay_kind: Some(overlay_kind.as_str().to_string()),
                mark_scale,
                caption_bottom_inset,
            },
        );
}

// ---------- Autopilot screen-change polling + stale-response detection ----------

/// Autopilot change detection is a BLOCK-DIFF, not a global average-hash. The old 8×8 aHash + a
/// Hamming threshold diluted localized changes: a dialog covering a few cells of a maximized
/// window flipped too few of the 64 global bits to cross the threshold, so Autopilot only ever
/// reacted to whole-view / navigation changes and missed a dropdown, a side panel, a dialog. A
/// per-cell diff lights up the changed region regardless of how small a FRACTION of the window it
/// is, and normalizes across window sizes.
///
/// `SIG_DIM`×`SIG_DIM` grayscale grid. `CELL_DELTA` (0–255) is how far one cell's brightness must
/// move to count as "changed" — ~24 ≈ 9%, above JPEG/caret shimmer, and it favors solid UI
/// (a dialog fills a cell) over thin text (a small area-fill of a ~60×34px cell barely moves its
/// average). `AUTOPILOT_MIN_CELLS` is how many cells must change to fire: 16/1024 ≈ 1.6% — a
/// dropdown/dialog is dozens of cells; a blinking caret or the pointer's breathing ring is a
/// handful, under the bar. All three are TUNABLE — the false-positive axis (a whole paragraph of
/// typing, a playing video) is what to watch live; the frontend runaway guard (AUTOPILOT_MAX_STALLS)
/// backstops a window that changes forever.
const SIG_DIM: u32 = 32;
const SIG_LEN: usize = (SIG_DIM * SIG_DIM) as usize;
const CELL_DELTA: u8 = 24;
const AUTOPILOT_MIN_CELLS: u32 = 16;

/// Hamming distance at which an AI response is considered "stale" — i.e. the
/// screen drifted enough during the 5–90 s of AI thinking that the rendered
/// guidance may no longer apply. Set higher than the autopilot threshold so
/// the interruptive banner only appears on clearly substantial drift.
const STALE_RESPONSE_THRESHOLD: u32 = 13;

/// Below this round-trip, the stale check is skipped outright: the screenshot the
/// AI answered from is still fresh, and the user has had no real chance to move on.
/// A banner in that window is noise however the drift is measured — the user's call
/// after the 2026-09-07 false positives ("if the AI comes back quick, there's no
/// need to re-check").
const STALE_MIN_THINK_MS: u128 = 8_000;

fn ahash_from_luma8(luma: &image::ImageBuffer<image::Luma<u8>, Vec<u8>>) -> u64 {
    let thumb = image::imageops::resize(luma, 8, 8, image::imageops::FilterType::Triangle);
    let pixels: Vec<u8> = thumb.pixels().map(|p| p.0[0]).collect();
    let mean: u64 = pixels.iter().map(|&v| v as u64).sum::<u64>() / pixels.len().max(1) as u64;
    let mut hash: u64 = 0;
    for (i, &v) in pixels.iter().enumerate() {
        if (v as u64) > mean {
            hash |= 1u64 << i;
        }
    }
    hash
}

/// Raw capture of the window guidance is anchored to, panel-blanked. Shared by the aHash
/// (stale-response) and block-sig (autopilot) paths.
///
/// `target_hwnd` (audit 2026-07-12 C5): the window guidance is anchored to (a pin, or the
/// last-guided window) so we watch the app being guided, not whatever the user alt-tabbed to.
/// FIX (2026-07-21): when a SPECIFIC target is set but its recapture fails, return `None` —
/// the old code silently fell back to the foreground window, so a momentary target-capture
/// failure would compare a target-window baseline against a foreground-window sample (garbage
/// distance → a false autopilot fire or a false stale banner). `None` target (full-screen mode)
/// legitimately captures the foreground.
fn capture_guidance_raw(
    target_hwnd: Option<usize>,
) -> Option<image::ImageBuffer<image::Rgba<u8>, Vec<u8>>> {
    let exclude = capture::get_panel_rects();
    match target_hwnd {
        Some(h) => capture::recapture_window_raw(h, &exclude)
            .map(|(img, _rect)| img)
            .ok(),
        None => capture::capture_active_window_raw(&exclude)
            .map(|(img, _, _)| img)
            .ok(),
    }
}

/// aHash of the guidance target — the stale-response primitive. BOTH the pre-response baseline
/// and the post-response sample now come through this one function (raw window recapture,
/// panel-blanked), so the comparison is like-for-like and only real on-screen change registers.
/// (Previously the baseline was the aHash of the downscaled AI JPEG — a different pipeline whose
/// app-dependent baseline drift false-fired the stale banner on detail-heavy UIs; fixed 2026-07-24.)
/// Kept on aHash (not the finer per-cell block-sig) because a modest global drift is exactly the
/// "screen meaningfully moved during thinking" signal we want here.
fn ahash_of_screen(target_hwnd: Option<usize>) -> Option<u64> {
    let img = capture_guidance_raw(target_hwnd)?;
    Some(ahash_from_luma8(&image::imageops::grayscale(&img)))
}

/// Downsample luma to the `SIG_DIM`×`SIG_DIM` change-detection signature (row-major bytes).
fn screen_sig_from_luma8(luma: &image::ImageBuffer<image::Luma<u8>, Vec<u8>>) -> Vec<u8> {
    let thumb = image::imageops::resize(
        luma,
        SIG_DIM,
        SIG_DIM,
        image::imageops::FilterType::Triangle,
    );
    let mut sig = Vec::with_capacity(SIG_LEN);
    sig.extend(thumb.pixels().map(|p| p.0[0]));
    sig
}

/// Block-diff signature of the guidance target — the Autopilot primitive. Both the baseline
/// anchor and the poll go through here (same raw-window pipeline), so the per-cell diff compares
/// like-for-like.
fn screen_sig_of_screen(target_hwnd: Option<usize>) -> Option<Vec<u8>> {
    let img = capture_guidance_raw(target_hwnd)?;
    Some(screen_sig_from_luma8(&image::imageops::grayscale(&img)))
}

/// Count cells (out of `SIG_LEN`) whose brightness moved more than `CELL_DELTA` between two
/// signatures. A length mismatch (shouldn't happen — `SIG_DIM` is fixed) yields 0, i.e. "no
/// change decided", never a false fire.
fn changed_cells(a: &[u8], b: &[u8]) -> u32 {
    if a.len() != b.len() {
        return 0;
    }
    a.iter()
        .zip(b.iter())
        .filter(|(&x, &y)| x.abs_diff(y) > CELL_DELTA)
        .count() as u32
}

#[cfg(all(test, windows))]
mod context_cache_tests {
    use super::*;

    fn el(id: u32, name: &str) -> locator::ContextElement {
        locator::ContextElement {
            id,
            role: "Button".into(),
            name: name.into(),
            rect: capture::Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            enabled: true,
            state: None,
            in_popup: false,
        }
    }

    /// A real, live top-level window to key fixtures on — the cache refuses handles that are
    /// not windows (see `a_recycled_or_dead_hwnd_is_never_served`), so a made-up number cannot
    /// be used here. The desktop always exists.
    ///
    /// It is also **the same handle in every test**, which is what `SERIAL` below exists for.
    fn live_hwnd() -> usize {
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow().0 as usize }
    }

    /// These tests must not run concurrently with each other.
    ///
    /// `context_cache` is one process-wide store, Rust runs a binary's tests in parallel,
    /// and every fixture here keys on the SAME handle (`live_hwnd`) because the cache
    /// rejects handles that are not real windows — so the a11y gate tests' trick of giving
    /// each test its own `0xDEAD_000n` key is not available. On top of that,
    /// `eviction_keeps_the_most_recent_windows` calls `invalidate_all()`, which wipes every
    /// entry in the store, not just its own.
    ///
    /// Left unserialised this produced a genuinely rare flake — roughly 1 run in 50 — where
    /// `stores_and_returns_within_ttl` panicked on `expect("just stored")` because another
    /// test had invalidated the entry in the window between its `store` and its `peek`. It
    /// survived 100 clean runs across idle, CPU load, 128 test threads and a live app before
    /// being caught, so if it ever reappears, suspect a new test in this module that forgot
    /// the guard rather than a real cache bug.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Take the module lock, ignoring poisoning: a panic in one test has already failed that
    /// test, and there is no shared invariant left to protect — every test here starts by
    /// invalidating what it is about to use.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn stores_and_returns_within_ttl() {
        let _guard = serial();
        let hwnd = live_hwnd();
        context_cache::store(hwnd, vec![el(1, "Save")], Some(vec![0u8; SIG_LEN]), 900);
        let (els, sig, age, cost) = context_cache::peek(hwnd).expect("just stored");
        assert!(cost >= CACHE_MIN_COST_MS, "fixture must look expensive enough to cache");
        assert_eq!(els.len(), 1);
        assert!(sig.is_some());
        assert_eq!(age, 0);
        context_cache::invalidate(hwnd);
        assert!(
            context_cache::peek(hwnd).is_none(),
            "invalidate must drop the entry — this is the post-step trigger"
        );
    }

    #[test]
    fn a_starved_read_does_not_overwrite_a_rich_bank() {
        let _guard = serial();
        // Live case: a 20-element failed read overwrote a fresh 107-element bank, so the only
        // cache hit of the session served the starved list. Less than half the banked size for
        // the same window identity = a failed read, kept out.
        //
        // Keys on the SHELL window, not the desktop window: these tests run in parallel and
        // `stores_and_returns_within_ttl` owns the desktop hwnd — sharing a key makes the two
        // tests race each other's stores.
        let hwnd =
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetShellWindow().0 as usize };
        assert!(hwnd != 0, "no shell window — cannot run this test");
        context_cache::invalidate(hwnd);
        let rich: Vec<_> = (1..=100).map(|i| el(i, "x")).collect();
        context_cache::store(hwnd, rich, None, 900);
        context_cache::store(hwnd, vec![el(1, "x")], None, 900); // starved: 1 vs 100
        let (els, _, _, _) = context_cache::peek(hwnd).expect("entry kept");
        assert_eq!(els.len(), 100, "the richer bank must survive a starved read");
        // A modest shrink is a real UI change and must be accepted.
        let smaller: Vec<_> = (1..=60).map(|i| el(i, "x")).collect();
        context_cache::store(hwnd, smaller, None, 900);
        let (els, _, _, _) = context_cache::peek(hwnd).expect("entry kept");
        assert_eq!(els.len(), 60, "a >=half-size read is a legitimate replacement");
        context_cache::invalidate(hwnd);
    }

    #[test]
    fn a_click_after_the_list_was_taken_makes_it_stale() {
        let _guard = serial();
        // L1, 2026-10-12: Word's "Link to Previous" switched off by a click that moved five
        // cells, and the cached list still said ON.
        let hwnd = live_hwnd();
        context_cache::invalidate(hwnd);
        let before = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        context_cache::store(hwnd, vec![el(1, "Link to Previous")], Some(vec![0u8; SIG_LEN]), 900);
        crate::last_click::set_last_click_at_for_test(None);
        assert!(!context_cache::clicked_since_capture(hwnd), "no click at all");
        crate::last_click::set_last_click_at_for_test(Some(before));
        assert!(!context_cache::clicked_since_capture(hwnd), "a click before the list was taken");
        crate::last_click::set_last_click_at_for_test(Some(std::time::Instant::now()));
        assert!(context_cache::clicked_since_capture(hwnd), "a click after it");
        crate::last_click::set_last_click_at_for_test(None);
        context_cache::invalidate(hwnd);
    }

    #[test]
    fn a_recycled_or_dead_hwnd_is_never_served() {
        let _guard = serial();
        // An HWND is a reusable OS handle. Serving a dead or recycled one would hand the model
        // another application's element list, which corrupts the PROMPT and not just the
        // pointer — a worse failure than a miss. A value that was never a window stands in for
        // the recycled case: identity cannot match, so nothing may be stored or returned.
        let bogus = 0xDEAD_BEEF_usize;
        context_cache::store(bogus, vec![el(1, "Save")], None, 900);
        assert!(
            context_cache::peek(bogus).is_none(),
            "a handle that is not a live window must never yield a cached list"
        );
        assert!(
            context_cache::identity_of(bogus).is_none(),
            "identity_of must report a dead handle rather than inventing one"
        );
    }

    #[test]
    fn eviction_keeps_the_most_recent_windows() {
        let _guard = serial();
        context_cache::invalidate_all();
        // One more than MAX_ENTRIES; the oldest must be the one that goes.
        // All five share one live handle's identity but distinct keys, so the eviction policy
        // is what is under test rather than the identity guard.
        let real = live_hwnd();
        for i in 1..=5usize {
            context_cache::store_for_test(0x1000 + i, vec![el(i as u32, "x")], 900, real);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            context_cache::len() <= 4,
            "the map must not grow past MAX_ENTRIES"
        );
        context_cache::invalidate_all();
    }

    #[test]
    fn signature_drift_is_measured_against_the_serve_threshold() {
        let _guard = serial();
        // The content check is what makes a stale entry safe to hold: ~24% of consecutive
        // request pairs differ by more than half, so an unchanged screen must read as
        // unchanged and a moved one must read as moved.
        let base = vec![100u8; SIG_LEN];
        assert_eq!(changed_cells(&base, &base), 0, "identical screen → serve");

        let mut nudged = base.clone();
        for c in nudged.iter_mut().take(CACHE_SIG_MAX_CELLS as usize) {
            *c += CELL_DELTA + 1;
        }
        assert_eq!(changed_cells(&base, &nudged), CACHE_SIG_MAX_CELLS);
        assert!(
            changed_cells(&base, &nudged) <= CACHE_SIG_MAX_CELLS,
            "exactly at the threshold still serves"
        );

        let mut moved = base.clone();
        for c in moved.iter_mut().take(CACHE_SIG_MAX_CELLS as usize + 1) {
            *c += CELL_DELTA + 1;
        }
        assert!(
            changed_cells(&base, &moved) > CACHE_SIG_MAX_CELLS,
            "one cell past the threshold must refuse the cache"
        );
    }

}

#[cfg(all(test, windows))]
mod drain_flag_live_tests {
    //! Live verification for the drain flag, which the unit tests can only prove
    //! *mechanically* (the flag flips) — not that it actually short-circuits a real
    //! enumeration against a real window.
    //!
    //! This exists because driving the same proof through the app proved unreliable: the
    //! panel loses its target under synthetic input (`GetWindowRect failed for target hwnd
    //! … treating as gone`), so the cascade condition could never be forced on demand. Here
    //! there is no panel, no AI, no clicking — just two concurrent calls at the exact layer
    //! the guard lives in.
    //!
    //! Get an hwnd (PowerShell), then run:
    //!   $env:NAVISUAL_TEST_HWND = (Get-Process WINWORD | ? {$_.MainWindowHandle -ne 0} |
    //!                              Select -First 1).MainWindowHandle
    //!   cargo test --lib drain_flag_blocks_a_second_enumeration -- --ignored --nocapture
    use super::*;

    /// The window under test, **printed with its class and title**.
    ///
    /// Not decoration. `(Get-Process WINWORD).MainWindowHandle` looks like the obvious way to
    /// get a target and is not: with a recovery document open it returned an
    /// `MSO_BORDEREFFECT_WINDOW_CLASS` shadow window with no title, which enumerates to zero
    /// elements because it genuinely has none. A whole run was spent concluding the code was
    /// broken when the handle was. Printing identity makes that failure obvious in one glance
    /// instead of one hour — pick the `OpusApp` window, not whatever Windows hands back first.
    fn test_hwnd() -> usize {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND to a real top-level window handle (decimal)")
            .parse()
            .expect("NAVISUAL_TEST_HWND must be a decimal integer");
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowTextW};
            let h = HWND(hwnd as *mut std::ffi::c_void);
            unsafe {
                let mut cls = [0u16; 64];
                let n = GetClassNameW(h, &mut cls);
                let mut title = [0u16; 128];
                let t = GetWindowTextW(h, &mut title);
                println!(
                    "  target: hwnd={hwnd} class={:?} title={:?}",
                    String::from_utf16_lossy(&cls[..n.max(0) as usize]),
                    String::from_utf16_lossy(&title[..t.max(0) as usize]),
                );
            }
        }
        hwnd
    }

    /// Is Structured-Context *fully* enabled on a heavy window at the current budget, or only
    /// some of the time? Everything answering that so far came from a standalone .NET UIA
    /// probe running ~3x slower than the real path, with the 3x factor calibrated on a single
    /// pair — too thin to set a budget on. This runs the production enumeration itself, so
    /// `Some` vs `None` IS the answer: `enumerate_context_elements` applies the budget
    /// internally and skips the block when it is exceeded.
    ///
    /// Sequential on purpose: concurrent calls would be refused by the drain flag, and
    /// stacking them is the cascade this is meant to characterise the absence of.
    ///
    ///   cargo test --lib context_budget_headroom_live -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn context_budget_headroom_live() {
        let hwnd = test_hwnd();
        let runs: usize = std::env::var("NAVISUAL_TEST_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);

        let mut times: Vec<u128> = Vec::new();
        let mut skipped = 0usize;
        for i in 1..=runs {
            let started = std::time::Instant::now();
            let got = tokio::task::spawn_blocking(move || enumerate_context_snapshot(hwnd))
                .await
                .expect("enumeration task panicked");
            let ms = started.elapsed().as_millis();
            times.push(ms);
            match &got {
                Some(v) => println!("  run {i:2}: {ms:5} ms  {} elements", v.len()),
                None => {
                    skipped += 1;
                    println!("  run {i:2}: {ms:5} ms  SKIPPED (over budget or empty)");
                }
            }
            // Let any straggler settle so runs stay independent.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }

        times.sort_unstable();
        let median = times[times.len() / 2];
        let over_1000 = times.iter().filter(|&&t| t > 1000).count();
        let over_1500 = times.iter().filter(|&&t| t > 1500).count();
        println!(
            "\n  min {} / median {} / max {} ms over {} runs",
            times[0],
            median,
            times[times.len() - 1],
            runs
        );
        println!("  skipped (no element block): {skipped}/{runs}");
        println!("  would exceed a 1000 ms budget: {over_1000}/{runs}");
        println!("  exceeds the current 1500 ms budget: {over_1500}/{runs}");
    }

    /// The cache end to end against a real window: a first call pays whatever the provider
    /// charges, a second is served from the bank. Asserts the second is *fast*, not merely
    /// `Some` — a slow `Some` would mean it re-enumerated and the cache did nothing.
    ///
    ///   cargo test --lib context_cache_serves_the_second_call_live -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn context_cache_serves_the_second_call_live() {
        let hwnd = test_hwnd();
        context_cache::invalidate_all();

        let t = std::time::Instant::now();
        let first = enumerate_context_snapshot_bounded(hwnd).await;
        let first_ms = t.elapsed().as_millis();
        println!(
            "  first  call: {first_ms:>5} ms  {:?} elements",
            first.as_ref().map(|v| v.len())
        );

        // A first call that timed out has still banked its result from inside the closure, but
        // the background task may not have finished; give a slow provider room to land.
        if first.is_none() {
            println!("  (first call was over budget — waiting for the harvest to land)");
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        }

        let t = std::time::Instant::now();
        let second = enumerate_context_snapshot_bounded(hwnd).await;
        let second_ms = t.elapsed().as_millis();
        println!(
            "  second call: {second_ms:>5} ms  {:?} elements",
            second.as_ref().map(|v| v.len())
        );

        assert!(
            second.is_some(),
            "the second call must produce a list — banked by the first even if it timed out"
        );
        assert!(
            second_ms < 400,
            "the second call must be served from the cache (was {second_ms} ms); a slow hit \
             means it re-enumerated and the cache bought nothing"
        );

        // Post-step invalidation must actually force a re-enumeration.
        context_cache_invalidate(hwnd);
        let t = std::time::Instant::now();
        let _ = enumerate_context_snapshot_bounded(hwnd).await;
        println!(
            "  after invalidate: {:>5} ms (cache refused, as designed)",
            t.elapsed().as_millis()
        );
    }

    /// Reproduces the reported failure — "only 1 hit_selection, then Word was gated" — as a
    /// repeatable sequence, and asserts it no longer happens.
    ///
    /// Each round is one request in a real session: post-step invalidation (the user did what
    /// we asked, so the cached list is dropped) followed by a request. Before the gate was
    /// changed to judge *productivity* rather than *duration*, two slow-but-successful
    /// enumerations gated the window, and being gated blocked the very enumeration the cache
    /// needed to refill — so round 1 produced a list and everything after it produced nothing.
    ///
    ///   cargo test --lib gate_does_not_starve_a_slow_but_productive_window_live -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn gate_does_not_starve_a_slow_but_productive_window_live() {
        let hwnd = test_hwnd();
        context_cache::invalidate_all();
        locator::a11y::context_window_mark_fast(hwnd); // clear strikes from earlier runs

        let rounds: usize = std::env::var("NAVISUAL_TEST_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);
        let mut with_list = 0;
        let mut timed_out = 0;
        for i in 1..=rounds {
            // The user just performed the step we pointed at.
            context_cache_invalidate(hwnd);
            let t = std::time::Instant::now();
            let got = enumerate_context_snapshot_bounded(hwnd).await;
            let ms = t.elapsed().as_millis();
            match &got {
                Some(v) => {
                    with_list += 1;
                    println!("  round {i}: {ms:>5} ms  {} elements", v.len());
                }
                None => {
                    timed_out += 1;
                    println!("  round {i}: {ms:>5} ms  NO LIST (over budget — banking behind us)");
                }
            }
            // Real sessions leave far more room than this (the 5th-percentile gap between
            // requests is 10.1 s); 2 s is enough for an abandoned call to land.
            tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        }
        println!(
            "\n  rounds that shipped an element list: {with_list}/{rounds} \
             (over budget in {timed_out})"
        );
        assert!(
            with_list * 2 > rounds,
            "a slow but PRODUCTIVE window must keep getting lists ({with_list}/{rounds}); the \
             old duration-based strike gated it after two slow successes and it never recovered"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn drain_flag_blocks_a_second_enumeration() {
        let hwnd = test_hwnd();
        assert!(
            !locator::a11y::context_is_inflight(hwnd),
            "nothing should be in flight before the test starts"
        );

        // First call runs the real enumeration and holds the flag for its duration.
        let first = tokio::spawn(async move { enumerate_context_snapshot_bounded(hwnd).await });

        // Give the blocking task a moment to actually start and set the flag. This is the
        // one timing assumption in the test, and it is checked rather than assumed below.
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(
            locator::a11y::context_is_inflight(hwnd),
            "the first enumeration should have marked the window in-flight by now — if this \
             fails the window enumerated in under 120 ms and the test cannot prove anything; \
             pick a heavier window"
        );

        // Second call, while the first is demonstrably still running. The guard must refuse
        // it *immediately* — the whole point is that it never queues behind the first.
        let started = std::time::Instant::now();
        let second = enumerate_context_snapshot_bounded(hwnd).await;
        let elapsed = started.elapsed();
        println!("[drain] second call returned in {:?}", elapsed);

        assert!(
            second.is_none(),
            "the second call must be refused while one is outstanding"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "refusal must be immediate (was {elapsed:?}) — a slow None means it fell through \
             to the timeout instead of the in-flight guard, which is the bug, not the fix"
        );

        let first = first.await.expect("first task panicked");
        println!(
            "[drain] first call yielded {:?} elements",
            first.as_ref().map(|v| v.len())
        );
        // The guard must clear once the real work returns, or one timeout would disable
        // Structured-Context on this window permanently.
        assert!(
            !locator::a11y::context_is_inflight(hwnd),
            "the flag must clear when the blocking call returns"
        );
    }
}

#[cfg(test)]
mod dock_tests {
    use super::*;

    const WORK: capture::Rect = capture::Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1032,
    };

    #[test]
    fn right_dock_puts_the_panel_on_the_right_edge_flush_with_the_partner() {
        let l = dock_split(WORK, "right", 480);
        assert_eq!(l.partner.x, 0);
        assert_eq!(l.partner.width, 1440);
        // The whole point: no gap and no overlap at the shared edge.
        assert_eq!(l.panel.x, l.partner.x + l.partner.width as i32);
        assert_eq!(l.panel.width, 480);
        // Full work-area height on both sides, never the monitor height.
        assert_eq!(l.panel.height, WORK.height);
        assert_eq!(l.partner.height, WORK.height);
    }

    #[test]
    fn left_dock_mirrors_it() {
        let l = dock_split(WORK, "left", 480);
        assert_eq!(l.panel.x, 0);
        assert_eq!(l.partner.x, 480);
        assert_eq!(l.partner.width, 1440);
    }

    #[test]
    fn the_split_covers_the_work_area_exactly() {
        for w in [1, 300, 480, 960, 1900, 5000] {
            let l = dock_split(WORK, "right", w);
            assert_eq!(
                l.panel.width + l.partner.width,
                WORK.width,
                "panel {} + partner {} should tile {} exactly",
                l.panel.width,
                l.partner.width,
                WORK.width
            );
        }
    }

    #[test]
    fn a_runaway_divider_drag_cannot_squeeze_the_partner_away() {
        // Dragging the panel edge past the far side of the screen must still
        // leave the app something to be seen in, not a zero-width window.
        let l = dock_split(WORK, "right", 1919);
        assert_eq!(l.partner.width, DOCK_MIN_PARTNER_W);
        assert_eq!(l.panel.width, WORK.width - DOCK_MIN_PARTNER_W);
        assert_eq!(l.panel.x, l.partner.x + l.partner.width as i32);
    }

    #[test]
    fn the_dock_is_anchored_to_the_work_area_not_the_origin() {
        // Second monitor at a negative x, with a taskbar-inset work area.
        let work = capture::Rect {
            x: -1920,
            y: 24,
            width: 1920,
            height: 1000,
        };
        let l = dock_split(work, "right", 480);
        assert_eq!(l.partner.x, -1920);
        assert_eq!(l.panel.x, -480); // work.x + partner width = -1920 + 1440
        assert_eq!(l.panel.y, 24);
        assert_eq!(l.panel.height, 1000);
    }

    // The distinction the whole "moving the panel undocks it" rule turns on: a divider
    // drag is ALSO a move and a resize, so it must survive, while every other drag must
    // not. Getting this backwards either kills the divider or makes the dock unescapable.
    #[test]
    fn a_divider_drag_keeps_the_dock() {
        // Right-docked, user drags the inner edge left: x and width both change, the
        // outer edge and the height do not.
        for w in [480, 600, 900, 380] {
            let panel = capture::Rect { x: 1920 - w, y: 0, width: w as u32, height: 1032 };
            assert!(
                dock_invariant_holds(WORK, panel, "right"),
                "width {w} is a divider position, not an undock"
            );
        }
        for w in [480, 600, 900] {
            let panel = capture::Rect { x: 0, y: 0, width: w as u32, height: 1032 };
            assert!(dock_invariant_holds(WORK, panel, "left"));
        }
    }

    #[test]
    fn dragging_the_panel_off_its_edge_breaks_the_dock() {
        // Titlebar drag: right size, wrong place.
        let moved = capture::Rect { x: 300, y: 200, width: 500, height: 600 };
        assert!(!dock_invariant_holds(WORK, moved, "right"));
        assert!(!dock_invariant_holds(WORK, moved, "left"));

        // Correct edge and width, but no longer full height (top edge dragged down).
        let short = capture::Rect { x: 1440, y: 120, width: 480, height: 912 };
        assert!(!dock_invariant_holds(WORK, short, "right"));

        // Correct height, but pulled away from the edge (outer edge dragged inward).
        let inset = capture::Rect { x: 1300, y: 0, width: 480, height: 1032 };
        assert!(!dock_invariant_holds(WORK, inset, "right"));
    }

    #[test]
    fn the_invariant_holds_on_a_negative_origin_monitor() {
        let work = capture::Rect { x: -1920, y: 24, width: 1920, height: 1000 };
        let docked = capture::Rect { x: -480, y: 24, width: 480, height: 1000 };
        assert!(dock_invariant_holds(work, docked, "right"));
        let docked_left = capture::Rect { x: -1920, y: 24, width: 480, height: 1000 };
        assert!(dock_invariant_holds(work, docked_left, "left"));
        // Same rect, wrong side.
        assert!(!dock_invariant_holds(work, docked_left, "right"));
    }

    #[test]
    fn the_default_fraction_is_a_quarter() {
        let want = (WORK.width as f64 * DOCK_PANEL_FRACTION) as u32;
        assert_eq!(want, 480);
        let l = dock_split(WORK, "right", want);
        assert_eq!(l.partner.width, 1440);
    }
}

#[cfg(test)]
mod pointer_mark_tests {
    use super::*;
    use crate::session_export::PointerState;

    fn rect(x: i32, y: i32, w: u32, h: u32) -> capture::Rect {
        capture::Rect { x, y, width: w, height: h }
    }

    /// The pointer's outcome and the mark's scale, derived the same way for a stored
    /// session's frame as for the export ring's.
    #[test]
    fn the_mark_is_relative_to_the_frame_it_is_stored_with() {
        let frame = rect(100, 50, 1000, 800);
        let (mark, scale) = pointer_for_frame(Some(rect(300, 250, 40, 30)), false, frame, 1000, 800);

        assert!(
            matches!(mark, PointerState::Hit { rect: [200, 200, 40, 30] }),
            "the drawn rect must come back in the frame's own pixels, offset by its origin"
        );
        // Native resolution, so the downscale term is 1 and what is left is the monitor
        // scale -- 1.0 only because this test machine is at 100%.
        assert!((scale - capture::monitor_scale_for_rect(&frame)).abs() < f32::EPSILON);
    }

    /// §4.4's rule, pinned by a case that fails if anyone hardcodes 1.0: a frame that was
    /// downscaled on the way to disk must scale the mark's fixed-size parts with it.
    #[test]
    fn a_downscaled_frame_scales_the_mark_never_assumes_one() {
        let frame = rect(0, 0, 1000, 800);
        let (_, scale) = pointer_for_frame(None, false, frame, 500, 400);
        assert!(
            (scale - capture::monitor_scale_for_rect(&frame) * 0.5).abs() < 1e-6,
            "half the pixels means half the scale, whatever the monitor is set to"
        );
    }

    #[test]
    fn a_rect_outside_the_frame_is_recorded_as_such_not_as_a_miss() {
        let frame = rect(0, 0, 100, 100);
        let (out, _) = pointer_for_frame(Some(rect(5000, 5000, 10, 10)), false, frame, 100, 100);
        assert!(
            matches!(out, PointerState::OffFrame),
            "the locator succeeded; the screenshot just cannot show it"
        );

        let (miss, _) = pointer_for_frame(None, false, frame, 100, 100);
        assert!(matches!(miss, PointerState::Miss), "nothing was drawn at all");
    }

    /// §4.3's drawing half: the mark lands on the picture, near the rect it was recorded
    /// against, and the rest of the frame is untouched.
    #[test]
    fn a_stored_frame_is_redrawn_with_its_pointer_at_the_recorded_place() {
        use crate::ai::session::StoredMark;

        // A plain white 160x160 frame, stored as PNG exactly as the app stores one.
        let blank = image::RgbaImage::from_pixel(160, 160, image::Rgba([255, 255, 255, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(blank)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("test frame encodes");

        let mark = StoredMark {
            pointer: PointerState::Hit { rect: [60, 60, 40, 30] },
            mark_scale: 1.0,
        };
        let out = compose_stored_frame(&png, Some(&mark), 4).expect("composes");

        let changed: Vec<(u32, u32)> = out
            .enumerate_pixels()
            .filter(|(_, _, p)| p.0[0] != 255 || p.0[1] != 255 || p.0[2] != 255)
            .map(|(x, y, _)| (x, y))
            .collect();
        assert!(!changed.is_empty(), "the pointer has to be drawn somewhere");

        // Not a bounding-box test: the mark is padded and floored, so it legitimately spreads
        // past the rect (the exporter draws the same one). What must hold is that the
        // mark is CENTRED on the rect it was recorded against -- a wrong origin or a wrong
        // scale moves that centre, which is the failure §4.4 is about.
        let (x0, y0) = changed.iter().fold((u32::MAX, u32::MAX), |a, b| (a.0.min(b.0), a.1.min(b.1)));
        let (x1, y1) = changed.iter().fold((0, 0), |a, b| (a.0.max(b.0), a.1.max(b.1)));
        let (cx, cy) = ((x0 + x1) as f32 / 2.0, (y0 + y1) as f32 / 2.0);
        // Recorded rect [60, 60, 40, 30] centres at (80, 75).
        assert!(
            (cx - 80.0).abs() <= 4.0 && (cy - 75.0).abs() <= 4.0,
            "mark centred at {cx},{cy}; the rect it was recorded against centres at 80,75"
        );
    }

    #[test]
    fn a_frame_without_a_mark_comes_back_untouched() {
        let blank = image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 255, 255, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(blank)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("test frame encodes");

        // A miss is recorded, but nothing was drawn — the picture must stay clean.
        let miss = crate::ai::session::StoredMark { pointer: PointerState::Miss, mark_scale: 1.0 };
        let out = compose_stored_frame(&png, Some(&miss), 4).expect("composes");
        assert!(out.pixels().all(|p| p.0 == [255, 255, 255, 255]));
    }

    #[test]
    fn the_hint_ring_is_kept_distinct_from_a_hit() {
        let frame = rect(0, 0, 100, 100);
        let (hint, _) = pointer_for_frame(Some(rect(10, 10, 5, 5)), true, frame, 100, 100);
        assert!(matches!(hint, PointerState::Hint { .. }));
    }
}

#[cfg(test)]
mod prompt_assembly_tests {
    use super::*;

    // These pin what `guide` and `send_correction` built inline before the extraction. The
    // replay harness relies on the same functions, so a reorder here would silently change
    // what every eval measured -- better a failing test than a quiet drift.

    #[test]
    fn window_context_keeps_the_order_the_model_has_always_seen() {
        let s = window_context_text(
            Some("Title: 'T'\nRect: [0, 0, 1, 1]"),
            "[PACK]",
            "[ELEMENTS]",
            "[OS]",
            Some("[STATE]"),
            Some("[CLICK]"),
        );
        assert_eq!(
            s,
            "\n[Current Window Info]\nTitle: 'T'\nRect: [0, 0, 1, 1][PACK][ELEMENTS][OS][STATE][CLICK]"
        );
    }

    #[test]
    fn whole_screen_capture_drops_the_header_and_the_pack() {
        assert_eq!(window_context_text(None, "[PACK]", "", "[OS]", None, None), "[OS]");
    }

    #[test]
    fn timing_states_the_gap_and_the_last_click() {
        use std::time::{Duration, Instant};
        let now = Instant::now() + Duration::from_secs(1000);
        let prev = now - Duration::from_secs(6);
        // First turn of a task: nothing to measure from.
        assert_eq!(timing_text(now, None, None), None);
        // Clicked before the previous screenshot: the user has been waiting since.
        let s = timing_text(now, Some(prev), Some(now - Duration::from_secs(75))).unwrap();
        assert!(s.contains("[Timing] This screenshot was taken 6 s after"), "{s}");
        assert!(s.contains("has not clicked in this app since the previous screenshot"), "{s}");
        assert!(s.contains("their last click there was 75 s ago"), "{s}");
        // Clicked since: how long ago.
        let s = timing_text(now, Some(prev), Some(now - Duration::from_secs(2))).unwrap();
        assert!(s.contains("last click in this app was 2 s ago"), "{s}");
        // No click recorded at all.
        let s = timing_text(now, Some(now - Duration::from_secs(125)), None).unwrap();
        assert!(s.contains("2 min 5 s after"), "{s}");
        assert!(s.contains("No click in this app"), "{s}");
    }

    #[test]
    fn a_nameless_icon_gets_the_hint_and_a_wait_step_does_not() {
        use crate::ai::types::TargetRole;
        let win = capture::Rect { x: 0, y: 0, width: 1300, height: 880 };
        let icon = capture::Rect { x: 300, y: 248, width: 31, height: 18 };
        assert!(nameless_hint_allowed(Some(&TargetRole::Button), icon, Some(win)));
        assert!(nameless_hint_allowed(Some(&TargetRole::Checkbox), icon, Some(win)));
        // A wait or scroll step: no role worth pointing at.
        assert!(!nameless_hint_allowed(Some(&TargetRole::Other), icon, Some(win)));
        assert!(!nameless_hint_allowed(None, icon, Some(win)));
        // An empty box, a region-sized box, or no capture to measure against.
        let empty = capture::Rect { x: 0, y: 0, width: 0, height: 0 };
        assert!(!nameless_hint_allowed(Some(&TargetRole::Button), empty, Some(win)));
        let region = capture::Rect { x: 0, y: 0, width: 600, height: 100 };
        assert!(!nameless_hint_allowed(Some(&TargetRole::Button), region, Some(win)));
        assert!(!nameless_hint_allowed(Some(&TargetRole::Button), icon, None));
    }

    #[test]
    fn the_caption_names_what_was_copied() {
        let tpl = "(Copied \u{201c}{text}\u{201d} \u{2014} press Ctrl+V to paste it.)";
        assert_eq!(
            clipboard_note_from(tpl, "Silk Aurora").as_deref(),
            Some("(Copied \u{201c}Silk Aurora\u{201d} \u{2014} press Ctrl+V to paste it.)")
        );
        // No template yet (the panel has not handed one over), or a broken one: nothing added.
        assert_eq!(clipboard_note_from("", "x"), None);
        assert_eq!(clipboard_note_from("copied", "x"), None);
        // A long value is cut so the instruction keeps its room under the caption's clamp.
        let long = "https://example.com/a/very/long/path/that/goes/on/and/on";
        let note = clipboard_note_from("{text}", long).unwrap();
        assert_eq!(note.chars().count(), CLIP_NOTE_MAX_CHARS);
        assert!(note.ends_with('\u{2026}'));
        // Line breaks in the value do not break the caption.
        assert_eq!(clipboard_note_from("{text}", "a\nb").as_deref(), Some("a b"));
    }

    #[test]
    fn next_past_an_unanswered_question_continues_the_session() {
        assert!(is_machine_continuation("[User completed: \"Click File.\"]"));
        assert!(is_machine_continuation(
            "[The user did not answer your question: \"您想找什么？\" — they pressed Next to move on.]"
        ));
        // The user's own words, in any language, are a task or a reply -- never a continuation.
        assert!(!is_machine_continuation("帮我在这个页面上找点东西"));
        assert!(!is_machine_continuation("The user did not answer, so open File"));
        assert!(!is_machine_continuation(""));
    }

    #[test]
    fn the_panel_still_writes_the_lines_the_backend_reads() {
        // The two lines are built in App.svelte and read here; nothing else ties them together.
        let panel = include_str!("../../src/App.svelte");
        assert!(panel.contains(&format!("`{SKIPPED_QUESTION_PREFIX} \"${{unanswered}}\"")));
        assert!(panel.contains(&format!("`{COMPLETED_PREFIX} \"${{completed}}\"]`")));
    }

    #[test]
    fn use_a_appends_the_completed_steps_expectation_only_when_on() {
        let step = |instruction: &str, expected: Option<&str>| {
            let mut s: GuidanceStep =
                serde_json::from_value(serde_json::json!({ "instruction": instruction })).unwrap();
            s.expected_result = expected.map(str::to_string);
            s
        };
        let steps = [
            step("Click File.", Some("The File menu opens.")),
            step("Press Ctrl+C.", None),
        ];
        let done = "[User completed: \"Click File.\"]";
        let on = continuation_task(done, &steps, true);
        assert!(on.starts_with(done));
        assert!(on.contains("[Expected after that step: The File menu opens.]"));
        // Off, no expectation, an unknown step, a resume: unchanged.
        assert_eq!(continuation_task(done, &steps, false), done);
        assert_eq!(continuation_task("[User completed: \"Press Ctrl+C.\"]", &steps, true), "[User completed: \"Press Ctrl+C.\"]");
        assert_eq!(continuation_task("[User completed: \"Click Edit.\"]", &steps, true), "[User completed: \"Click Edit.\"]");
        assert_eq!(continuation_task("", &steps, true), "");
    }

    #[test]
    fn a_refused_byok_key_is_a_code_and_the_relays_is_not() {
        let qwen = "Qwen API error (401 Unauthorized): {\"error\":{\"code\":\"invalid_api_key\"}}";
        assert_eq!(super::panel_error(qwen, "qwen"), "byok_key_rejected");
        assert_eq!(super::panel_error("Gemini API error (401 Unauthorized): x", "gemini"), "byok_key_rejected");
        assert_eq!(super::panel_error(qwen, "managed"), qwen);
        let busy = "Qwen API error (429 Too Many Requests): x";
        assert_eq!(super::panel_error(busy, "qwen"), busy);
    }

    #[test]
    fn continuation_prompt_is_what_guide_built_inline() {
        let task = "[User completed: \"Click Export.\"]";
        let ctx = "\n[Current Window Info]\nTitle: 'Contoso Notes'";
        let p = compose_continuation_prompt(task, "DONE: opened File.", ctx, "Export as PDF", None, "auto");
        let inline = format!(
            "{}{}{}",
            format!(
                "{task} The previous state summary: DONE: opened File.. Here is the current screen. Please provide the next instruction.\n{ctx}"
            ),
            crate::ai::prompts::goal_anchor("Export as PDF"),
            crate::ai::prompts::reply_language_directive(None, "Export as PDF", "auto")
        );
        assert_eq!(p, inline);
        // A resumed session (empty task) opens with the resume template instead.
        let resumed = compose_continuation_prompt("", "S", "", "G", None, "auto");
        assert!(resumed.starts_with(&crate::ai::prompts::session_resume_template("S")));
    }

    #[test]
    fn turn1_prompt_is_request_then_context_then_language_tail() {
        let p = compose_turn1_prompt("Open Settings", "\n[Current Window Info]\nX", None, "auto");
        let head = crate::ai::prompts::initial_context_template("Open Settings");
        let tail = crate::ai::prompts::reply_language_directive(None, "Open Settings", "auto");
        assert_eq!(p, format!("{head}\n\n[Current Window Info]\nX{tail}"));
        // No window context at all: no stray newline before the tail.
        assert_eq!(compose_turn1_prompt("Open Settings", "", None, "auto"), format!("{head}{tail}"));
    }

    #[test]
    fn a_followed_tutorial_rides_later_turns_and_survives_a_save() {
        use crate::tutorial::digest::{Digest, Step};
        let step = |action: &str, control: &str| Step {
            action: action.into(),
            controls: vec![control.into()],
            ..Default::default()
        };
        let mut s = crate::ai::session::Session::new("Replace cat with dog".into());
        assert_eq!(with_session_memory("[CTX]".into(), Some(&s), false, false), "[CTX]");
        let steps = vec![step("Open Edit", "Edit"), step("Click Replace", "Replace..."), step("Click Replace All", "Replace All")];
        let steps = steps.into_iter().enumerate().map(|(i, x)| Step { n: i as u32 + 1, ..x }).collect();
        s.tutorial = Some(crate::tutorial::route::Followed::new(
            "https://example.com/a",
            Digest { title: "Replace".into(), steps, ..Default::default() },
            true,
        ));
        let answer: GuidanceStep =
            serde_json::from_value(serde_json::json!({"instruction": "Click Replace.", "target_text": "Replace"})).unwrap();
        record_exchange(&mut s, "Replace cat with dog", false, "", vec![], None, "S", &[answer], None, &[]);
        let ctx = with_session_memory("[CTX]".into(), Some(&s), false, false);
        assert!(ctx.starts_with("[CTX]\n[Tutorial] Still following the tutorial \"Replace\""), "{ctx}");
        assert!(ctx.contains("1. Open Edit | on screen: \"Edit\"
2. Click Replace"), "the whole list: {ctx}");
        // Stored with the session, so a reopened session keeps following it.
        let back: crate::ai::session::Session = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.tutorial, s.tutorial);
        // A session saved before the field existed loads with none.
        let mut old = serde_json::to_value(&s).unwrap();
        old.as_object_mut().unwrap().remove("tutorial");
        assert!(serde_json::from_value::<crate::ai::session::Session>(old).unwrap().tutorial.is_none());
        // A tutorial sent mid-task replaces this one (`tutorial_for_turn`): its block comes out of
        // the context already built for the turn, and the kept notes after it stay.
        s.add_kept(&["Code 4417".into()]);
        let ctx = with_session_memory("[CTX]".into(), Some(&s), false, false);
        let stale = s.tutorial.as_ref().unwrap().turn_block();
        let without = ctx.replacen(&stale, "", 1);
        assert!(!without.contains("[Tutorial]") && !without.contains("Open Edit"), "{without}");
        assert!(without.starts_with("[CTX]") && without.contains("Code 4417"), "{without}");
    }
}

#[cfg(all(test, windows))]
mod live_pack_locate_tests {
    use super::*;

    /// Live: the locate a step gets, pack hints included, for NAVISUAL_LIVE_TARGET in the window
    /// whose title contains NAVISUAL_LIVE_TITLE. NAVISUAL_LIVE_BBOX="x,y,w,h" (physical px) stands
    /// in for the model's box; NAVISUAL_LIVE_ROLE for its role.
    #[test]
    #[ignore = "reads a live window; run by name"]
    fn live_locate_with_pack_hints() {
        let title = std::env::var("NAVISUAL_LIVE_TITLE").expect("NAVISUAL_LIVE_TITLE");
        let target = std::env::var("NAVISUAL_LIVE_TARGET").expect("NAVISUAL_LIVE_TARGET");
        let hwnd = capture::find_window_by_title(&title, "").expect("no window with that title");
        let bundled = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs");
        let reg = packs::PackRegistry::load(None, Some(bundled.as_path()));
        let (icons, region, scale, named) = pack_locate_hints(&reg, Some(hwnd), &target);
        let names: Vec<String> = icons.iter().map(|(n, _)| n.clone()).collect();
        let icon_target = named && !icons.is_empty();
        let ai_bbox = std::env::var("NAVISUAL_LIVE_BBOX").ok().map(|b| {
            let p: Vec<i32> = b.split(',').map(|s| s.trim().parse().unwrap()).collect();
            capture::Rect { x: p[0], y: p[1], width: p[2] as u32, height: p[3] as u32 }
        });
        let opts = locator::orchestrator::LocateOptions {
            role: std::env::var("NAVISUAL_LIVE_ROLE").ok().filter(|r| !r.is_empty()),
            ai_bbox,
            bbox_decisive: true,
            a11y_timeout_ms: if icon_target { 150 } else { 500 },
            min_confidence: 0.5,
            target_hwnd: Some(hwnd),
            icon_templates: icons,
            icon_region: region,
            icon_target,
            icon_authoring_scale: scale,
            ..Default::default()
        };
        let (hit, trace) = locator::orchestrator::locate(&target, &opts, None).expect("locate");
        println!(
            "\n[live] '{target}' candidates={names:?} icon_target={icon_target} -> {:?} via {:?}; region OCR tried: {}",
            hit.map(|h| (h.bbox, h.role)),
            trace.final_decision,
            trace.ocr.region_ocr_attempted
        );
    }
}

#[cfg(test)]
mod logged_request_tests {
    use super::*;

    #[test]
    fn opting_out_stores_nothing() {
        assert_eq!(clamp_logged_request(Some("where is cell G2?".into()), false), None);
    }

    #[test]
    fn opting_in_stores_the_request_verbatim() {
        assert_eq!(
            clamp_logged_request(Some("why the connected experiences unavailable?".into()), true),
            Some("why the connected experiences unavailable?".to_string())
        );
    }

    #[test]
    fn blank_and_whitespace_only_store_nothing() {
        assert_eq!(clamp_logged_request(None, true), None);
        assert_eq!(clamp_logged_request(Some("".into()), true), None);
        assert_eq!(clamp_logged_request(Some("   \n\t ".into()), true), None);
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        assert_eq!(
            clamp_logged_request(Some("  make pivot table  ".into()), true),
            Some("make pivot table".to_string())
        );
    }

    #[test]
    fn a_pasted_wall_of_text_is_capped() {
        let long = "a".repeat(MAX_LOGGED_REQUEST_CHARS + 500);
        let got = clamp_logged_request(Some(long), true).unwrap();
        assert_eq!(got.chars().count(), MAX_LOGGED_REQUEST_CHARS);
    }

    /// The cap counts characters, not bytes. Slicing a byte range would split a
    /// multi-byte character and panic -- and real task text in prompt_log.jsonl
    /// is full of Chinese, e.g. the Gemini/Claude Code setup questions.
    #[test]
    fn capping_multibyte_text_does_not_panic_and_counts_chars() {
        let cn = "在 Claude Code 中配置并使用 Gemini API".repeat(40);
        assert!(cn.chars().count() > MAX_LOGGED_REQUEST_CHARS);
        let got = clamp_logged_request(Some(cn), true).unwrap();
        assert_eq!(got.chars().count(), MAX_LOGGED_REQUEST_CHARS);
    }

    /// A request exactly at the cap is kept whole -- the boundary is inclusive.
    #[test]
    fn a_request_exactly_at_the_cap_is_untouched() {
        let exact = "b".repeat(MAX_LOGGED_REQUEST_CHARS);
        assert_eq!(clamp_logged_request(Some(exact.clone()), true), Some(exact));
    }
}

#[cfg(test)]
mod autopilot_change_tests {
    use super::*;

    #[test]
    fn sig_downsamples_to_fixed_length() {
        let luma = image::ImageBuffer::from_pixel(200, 120, image::Luma([128u8]));
        assert_eq!(screen_sig_from_luma8(&luma).len(), SIG_LEN);
    }

    #[test]
    fn changed_cells_counts_only_cells_over_delta() {
        let base = vec![100u8; SIG_LEN];
        // Identical → nothing changed.
        assert_eq!(changed_cells(&base, &base), 0);
        // Sub-delta drift (JPEG/caret shimmer) → ignored.
        let mut jitter = base.clone();
        for c in jitter.iter_mut().take(50) {
            *c += CELL_DELTA; // exactly the threshold is NOT over it
        }
        assert_eq!(changed_cells(&base, &jitter), 0);
        // A localized change (a small block of cells moving well past the delta) IS counted,
        // even though it's a tiny fraction of the whole signature — the point of block-diff.
        let mut dialog = base.clone();
        for c in dialog.iter_mut().take(20) {
            *c = 255;
        }
        assert_eq!(changed_cells(&base, &dialog), 20);
        assert!(20 >= AUTOPILOT_MIN_CELLS, "a 20-cell change should fire");
        // Length mismatch is a no-decision, never a false fire.
        assert_eq!(changed_cells(&base, &base[..10]), 0);
    }

    /// `context_diag` is pure instrumentation, so nothing downstream would fail if it silently
    /// degraded to a constant — and a diagnostic that always prints the same thing is worse
    /// than none, because it looks like evidence. Pin that each field is actually produced.
    #[cfg(windows)]
    #[test]
    fn context_diag_emits_all_fields_and_tolerates_a_dead_hwnd() {
        let s = super::context_diag(0); // no such window: must degrade, never panic
        assert!(s.contains("app=?"), "unknown window should report app=? — got {s}");
        assert!(s.contains("tid="), "missing thread id — got {s}");
        assert!(s.contains("apt="), "missing apartment type — got {s}");
        assert!(s.contains("warm:"), "missing keep-warm state — got {s}");
        // The apartment must be one of the values the root-cause hypothesis distinguishes;
        // an unrecognised APTTYPE printing as "?" would make the STA/MTA question unanswerable.
        assert!(
            ["STA", "MTA", "NA", "MAINSTA", "none"]
                .iter()
                .any(|a| s.contains(&format!("apt={a} "))),
            "apartment must resolve to a known value, got {s}"
        );
    }
}

/// The window guidance is currently anchored to — a pin if set, else the last-guided
/// target window. `None` in full-screen mode (no single window) so hashing falls back
/// to the foreground. This is the reference `ahash_of_screen` should hash so autopilot
/// and stale-detection watch the guided app, not whatever is foreground (C5).
fn guidance_target_hwnd(state: &AppState) -> Option<usize> {
    let g = state.guidance.lock();
    if g.full_screen_mode {
        return None;
    }
    g.pinned_hwnd.or(g.target_hwnd)
}

fn hamming64(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Stale-response check: compare the pre-AI-call screen hash against the
/// post-response one and emit `ai_response_stale` when the drift crosses the
/// threshold. The drift is ALWAYS logged (hits and near-misses) so a "banner
/// shows every time" report is diagnosable from the log — the 2026-07-17
/// PowerPoint session needed offline image forensics because nothing recorded
/// the measured drift.
fn emit_stale_if_drifted(
    app: &tauri::AppHandle,
    pre_hash: Option<u64>,
    post_hash: Option<u64>,
    think_ms: u128,
) {
    if think_ms < STALE_MIN_THINK_MS {
        log::info!("[stale] skipped — AI answered in {think_ms} ms (< {STALE_MIN_THINK_MS} ms), so the screenshot is still fresh");
        return;
    }
    match (pre_hash, post_hash) {
        (Some(p), Some(q)) => {
            let drift = hamming64(p, q);
            let stale = drift >= STALE_RESPONSE_THRESHOLD;
            log::info!("[stale] drift={drift}/64 threshold={STALE_RESPONSE_THRESHOLD} think={think_ms} ms emitting={stale}");
            if stale {
                let _ = app.emit("ai_response_stale", serde_json::json!({ "drift": drift }));
            }
        }
        // The post sample is taken on a thread at first token; a response that
        // completes almost immediately after ttft can outrun it. No sample means
        // no check — a missed warning beats a false one.
        _ => log::info!("[stale] no comparison (pre={} post={})", pre_hash.is_some(), post_hash.is_some()),
    }
}

/// Capture a fresh block-diff signature off the blocking pool and store it as the Autopilot
/// baseline. Called at the end of every AI/local guidance event (`guide`, `next_step`,
/// `send_correction`) so the baseline always reflects the screen the user is being directed
/// against, not a drifting 500 ms-old sample. Stale detection is separate (aHash) — it no longer
/// piggybacks on this return value.
async fn anchor_autopilot_baseline(state: &AppState) {
    let target = guidance_target_hwnd(state);
    let sig = tokio::task::spawn_blocking(move || screen_sig_of_screen(target))
        .await
        .ok()
        .flatten();
    *state.screen_sig.lock() = sig;
}

/// Called by the frontend Autopilot polling loop every 500 ms while autopilot
/// is on. Compares the current screen against the *anchored* baseline (set
/// when the AI last gave guidance) — does NOT update the baseline. Without
/// the anchor, the previous design compared each poll against the previous
/// poll, which made the baseline drift with the screen and only caught sudden
/// changes within a 500 ms window.
///
/// The screen capture happens on the blocking pool so it never ties up a tokio
/// async worker — important because this fires twice per second and an in-flight
/// AI streaming request shares those workers.
#[tauri::command]
async fn check_screen_changed(
    state: State<'_, AppState>,
    // The applied sensitivity, passed by the poll loop so the hot path never locks the config.
    // Clamped here too — the command is callable independent of the settings UI.
    min_cells: Option<u32>,
) -> Result<serde_json::Value, String> {
    let threshold = min_cells.unwrap_or(AUTOPILOT_MIN_CELLS).clamp(4, 200);
    let target = guidance_target_hwnd(&state);
    let sig = tokio::task::spawn_blocking(move || screen_sig_of_screen(target))
        .await
        .ok()
        .flatten();
    let changed = {
        let base = state.screen_sig.lock();
        match (sig.as_ref(), base.as_ref()) {
            (Some(s), Some(b)) => changed_cells(s, b) >= threshold,
            _ => false,
        }
    };
    Ok(serde_json::json!({ "changed": changed }))
}

/// Append one AI-call timing row to `%APPDATA%\com.navisual.app\model_timings.csv`
/// so per-model latency can be pulled into a spreadsheet for comparison. Records
/// the pure AI round-trip (capture + locate excluded). Best-effort — write
/// failures are logged and ignored. `elapsed_ms` is the wall-clock AI time;
/// `model` for the managed provider is the client-sent hint (the relay may
/// override server-side).
fn log_model_timing(
    app: &AppHandle,
    provider: &str,
    model: &str,
    elapsed_ms: u128,
    ok: bool,
    steps: usize,
) {
    use std::io::Write;
    let Ok(dir) = app.path().navisual_data_dir() else {
        return;
    };
    let path = dir.join("model_timings.csv");
    let new_file = !path.exists();
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let status = if ok { "ok" } else { "error" };
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut f) => {
            if new_file {
                let _ = writeln!(f, "timestamp,provider,model,elapsed_ms,status,steps");
            }
            let _ = writeln!(f, "{ts},{provider},{model},{elapsed_ms},{status},{steps}");
        }
        Err(e) => log::warn!("model_timings.csv write failed: {e}"),
    }
}

/// Optionally append a trace to the rolling JSONL log. Written when the locate-log
/// toggle OR training capture is on (a training triple needs the verified locate
/// outcome — it's the label); `training` additionally switches rotation to
/// archive-not-delete (see `jsonl_log`).
fn maybe_log_trace(
    app: &AppHandle,
    trace: &locator::trace::LocateTrace,
    log_enabled: bool,
    training: bool,
) {
    if !log_enabled && !training {
        return;
    }
    if let Ok(dir) = app.path().navisual_data_dir() {
        let path = dir.join("locate_log.jsonl");
        if let Err(e) = locator::trace::append_jsonl(&path, trace, training) {
            log::warn!("locate_log.jsonl write failed: {e}");
        }
    }
}

/// Flow A — resolve any pending candidate boxes via state readback: which candidate
/// did the user's real click land on? Called at the start of every backend guidance
/// entry (guide / next_step / send_correction / retry_locate) — by then the user has
/// acted, and the app's own state (Word caret, PowerPoint shape selection, UIA focus)
/// still carries the answer. The resolved pick is banked to the local training mirror
/// as a ground-truth label; an unresolvable or expired pending is dropped honestly.
/// `escalation`: the resolving event is itself another ✗ Wrong (correction /
/// retry_locate) — an explicit rejection of the shown set, so the readback is never
/// trusted as a "chosen" label (the caret may sit in a candidate the user clicked
/// BEFORE deciding it was wrong). Neutral progress events (guide / next_step) pass
/// false and let the baseline comparison separate a real pick from stale state.
async fn resolve_pending_candidates(app: &AppHandle, state: &AppState, escalation: bool) {
    let Some(pending) = state.guidance.lock().pending_candidates.take() else {
        return;
    };
    let age_ms = chrono::Utc::now().timestamp_millis() - pending.armed_ms;
    if age_ms > locator::candidates::PENDING_EXPIRY_MS {
        log::info!("[candidates] pending expired unresolved ({age_ms} ms old)");
        return;
    }
    let training_enabled = state
        .ai_router
        .lock()
        .await
        .config
        .training_capture_enabled;
    let hwnd = pending.target_hwnd;
    let resolved = tokio::task::spawn_blocking(move || {
        locator::candidates::read_acted_rect(hwnd)
    })
    .await
    .ok()
    .flatten();
    let (resolved_bbox, method) = match &resolved {
        Some((rect, method)) => (Some(*rect), *method),
        None => (None, "no-readback"),
    };
    let outcome = locator::candidates::resolution_outcome(
        escalation,
        pending.baseline.as_ref(),
        resolved_bbox.as_ref(),
        &pending.boxes,
    );
    let chosen = match outcome {
        locator::candidates::Outcome::Chosen(i) => Some(i),
        _ => None,
    };
    log::info!(
        "[candidates] resolution: shown={} outcome={} chosen={:?} method={} age={}ms",
        pending.boxes.len(),
        outcome.as_str(),
        chosen,
        method,
        age_ms
    );
    if training_enabled {
        if let Ok(dir) = app.path().navisual_data_dir() {
            let row = serde_json::json!({
                "kind": "candidate_resolved",
                "ts_ms": chrono::Utc::now().timestamp_millis(),
                "request_id": pending.request_id,
                "target_text": pending.target_text,
                "shown": pending.boxes.len(),
                "boxes": pending.boxes,
                "outcome": outcome.as_str(),
                "chosen_index": chosen,
                "method": method,
                "baseline_bbox": pending.baseline,
                "resolved_bbox": resolved_bbox,
            });
            let path = dir.join("training").join("feedback.jsonl");
            if let Err(e) = jsonl_log::append_line(&path, &row.to_string(), true) {
                log::warn!("training candidate row write failed: {e}");
            }
        }
    }
}

/// Arm the candidate state-readback after boxes were shown (Flow A collection or a
/// Flow B ambiguity set): take the app-state baseline NOW so resolution can tell a
/// genuine post-arm click from stale state. No-op under 2 boxes.
async fn arm_candidates_if_shown(
    state: &AppState,
    request_id: Option<String>,
    target_text: Option<&str>,
    boxes: &[capture::Rect],
    hwnd: Option<usize>,
) {
    if boxes.len() < 2 {
        return;
    }
    let baseline_hwnd = hwnd;
    let baseline = tokio::task::spawn_blocking(move || {
        locator::candidates::read_acted_rect(baseline_hwnd).map(|(r, _)| r)
    })
    .await
    .ok()
    .flatten();
    let mut g = state.guidance.lock();
    g.pending_candidates = Some(locator::candidates::PendingCandidates {
        request_id,
        target_text: target_text.unwrap_or_default().to_string(),
        boxes: boxes.to_vec(),
        target_hwnd: hwnd,
        armed_ms: chrono::Utc::now().timestamp_millis(),
        baseline,
    });
}

/// The `[System]` line, resolved once. The OS cannot change under a running process, and this
/// rides on every request -- so the Win32 call happens on the first one and never again.
/// The `[Current Window Info]` block and the context lines under it, in the order the model
/// has always seen them. One function for every place that builds it -- `guide`,
/// `send_correction` and the replay harness (`eval.rs`) -- because the order is part of the
/// prompt, and a third hand-copied sequence would drift from the other two in silence.
///
/// `info` is `capture::get_window_prompt_info`'s text. `None` (a whole-screen capture) drops the
/// header and the pack context with it, exactly as the inline versions did.
fn window_context_text(
    info: Option<&str>,
    pack_context: &str,
    elements_block: &str,
    os_line: &str,
    app_state: Option<&str>,
    click_line: Option<&str>,
) -> String {
    let mut s = String::new();
    if let Some(info) = info {
        s = format!("\n[Current Window Info]\n{info}");
        s.push_str(pack_context);
    }
    s.push_str(elements_block);
    s.push_str(os_line);
    if let Some(block) = app_state {
        s.push_str(block);
    }
    if let Some(line) = click_line {
        s.push_str(line);
    }
    s
}

/// `text`, then the window context on the next line when there is any. (Was the `add_grid`
/// closure in `guide`, named for a grid suffix that no longer exists; its last use is now
/// `compose_reply_prompt`.)
fn with_window_context(text: String, window_context: &str) -> String {
    if !window_context.is_empty() {
        format!("{text}\n{window_context}")
    } else {
        text
    }
}

/// The first-turn user message: the request, the window context under it, and the
/// reply-language anchor at the tail. Shared with the replay harness so an eval result
/// measures the prompt the app actually sends.
fn compose_turn1_prompt(
    task: &str,
    window_context: &str,
    reply_sample: Option<&str>,
    voice_language: &str,
) -> String {
    format!(
        "{}{}",
        with_window_context(crate::ai::prompts::initial_context_template(task), window_context),
        crate::ai::prompts::reply_language_directive(reply_sample, task, voice_language)
    )
}

/// A continuation turn's user message -- Next, a screen change, or a resumed session: the
/// machine-built `[User completed: …]` line with the state summary (or the resume template when
/// `task` is empty), the window context under it, then the goal and reply-language anchors at
/// the tail. Extracted from `guide` for the same reason as `compose_turn1_prompt`: the replay
/// harness sends turn 2 through it, so an eval of a continuation measures what the app sends.
fn compose_continuation_prompt(
    task: &str,
    summary: &str,
    window_context: &str,
    original_task: &str,
    reply_sample: Option<&str>,
    voice_language: &str,
) -> String {
    let base = if task.is_empty() {
        crate::ai::prompts::session_resume_template(summary)
    } else {
        format!(
            "{task} The previous state summary: {summary}. \
            Here is the current screen. Please provide the next instruction.",
        )
    };
    format!(
        "{}{}{}",
        with_window_context(base, window_context),
        // Restate the goal. CLAUDE.md and a comment in `guide` both once claimed
        // `prompts::language_anchor` already did this on every continuation turn -- that
        // function never existed; `reply_language_directive` kept the language half and
        // dropped the goal half. Without this the objective is stated once on turn 1 and
        // then evicted with the window, leaving the model steering from its own rolling
        // summary (memory-management-plan.md §1).
        crate::ai::prompts::goal_anchor(original_task),
        crate::ai::prompts::reply_language_directive(reply_sample, original_task, voice_language)
    )
}

/// A typed reply mid-session (`is_reply`): the user's own words with the window context under
/// them, then the goal and reply-language anchors. The state summary does not ride in this text
/// -- it goes to `send_guidance_request` separately. Extracted from `guide` so the replay
/// harness's multi-turn sessions (S3) send what the app sends.
fn compose_reply_prompt(
    task: &str,
    window_context: &str,
    original_task: &str,
    reply_sample: Option<&str>,
    voice_language: &str,
) -> String {
    format!(
        "{}{}{}",
        with_window_context(task.to_string(), window_context),
        crate::ai::prompts::goal_anchor(original_task),
        crate::ai::prompts::reply_language_directive(reply_sample, original_task, voice_language)
    )
}

/// Whether this request offers `recall` (H6): its switch is on and the session has kept a screen.
fn recall_offered(router: &ai::router::AiRouter) -> bool {
    router.config.recall
        && router
            .session_manager
            .current_session
            .as_ref()
            .is_some_and(|s| !s.recall_screens.is_empty())
}

/// What the look tools may look at for this request -- H2 zoom and H4 read_text on the native
/// frame, H6 recall on the earlier screens, H3 ui_tree on the accessibility tree -- each only
/// when its switch is on (`INSPECT`, `RECALL`, `UI_TREE`). The replay harness had them all; the
/// app had none until L1 step 3 needed the harness measured live (2026-10-12). Every field is
/// set on every request: a value left from the last one would offer a tool its switch no longer
/// allows, or a screen that has gone.
async fn set_look_sources(
    router: &mut ai::router::AiRouter,
    hwnd: Option<usize>,
    capture_rect: Option<capture::Rect>,
    ocr_png: Option<&[u8]>,
) {
    router.inspect_frame = if router.config.inspect != ai::inspect::Mode::Off {
        ocr_png
            .and_then(|png| image::load_from_memory(png).ok())
            .map(|img| std::sync::Arc::new(img.to_rgb8()))
    } else {
        None
    };
    router.recall_screens = if recall_offered(router) {
        router
            .session_manager
            .current_session
            .as_ref()
            .map(|s| std::sync::Arc::new(s.recall_screens.clone()))
    } else {
        None
    };
    router.ui_snapshot = None;
    #[cfg(windows)]
    if router.config.ui_tree {
        if let (Some(h), Some(r)) = (hwnd, capture_rect) {
            let read = tokio::time::timeout(
                std::time::Duration::from_millis(2000),
                tokio::task::spawn_blocking(move || locator::a11y::snapshot_ui_tree(h)),
            )
            .await;
            match read {
                Ok(Ok(Ok(nodes))) => {
                    router.ui_snapshot = Some(std::sync::Arc::new(ai::inspect::UiSource {
                        nodes,
                        capture: [r.x, r.y, r.width as i32, r.height as i32],
                    }))
                }
                Ok(Ok(Err(why))) => log::info!("[looks] ui_tree unavailable: {why}"),
                _ => log::info!("[looks] ui_tree read timed out or failed; not offered this turn"),
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (hwnd, capture_rect);
    if router.inspect_frame.is_some() || router.recall_screens.is_some() || router.ui_snapshot.is_some() {
        log::info!(
            "[looks] offered this request: frame={} recall_screens={} ui_tree_nodes={}",
            router.inspect_frame.as_ref().map(|f| format!("{}x{}", f.width(), f.height())).unwrap_or_else(|| "-".into()),
            router.recall_screens.as_ref().map(|s| s.len()).unwrap_or(0),
            router.ui_snapshot.as_ref().map(|u| u.nodes.len()).unwrap_or(0)
        );
    }
}

/// The window context with the session's memory after it: the kept notes, the tutorial being
/// followed, the planned route, then the list of earlier screens when that is on. Each only when it has anything in it. One
/// function for `guide`, `send_correction` and the replay harness.
fn with_session_memory(
    window_context: String,
    session: Option<&crate::ai::session::Session>,
    list_on: bool,
    offer_recall: bool,
) -> String {
    let Some(s) = session else { return window_context };
    let tutorial = s.tutorial.as_ref().map(|t| t.turn_block()).unwrap_or_default();
    if !tutorial.is_empty() {
        log::info!("[tutorial] this turn carries the list ({} chars)", tutorial.chars().count());
    }
    let mut parts = vec![window_context, s.kept_notes(), tutorial, s.planned_route()];
    if list_on {
        parts.push(s.earlier_screens(offer_recall));
    }
    parts.retain(|p| !p.is_empty());
    parts.join("\n")
}

/// What the panel is told of a failed request: a code it translates where one fits, else the
/// error as it came. A BYOK key the provider refuses (HTTP 401) is `byok_key_rejected`: the raw
/// answer, in English with the provider's JSON, told a Chinese user nothing about what to do
/// (2026-12-09, a 96-character paste saved as the Qwen key). The relay's own 401 is not the
/// user's key, so the managed provider keeps its text.
fn panel_error(err: &str, provider: &str) -> String {
    if provider != "managed" && err.contains(" API error (401") {
        log::warn!("[ai] {provider} refused the API key: {err}");
        return "byok_key_rejected".into();
    }
    err.to_string()
}

/// The tutorial step an answer says it is on (`tutorial_step`), kept with the tutorial: a long
/// page read in parts carries the list around it (`Followed::list_range`).
fn note_tutorial_step(session: &mut crate::ai::session::Session, step: Option<u32>) {
    let (Some(n), Some(f)) = (step, session.tutorial.as_mut()) else { return };
    let before = f.at_step;
    if f.set_at_step(n) {
        let (from, to) = f.list_range();
        log::info!("[tutorial] the user is at step {n} (was {before:?}): later turns carry steps {from}-{to}");
    } else if before != f.at_step {
        log::debug!("[tutorial] the user is at step {n}");
    }
}

/// What an answer writes into the session: the model-owned goal and plan, the state summary,
/// the user's turn (with the window it was on) and the assistant's steps. Extracted from `guide` so a replayed multi-turn
/// session (S3) remembers exactly what the app remembers -- the window, the pinning and the
/// summary are the whole of the app's working memory, and a harness copy would drift.
#[allow(clippy::too_many_arguments)]
fn record_exchange(
    session: &mut crate::ai::session::Session,
    task: &str,
    is_next_requery: bool,
    response_goal: &str,
    response_plan_outline: Vec<String>,
    response_plan_completed_count: Option<usize>,
    state_summary: &str,
    steps: &[GuidanceStep],
    window_title: Option<String>,
    keep: &[String],
) {
    // The model owns the goal (stage 2). Empty means "unchanged", so a model that ignores
    // the field leaves the stored goal alone rather than wiping it — the failure mode here
    // must be inaction, never destruction.
    if !response_goal.trim().is_empty() && response_goal.trim() != session.task_description {
        log::info!(
            "[memory] goal (model): {:?} -> {:?}",
            session.task_description,
            response_goal
        );
        session.set_task_description(response_goal.trim().to_string());
    }
    // Same contract as goal: empty means "unchanged". Unlike goal, a non-empty
    // outline always replaces rather than being compared first — a revised route
    // is the expected, routine case (the model is meant to redraw it as the plan
    // develops), not a rare correction worth logging every time.
    if !response_plan_outline.is_empty() {
        session.set_plan_outline(response_plan_outline);
    }
    // Applied AFTER set_plan_outline so a same-turn revision clamps the count
    // against the NEW list length, not a stale one.
    if let Some(count) = response_plan_completed_count {
        session.set_plan_completed_count(count);
    }
    session.update_state(state_summary.to_string());
    let user_turn_text = if task.is_empty() {
        "Next".to_string()
    } else {
        task.to_string()
    };
    // Pin turns where the user stated intent IN THEIR OWN WORDS — the opening task and any
    // `needs_input` answer. Those are the only turns the model cannot reconstruct from a
    // summary. Retention by KIND, not recency.
    //
    // `!task.is_empty()` alone is NOT that test, and using it pinned 18 of 36 turns in a
    // live 16-step session (2026-08-14): a → Next re-query carries a machine-built
    // "[User completed: …]" string, so `task` is non-empty and every turn got pinned —
    // which makes pinning meaningless and stops the window evicting user turns at all,
    // growing the prompt without bound. `is_next_requery` is the discriminator (it is
    // `is_machine_continuation(task)`, set at the top of `guide`).
    let pinned = !task.is_empty() && !is_next_requery;
    session.add_turn_pinned("user", user_turn_text, None, pinned);
    session.set_last_user_turn_title(window_title);
    // After the user turn, so a fact is numbered with the turn it was kept on.
    session.add_kept(keep);
    let content = steps
        .iter()
        .map(|s| s.instruction.clone())
        .collect::<Vec<_>>()
        .join("\n");
    session.add_turn("assistant", content, Some("...".to_string()));
}

/// The panel's → Next re-query sends one of two lines it builds itself (App.svelte, `nextStep`):
/// a step the user completed, or a question the user did not answer. Both are the app's words,
/// and both continue the session.
pub(crate) const COMPLETED_PREFIX: &str = "[User completed:";
pub(crate) const SKIPPED_QUESTION_PREFIX: &str = "[The user did not answer your question:";

/// Is `task` one of the panel's own continuation lines rather than something the user typed?
///
/// Only the completion line was recognised until 2026-11-21. Next past an unanswered question
/// was taken for a NEW task: the session, its history and its goal were dropped, and the
/// language sample was read from the English briefing, so a Chinese user was answered in
/// English (seen live, mainland routing test, Speed tier). Any provider, any version.
pub(crate) fn is_machine_continuation(task: &str) -> bool {
    task.starts_with(COMPLETED_PREFIX) || task.starts_with(SKIPPED_QUESTION_PREFIX)
}

/// Use A of H1 (harness-plan.md): the `[User completed: "…"]` line, followed by the completed
/// step's own `expected_result` (`prompts::expectation_note`), when the switch is on and the
/// step carried one. The step is found by its instruction, because the frontend builds the line
/// from it. Anything else -- the switch off, a resumed session, an unknown step, a step without
/// an expectation -- returns `task` unchanged.
fn continuation_task(task: &str, steps: &[GuidanceStep], expected_result: bool) -> String {
    if !expected_result {
        return task.to_string();
    }
    let done = task
        .strip_prefix("[User completed: \"")
        .and_then(|t| t.strip_suffix("\"]"));
    match done
        .and_then(|d| steps.iter().find(|s| s.instruction == d))
        .and_then(|s| s.expected_result.as_deref())
    {
        Some(e) => format!("{task}{}", crate::ai::prompts::expectation_note(e)),
        None => task.to_string(),
    }
}

fn os_context_line() -> &'static str {
    static LINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LINE.get_or_init(|| match capture::os_version() {
        Some(os) => {
            log::info!("[system] reported to AI: {os}");
            crate::ai::prompts::os_context(&os)
        }
        // Unreadable is not worth a guess: saying nothing leaves the model where it was
        // before this existed, while a wrong version is worse than none.
        None => {
            log::warn!("[system] OS version unreadable; the AI gets no [System] line");
            String::new()
        }
    })
}

/// L1 app-state block for the prompt, bounded so a wedged script channel can never
/// stall a capture (the channel's own connect/read timeouts are ~200/700 ms; this is
/// the outer safety net, mirroring `enumerate_context_snapshot_bounded`'s contract).
fn app_state_snapshot(hwnd: Option<usize>) -> Option<String> {
    let started = std::time::Instant::now();
    let block = locator::adapters::app_state_block(hwnd)?;
    log::info!(
        "[app_state] block collected in {} ms ({} chars)",
        started.elapsed().as_millis(),
        block.len()
    );
    Some(block)
}

/// When the screenshot the model last saw was taken. Not keyed by session: a new task's first
/// turn resets it (it may still run under the previous session's id), and every later turn
/// measures from the one before.
static LAST_AI_SHOT: parking_lot::Mutex<Option<std::time::Instant>> = parking_lot::Mutex::new(None);

/// "6 s", "2 min 5 s".
fn fmt_secs(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s < 120 {
        format!("{s} s")
    } else {
        format!("{} min {} s", s / 60, s % 60)
    }
}

/// The `[Timing]` line: how long since the screenshot the model saw last, and since the user's
/// last click in the guided app. A model sees each screenshot as a still, so two frames of a
/// loading screen read the same whether five seconds or a minute separate them; it closed a
/// dialog that was still loading and quit OrcaSlicer over it (L1, 2026-12-06). How long to wait
/// stays the model's judgement, and the user's -- local code only states the times. Mouse
/// clicks only, from `last_click`: keyboard input is deliberately never observed (privacy), and
/// the system-wide last-input time would only report the user pressing Next.
fn timing_line(now: std::time::Instant, opens_task: bool, last_click: Option<std::time::Instant>) -> Option<String> {
    let prev = LAST_AI_SHOT.lock().replace(now);
    timing_text(now, if opens_task { None } else { prev }, last_click)
}

fn timing_text(
    now: std::time::Instant,
    prev: Option<std::time::Instant>,
    last_click: Option<std::time::Instant>,
) -> Option<String> {
    let prev = prev?;
    let since_prev = now.saturating_duration_since(prev);
    let mut s = format!(
        "\n[Timing] This screenshot was taken {} after the previous one you saw.",
        fmt_secs(since_prev)
    );
    match last_click {
        Some(c) if c > prev => s.push_str(&format!(
            " The user's last click in this app was {} ago.",
            fmt_secs(now.saturating_duration_since(c))
        )),
        Some(c) => s.push_str(&format!(
            " The user has not clicked in this app since the previous screenshot; their last click \
             there was {} ago.",
            fmt_secs(now.saturating_duration_since(c))
        )),
        None => s.push_str(" No click in this app has been recorded since then."),
    }
    s.push('\n');
    Some(s)
}

/// A line when Windows marks the guided app "Not Responding". The screenshot then shows the
/// frozen frame Windows keeps in its place, which looks like any other screen; this is the only
/// way the model learns the app is busy rather than idle.
fn hung_line(hwnd: Option<usize>) -> Option<String> {
    #[cfg(windows)]
    {
        if hwnd.is_some_and(capture::window_is_hung) {
            return Some(format!(
                "{nl}[App status] Windows reports this app as \"Not Responding\" right now: it is \
                 busy (often loading) and does not react to input until it finishes.{nl}",
                nl = '\n'
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = hwnd;
    None
}

/// Two optional prompt lines as one, either or both absent.
fn join_lines(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}{b}")),
        (a, b) => a.or(b),
    }
}

/// How stale a recorded click may be and still be worth telling the AI about. Long enough to
/// cover a user reading an instruction and acting on it; short enough that a click from a
/// previous, abandoned line of work is never presented as "what they just did".
const LAST_CLICK_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(120);

/// Arm the click hook for the window being guided and render the `[Last user action]` line.
/// Arming here means the hook is always pointed at the app of the *current* target before the
/// user's next click, and is disarmed (pid 0) whenever there is no single target — full-screen
/// mode included, where "which app did they click" has no answer worth reporting.
fn last_click_snapshot(hwnd: Option<usize>, report: bool) -> Option<String> {
    #[cfg(windows)]
    {
        let pid = hwnd
            .filter(|h| *h != 0)
            .and_then(capture::pid_for_hwnd)
            .unwrap_or(0);
        last_click::set_target_pid(pid);
        if pid == 0 {
            return None;
        }
        let line = last_click::describe(LAST_CLICK_MAX_AGE)?;
        if !report {
            log::info!("[click] not reported, a new task has asked for nothing yet: {}", line.trim());
            return None;
        }
        log::info!("[click] reported to AI: {}", line.trim());
        Some(line)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, report);
        None
    }
}

/// The session's current goal, for `GuideResponse.goal` (stage 4). Read from the live session
/// rather than the request's `task` so it reflects a goal PROMOTED from a `needs_input` reply —
/// the whole point being that the opener is often not the goal.
///
/// Uses `try_lock`: this is display-only, and blocking a response on a router lock that a
/// concurrent locate may hold would trade a real capability for a cosmetic one.
fn session_goal(state: &AppState) -> String {
    state
        .ai_router
        .try_lock()
        .ok()
        .and_then(|r| {
            r.session_manager
                .current_session
                .as_ref()
                .map(|s| s.task_description.clone())
        })
        .unwrap_or_default()
}

/// The session's current route overview, for `GuideResponse.plan_outline`. Same
/// try_lock rationale as `session_goal` — display-only, never worth blocking a
/// response on.
fn session_plan_outline(state: &AppState) -> Vec<String> {
    state
        .ai_router
        .try_lock()
        .ok()
        .and_then(|r| {
            r.session_manager
                .current_session
                .as_ref()
                .map(|s| s.plan_outline.clone())
        })
        .unwrap_or_default()
}

/// The session's current progress into `plan_outline`, for `GuideResponse.plan_completed_count`.
/// Already clamped in-bounds by `Session::set_plan_completed_count` — safe to use directly as
/// an array index / highlight cutoff with no further range-checking.
fn session_tutorial_card(state: &AppState) -> Option<tutorial::route::Card> {
    state
        .ai_router
        .try_lock()
        .ok()
        .and_then(|r| r.session_manager.current_session.as_ref().and_then(|s| s.tutorial.as_ref().map(|f| f.card())))
}

fn session_plan_completed_count(state: &AppState) -> usize {
    state
        .ai_router
        .try_lock()
        .ok()
        .and_then(|r| {
            r.session_manager
                .current_session
                .as_ref()
                .map(|s| s.plan_completed_count)
        })
        .unwrap_or_default()
}

/// Exe filename stem for `LocateTrace.app_name` — PII-free app identity (see the field's
/// doc comment for why this is the exe stem and not the resolved display title).
fn trace_app_name(hwnd_opt: Option<usize>) -> Option<String> {
    let info = capture::get_window_info_for_hwnd(hwnd_opt?)?;
    let stem = std::path::Path::new(&info.exe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&info.exe_name)
        .to_string();
    Some(stem)
}

/// Developer option — append the exact prompt sent to the AI to a single running
/// `prompt_log.jsonl`. Written when the prompt-log toggle OR training capture is on
/// (training triples need the prompt; the toggle alone shouldn't have to be
/// remembered separately). Covers every call site (guide/reply/requery/correction),
/// unlike `debug_screenshot_enabled`'s per-call `prompt_<ts>.txt` dumps (guide()
/// only). System prompt is static and never logged — see `ai/prompts.rs`. With
/// training capture on, the entry also carries the parsed response, the
/// request-id join keys, and archive-not-delete rotation (prompt_log.rs docs).
fn maybe_log_prompt(
    app: &AppHandle,
    log_enabled: bool,
    training: bool,
    fields: prompt_log::PromptLogFields<'_>,
) {
    if !log_enabled && !training {
        return;
    }
    let entry = prompt_log::PromptLogEntry::new(fields);
    if let Ok(dir) = app.path().navisual_data_dir() {
        let path = dir.join("prompt_log.jsonl");
        if let Err(e) = prompt_log::append_jsonl(&path, &entry, training) {
            log::warn!("prompt_log.jsonl write failed: {e}");
        }
    }
}

/// Training capture (llm-finetuning-eval.md §5b): persist the exact AI-sent JPEG as
/// `training/shot_<request_id>.jpg`. Returns the app-data-relative filename for the
/// prompt-log entry's `screenshot_file`. The `training/` dir is deliberately exempt
/// from `cleanup_old_debug_artifacts` — it only exists when the toggle is on, and
/// accumulation is its purpose.
fn save_training_shot(base_dir: Option<&std::path::Path>, request_id: &str, jpeg: &[u8]) -> Option<String> {
    let dir = base_dir?.join("training");
    std::fs::create_dir_all(&dir).ok()?;
    let name = format!("shot_{request_id}.jpg");
    std::fs::write(dir.join(&name), jpeg).ok()?;
    Some(format!("training/{name}"))
}

/// Nav-Pack prompt injection (Workstream C): if a loaded pack's `window_title_pattern`
/// matches the focused window, return its formatted guidance + shortcut block to append to
/// the prompt; empty string otherwise. Keeps the lookup out of the two guidance call sites.
///
/// A learned guide for the same app follows as a block of its own (H7b); `focus` -- the
/// request and the session's goal -- chooses which of a long guide's notes go in whole.
fn active_pack_context(state: &AppState, hwnd: usize, focus: &str, session: &str) -> String {
    let registry = &state.packs;
    let title = capture::get_window_title(hwnd);
    let mut out = match registry.get_active_pack(&title) {
        Some(pack) => {
            log::debug!("nav-pack '{}' active for '{}'", pack.manifest.id, title);
            ai::prompts::pack_context_block(
                &pack.manifest.target_app,
                &pack.manifest.system_prompt_injection,
                &pack.manifest.shortcuts,
            )
        }
        None => String::new(),
    };
    if let Some(app) = learned_app(Some(hwnd)) {
        out.push_str(&state.learned.lock().prompt_block(&app, focus, session));
    }
    out
}

/// H7b: the guided app as the learned guide knows it. `None` without a single target window.
fn learned_app(hwnd: Option<usize>) -> Option<packs::learn::AppKey> {
    let hwnd = hwnd.filter(|h| *h != 0)?;
    let (exe, name, version) = capture::app_identity(hwnd)?;
    Some(packs::learn::AppKey { exe, name, version, title: capture::get_window_title(hwnd) })
}

/// A test run's own data folder, from `NAVISUAL_DATA_DIR` (an absolute path), read once.
///
/// The dev build is the same app as the installed one (`com.navisual.app`), so without this a live
/// test writes into the founder's sessions, training data, usage, packs and login: on 2026-10-11
/// six test requests pruned six of the founder's sessions for good. Set, it moves everything the
/// app keeps -- data, logs, WebView2 storage, and the vault entries it writes (`credvault`).
/// Unset, nothing changes.
pub(crate) fn isolated_data_dir() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os("NAVISUAL_DATA_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    })
    .as_deref()
}

/// The app's data folder: the isolated one when a test run set it, else Tauri's app-local one.
/// Every path the app keeps hangs off this, so one switch moves all of them.
trait DataDir {
    fn navisual_data_dir(&self) -> tauri::Result<PathBuf>;
}

impl<R: tauri::Runtime> DataDir for tauri::path::PathResolver<R> {
    fn navisual_data_dir(&self) -> tauri::Result<PathBuf> {
        match isolated_data_dir() {
            Some(dir) => Ok(dir.to_path_buf()),
            None => self.app_local_data_dir(),
        }
    }
}

fn learned_today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// H7b: show the learned guide the clicks made in the guided app since it last looked. Called
/// before each new step goes on screen, so they are matched against the step that was there.
fn learned_clicks(state: &AppState, app: &packs::learn::AppKey) {
    use std::sync::atomic::Ordering;
    let new = last_click::history_after(state.learned_click_gen.load(Ordering::Relaxed));
    if let Some(r) = new.last() {
        state.learned_click_gen.store(r.gen, Ordering::Relaxed);
    }
    let clicks: Vec<packs::learn::Click> = new
        .into_iter()
        .map(|r| packs::learn::Click { role: r.role, name: r.name, parent: r.parent })
        .collect();
    state.learned.lock().clicks(app, &clicks, &learned_today());
}

/// H7b: pass over the clicks made so far without matching them.
fn learned_skip_clicks(state: &AppState) {
    use std::sync::atomic::Ordering;
    if let Some(r) = last_click::history_after(state.learned_click_gen.load(Ordering::Relaxed)).last() {
        state.learned_click_gen.store(r.gen, Ordering::Relaxed);
    }
}

/// H7b: a step went on screen. `list` is the [Screen Elements] captured with this very screen,
/// or `None` when the list on hand predates it.
fn learned_step_shown(
    state: &AppState,
    app: Option<&packs::learn::AppKey>,
    step: &GuidanceStep,
    located: bool,
    list: Option<&[String]>,
) {
    if let Some(app) = app {
        state.learned.lock().step_shown(app, step.target_text.as_deref(), located, list, &learned_today());
    }
}

/// What a learned guide's notes are chosen against: the request and the session's goal.
fn guide_focus(task: &str, session: Option<&crate::ai::session::Session>) -> String {
    match session {
        Some(s) => format!("{task} {}", s.task_description),
        None => task.to_string(),
    }
}

/// Pass-3 icon templates: `(icon_name, image bytes)` pairs.
type IconTemplates = Vec<(String, Vec<u8>)>;

/// Workstream B: pack-derived locate hints for `target_text` on the focused window —
/// candidate icon crops `(name, bytes)` for Pass-3 template matching, plus the `element_hints`
/// search region (fractional rect) that makes matching independent of the AI bbox. All empty/
/// None (the common case) when there's no focused window, no active pack, or no match — so
/// Pass 3 stays a no-op. The last value says whether the target names one of those icons in
/// full, the test for an icon target. Reads icon files lazily here; only reached on a real locate.
fn pack_locate_hints(
    registry: &packs::PackRegistry,
    hwnd: Option<usize>,
    target_text: &str,
) -> (IconTemplates, Option<[f32; 4]>, f32, bool) {
    let Some(hwnd) = hwnd.filter(|h| *h != 0) else {
        return (Vec::new(), None, 1.0, false);
    };
    if registry.is_empty() {
        return (Vec::new(), None, 1.0, false);
    }
    let title = capture::get_window_title(hwnd);
    let Some(pack) = registry.get_active_pack(&title) else {
        return (Vec::new(), None, 1.0, false);
    };
    let icons = pack
        .candidate_icons(target_text)
        .into_iter()
        .filter_map(|a| std::fs::read(&a.path).ok().map(|bytes| (a.stem.clone(), bytes)))
        .collect();
    (
        icons,
        pack.region_hint_for(target_text),
        pack.authoring_scale(),
        pack.names_an_icon(target_text),
    )
}

/// Workstream P (v0.7) — curated starter tasks from the nav-pack matching `hwnd`'s
/// window, for the cold-start prefill dropdown. Empty when no pack matches or the
/// pack has none; the frontend falls back to its generic "Show me around {app}".
#[tauri::command]
fn get_pack_starters(state: State<'_, AppState>, hwnd: u64) -> Vec<String> {
    #[cfg(windows)]
    {
        if hwnd == 0 || state.packs.is_empty() {
            return Vec::new();
        }
        let title = capture::get_window_title(hwnd as usize);
        state
            .packs
            .get_active_pack(&title)
            .map(|pack| pack.manifest.starter_tasks.iter().take(3).cloned().collect())
            .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        let _ = (state, hwnd);
        Vec::new()
    }
}

/// Of the key combos a step names, the ones another program holds for itself (`held_keys`). The
/// panel passes what it does not hold itself; what this finds is told to the user there and to the
/// model on the next request.
#[tauri::command]
fn combos_held_elsewhere(combos: Vec<String>) -> Vec<String> {
    held_keys::probe(&combos)
}

/// The panel registers its global shortcuts through the plugin's JS API, so neither what it holds
/// nor what it failed to take ever reached this log: two Navisual windows fighting over
/// Ctrl+Shift+` (2026-10-16) were found in the process list. One line per registration pass and
/// per failure (rule 1). Capped, because the text comes from the webview.
#[tauri::command]
fn log_hotkeys(line: String) {
    let line: String = line.chars().take(300).collect();
    log::info!("[hotkeys] {line}");
}

/// Voice input runs entirely in the webview, so the language it listened for and how each attempt
/// ended never reached this log: "Auto" quietly meant the OS language, and an English Windows with
/// a Chinese interface turned Mandarin into English words with nothing here to say why
/// (2026-11-08). One line per attempt and per outcome (rule 1); the transcript's length, never its
/// words. Capped, because the text comes from the webview.
#[tauri::command]
fn log_voice(line: String) {
    let line: String = line.chars().take(200).collect();
    log::info!("[voice] {line}");
}

/// The updater runs from the webview, and the panel swallowed every failure: a manual check that
/// failed, or an install whose download or signature failed, left no line saying which check it
/// was or how it ended (2026-11-22, a mainland machine that could not reach GitHub). One line per
/// failure (rule 1). Capped, because the text comes from the webview.
#[tauri::command]
fn log_update(line: String) {
    let line: String = line.chars().take(300).collect();
    log::warn!("[update] {line}");
}

/// Deployment status of the pack-shipped Blender add-on (the script-channel bridge):
/// which Blender installs exist, whether each has the add-on, and whether any is older
/// than the version the pack ships. Drives the panel's install prompt.
#[tauri::command]
fn blender_addon_status(
    state: State<'_, AppState>,
    hwnd: u64,
) -> packs::addon_install::AddonStatus {
    let dir = state.packs.get_by_id("blender").map(|p| p.dir.clone());
    let version = blender_target_version(hwnd);
    let mut st = packs::addon_install::status(dir.as_deref(), version.as_deref());
    // The file check cannot see a bridge loaded any other way -- a portable Blender with its
    // own config folder, a startup script. L1 ran with the bridge answering every query while
    // the panel offered to install it (2026-10-12). Ask the bridge itself, and count it only
    // when it runs in the Blender this prompt is about.
    #[cfg(windows)]
    if st.needs_action {
        if let (Some((running, blender)), Some(target)) =
            (locator::adapters::blender::running_bridge(), st.target_version.as_deref())
        {
            let same_blender = blender == target || blender.starts_with(&format!("{target}."));
            if same_blender && st.pack_version.is_some_and(|pv| running >= pv) {
                log::info!(
                    "[addon] bridge v{running} already running in Blender {blender}; no install offer"
                );
                st.running_version = Some(running);
                st.needs_action = false;
            }
        }
    }
    st
}

/// Config-folder version ("5.1") of the Blender the prompt is about. Scoping to the
/// TARGET is what keeps the offer about the Blender in front of the user.
///
/// Two sources, because neither alone covers every version: the window title carries
/// it on 4.x+ ("… - Blender 5.1.2"), while **Blender ≤3.x titles its window just
/// "Blender"** — for those, the `<major>.<minor>` resource folder beside `blender.exe`
/// is authoritative (live 2026-07-19: title-only made 3.6 permanently silent).
fn blender_target_version(hwnd: u64) -> Option<String> {
    #[cfg(windows)]
    {
        if hwnd == 0 {
            return None;
        }
        let hwnd = hwnd as usize;
        let from_title =
            packs::addon_install::config_version_from_title(&capture::get_window_title(hwnd));
        from_title.or_else(|| {
            locator::adapters::window_exe_path(hwnd)
                .as_deref()
                .and_then(packs::addon_install::config_version_from_exe)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        None
    }
}

/// Copy the pack's add-on into every detected Blender config directory. Explicitly
/// user-initiated (writing into another application's config dir is not something to do
/// silently), and deliberately does NOT enable it — the Add-ons checkbox stays the
/// consent gate. Returns what the user must do next.
#[tauri::command]
fn install_blender_addon(
    state: State<'_, AppState>,
    hwnd: u64,
) -> packs::addon_install::InstallResult {
    let dir = state.packs.get_by_id("blender").map(|p| p.dir.clone());
    let version = blender_target_version(hwnd);
    let result = packs::addon_install::install(dir.as_deref(), version.as_deref());
    log::info!(
        "[blender-addon] install (target {version:?}) → {:?} (errors: {:?}, needs_enable={})",
        result.installed,
        result.errors,
        result.needs_enable
    );
    result
}

/// Label for the capture indicator drawn around a whole-screen capture. The monitor
/// index is the picker's own numbering, so the box agrees with the header chip.
#[cfg(windows)]
fn fs_label(monitor: Option<capture::Rect>) -> String {
    match monitor {
        Some(_) => "Screen".to_string(),
        None => "Entire desktop".to_string(),
    }
}

/// Must match Overlay.svelte's `APP_BOUNDARY_DURATION_MS` — no constant is
/// shared across the Rust/Svelte boundary, so keep the two in sync by hand.
/// Lowered 3_000 -> 2_200 on 2026-09-22 when the box was softened; this side only
/// bounds `track::watch_boundary`'s lifetime, so drift shows up as a watcher that
/// outlives the animation rather than as anything that fails loudly.
#[cfg(windows)]
const APP_BOUNDARY_DURATION_MS: u64 = 2_200;

/// The error code when a pinned window cannot be captured, or None when it can. Logged, because
/// the refusal is the only sign of it (rule 1).
#[cfg(windows)]
fn pinned_window_refusal(hwnd: usize) -> Option<&'static str> {
    let code = match capture::pinned_window_state(hwnd) {
        capture::PinnedWindow::Usable => return None,
        capture::PinnedWindow::Minimized => "pinned_window_minimized",
        capture::PinnedWindow::Gone => "pinned_window_gone",
    };
    log::warn!("[target] pinned window {hwnd:#x} cannot be captured ({code}); nothing captured in its place");
    Some(code)
}

/// Phase 0.2: emit the animated "shared app boundary" overlay and the
/// `app_changed` event so the panel chip stays in sync with what's captured.
#[cfg(windows)]
fn announce_shared_app(app: &AppHandle, hwnd_raw: Option<usize>, draw_boundary: bool) {
    let info = hwnd_raw.and_then(capture::get_window_info_for_hwnd);
    if let Some(info) = info {
        let target_hwnd = info.hwnd;
        let payload = SharedAppInfoPayload {
            hwnd: info.hwnd as u64,
            rect: info.rect,
            app_name: info.app_name.clone(),
            exe_name: info.exe_name.clone(),
        };
        let _ = app.emit("app_changed", Some(&payload));

        if draw_boundary {
            // Animated boundary box.
            if let Ok(update) = overlay::make_update(
                overlay::OverlayKind::AppBoundary,
                Some(info.rect),
                Some(info.app_name),
            ) {
                if let Err(e) = overlay::emit_update(app, update) {
                    log::debug!("app_boundary emit failed: {e}");
                }
            }
            track::watch_boundary(
                target_hwnd,
                app.clone(),
                Duration::from_millis(APP_BOUNDARY_DURATION_MS),
            );
        }
    } else {
        let _ = app.emit("app_changed", Option::<SharedAppInfoPayload>::None);
        if draw_boundary {
            if let Ok(update) = overlay::make_update(
                overlay::OverlayKind::AppBoundary,
                None,
                None,
            ) {
                if let Err(e) = overlay::emit_update(app, update) {
                    log::debug!("app_boundary emit failed: {e}");
                }
            }
        }
    }
}

#[cfg(windows)]
pub fn refresh_active_window(app: &AppHandle) {
    // Startup race: the win-tracker thread's WinEvent hook starts firing the moment
    // `WindowTracker::new()` runs in setup(), which is BEFORE `handle.manage(AppState)` later in
    // the same setup(). `APP_HANDLE` is already set by then, so the tracker's `if let Some(app)`
    // guard passes and reaches here. `state::<AppState>()` PANICS when state isn't managed yet, and
    // because this runs inside a Win32 callback that cannot unwind, that panic ABORTS the whole
    // process (STATUS_STACK_BUFFER_OVERRUN) instead of being caught — intermittent, race-dependent.
    // `try_state` degrades to a no-op until state is live; the next event refreshes normally. This
    // is the backend twin of the frontend's `invokeReady()` "state not managed" retry.
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let active_info = capture::get_active_window_info();
    let (announce_hwnd, changed, pinned) = {
        let mut g = state.guidance.lock();
        if g.pinned_hwnd.is_none() {
            g.target_hwnd = active_info.as_ref().map(|info| info.hwnd);
        }
        let hwnd = g.pinned_hwnd.or(g.target_hwnd);
        let changed = hwnd != g.last_announced_hwnd;
        g.last_announced_hwnd = hwnd;
        (hwnd, changed, g.pinned_hwnd.is_some())
    };
    // A stale AI-bbox hint ring (drawn on a miss) is NOT tracked — it sits at fixed screen
    // coordinates and would otherwise linger over the newly-focused app (live 2026-07-24:
    // Photoshop's "Crop" hint ring drew over Word/VLC after an app switch). When the followed
    // app genuinely changed and there's no live *tracked* pointer to preserve, clear it. Gating
    // on `!tracker.is_active()` keeps the glance-away-and-back case intact: a tracked pointer is
    // hidden/re-shown by the tracker's own occlusion logic, so we must not wipe it here.
    if changed && !state.tracker.is_active() {
        state.tracker.clear();
        if let Ok(update) = overlay::make_update(overlay::OverlayKind::None, None, None) {
            let _ = overlay::emit_update(app, update);
        }
    }
    // Warm the element-list cache for the app that just took focus (item 0c). This is the
    // trigger that makes the cache pay on the FIRST request rather than the second: the user
    // now has to read the screen and type a task, which is far longer than the worst
    // enumeration measured (3.7 s). Gated on `changed` for the same reason the flash is —
    // a passive refresh must not kick off work.
    //
    // Deliberately unconditional about the app's identity: like every other mechanism in this
    // path it reacts to behaviour (focus moved) and knows nothing about which program it is.
    if changed {
        if let Some(hwnd) = announce_hwnd {
            context_cache_refresh_in_background(hwnd);
        }
    }
    // Flash only when the followed target actually changed (a new app took focus),
    // not on every passive refresh (z-order shuffle, object update, same app
    // re-settling) — see commit 1601f40 for why a blanket flash-on-every-refresh
    // was reverted.
    // The EVENT still fires and matters — the header chip, the prefill refresh and the
    // nav-pack check all want to know which app the user moved to. The BOX does not: a
    // passive focus change is not something that happened to the user's screen, and
    // flashing one while nobody is using Navisual reads as "I just captured this".
    // Boxes are now reserved for discrete events — a real capture, an explicit pin, a
    // hovered screen row — which is why no definition of "currently guiding" is needed.
    //
    // A pinned window that is gone is announced as nothing, and the chip then says the pin is
    // gone. A hidden window still has a name (Word keeps one titled "Word"), so without this the
    // chip named a window guide() refuses to capture; and a destroyed one fell through to the
    // chip's "Auto-detect" while the pin was still in force (2026-10-15).
    let announce_hwnd = announce_hwnd.filter(|&h| !(pinned && pinned_window_gone(h)));
    announce_shared_app(app, announce_hwnd, false);
}

/// The pinned window is closed, hidden or cloaked -- see `capture::pinned_window_state`.
#[cfg(windows)]
fn pinned_window_gone(hwnd: usize) -> bool {
    capture::pinned_window_state(hwnd) == capture::PinnedWindow::Gone
}

#[cfg(not(windows))]
fn announce_shared_app(_app: &AppHandle, _hwnd_raw: Option<usize>, _draw_boundary: bool) {}

#[cfg(not(windows))]
pub fn refresh_active_window(_app: &AppHandle) {}

#[derive(serde::Serialize)]
struct GuideResponse {
    ok: bool,
    session_id: String,
    /// Training-data join key for THIS AI request (llm-finetuning-eval.md §5b) —
    /// the frontend echoes it back on feedback rows so worked/wrong signals join
    /// the request's prompt/response/screenshot/trace records. `None` when no AI
    /// call happened (local advance, pre-capture errors).
    request_id: Option<String>,
    steps: Vec<GuidanceStep>,
    step_index: usize,
    instruction: String,
    located: Option<locator::LocateResult>,
    needs_input: bool,
    /// The goal the session is currently working toward, as the backend understands it.
    /// Surfaced so the user can SEE it — a memory the user cannot see is one they cannot
    /// correct, and today the model decides what to remember while the user finds out three
    /// wrong steps later. Empty before a goal exists. This is the product's own slogan
    /// applied to memory: the AI guides, you decide.
    goal: String,
    /// Model-maintained route overview toward `goal` (the nav-app "route overview" the
    /// panel's goal line expands into on click). Empty when the model hasn't offered one
    /// yet; never cleared once set except by a model-issued revision (see
    /// `Session::set_plan_outline`).
    plan_outline: Vec<String>,
    /// How many leading `plan_outline` entries are done (0-based index of the current
    /// one). Always `<= plan_outline.len()` — see `Session::set_plan_completed_count`.
    plan_completed_count: usize,
    provider: String,
    /// What the user clicked to produce this turn, as a resolved control from `last_click`
    /// (`Button "Insert"`). Carried on the response so the panel can show it against the
    /// step it completed -- the click is the fact, the instruction is only what we asked
    /// for, and the two disagreeing is the case worth seeing. `None` when no click was
    /// recorded, which is also what gets stored on the turn.
    last_click: Option<String>,
    /// The model that actually handled this request. For managed this is the concrete
    /// model OpenRouter routed to (the relay sends the `openrouter/free` router); for
    /// other providers it's the configured model. Surfaced in the debug drawer + logged.
    model: Option<String>,
    /// Input / output token counts for this AI call (None on local-advance / on errors
    /// with no AI call). Shown in the debug Response-info drawer.
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    error: Option<String>,
    /// Path to the debug screenshot saved for this request (None when disabled).
    debug_screenshot_path: Option<String>,
    /// Tiny thumbnail (160×90, JPEG q=40, base64) of the screenshot sent to AI.
    /// Separate from debug screenshots — shown in the chat history bubble.
    chat_thumb_b64: Option<String>,
    /// Locator trace for the current step (Phase 0.1).
    /// `None` when the step has no target_text or when the locator wasn't run.
    locate_trace: Option<locator::trace::LocateTrace>,
    /// AI-returned bounding box in screen (virtual desktop) coordinates.
    /// Developer "Show AI bbox" overlay reads this.
    ai_bbox: Option<capture::Rect>,
    /// Workstream P (v0.7): up to 3 AI-suggested next tasks (already lax-parsed and
    /// capped). Empty when the model offered none, on local advances/errors, or when
    /// the `task_suggestions` setting is off. Display-only — the frontend prefills
    /// the task box (selected) and never auto-submits.
    suggested_tasks: Vec<String>,
    /// The diffuse AI-bbox hint ring was drawn for this step (locator missed, trusted
    /// bbox present). Third picker state: a visible hint is rejectable — "Wrong spot"
    /// on it is a model-grounding-fault label (located=false on the feedback row
    /// distinguishes it from a real-pointer rejection), routed straight to the AI
    /// (the locator already ran everything and missed — nothing local to retry).
    hint_shown: bool,
    /// Flow A (candidate hints): the ranked candidate boxes shown after a "Wrong
    /// spot" local retry found 2+ distinct possibilities (virtual-desktop pixels,
    /// strongest first; `located` is the primary). Empty everywhere else. The
    /// frontend adjusts its copy and adds ALL boxes to the rejected-spot memory
    /// so a further "Wrong spot" escalates to the AI avoiding every shown box.
    candidates: Vec<capture::Rect>,
    /// There was nothing to guide: the z-order walk found no candidate window at all,
    /// which in practice means an empty desktop. Distinct from a capture that WAS
    /// attempted and failed -- one sentence used to cover both, and it told the user to
    /// go click a program even when the real fault was an encode error.
    ///
    /// The panel turns this into an offer (guide on this screen / pick an app) rather
    /// than a dead end, so `error` is deliberately None alongside it: the message
    /// belongs to the side that can localize it and hang buttons off it.
    no_target: bool,
    /// A correction's answer gave back a step the user had already rejected on this screen,
    /// so no step is shown: the panel says it has no other suggestion and asks what the user
    /// sees (its own words, translated there).
    no_new_step: bool,
    /// The tutorial this session follows, for the panel's card (`tutorial::route::Card`). Carried
    /// on every response, so the card follows the session -- a reopened one, or a dropped one.
    tutorial: Option<tutorial::route::Card>,
}

#[derive(serde::Serialize, Clone)]
struct StreamChunkPayload {
    delta: String,
    /// How many steps have STARTED streaming in the partial response so far
    /// (streaming::count_streamed_steps). The panel shows "Step 1 of ~N" live while
    /// the response is still forming, instead of discarding that signal until
    /// completion. Monotonic within one response.
    steps_seen: usize,
}

/// Phase 0.2: payload for "Shared: <App>" header chip and `app_changed` event.
#[derive(serde::Serialize, Clone)]
struct SharedAppInfoPayload {
    hwnd: u64,
    rect: capture::Rect,
    app_name: String,
    exe_name: String,
}

/// serde default for `autopilot_min_cells` — keeps older `.env`/payloads without the field on the
/// shipped default rather than 0 (which would fire on any pixel of noise).
fn default_autopilot_min_cells() -> u32 {
    AUTOPILOT_MIN_CELLS
}

/// serde default for `ui_language` — a payload from a frontend that predates the setting
/// deserializes to "system" rather than failing, which would take every other setting with it.
fn default_ui_language() -> String {
    "system".to_string()
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct SettingsPayload {
    api_provider: String,
    /// `""` = leave the provider's own default alone. Otherwise one of
    /// none|minimal|low|medium|high|xhigh|max -- see `Config::reasoning_effort`.
    #[serde(default)]
    reasoning_effort: String,
    anthropic_api_key: String,
    anthropic_model: String,
    anthropic_fast_model: String,
    gemini_api_key: String,
    gemini_model: String,
    gemini_fast_model: String,
    ollama_base_url: String,
    ollama_model: String,
    openai_api_key: String,
    openai_model: String,
    deepseek_api_key: String,
    deepseek_model: String,
    qwen_api_key: String,
    qwen_model: String,
    qwen_base_url: String,
    custom_api_key: String,
    custom_model: String,
    custom_base_url: String,
    #[serde(default)]
    managed_tier: String,
    overlay_color: String,
    overlay_thickness: u32,
    subtitle_enabled: bool,
    auto_advance: bool,
    #[serde(default = "default_autopilot_min_cells")]
    autopilot_min_cells: u32,
    tts_enabled: bool,
    tts_voice: String,
    voice_input_enabled: bool,
    voice_language: String,
    /// Serde default so a settings payload written by an older frontend -- which has no
    /// such field -- loads as "system" instead of failing the whole deserialize.
    #[serde(default = "default_ui_language")]
    ui_language: String,
    hotkey_next: String,
    hotkey_wrong: String,
    hotkey_pause: String,
    hotkey_icon: String,
    hotkey_talk: String,
    debug_screenshot_enabled: bool,
    /// Consolidated developer switches (2026-09-04). `#[serde(default)]` on both so
    /// a frontend that predates the merge still deserialises rather than failing
    /// the whole save.
    #[serde(default)]
    debug_diagnostics_enabled: bool,
    #[serde(default)]
    debug_log_files_enabled: bool,
    /// Training-data banking (llm-finetuning-eval.md §5b) — see Config field docs.
    #[serde(default)]
    training_capture_enabled: bool,
    /// v0.7 Workstream P — prefilled task suggestions (cold-start prefill + AI
    /// suggested_tasks). Screen Guide toggle; default on (display-only, no risk).
    #[serde(default = "default_true_setting")]
    task_suggestions: bool,
    /// Session export UI (`session_export.rs`). Developer-gated; the ring buffer
    /// itself runs regardless, so enabling this mid-session finds it already full.
    #[serde(default)]
    session_export_enabled: bool,
    /// Send the task you typed with each feedback row. Defaults ON (opt-OUT), and
    /// applies to every provider including Ollama/Custom -- which is why the
    /// toggle exists at all. Enforced in `submit_feedback`, not here.
    #[serde(default = "default_true_setting")]
    log_request_text: bool,
    /// Keep each step's frame beside its stored session (plan §4). User-facing, off by
    /// default, and applied from the call site rather than the config flag -- the same
    /// lesson v0.7.19 learned when a feature meant to be opt-in charged everyone.
    #[serde(default)]
    session_screenshots: bool,
    /// Read-only — true when the process was launched with NAVISUAL_DEV=true.
    /// Frontend uses this to show/hide the Developer settings tab. Never
    /// written by save_settings (it's deserialized but ignored on the way in).
    #[serde(default)]
    developer_mode: bool,
}

/// Serde default for settings that are ON unless explicitly disabled.
fn default_true_setting() -> bool {
    true
}

#[derive(serde::Serialize, Clone)]
struct OverlayThemePayload {
    color: String,
    thickness: u32,
    subtitle_enabled: bool,
}

fn update_env_file(path: &std::path::Path, updates: &[(&str, &str)]) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(|s| s.to_string()).collect();

    'outer: for (key, value) in updates {
        let prefix = format!("{}=", key);
        for line in &mut lines {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if !trimmed.starts_with('#') && trimmed.starts_with(&prefix) {
                *line = format!("{}={}", key, value);
                continue 'outer;
            }
        }
        lines.push(format!("{}={}", key, value));
    }

    let mut content = lines.join("\n");
    if !content.ends_with('\n') && !content.is_empty() {
        content.push('\n');
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &content).map_err(|e| format!(".env write: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!(".env rename: {e}"))?;
    Ok(())
}

/// Encode a 160×90 thumbnail of the AI image as base64 — for the inline chat
/// bubble in the panel. Pure in-memory: nothing is written to disk. The full
/// JPEG is held in `AppState::chat_full_jpegs` for the lightbox.
fn make_chat_thumbnail(jpeg_bytes: &[u8]) -> Option<String> {
    let img = image::load_from_memory(jpeg_bytes).ok()?;
    let thumb = img.resize(160, 90, image::imageops::FilterType::Nearest);
    let mut buf = Vec::new();
    {
        use image::codecs::jpeg::JpegEncoder;
        let mut enc = JpegEncoder::new_with_quality(&mut buf, 40);
        enc.encode_image(&thumb).ok()?;
    }
    Some(capture::to_base64(&buf))
}

/// One stored frame, with its pointer redrawn on it -- the row thumbnail or the lightbox.
///
/// Composed here rather than in the panel for §4.3's reason: the compositor is the
/// exporter's, and a second drawing implementation is exactly how a replay would come to
/// disagree with the record about the same step. Nothing is burned into the file -- the
/// stored PNG is clean and the mark is applied per request, so a pointer that landed wrong
/// stays that way in the record and can be re-read, re-drawn or ignored later.
/// Decode a stored frame, draw the mark it was recorded with, and hand back the pixels.
///
/// `pub(crate)` because §6's HTML export embeds the same picture: one compositor for the
/// panel, the artifact and the exporter, or the three drift.
///
/// Split from the command so the drawing can be tested without an `AppState` -- the half
/// of §4.3 that no unit test could otherwise reach, since it only happens in the panel.
pub(crate) fn compose_stored_frame(
    png: &[u8],
    mark: Option<&crate::ai::session::StoredMark>,
    thickness: u32,
) -> anyhow::Result<image::RgbaImage> {
    let mut img = image::load_from_memory(png)?.to_rgba8();
    if let Some(mark) = mark {
        if let Some([x, y, w, h]) = mark.pointer.draw_rect() {
            // The exporter's own compositor and the same scale it uses, from the pixels of
            // THIS frame (§4.3). Never a second drawing implementation: a replay that drew
            // differently from the export would be the two-renderer problem again.
            session_export::draw_pointer(
                &mut img,
                [x, y, w, h],
                session_export::stroke_scale(thickness),
                mark.mark_scale,
                matches!(mark.pointer, session_export::PointerState::Hint { .. }),
            );
        }
    }
    Ok(img)
}

#[tauri::command]
async fn session_frame(
    state: State<'_, AppState>,
    session_id: String,
    frame: String,
    thumb: bool,
) -> Result<Option<String>, String> {
    // Both strings come from the page and are joined into a path, so both are checked
    // rather than trusted: a bare UUID, and a plain file name inside that session's own
    // frame directory.
    if session_id.is_empty() || !session_id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err("not a session id".into());
    }
    // `.png` is the whole set: the only writer is the app's own capture, and a session
    // opened from a file carries its pictures inline rather than putting them here. One rule
    // for the name itself, shared with the write (`safe_frame_name`) -- two copies of a
    // path-safety check is how they come to disagree.
    if !ai::session::safe_frame_name(&frame) || !frame.ends_with(".png") {
        return Err("not a frame name".into());
    }

    let (path, mark, thickness) = {
        let router = state.ai_router.lock().await;
        (
            router.session_manager.frames_dir(&session_id).join(&frame),
            router.session_manager.frame_mark(&session_id, &frame),
            router.config.overlay_thickness,
        )
    };

    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            // Pruned since the list was drawn, or the archive moved it. Not an error the
            // panel has to say anything about -- it simply has no picture for that row.
            log::warn!("[sessions] frame not readable {path:?}: {e}");
            return Ok(None);
        }
    };
    let img = compose_stored_frame(&bytes, mark.as_ref(), thickness).map_err(|e| e.to_string())?;

    let mut buf = Vec::new();
    {
        use image::codecs::jpeg::JpegEncoder;
        // JPEG both ways, matching the live path's formats: a thumbnail at 160x90 q40 for
        // the row, q75 at full size for the lightbox. The mark is drawn BEFORE the
        // downscale, so it keeps the proportions it had on screen.
        let out = if thumb {
            image::DynamicImage::ImageRgba8(img).resize(160, 90, image::imageops::FilterType::Nearest)
        } else {
            image::DynamicImage::ImageRgba8(img)
        };
        let mut enc = JpegEncoder::new_with_quality(&mut buf, if thumb { 40 } else { 75 });
        enc.encode_image(&out).map_err(|e| e.to_string())?;
    }
    Ok(Some(capture::to_base64(&buf)))
}

/// Every stored session, one self-contained HTML file each, plus an index — plan §6.
///
/// Deliberately not `export_session`: that one writes an annotated folder from the live
/// frame ring for the session in progress, while this writes stored sessions read from disk,
/// including ones from weeks ago whose pictures exist only if the user asked for them. The
/// folder dialog is the consent — one choice per export, rather than a path configured once
/// and forgotten.
///
/// `None` means the dialog was cancelled, which is the normal path rather than an error.
#[tauri::command]
async fn export_sessions_html(
    state: State<'_, AppState>,
    // The sessions ticked in the picker, or empty for everything it was showing. The
    // button's own label says which of the two it is offering, so nothing here guesses.
    ids: Vec<String>,
) -> Result<Option<SessionExportSummary>, String> {
    let start = Some(session_export::default_destination().join("sessions"));
    let Some(dest) = session_export::pick_folder(start) else {
        return Ok(None);
    };

    // Collected under the lock, written outside it: a few megabytes of HTML should not hold
    // up the guidance loop.
    let (sessions, session_dir, thickness) = {
        let router = state.ai_router.lock().await;
        (
            router.session_manager.all_sessions(),
            router.session_manager.session_dir.clone(),
            router.config.overlay_thickness,
        )
    };

    let chosen: Vec<_> = if ids.is_empty() {
        sessions
    } else {
        sessions
            .into_iter()
            .filter(|s| ids.contains(&s.id.to_string()))
            .collect()
    };

    let count = session_html::write_all(&session_dir, &chosen, &dest, thickness)
        .map_err(|e| format!("{e:#}"))?;
    log::info!(
        "[sessions] exported {count} session(s) to {}",
        dest.display()
    );
    Ok(Some(SessionExportSummary {
        folder: dest.display().to_string(),
        count,
    }))
}

/// What an HTML session export wrote, for the panel to report.
#[derive(serde::Serialize)]
struct SessionExportSummary {
    folder: String,
    count: usize,
}

/// Open one exported session file in the panel (plan §6).
///
/// **Nothing is written.** The file is the archive and the store is the recent working set,
/// so a session read out of a file appears in the panel and joins the store only if the user
/// carries on working in it -- the same act that keeps any other session alive.
///
/// This replaced an import that wrote into the store, which could not work: the store keeps
/// the twenty most recent, so restoring an old session raced the prune it was exported to
/// escape. The 2026-09-17 log has three sessions imported at 07:10 and pruned at 07:18.
/// Opening the file removes the conflict instead of arbitrating it, and takes the duplicate
/// detection, the replace rule and the "older than the kept window" warning with it.
///
/// Single-select, unlike the export: you open the one you want to look at, where an export
/// writes the whole set.
///
/// `None` means the dialog was cancelled, or the file was not a session.
#[tauri::command]
async fn open_session_file(
    state: State<'_, AppState>,
) -> Result<Option<OpenedSessionPayload>, String> {
    let start = Some(session_export::default_destination().join("sessions"));
    let Some(path) = session_export::pick_file(start, "html") else {
        return Ok(None);
    };

    let text = std::fs::read_to_string(&path).map_err(|e| format!("could not read the file: {e}"))?;
    let Some(opened) = session_html::open_artifact(&text) else {
        log::info!("[sessions] {path:?} is not a session file");
        return Err("that file is not a Navisual session".into());
    };

    // Adopted as the live session WITHOUT a save: `save_session` runs on the next turn, which
    // is exactly the moment the user has carried on and the session has earned its place.
    {
        let mut router = state.ai_router.lock().await;
        router.session_manager.current_session = Some(opened.session.clone());
    }
    adopt_session_state(&state, &opened.session);

    Ok(Some(OpenedSessionPayload {
        session: opened.session,
        pictures: opened
            .pictures
            .into_iter()
            .map(|(turn, jpeg_base64)| OpenedPicture { turn, jpeg_base64 })
            .collect(),
    }))
}

/// A session opened from a file, for the panel.
#[derive(serde::Serialize)]
struct OpenedSessionPayload {
    session: Session,
    pictures: Vec<OpenedPicture>,
}

/// One picture out of an artifact, by the conversation index it belongs to. Base64 JPEG,
/// the same encoding `session_frame` returns, so the panel renders both the same way.
#[derive(serde::Serialize)]
struct OpenedPicture {
    turn: usize,
    jpeg_base64: String,
}

/// Point the volatile state at a session that has just become the live one.
///
/// Shared by `load_session` and `open_session_file` because the reasoning is identical and
/// duplicating it is how the two would come to reset different things: the steps, the located
/// rect and the target handle all describe a screen that is no longer there, and a click from
/// the previous task is not "what the user just did" for this one.
fn adopt_session_state(state: &State<'_, AppState>, session: &Session) {
    state.export.lock().clear();
    let mut g = state.guidance.lock();
    g.session_id = Some(session.id.to_string());
    g.steps = vec![];
    g.state_summary = session
        .current_state_summary
        .as_ref()
        .map(|s| s.summary_text.clone())
        .unwrap_or_default();
    g.target_hwnd = None;
    g.context_elements = None;
    g.needs_input = false;
    drop(g);
    last_click::clear();
}

/// Full-size screenshots kept for the panel's thumbnails: 40 requests back, a few hundred KB
/// each, memory only. Was 20, which a 28-request OrcaSlicer tutorial outran (2026-12-07). The
/// panel names the same number (`FULL_SHOTS_KEPT` in App.svelte) when one is gone.
const FULL_SHOTS_KEPT: usize = 40;

/// Keep this request's AI-image JPEG for its thumbnail, dropping the oldest past the cap.
fn keep_full_shot(state: &AppState, request_id: &str, bytes: Vec<u8>) {
    let mut shots = state.chat_full_jpegs.lock();
    shots.retain(|(id, _)| id != request_id);
    shots.push_back((request_id.to_string(), bytes));
    while shots.len() > FULL_SHOTS_KEPT {
        shots.pop_front();
    }
}

/// The full-resolution screenshot of one request as base64 (for the lightbox): the one
/// `request_id` names, or the newest when the row carries no id. Read from memory — never
/// touched disk. None if nothing has been captured in this task, and None for a named request
/// that is no longer kept: answering with the newest instead showed a thumbnail's click the
/// wrong screen (founder's test, 2026-12-07).
#[tauri::command]
fn get_chat_full_screenshot(state: State<'_, AppState>, request_id: Option<String>) -> Option<String> {
    let shots = state.chat_full_jpegs.lock();
    let bytes = match request_id {
        Some(id) => shots.iter().find(|(k, _)| *k == id).map(|(_, b)| b),
        None => shots.back().map(|(_, b)| b),
    }?;
    Some(capture::to_base64(bytes))
}

/// Move any plaintext BYOK API key still sitting in `.env` into the Windows
/// Credential Manager, replacing its line with the sentinel (see credvault.rs).
/// Idempotent: sentinel/empty lines are skipped, so this is a no-op after the
/// first migration; a key the user hand-pastes into `.env` later simply gets
/// migrated on the following launch. A failed vault write leaves the plaintext
/// line untouched (the key must never be lost).
fn migrate_env_secrets_to_credvault(env_path: &std::path::Path) {
    let Ok(existing) = std::fs::read_to_string(env_path) else {
        return; // no .env yet — nothing to migrate
    };
    let mut sentinel_updates: Vec<(&str, &str)> = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        for &key in credvault::SECRET_KEYS {
            let prefix = format!("{key}=");
            if let Some(value) = trimmed.strip_prefix(&prefix) {
                let value = value.trim();
                if !value.is_empty()
                    && value != credvault::SENTINEL
                    && credvault::store(key, value)
                {
                    sentinel_updates.push((key, credvault::SENTINEL));
                    log::info!("[credvault] migrated {key} from .env to the Credential Manager");
                }
            }
        }
    }
    if !sentinel_updates.is_empty() {
        if let Err(e) = update_env_file(env_path, &sentinel_updates) {
            log::warn!("[credvault] .env rewrite after migration failed: {e}");
        }
    }
}

/// On first launch after the Roaming→Local migration (v0.5.24+), move any
/// files written to `%APPDATA%\com.navisual.app` to `%LOCALAPPDATA%\com.navisual.app`.
/// API keys, auth tokens, sessions, and logs are machine-specific and must not
/// sync across devices via roaming profiles.
fn migrate_roaming_to_local(old_dir: &std::path::Path, new_dir: &std::path::Path) {
    if old_dir == new_dir || !old_dir.exists() {
        return;
    }
    const FILES: &[&str] = &[
        ".env",
        "usage.json",
        "supabase_session.json",
        "locate_log.jsonl",
        "locate_log.jsonl.1",
        "model_timings.csv",
    ];
    const DIRS: &[&str] = &["sessions", "debug"];
    let mut moved = 0usize;
    for name in FILES {
        let src = old_dir.join(name);
        let dst = new_dir.join(name);
        if src.exists() && !dst.exists() {
            if std::fs::rename(&src, &dst).is_ok() {
                moved += 1;
            } else {
                log::warn!("migrate {name}: rename failed");
            }
        }
    }
    for name in DIRS {
        let src = old_dir.join(name);
        let dst = new_dir.join(name);
        if src.exists() && !dst.exists() {
            if std::fs::rename(&src, &dst).is_ok() {
                moved += 1;
            } else {
                log::warn!("migrate dir {name}: rename failed");
            }
        }
    }
    if moved > 0 {
        log::info!("migrated {moved} item(s) from Roaming to Local AppData");
        std::fs::remove_dir(old_dir).ok(); // clean up if now empty
    }
}

/// On startup, delete debug-mode artifacts older than 7 days. Both flags
/// (`DEBUG_SCREENSHOT_ENABLED`, `DEBUG_LOCATE_LOG_FILE_ENABLED`) are off
/// by default — this is a safety net for developers who turn them on,
/// forget, and accumulate window-title / OCR-text PII indefinitely.
///
/// Targets: `<app_data>/debug/*` and `<app_data>/locate_log.jsonl{,.1}`.
/// Deliberately does NOT touch `<app_data>/training/` — that dir only exists
/// when `TRAINING_CAPTURE_ENABLED` is deliberately on, and accumulation is its
/// entire purpose (llm-finetuning-eval.md §5b).
fn cleanup_old_debug_artifacts(app_data_dir: &std::path::Path) {
    use std::time::{Duration, SystemTime};
    const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    let now = SystemTime::now();
    let mut removed = 0usize;

    let mut try_remove = |p: &std::path::Path| {
        if let Ok(meta) = std::fs::metadata(p) {
            if let Ok(modified) = meta.modified() {
                if now
                    .duration_since(modified)
                    .map(|d| d > MAX_AGE)
                    .unwrap_or(false)
                    && std::fs::remove_file(p).is_ok()
                {
                    removed += 1;
                }
            }
        }
    };

    let debug_dir = app_data_dir.join("debug");
    if let Ok(entries) = std::fs::read_dir(&debug_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                try_remove(&p);
            }
        }
    }
    try_remove(&app_data_dir.join("locate_log.jsonl"));
    try_remove(&app_data_dir.join("locate_log.jsonl.1"));

    if removed > 0 {
        log::info!("debug cleanup: removed {removed} file(s) older than 7 days");
    }
}

/// L1 harness: one JSON line per guidance response the panel receives, when
/// `NAVISUAL_STEP_FEED` names a file. The live driver follows the pointer from it: the step on
/// screen, where the locator put it (physical pixels, virtual desktop), what it asks to paste,
/// and whether the model is asking a question. When the locator missed and the dashed hint ring
/// stood in, `hint_shown` is set and `ai_bbox` is the box the ring surrounds -- a person clicks
/// inside the ring, so the driver does too. Off unless the variable is set; read once.
fn step_feed(kind: &str, result: &Result<GuideResponse, String>) {
    use std::io::Write;
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(path) = PATH.get_or_init(|| {
        std::env::var_os("NAVISUAL_STEP_FEED").filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
    }) else {
        return;
    };
    let ts_ms = chrono::Utc::now().timestamp_millis();
    let line = match result {
        Ok(r) => {
            let step = r.steps.get(r.step_index);
            serde_json::json!({
                "ts_ms": ts_ms,
                "kind": kind,
                "ok": r.ok,
                "request_id": r.request_id,
                "step_index": r.step_index,
                "step_count": r.steps.len(),
                "instruction": step.map(|s| s.instruction.as_str()).unwrap_or(r.instruction.as_str()),
                "target_text": step.and_then(|s| s.target_text.as_deref()),
                "target_role": step.and_then(|s| s.target_role.as_ref()).map(|t| format!("{t:?}")),
                "clipboard": step.and_then(|s| s.clipboard.as_deref()),
                "checkpoint": step.map(|s| s.checkpoint),
                "located": r.located,
                "hint_shown": r.hint_shown,
                "ai_bbox": r.ai_bbox,
                "no_target": r.no_target,
                "needs_input": r.needs_input,
                "goal": r.goal,
                "plan_outline_len": r.plan_outline.len(),
                "plan_completed_count": r.plan_completed_count,
                "model": r.model,
                "input_tokens": r.input_tokens,
                "output_tokens": r.output_tokens,
                "error": r.error,
            })
        }
        Err(e) => serde_json::json!({ "ts_ms": ts_ms, "kind": kind, "ok": false, "error": e }),
    };
    match std::fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(mut f) => {
            let _ = writeln!(f, "{line}");
        }
        Err(e) => log::warn!("step feed write failed: {e}"),
    }
}

#[tauri::command]
async fn guide(
    app: AppHandle,
    state: State<'_, AppState>,
    task: String,
    is_reply: bool,
    advance: Option<String>,
    // The user's answer to the panel's "read this page as a tutorial?" (`read` / `skip`), asked
    // before the first request (plan 3.5). None when nothing was asked.
    tutorial: Option<String>,
) -> Result<GuideResponse, String> {
    let r = guide_inner(app, state, task, is_reply, advance, tutorial).await;
    step_feed("guide", &r);
    r
}

#[tauri::command]
async fn next_step(
    app: AppHandle,
    state: State<'_, AppState>,
    step_index: usize,
) -> Result<GuideResponse, String> {
    let r = next_step_inner(app, state, step_index).await;
    step_feed("next", &r);
    r
}

#[tauri::command]
async fn send_correction(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    avoid_bboxes: Option<Vec<locator::candidates::AvoidEntry>>,
    reason: Option<String>,
    step_index: Option<usize>,
) -> Result<GuideResponse, String> {
    let r = send_correction_inner(app, state, note, avoid_bboxes, reason, step_index).await;
    step_feed("correction", &r);
    r
}

async fn guide_inner(
    app: AppHandle,
    state: State<'_, AppState>,
    task: String,
    is_reply: bool,
    // What moved the session on, when the frontend knows it did not come from a click in the
    // guided app: the Next control, Autopilot (a screen change), or the user saying the step
    // was already done. Stored on the turn purely so a reopened row says what actually
    // happened instead of crediting the user with an action they never took.
    advance: Option<String>,
    tutorial_choice: Option<String>,
) -> Result<GuideResponse, String> {
    // Flow A: any candidate boxes on screen are resolved by the state the user's
    // click left behind — read it before this request changes anything.
    resolve_pending_candidates(&app, &state, false).await;
    let is_next_requery = is_machine_continuation(&task);
    // A web address in a new task, or in a reply the user typed mid-task (plan 3.4): read that
    // page on this machine while the screen is captured, and put it in front of this request
    // (tutorial/). Only the typed text is logged; the page travels with the AI request alone. A
    // known tutorial site is read; any other public page only when the user answered the panel's
    // question with "read it" (`tutorial_entry`, plan 3.5); the user's own network never. A
    // continuation with no typed text (Next, Autopilot) never reads one.
    // A page the user pasted (plan 4.2) goes with the message it was pasted into, and stands in
    // for any address the message names: the user chose this page and has already seen it.
    // It leaves the panel only once the screen is captured: a request refused before that (the
    // pinned window minimized or gone, nothing to capture) puts it back, so a two-minute video
    // read is not lost with it (seen on 2026-12-11, darktable on a cloud desktop).
    let mut pasted = (!task.is_empty() && !is_next_requery).then(|| state.pasted_page.lock().take()).flatten();
    let put_back = |p: Option<tutorial::Attached>| {
        if let Some(p) = p {
            log::info!("[tutorial] the attached {:?} stays attached: nothing was sent", p.doc.source.title);
            *state.pasted_page.lock() = Some(p);
        }
    };
    let mut tutorial_fetch = if pasted.is_some() {
        None
    } else {
        (!task.is_empty() && !is_next_requery)
            .then(|| tutorial::entry::find_urls(&task).into_iter().next())
            .flatten()
            .and_then(|url| {
                let entry = tutorial::entry::classify(&url);
                let shown = tutorial::for_log(&url);
                match (entry, tutorial_choice.as_deref()) {
                    (_, Some("skip")) => {
                        log::info!("[tutorial] {shown}: the user said they only mentioned it");
                        None
                    }
                    (tutorial::entry::Entry::Read, _) => Some(url),
                    (tutorial::entry::Entry::Ask, Some("read")) => {
                        log::info!("[tutorial] {shown}: the user chose to read it as a tutorial");
                        Some(url)
                    }
                    (tutorial::entry::Entry::Ask, _) if ask_answers_yes() => {
                        log::info!("[tutorial] {shown}: would ask; NAVISUAL_TUTORIAL_ASK_YES answers yes");
                        Some(url)
                    }
                    (other, _) => {
                        log::info!("[tutorial] {shown}: {other:?}, not read");
                        None
                    }
                }
            })
            .map(|url| {
                let _ = app.emit("tutorial_stage", serde_json::json!({ "stage": "reading" }));
                let app = app.clone();
                tutorial::Reading(tokio::spawn(async move {
                    let r = tutorial::read_page(&url, Some(&app)).await;
                    (url, r)
                }))
            })
    };
    if task.starts_with(SKIPPED_QUESTION_PREFIX) {
        log::info!("[memory] Next past an unanswered question: same session, language kept");
    }
    // ✗ Wrong's memory is for the screen the user is stuck on: an advance or a new task ends it.
    // A typed reply does not -- it is usually about the same problem.
    if !task.is_empty() && !is_reply {
        state.guidance.lock().rejected_steps.clear();
    }
    // Only reset session state for a genuine new task (not resume, not reply, not next-requery).
    // target_hwnd is intentionally NOT reset here — it persists across new sub-tasks in the same
    // working context so recording tools in the foreground (OBS, ScreenToGif) can't steal the
    // target. The "＋ New task" button calls `new_session` to reset target_hwnd explicitly.
    if !task.is_empty() && !is_reply && !is_next_requery {
        // H7b: the last step's click finishes the previous task's path, and the path ends with
        // that task -- typing a new one does not go through `new_session`.
        let prev = {
            let g = state.guidance.lock();
            g.pinned_hwnd.or(g.target_hwnd)
        };
        if let Some(a) = learned_app(prev) {
            learned_clicks(&state, &a);
        }
        state.learned.lock().end();
        let mut g = state.guidance.lock();
        g.session_id = None;
        g.steps = vec![];
        g.state_summary = String::new();
        // A new task governs its own reply language — store it as the language sample when it's
        // substantial enough to read (else clear, and the directive falls back to the task text).
        g.reply_lang_sample = crate::ai::prompts::is_language_sample(&task).then(|| task.clone());
        // Drop the previous task's screenshots from RAM — new task starts fresh.
        state.chat_full_jpegs.lock().clear();
    } else if is_reply && crate::ai::prompts::is_language_sample(&task) {
        // A substantial reply updates the sticky language sample, so a mid-session switch takes
        // effect and survives the next machine `[User completed:]` turn — in BOTH directions
        // (into "请说中文", and back out with "please speak English."). A short ack ("ok") is not a
        // sample, so it leaves the current session language untouched.
        state.guidance.lock().reply_lang_sample = Some(task.clone());
    }

    let session_id = {
        let mut router = state.ai_router.lock().await;
        if task.is_empty() || is_reply || is_next_requery {
            if let Some(session) = &mut router.session_manager.current_session {
                // A `needs_input` answer is very often the REAL goal: the opener is
                // "help me with this document", the AI asks what for, and the objective
                // arrives here. `task_description` used to be write-once, so that opener
                // stayed the goal for the whole session (memory-management-plan.md §1).
                // Promote a substantial reply; short acknowledgements ("ok", "yes") are
                // not goals and must not overwrite one.
                // Promote a `needs_input` answer ONLY while the goal is still the opener —
                // i.e. the one case where the stored goal is known to be a placeholder rather
                // than something worth preserving.
                //
                // This used to fire on every substantial reply, which was last-write-wins and
                // therefore destructive: six follow-ups refining one task left the goal as the
                // last fragment ("And centre them at the bottom") with the real objective gone
                // (measured 2026-08-15). Refinement needs MERGING, which requires language
                // understanding — so it is now the model's job via `NavigateStepResponse.goal`,
                // applied after the response arrives. This branch only covers the bootstrap.
                if is_reply
                    && crate::ai::prompts::is_language_sample(&task)
                    && session.task_description.trim().is_empty()
                {
                    log::info!("[memory] goal bootstrapped from reply: {task:?}");
                    session.set_task_description(task.clone());
                }
                session.id.to_string()
            } else {
                return Err("No active session to continue".to_string());
            }
        } else {
            let session = router.session_manager.create_session(task.clone());
            session.id.to_string()
        }
    };

    let (debug_screenshot_enabled, training_enabled) = {
        let router = state.ai_router.lock().await;
        (
            router.config.debug_screenshot_enabled,
            router.config.training_capture_enabled,
        )
    };

    // Training-data join key (llm-finetuning-eval.md §5b): one UUID per AI request,
    // shared by the prompt-log entry, the locate trace, the saved screenshot, and
    // any feedback row. prev_request_id chains this session's requests (a correction
    // entry's prev is the response it rejects — a natural preference pair). Read
    // before the state stores the new id; stored only once the AI call succeeds.
    let request_id = uuid::Uuid::new_v4().to_string();
    let prev_request_id = state.guidance.lock().request_id.clone();

    // `is_fs` is the user's sticky "Entire desktop" choice from the target picker
    // (GuidanceState.full_screen_mode). The AI no longer decides this — full-screen
    // is now an explicit, user-initiated capture scope. When set, pinned/target HWNDs
    // are ignored and the whole virtual desktop is captured.
    let (stored_hwnd, is_pinned, is_fs, fs_monitor) = {
        let g = state.guidance.lock();
        (
            g.pinned_hwnd.or(g.target_hwnd),
            g.pinned_hwnd.is_some(),
            g.full_screen_mode,
            g.full_screen_monitor,
        )
    };

    // Data-leak guard: a screen BitBlt of a window's rect grabs whatever is
    // *visually* there, so a target that's fully hidden behind another app would be
    // captured as the OCCLUDING app's pixels and sent to the AI. The user chose
    // "refuse + prompt" over auto-raising (which steals focus / is unreliable), so
    // bail before capturing and tell them to bring it forward.
    //
    // This used to be scoped to PINNED targets, on the reasoning that "in auto-detect
    // the tracker keeps the target on the foreground, so it cannot be occluded, and
    // the mask fails safe anyway". Both halves turned out to be wrong on 2026-09-14.
    // `target_hwnd` is a STORED handle, not a live foreground lookup, so it goes stale
    // the moment focus moves — and failing safe means the AI receives a flat grey
    // rectangle, which it cannot recognise as "no data". It reasons about the blank
    // image instead: once producing four escalating "please move the panel" steps, and
    // once producing a confident, plausible, entirely invented instruction. The second
    // is the dangerous one, and neither is something a user can diagnose.
    //
    // `stored_hwnd` is `pinned_hwnd.or(target_hwnd)`, so dropping the `is_pinned`
    // condition is the whole change: the pinned case behaves exactly as before.
    #[cfg(windows)]
    if !is_fs {
        if let Some(hwnd) = stored_hwnd {
            // A pin is that one window; when it is gone or minimized, nothing is captured in
            // its place (`capture::pinned_window_state`).
            let pin_refusal = if is_pinned { pinned_window_refusal(hwnd) } else { None };
            if pin_refusal.is_some() || capture::window_fully_occluded(hwnd) {
                let app = capture::get_window_info_for_hwnd(hwnd)
                    .map(|i| i.app_name)
                    .unwrap_or_else(|| {
                        // Only claim a pin when there is one; in auto-detect this
                        // window is simply whatever was last in front.
                        if is_pinned { "The pinned app" } else { "The target app" }.to_string()
                    });
                put_back(pasted.take());
                return Ok(GuideResponse {
        last_click: None,
                    goal: session_goal(&state),
                    plan_outline: session_plan_outline(&state),
                    plan_completed_count: session_plan_completed_count(&state),
                    ok: false,
                    session_id,
                    request_id: None,
                    steps: vec![],
                    step_index: 0,
                    instruction: String::new(),
                    located: None,
                    needs_input: false,
                    provider: String::new(),
                    model: None,
                    input_tokens: None,
                    output_tokens: None,
                    error: Some(pin_refusal.map(str::to_string).unwrap_or_else(|| format!(
                        "{app} is hidden behind another window, so Navisual can't see it. \
                         Bring it to the front (click it in the taskbar), or pick a different \
                         app with the target selector (🎯), then try again."
                    ))),
                    debug_screenshot_path: None,
                    chat_thumb_b64: None,
                    locate_trace: None,
                    ai_bbox: None,
                    suggested_tasks: Vec::new(),
        hint_shown: false,
        candidates: Vec::new(),
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
                });
            }
        }
    }

    // Get the panel rect before entering spawn_blocking — blanked from the
    // capture so the AI never sees our own UI chrome in screenshots.
    let exclude = capture::get_panel_rects();

    // Debug folder is a sub-directory of the app data dir.
    let debug_dir = app.path().navisual_data_dir().map(|p| p.join("debug")).ok();

    // Session export is developer-gated (user's call, 2026-09-07, reversing the
    // original "the ring buffer runs for everyone"): the only user of the feature
    // would rather redo a session than have every request pay ~480 ms for one.
    let export_on = export_enabled(&state);

    // Clear the previous step's pointer before capture — prevents it from
    // appearing in the AI's screenshot. Stop the tracker first so it can't
    // re-emit the old overlay during the 33 ms DWM composite wait.
    state.tracker.clear();
    if let Ok(update) = overlay::make_update(overlay::OverlayKind::None, None, None) {
        let _ = overlay::emit_update(&app, update);
    }
    // The app-boundary flash runs on its OWN animation track in Overlay.svelte, so the
    // clear above does not touch it: it keeps animating for its full 3 s. Submit a task
    // within 3 s of switching apps and that outline is still on screen when the export
    // frame is read -- which is exactly how an orange rectangle tracing the window ended
    // up baked into a live export. An AppBoundary update with no bbox cancels it (the
    // same signal `watch_boundary` uses when the window disappears mid-flash).
    //
    // Only when an export frame is actually going to be taken: truncating the flash is a
    // real, if small, visual cost, and no one else should pay it.
    if export_on {
        if let Ok(update) = overlay::make_update(overlay::OverlayKind::AppBoundary, None, None) {
            let _ = overlay::emit_update(&app, update);
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(33)).await;

    // Clock the capture. Everything before this is two lock acquisitions and a 33ms
    // settle sleep; everything after is pixels. If the empty-desktop answer feels like
    // an AI round trip, this line is what says whether the capture is the reason.
    let capture_started = std::time::Instant::now();

    #[allow(clippy::type_complexity)]
    let capture_result = tokio::task::spawn_blocking(move || -> Result<(String, Option<capture::Rect>, Option<usize>, Option<String>, Option<String>, Vec<u8>, Option<u64>, Option<Vec<u8>>, Option<capture::Rect>, Option<capture::RawExportFrame>), ()> {
        // ONE capture, two encodings.
        //
        // The AI image and the OCR image are the same pixels: `recapture_window_jpeg`
        // was `recapture_window_raw` plus `cap_size` + `encode_jpeg`, and nothing else.
        // Taking them separately meant doing the entire capture twice per request — two
        // BitBlts, two `pid_visible_keep_rects_raw` z-order walks, and two blanking
        // passes — to produce a downscaled JPEG and a native-res PNG of one screen.
        //
        // Capturing raw once and encoding twice also removes a correctness hazard nobody
        // had hit yet: the two reads were milliseconds apart, so a screen that changed in
        // between gave the locator an image the model never saw.
        let (raw_img, rect_opt, hwnd_opt) = if is_fs {
            // A chosen single monitor, else (single-monitor systems) the whole desktop.
            let region = match fs_monitor {
                Some(r) => r,
                None => capture::virtual_desktop_rect(),
            };
            match capture::capture_region_raw(region, &exclude) {
                Ok(img) => (img, Some(region), None),
                Err(_) => return Err(()),
            }
        } else if let Some(hwnd_raw) = stored_hwnd {
            // Reuse the HWND we already discovered — skip z-order walk entirely.
            match capture::recapture_window_raw(hwnd_raw, &exclude) {
                Ok((img, rect)) => (img, Some(rect), Some(hwnd_raw)),
                // A pin is never replaced by whatever is in front -- here only if the window
                // went between the check above and this capture.
                Err(_) if is_pinned => {
                    log::warn!("[target] pinned window {hwnd_raw:#x} went before the capture; nothing captured");
                    return Err(());
                }
                Err(_) => {
                    // Auto-detect: the window it last followed was closed/minimised —
                    // rediscover.
                    log::info!("[target] followed window {hwnd_raw:#x} cannot be captured; rediscovering the window in front");
                    match capture::capture_active_window_raw(&exclude) {
                        Ok((img, rect, hwnd)) => (img, Some(rect), Some(hwnd)),
                        Err(_) => return Err(()),
                    }
                }
            }
        } else {
            // First call for this task — discover the target window.
            match capture::capture_active_window_raw(&exclude) {
                Ok((img, rect, hwnd)) => (img, Some(rect), Some(hwnd)),
                Err(_) => return Err(()),
            }
        };
        // Native-res, lossless, for the locator's OCR — encoded from the same buffer,
        // before the AI copy consumes it by downscaling.
        let ocr_png = capture::encode_png_for_ocr(&raw_img).ok();
        let ocr_rect = rect_opt;
        let final_bytes = match capture::encode_capture_jpeg(raw_img, capture::AI_JPEG_QUALITY) {
            Ok(b) => b,
            Err(_) => return Err(()),
        };

        let debug_path = if debug_screenshot_enabled {
            if let Some(ref dir) = debug_dir {
                let _ = std::fs::create_dir_all(dir);
                let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
                let path = dir.join(format!("screenshot_{ts}.jpg"));
                let txt_path = dir.join(format!("screenshot_{ts}.txt"));

                if let Some(hwnd) = hwnd_opt {
                    #[cfg(windows)]
                    {
                        let info = capture::get_window_info(hwnd);
                        let _ = std::fs::write(&txt_path, info);
                    }
                }

                if std::fs::write(&path, &final_bytes).is_ok() {
                    Some(path.to_string_lossy().into_owned())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let thumb_b64 = make_chat_thumbnail(&final_bytes);
        // Stale baseline: hash a RAW recapture of the same window (identical pipeline to the
        // post-response `ahash_of_screen`), NOT the downscaled+JPEG AI image. Comparing a
        // downscaled JPEG aHash against a native-res raw aHash injected an app-dependent baseline
        // drift that, on a detail-heavy UI like File Explorer, sat right at the 13/64 threshold and
        // false-fired the "guidance may be out of date" banner on unchanged screens (live
        // 2026-07-24, 3/3 FE locates). Same pipeline both sides ⇒ only *real* change registers.
        let pre_hash = ahash_of_screen(hwnd_opt);
        // Session-export frame: PIXELS ONLY, taken here and nowhere else.
        //
        // This is the one instant the screen is provably ours to read — the overlay was
        // cleared just above and one DWM composite has passed, the streamed caption does
        // not exist yet, and the app-boundary flash has not been emitted yet either.
        // Capturing it asynchronously after this closure looked free and was not: the
        // flash fires ~immediately afterwards and landed IN the frame (visible live as an
        // orange rectangle tracing the window in an exported screenshot). The clean-frame
        // guarantee is the whole premise of the export, so the ~125 ms is paid here, and
        // only by someone who turned the feature on.
        //
        // The ~355 ms JPEG encode has no such constraint and is done off this path.
        let pre_export = if export_on {
            session_export::capture_frame_raw(rect_opt)
        } else {
            None
        };
        let b64 = capture::to_base64(&final_bytes);
        Ok((b64, rect_opt, hwnd_opt, debug_path, thumb_b64, final_bytes, pre_hash, ocr_png, ocr_rect, pre_export))
    })
    .await
    .map_err(|e| format!("capture task join: {e}"))?;

    // App-data-relative filename of the saved training JPEG (None unless training
    // capture is on and the save succeeded) — recorded on the prompt-log entry.
    let mut training_shot_file: Option<String> = None;
    let (
        screenshot_b64,
        capture_rect_opt,
        new_hwnd_opt,
        debug_screenshot_path,
        chat_thumb_b64,
        pre_hash,
        pre_ocr,
        pre_export,
    ) = match capture_result {
        Ok((b64, rect_opt, hwnd_opt, dbg, thumb, full_bytes, pre_hash, ocr_png, ocr_rect, pre_export)) => {
            if training_enabled {
                let base = app.path().navisual_data_dir().ok();
                training_shot_file = save_training_shot(base.as_deref(), &request_id, &full_bytes);
            }
            log::info!("[capture] ok in {} ms", capture_started.elapsed().as_millis());
            keep_full_shot(&state, &request_id, full_bytes);
            (
                b64,
                rect_opt,
                hwnd_opt,
                dbg,
                thumb,
                pre_hash,
                ocr_png.zip(ocr_rect),
                pre_export,
            )
        }
        Err(()) => {
            let no_target = capture::get_active_window_info().is_none();
            log::info!(
                "[capture] FAILED in {} ms — {} (no AI request made)",
                capture_started.elapsed().as_millis(),
                if no_target {
                    "no candidate window exists (empty desktop)"
                } else {
                    "a target was found but the capture or encode failed"
                }
            );
            put_back(pasted.take());
            return Ok(GuideResponse {
        last_click: None,
                goal: session_goal(&state),
                plan_outline: session_plan_outline(&state),
                plan_completed_count: session_plan_completed_count(&state),
                ok: false,
                session_id,
                request_id: None,
                steps: vec![],
                step_index: 0,
                instruction: String::new(),
                located: None,
                needs_input: false,
                provider: String::new(),
                model: None,
                input_tokens: None,
                output_tokens: None,
                // `get_active_window_info()` is `get_foreground_target()` plus
                // metadata, so None means the z-order walk found no candidate at all --
                // an empty desktop. Anything else here is a capture that was attempted
                // and failed, which must NOT tell the user to go click a program.
                error: if no_target {
                    None
                } else {
                    Some(
                        "Could not capture the screen for this request. Try again, or \
                         pick a different target from the chip in the title bar."
                            .to_string(),
                    )
                },
                debug_screenshot_path: None,
                chat_thumb_b64: None,
                locate_trace: None,
                ai_bbox: None,
                suggested_tasks: Vec::new(),
        hint_shown: false,
        candidates: Vec::new(),
        no_target,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
            });
        }
    };
    // The screen is in hand, so the attached tutorial goes now.
    if let Some(doc) = pasted.take() {
        log::info!("[tutorial] the attached {:?} goes with this request", doc.doc.source.title);
        let _ = app.emit("tutorial_stage", serde_json::json!({ "stage": "reading" }));
        tutorial_fetch = Some(tutorial::Reading(tokio::spawn(async move {
            let url = doc.doc.source.url.clone();
            (url, Ok(tutorial::read_attached(doc).await))
        })));
    }

    // Finish the frame captured above WHILE THE AI IS THINKING. Only the encode is
    // left here (~355 ms); the pixels are already read, so nothing downstream — the
    // boundary flash below, the streamed caption — can contaminate it.
    let export_task = pre_export.map(|(img, rect)| {
        tokio::task::spawn_blocking(move || session_export::encode_frame(img, rect))
    });

    // Phase 0.2 — flash the shared-app boundary so the user can see what
    // we're capturing. Emits the `app_changed` event for the header chip too.
    if let Some(hwnd_raw) = new_hwnd_opt {
        state.guidance.lock().last_announced_hwnd = Some(hwnd_raw);
        announce_shared_app(&app, Some(hwnd_raw), true);
    } else if let Some(region) = capture_rect_opt {
        // A whole-screen capture has no hwnd, so the branch above never ran and the most
        // invasive capture the app makes was the only one that announced nothing.
        // Decision 5 promises a visible capture indicator; this is it, drawn around the
        // region actually captured.
        //
        // NOT the thing suppressed in v0.7.29: that was the boundary chasing whichever
        // app took FOCUS while a screen was the target, which outlined something that is
        // not what we capture. This outlines exactly what we did capture, and only when
        // a capture really happened. It is emitted here, after the pixels are read, so
        // it cannot appear in the frame it announces.
        if let Ok(update) = overlay::make_update(
            overlay::OverlayKind::AppBoundary,
            Some(region),
            Some(fs_label(fs_monitor)),
        ) {
            if let Err(e) = overlay::emit_update(&app, update) {
                log::debug!("screen_boundary emit failed: {e}");
            }
        }
    }

    // S.1 — Structured-Context enumeration at AI-capture time (v0.7 Workstream S): the
    // element list the AI can select from, same freshness contract as the screenshot.
    // Gated on: (a) a single captured window (full-screen mode has no one tree), and
    // (b) the provider being able to USE the block without choking on it — the managed
    // free tier's weak OpenRouter vision models hang past the client timeout on the big
    // [Screen Elements] block (confirmed 2026-07-10) and can't select from it well
    // anyway, so it's skipped for them; every other provider (paid managed, all BYOK
    // incl. text-only DeepSeek) keeps it. A warm tree is ~ms; enumerate_context_snapshot_bounded
    // caps the worst case (see its doc comment) before the (multi-second) AI call starts.
    let sc_enabled = state.ai_router.lock().await.structured_context_enabled();
    let context_elements: Option<std::sync::Arc<Vec<locator::ContextElement>>> = match (
        is_fs,
        new_hwnd_opt,
        sc_enabled,
    ) {
        (false, Some(hwnd), true) => enumerate_context_snapshot_bounded(hwnd)
            .await
            .map(std::sync::Arc::new),
        _ => None,
    };

    let mut router = state.ai_router.lock().await;

    let info = new_hwnd_opt.map(capture::get_window_prompt_info);
    // H7b: the clicks answer the step that was on screen, and they happened before this request
    // began -- so they are read before the prompt is built, which lets a note they complete ask
    // for its line in this very request instead of one that may never come.
    let learned_target = learned_app(new_hwnd_opt);
    if let Some(a) = &learned_target {
        learned_clicks(&state, a);
    }
    let focus = guide_focus(&task, router.session_manager.current_session.as_ref());
    let session_key = router.session_manager.current_session.as_ref().map(|s| s.id.to_string()).unwrap_or_default();
    let pack_context = new_hwnd_opt
        .map(|hwnd| active_pack_context(&state, hwnd, &focus, &session_key))
        .unwrap_or_default();
    let elements_block = match (context_elements.as_deref(), capture_rect_opt) {
        (Some(els), Some(rect)) => ai::prompts::elements_context_block_with(els, rect, router.config.list_states),
        _ => String::new(),
    };
    let os_line = os_context_line();
    // L1 app state from a script channel (Blender bridge today) — facts the screenshot
    // can't convey. Same capture-time atomicity as [Screen Elements]; absent when no
    // channel applies.
    let app_state_text = app_state_snapshot(new_hwnd_opt);
    // What the user actually did since the last turn, as a resolved control. Also (re)arms
    // the click hook for the app being guided — see `last_click` for the privacy contract.
    // Not on a new task's first turn: nothing has been asked yet, so a click before it is no
    // answer to a step, and the model narrated it as if remembered from the last task ("The
    // dialog is closed." opening a fresh one after a Close click -- founder, 2026-11-24).
    let opens_task = !task.is_empty() && !is_reply && !is_next_requery;
    let click_line = last_click_snapshot(new_hwnd_opt, !opens_task);
    // A key the last step named that another program holds: the model is told once.
    // Taken either way, so it is told once; dropped with the click when the step it was about
    // belonged to the last task.
    let held_note = held_keys::take_note().filter(|_| !opens_task);
    let click_line = join_lines(click_line, held_note);
    let timing = timing_line(std::time::Instant::now(), opens_task, last_click::last_click_at());
    let timing = join_lines(timing, hung_line(new_hwnd_opt));
    if let Some(t) = &timing {
        log::info!("[timing] {}", t.trim());
    }
    let click_line = join_lines(click_line, timing);
    let window_context = window_context_text(
        info.as_deref(),
        &pack_context,
        &elements_block,
        os_line,
        app_state_text.as_deref(),
        click_line.as_deref(),
    );
    // The kept notes, and the list of earlier screens: which window each earlier turn was in.
    let window_context = with_session_memory(
        window_context,
        router.session_manager.current_session.as_ref(),
        router.config.earlier_screens,
        recall_offered(&router),
    );


    // Streaming-first surfacing: as the instruction streams in token-by-token,
    // push it to BOTH the panel (stream_chunk) and the on-screen caption
    // (overlay Subtitle). The caption used to appear only after the full
    // response + locate (~7-10 s); now it forms live so perceived latency drops
    // to first-token (~1-2 s). The overlay honours subtitle_enabled, so this is
    // a no-op when captions are off. execute_step later replaces this transient
    // caption with the real pointer + final instruction.
    let app_clone = app.clone();
    let mut streamed = String::new();
    // Warm the target window's UIA tree as soon as the AI starts streaming, so Chromium/
    // Electron materialises its lazy a11y tree during generation and find_element hits by
    // locate time (seconds later). Fired once, on a background thread; no-op off-Chromium.
    let prime_hwnd = new_hwnd_opt;
    let mut primed = false;
    // First-token timestamp. The caption streams, so this — not the full round-trip — is
    // when the user stops staring at nothing. Recorded as an Instant rather than a delta
    // because `ai_started` is declared below; the difference is taken after the call.
    let ttft_at: std::sync::Arc<parking_lot::Mutex<Option<std::time::Instant>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(None));
    let ttft_setter = ttft_at.clone();
    // Post side of the stale comparison, sampled at FIRST TOKEN — see the spawn below.
    let stale_hwnd = if is_fs { None } else { new_hwnd_opt };
    let stale_post: std::sync::Arc<parking_lot::Mutex<Option<u64>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(None));
    let stale_post_setter = stale_post.clone();
    let on_chunk = move |chunk: &str, steps_seen: usize| {
        // The request stalled mid-answer and is being sent again (streaming::STREAM_RESET):
        // what streamed so far is void, in the panel and in the caption.
        if steps_seen == crate::ai::streaming::STREAM_RESET {
            streamed.clear();
            let _ = app_clone.emit("stream_reset", ());
            if let Ok(update) =
                overlay::make_update(overlay::OverlayKind::Subtitle, None, Some(String::new()))
            {
                let _ = overlay::emit_update(&app_clone, update);
            }
            return;
        }
        if !primed {
            primed = true;
            *ttft_setter.lock() = Some(std::time::Instant::now());
            // Stale, post side. Taken HERE and nowhere else, for two reasons.
            //
            // (1) This is the end of the thinking window. The model has committed to
            //     its answer by first token; everything after is transport.
            // (2) It is the last instant this turn before WE draw. The overlay is
            //     deliberately exempt from panel blanking (`own_panel_rects`: blanking
            //     a canvas that spans the virtual desktop would wipe the whole image),
            //     so anything it paints lands in the hash. Sampling after the caption
            //     was measuring our own strip: the pre sample comes from a cleared
            //     overlay + one DWM composite, the post sample did not, and on a
            //     bottom-anchored caption that is 14–18 of 64 aHash bits (live
            //     2026-09-07, the only two firings in 42 checks, both false).
            //
            // The 2026-05-20 fix moved this before `execute_step` and called the
            // result "pointer-free" — true, and narrower than it read: the streamed
            // caption is emitted from this very closure, long before execute_step.
            // Hence "before we draw anything", not "before the pointer".
            //
            // Spawned, not awaited, so it cannot delay first paint: the BitBlt starts
            // immediately while the caption still needs an IPC hop, a canvas draw and
            // a composite (≥1 frame) to appear.
            {
                let setter = stale_post_setter.clone();
                std::thread::spawn(move || {
                    *setter.lock() = ahash_of_screen(stale_hwnd);
                });
            }
            #[cfg(windows)]
            if let Some(h) = prime_hwnd {
                std::thread::spawn(move || crate::locator::a11y::prime(h));
                // Keep the target's a11y tree built for the whole session — an active UIA
                // subscription so lazy apps (Qt/VLC, Chromium past its ~30s fade) expose their
                // tree to our locator. Idempotent; re-targets when the focused app changes.
                crate::locator::keepwarm::warm(h);
            }
            #[cfg(not(windows))]
            let _ = prime_hwnd;
        }
        streamed.push_str(chunk);
        let _ = app_clone.emit(
            "stream_chunk",
            StreamChunkPayload {
                delta: chunk.to_string(),
                steps_seen,
            },
        );
        if let Ok(update) =
            overlay::make_update(overlay::OverlayKind::Subtitle, None, Some(streamed.clone()))
        {
            let _ = overlay::emit_update(&app_clone, update);
        }
    };

    // Measure the pure AI round-trip (excludes capture + locate) for the model
    // latency log. Provider captured before the borrow; the actual model is read
    // after the request (managed routes to a concrete model server-side).
    let timing_provider = router.config.api_provider.clone();
    let ai_started = std::time::Instant::now();

    // The session's goal. Feeds TWO tail anchors on continuation turns: `goal_anchor`
    // restates the objective (it would otherwise be stated once on turn 1 and evicted with
    // the window), and `reply_language_directive` reads it to pin the reply language (fixes
    // Qwen drifting to Chinese on multi-turn English sessions). Empty on the first turn,
    // where the request IS the prompt. NB: a comment here used to credit the goal half to
    // `prompts::language_anchor` — no such function ever existed.
    let original_task = router
        .session_manager
        .current_session
        .as_ref()
        .map(|s| s.task_description.clone())
        .unwrap_or_default();
    // An explicitly-chosen Language setting is an authoritative reply-language signal (it also
    // rescues the pinyin-mis-transcription case); "auto" defers to the request's own script.
    let voice_language = router.config.voice_language.clone();
    // Session-sticky language sample — the user's last substantial message. The directive treats
    // it as the language authority, so it survives the machine turns that carry no language signal.
    let reply_sample = state.guidance.lock().reply_lang_sample.clone();

    set_look_sources(
        &mut router,
        new_hwnd_opt,
        capture_rect_opt,
        pre_ocr.as_ref().map(|(png, _)| png.as_slice()),
    )
    .await;

    let (resp, sent_user_prompt) = if task.is_empty() || is_next_requery {
        let expect = router.config.expected_result;
        let (summary, task_line) = {
            let g = state.guidance.lock();
            (g.state_summary.clone(), continuation_task(&task, &g.steps, expect))
        };
        let prompt = compose_continuation_prompt(
            &task_line,
            &summary,
            &window_context,
            &original_task,
            reply_sample.as_deref(),
            &voice_language,
        );
        (
            router
                .send_guidance_request(&prompt, Some(&screenshot_b64), None, on_chunk)
                .await,
            prompt,
        )
    } else if is_reply {
        let summary = {
            let g = state.guidance.lock();
            g.state_summary.clone()
        };
        // A page named in a typed reply (plan 3.4) goes in front, as on turn 1. When it replaces
        // the tutorial being followed, this turn's context loses the old list it already carries.
        let (page, stale) = tutorial_for_turn(&app, &mut router, tutorial_fetch, true).await;
        let window_context = match stale {
            Some(old) => window_context.replacen(&old, "", 1),
            None => window_context,
        };
        let prompt = format!(
            "{page}{}",
            compose_reply_prompt(&task, &window_context, &original_task, reply_sample.as_deref(), &voice_language)
        );
        (
            router
                .send_guidance_request(&prompt, Some(&screenshot_b64), Some(&summary), on_chunk)
                .await,
            prompt,
        )
    } else {
        // Turn 1: the request IS the prompt, but it sits near the TOP with the whole screenshot +
        // [Screen Elements] list (often in the app's UI language) between it and the model's reply.
        // Anchor on `task` itself at the tail so a short request can't be out-shouted by a screen
        // full of another language — the user's language ≠ app-UI-language case.
        // A tutorial page goes in FRONT, so the request and the language anchors keep the tail.
        let (page, _) = tutorial_for_turn(&app, &mut router, tutorial_fetch, false).await;
        let prompt = format!(
            "{page}{}",
            compose_turn1_prompt(&task, &window_context, reply_sample.as_deref(), &voice_language)
        );
        (
            router
                .send_guidance_request(&prompt, Some(&screenshot_b64), None, on_chunk)
                .await,
            prompt,
        )
    };

    let ai_elapsed_ms = ai_started.elapsed().as_millis();
    let ai_ttft_ms = ttft_at
        .lock()
        .map(|t| t.saturating_duration_since(ai_started).as_millis());
    log::info!(
        "[latency] ttft={} ms  full={ai_elapsed_ms} ms  (caption at ttft; pointer only AFTER the locate that follows, which is not in either number)",
        ai_ttft_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".into())
    );

    // Payload audit (debug captures on): write the exact dynamic text we sent to
    // the AI alongside screenshot_<ts>.jpg. The appended [Current Window Info]
    // (incl. the window title) is the least-obvious thing that leaves the machine,
    // so this lets you verify nothing unintended is sent. System prompt is static
    // (src-tauri/src/ai/prompts.rs); conversation history is reset on a new task.
    if debug_screenshot_enabled {
        if let Ok(base) = app.path().navisual_data_dir() {
            let dir = base.join("debug");
            let _ = std::fs::create_dir_all(&dir);
            let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
            // The conversation goes in too. This file's whole job is "verify nothing
            // unintended is sent", and it was showing one message out of up to sixteen --
            // the history is sent on every request and was the one part of the payload
            // nobody could audit.
            let history = router.get_last_conversation();
            let dump = format!(
                "Dynamic text sent to the AI (system prompt is static — see \
                 src-tauri/src/ai/prompts.rs; screenshot is screenshot_<ts>.jpg).\n\n\
                 === CONVERSATION HISTORY ({} turn(s)) ===\n{}\n\n\
                 === USER MESSAGE ===\n{sent_user_prompt}\n",
                router.get_last_conversation_turns(),
                if history.is_empty() {
                    "(none — first request of this session)"
                } else {
                    history
                },
            );
            let _ = std::fs::write(dir.join(format!("prompt_{ts}.txt")), dump);
        }
    }

    {
        // Rule 1: a memory change that cannot be observed from outside is a memory change
        // nobody can check. One line per request, naming the size of the window that was
        // actually sent -- the full text is in the payload dump when debug captures are on.
        let history = router.get_last_conversation();
        let turns = router.get_last_conversation_turns();
        let with_actions = history.matches("[What the user did:").count();
        log::info!(
            "[memory] sent {turns} turn(s) of history, {with_actions} carrying a user action"
        );
    }

    let (timing_ok, timing_steps) = match &resp {
        Ok(r) => (true, r.steps.len()),
        Err(_) => (false, 0),
    };
    // The model that actually handled this request: for managed, the concrete model
    // OpenRouter routed to (relay sends the `openrouter/free` router); else the configured one.
    let used_model = router
        .get_managed_routed_model()
        .unwrap_or_else(|| router.active_model());
    let (in_tok, out_tok) = router.get_last_usage();
    let app_version = app.package_info().version.to_string();
    let resp_err_str = resp.as_ref().err().map(|e| e.to_string());
    maybe_log_prompt(
        &app,
        router.config.debug_log_files_enabled,
        training_enabled,
        prompt_log::PromptLogFields {
            session_id: &session_id,
            request_id: Some(&request_id),
            prev_request_id: prev_request_id.as_deref(),
            app_version: Some(&app_version),
            call_kind: if is_reply {
                "reply"
            } else if is_next_requery {
                "requery"
            } else if task.is_empty() {
                "resume"
            } else {
                "task"
            },
            provider: &timing_provider,
            model: &used_model,
            has_screenshot: true,
            screenshot_file: training_shot_file.as_deref(),
            prompt: &sent_user_prompt,
            response: resp
                .as_ref()
                .ok()
                .and_then(|r| serde_json::to_value(r).ok()),
            response_error: resp_err_str.as_deref(),
        },
    );
    log_model_timing(
        &app,
        &timing_provider,
        &used_model,
        ai_elapsed_ms,
        timing_ok,
        timing_steps,
    );

    // Emit balance update for managed provider before processing the result.
    if let Some(remaining) = router.get_managed_free_remaining() {
        if remaining <= 5 {
            log::info!("[quota] free requests left: {remaining}");
        }
        let _ = app.emit("balance_update", remaining);
    }
    if let Some(coins) = router.get_managed_coin_balance() {
        let _ = app.emit("coin_balance_update", coins);
    }
    if let Some(price) = router.get_managed_digest_part_price() {
        let _ = app.emit("digest_price_update", price);
    }
    // A digest's prices by size, and what the one just read was charged (relay `digest.ts`).
    if let Some(p) = router.get_managed_digest_prices() {
        let _ = app.emit("digest_prices_update", p.micro);
    }
    if let Some(charged) = router.take_managed_digest_charged() {
        let _ = app.emit("digest_charged", charged);
    }
    if let Some(price) = router.get_managed_video_minute_price() {
        let _ = app.emit("video_price_update", price);
    }
    // One-shot: only present when THIS request billed real coins despite a
    // "Free" quality-tier preference (ran out mid-preference, silently fell
    // back to paid — reported live 2026-07-11, needed a user-visible notice).
    if let Some((tier, price_micro)) = router.take_managed_tier_auto_selected() {
        let _ = app.emit("tier_auto_selected", (tier, price_micro));
    }

    let response = match resp {
        Ok(r) => r,
        Err(e) => {
            let err_str = panel_error(&e.to_string(), &router.config.api_provider);
            if err_str == "free_trial_exhausted" {
                let _ = app.emit("trial_exhausted", ());
            } else if err_str == "insufficient_coins" {
                let _ = app.emit("insufficient_coins", ());
            }
            return Ok(GuideResponse {
        last_click: None,
                goal: session_goal(&state),
                plan_outline: session_plan_outline(&state),
                plan_completed_count: session_plan_completed_count(&state),
                ok: false,
                session_id,
                request_id: Some(request_id),
                steps: vec![],
                step_index: 0,
                instruction: String::new(),
                located: None,
                needs_input: false,
                provider: router.config.api_provider.clone(),
                model: Some(used_model.clone()),
                input_tokens: Some(in_tok),
                output_tokens: Some(out_tok),
                // Pass the code straight through. Converting it to English here is
                // what put an English sentence in front of a Chinese user: the
                // dictionary lives in the frontend, and a second copy in Rust would be
                // a second thing to keep in sync (rule 8).
                error: Some(err_str),
                debug_screenshot_path: None,
                chat_thumb_b64: None,
                locate_trace: None,
                ai_bbox: None,
                suggested_tasks: Vec::new(),
        hint_shown: false,
        candidates: Vec::new(),
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
            });
        }
    };

    let mut steps = response.steps;
    // Rule-14 defense in depth: strip leaked element ids / markdown from the
    // user-facing text; recover an unambiguous leaked id into an empty
    // target_element_id (verification-gated). See ai::types::sanitize_steps.
    ai::types::sanitize_steps(&mut steps);
    let steps = steps;
    let state_summary = response.state_summary;
    let response_goal = response.goal.clone();
    let response_app_note = response.app_note.clone();
    let response_plan_outline = response.plan_outline.clone();
    let response_plan_completed_count = response.plan_completed_count;
    let needs_input = response.needs_input;
    // Workstream P: the toggle gates the data at the source — when off, suggestions
    // never reach the frontend (the static prompt rule stays; making it dynamic
    // would break Anthropic prompt caching for ~4 lines of text).
    let suggested_tasks = if router.config.task_suggestions {
        response.suggested_tasks
    } else {
        Vec::new()
    };
    let provider = router.config.api_provider.clone();
    let bbox_distrust = router.config.bbox_distrust_models.clone();

    // What the user clicked, consumed once so it decorates exactly one row -- this request's.
    // `describe` read the same click for the prompt above and deliberately does not consume it:
    // the prompt is built first and must keep seeing it. At function scope, because the
    // response is built outside the session block below.
    let clicked = last_click::take(LAST_CLICK_MAX_AGE);

    // §4: the frame this step was guided from, written beside the session when the user has
    // asked for that. Written before the block below borrows the manager mutably, and a
    // failed write is deliberately not an error the session pays for: no frame is a smaller
    // loss than no session. `pre_ocr` is the OCR PNG -- the masked, native-resolution frame
    // the locator read, never the unmasked whole-monitor export frame.
    let keep_frames = router.config.session_screenshots;
    // The OCR frame's region, kept because the bytes themselves are moved into
    // `execute_step` below and the mark needs the geometry afterwards.
    let ocr_frame_rect = pre_ocr.as_ref().map(|(_, rect)| *rect);
    let frame = if keep_frames {
        match (&router.session_manager.current_session, pre_ocr.as_ref()) {
            (Some(session), Some((png, _))) => router.session_manager.save_frame(
                &session.id.to_string(),
                session.conversation.len(),
                png,
            ),
            _ => None,
        }
    } else {
        None
    };

    let remember_screens = router.config.recall;
    if let Some(session) = &mut router.session_manager.current_session {
        record_exchange(
            session,
            &task,
            is_next_requery,
            &response_goal,
            response_plan_outline,
            response_plan_completed_count,
            &state_summary,
            &steps,
            new_hwnd_opt.map(capture::get_window_title),
            &response.keep,
        );
        note_tutorial_step(session, response.tutorial_step);
        if remember_screens {
            session.remember_screen(screenshot_b64.clone());
        }
        // Searches back for the user turn, so it lands there though the assistant's is newer.
        session.set_last_user_turn_facts(clicked.clone(), advance.clone(), frame.clone());
        router.session_manager.save_session(None);
        // Bound the store as it grows, not only at launch — a machine that stays
        // on for days must not drift past the limit between restarts.
        router.session_manager.prune(SESSION_HISTORY_KEEP);
    }

    // Release the ai_router Mutex before execute_step so that concurrent
    // commands (next_step, send_correction) do not deadlock while the
    // locator runs its blocking A11y/OCR calls.
    drop(router);

    {
        let mut g = state.guidance.lock();
        g.session_id = Some(session_id.clone());
        g.steps = steps.clone();
        g.state_summary = state_summary;
        g.needs_input = needs_input;
        g.provider = provider.clone();
        g.capture_rect = capture_rect_opt;
        g.target_hwnd = new_hwnd_opt;
        // Also stored when None — a skipped enumeration must clear the previous
        // snapshot, or next_step would resolve ids against a stale list.
        g.context_elements = context_elements.clone();
        // These steps came from THIS request — next_step's locate traces and the
        // frontend's feedback rows attribute to it (llm-finetuning-eval.md §5b).
        g.request_id = Some(request_id.clone());
    }

    if steps.is_empty() {
        // Still anchor the autopilot baseline + run stale detection so the needs_input
        // branch behaves like a normal response. The post sample was taken at first
        // token (see on_chunk) — before any caption, so it is overlay-clean like pre_hash.
        anchor_autopilot_baseline(&state).await;
        emit_stale_if_drifted(&app, pre_hash, *stale_post.lock(), ai_elapsed_ms);
        return Ok(GuideResponse {
        last_click: None,
            goal: session_goal(&state),
            plan_outline: session_plan_outline(&state),
            plan_completed_count: session_plan_completed_count(&state),
            ok: true,
            session_id,
            request_id: Some(request_id),
            steps,
            step_index: 0,
            instruction: String::new(),
            located: None,
            needs_input,
            provider,
            model: Some(used_model.clone()),
            input_tokens: Some(in_tok),
            output_tokens: Some(out_tok),
            error: None,
            debug_screenshot_path,
            chat_thumb_b64,
            locate_trace: None,
            ai_bbox: None,
            // A no-step "looks complete" reply is exactly where suggestions matter.
            suggested_tasks,
            hint_shown: false,
            candidates: Vec::new(),
            no_target: false,
            tutorial: session_tutorial_card(&state),
            no_new_step: false,
        });
    }

    let log_trace = state
        .ai_router
        .lock()
        .await
        .config
        .debug_log_files_enabled;
    let debug_ocr_path = if debug_screenshot_enabled {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
        app.path()
            .navisual_data_dir()
            .ok()
            .map(|p| p.join("debug").join(format!("ocr_{ts}.png")))
    } else {
        None
    };
    let ai_bbox = compute_ai_bbox_for_step(&steps[0], capture_rect_opt, &provider);
    let bbox_decisive = ai::bbox::bbox_is_decisive(&used_model, &bbox_distrust);

    // Stale detection must run BEFORE execute_step draws the new pointer.
    // Capturing afterwards would include our own overlay pointer — a large
    // visual change that trips the threshold on every response. The overlay
    // was cleared before the AI capture, so the screen is pointer-free here
    // too; any drift now reflects a real user change while the AI was thinking.
    // Hash the SAME window the AI capture used (new_hwnd_opt) so pre/post compare
    // like-for-like (C5) — pre_hash came from that window, not the foreground.
    // The post sample itself was taken at first token, before this turn drew anything.
    emit_stale_if_drifted(&app, pre_hash, *stale_post.lock(), ai_elapsed_ms);

    // Session export (§0.7): record the exchange BEFORE the locate, so the frame
    // and pointer outcome that `execute_step` banks have a turn to attach to.
    //
    // `task` here can be a synthesized `[User completed: ...]` continuation string
    // rather than anything the user typed, which is exactly the distinction
    // `classify_user_input` exists to preserve.
    if export_on {
        push_export_turn(
            &state,
            classify_user_input(&task, is_reply, is_next_requery),
            &steps,
            needs_input,
        );
    }

    // H7b: the model's line answers the request this prompt carried; then this step goes up.
    if let Some(a) = &learned_target {
        state.learned.lock().attach_line(a, &response_app_note, &learned_today());
    }
    let learned_list: Option<Vec<String>> =
        context_elements.as_ref().map(|els| els.iter().map(|e| e.name.clone()).collect());
    let (located, mut locate_trace, hint_shown, shown_candidates, drawn_rect) = execute_step(
        &app,
        &steps[0],
        new_hwnd_opt,
        debug_ocr_path,
        &state.tracker,
        &state.last_overlay,
        ai_bbox,
        bbox_decisive,
        Vec::new(),
        capture_rect_opt,
        pre_ocr,
        &state.packs,
        context_elements,
        None,
        &[],
        // guide(): this response's first step, recorded against the turn just pushed.
        // None when the toggle is off, which switches the whole export path off.
        if export_on { Some(0) } else { None },
        // The AI round-trip has already covered blit+encode; this is a join, not a
        // wait. None (disabled, or a failed capture) simply means no frame for this
        // step, which the ring buffer already tolerates.
        match export_task {
            Some(h) => h.await.ok().flatten(),
            None => None,
        },
        None, // an answer's first step
    )
    .unwrap_or((None, None, false, Vec::new(), None));
    remember_pointer(&state, 0, located.as_ref());
    learned_step_shown(&state, learned_target.as_ref(), &steps[0], located.is_some(), learned_list.as_deref());
    // Flow B: a first-locate ambiguity set was drawn — arm the state readback.
    arm_candidates_if_shown(
        &state,
        Some(request_id.clone()),
        steps[0].target_text.as_deref(),
        &shown_candidates,
        new_hwnd_opt,
    )
    .await;
    if let Some(ref mut t) = locate_trace {
        t.request_id = Some(request_id.clone());
        t.model = Some(used_model.clone());
        t.provider = Some(provider.clone());
        t.input_tokens = Some(in_tok);
        t.output_tokens = Some(out_tok);
        t.ai_elapsed_ms = Some(ai_elapsed_ms as u32);
        t.ai_ttft_ms = ai_ttft_ms.map(|v| v as u32);
        t.app_name = trace_app_name(new_hwnd_opt);
        maybe_log_trace(&app, t, log_trace, training_enabled);
    }

    // §4.3: what the overlay ACTUALLY drew, recorded against the frame stored for this
    // round. The router lock was released before `execute_step` (it runs the locator), so
    // this takes it again briefly; if it is contended the mark is dropped rather than the
    // response stalled -- a frame that came back without its pointer is the smaller loss.
    if let (Some(_), Some(ocr_rect)) = (frame.as_ref(), ocr_frame_rect) {
        // Native resolution, so the downscale term is exactly 1.0 and the factor left is
        // the monitor scale -- computed by the same helper the export ring uses, never
        // assumed to be 1.0 (§4.4).
        let (pointer, mark_scale) =
            pointer_for_frame(drawn_rect, hint_shown, ocr_rect, ocr_rect.width, ocr_rect.height);
        match state.ai_router.try_lock() {
            Ok(mut router) => {
                if let Some(session) = &mut router.session_manager.current_session {
                    session.set_last_user_turn_mark(Some(crate::ai::session::StoredMark {
                        pointer,
                        mark_scale,
                    }));
                }
                // Saved again on purpose: the turn was written before the locate ran, so
                // the mark had nowhere to live until now.
                router.session_manager.save_session(None);
            }
            Err(_) => log::warn!("[sessions] frame stored without its pointer: router busy"),
        }
    }

    // Anchor the autopilot baseline AFTER the pointer is drawn so that
    // check_screen_changed (which also sees the pointer) compares like-for-like.
    let _ = anchor_autopilot_baseline(&state).await;

    Ok(GuideResponse {
        last_click: clicked,
        goal: session_goal(&state),
        plan_outline: session_plan_outline(&state),
        plan_completed_count: session_plan_completed_count(&state),
        ok: true,
        session_id,
        request_id: Some(request_id),
        steps: steps.clone(),
        step_index: 0,
        instruction: steps[0].instruction.clone(),
        located,
        needs_input,
        provider,
        model: Some(used_model),
        input_tokens: Some(in_tok),
        output_tokens: Some(out_tok),
        error: None,
        debug_screenshot_path,
        chat_thumb_b64,
        locate_trace,
        ai_bbox,
        suggested_tasks,
        hint_shown,
        candidates: shown_candidates,
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
    })
}

async fn next_step_inner(
    app: AppHandle,
    state: State<'_, AppState>,
    step_index: usize,
) -> Result<GuideResponse, String> {
    // The user moved on: what they rejected on the last screen no longer applies.
    state.guidance.lock().rejected_steps.clear();
    // Flow A: resolve candidate boxes from the app state the user's click produced.
    resolve_pending_candidates(&app, &state, false).await;
    // The user just performed the step we pointed at, so the UI has almost certainly moved —
    // and the corpus agrees: across 593 consecutive request pairs, ~24 % differed by more than
    // half, and those large changes are overwhelmingly *caused* by the user acting. This is the
    // cheapest and most reliable of the invalidation triggers (item 0c). The block-signature
    // check would catch most of it anyway, but a small change (a dropdown opening) can move few
    // cells while invalidating many element rects, so do not rely on the signature alone here.
    {
        let target = {
            let g = state.guidance.lock();
            g.pinned_hwnd.or(g.target_hwnd)
        };
        if let Some(hwnd) = target {
            context_cache_invalidate(hwnd);
        }
    }
    let (steps, session_id, needs_input, provider, capture_rect, context_elements, request_id) = {
        let g = state.guidance.lock();
        (
            g.steps.clone(),
            g.session_id.clone().unwrap_or_default(),
            g.needs_input,
            g.provider.clone(),
            g.capture_rect,
            // The snapshot from the capture that produced these steps — ids in
            // steps[1..] resolve against the SAME list the AI saw (v0.7 S.1).
            g.context_elements.clone(),
            // No AI call here — attribute this locate to the request whose
            // response the advanced-to step came from (LocateTrace doc comment).
            g.request_id.clone(),
        )
    };

    if step_index >= steps.len() {
        return Err(format!(
            "step_index {step_index} out of range ({})",
            steps.len()
        ));
    }

    let (log_trace, training_enabled, debug_screenshot_enabled, bbox_decisive, used_model) = {
        let router = state.ai_router.lock().await;
        // No AI call here; the cached routed/active model is the one that produced
        // these steps (and their bboxes), so its trust still applies.
        let used_model = router
            .get_managed_routed_model()
            .unwrap_or_else(|| router.active_model());
        (
            router.config.debug_log_files_enabled,
            router.config.training_capture_enabled,
            router.config.debug_screenshot_enabled,
            ai::bbox::bbox_is_decisive(&used_model, &router.config.bbox_distrust_models),
            used_model,
        )
    };
    let stored_hwnd = {
        let g = state.guidance.lock();
        g.pinned_hwnd.or(g.target_hwnd)
    };
    let debug_ocr_path = if debug_screenshot_enabled {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
        app.path()
            .navisual_data_dir()
            .ok()
            .map(|p| p.join("debug").join(format!("ocr_{ts}.png")))
    } else {
        None
    };
    let ai_bbox = compute_ai_bbox_for_step(&steps[step_index], capture_rect, &provider);
    let learned_target = learned_app(stored_hwnd);
    if let Some(a) = &learned_target {
        learned_clicks(&state, a);
    }
    let (located, mut locate_trace, hint_shown, shown_candidates, _drawn_rect) = execute_step(
        &app,
        &steps[step_index],
        stored_hwnd,
        debug_ocr_path,
        &state.tracker,
        &state.last_overlay,
        ai_bbox,
        bbox_decisive,
        Vec::new(),
        capture_rect,
        None, // next_step reuses the prior capture; locator re-captures for OCR
        &state.packs,
        context_elements,
        None,
        &[],
        // next_step(): a local advance through steps guide() already recorded.
        Some(step_index),
        None, // no AI capture on this path — see execute_step's pre_export
        last_pointer_before(&state, step_index),
    )
    .unwrap_or((None, None, false, Vec::new(), None));
    remember_pointer(&state, step_index, located.as_ref());
    // The list on hand was captured before the steps began, so it cannot vouch for this screen.
    learned_step_shown(&state, learned_target.as_ref(), &steps[step_index], located.is_some(), None);
    arm_candidates_if_shown(
        &state,
        request_id.clone(),
        steps[step_index].target_text.as_deref(),
        &shown_candidates,
        stored_hwnd,
    )
    .await;
    if let Some(ref mut t) = locate_trace {
        t.request_id = request_id.clone();
        t.model = Some(used_model.clone());
        t.provider = Some(provider.clone());
        // No AI call this turn — nothing new to attribute (see LocateTrace doc comment).
        t.app_name = trace_app_name(stored_hwnd);
        maybe_log_trace(&app, t, log_trace, training_enabled);
    }

    // Local step advance — no AI call, so no stale check. But anchor the
    // autopilot baseline to the new pointer state so autopilot waits for the
    // *next* change (user completing this step) rather than firing on the
    // change that just triggered this advance.
    let _ = anchor_autopilot_baseline(&state).await;

    Ok(GuideResponse {
        last_click: None,
        goal: session_goal(&state),
        plan_outline: session_plan_outline(&state),
        plan_completed_count: session_plan_completed_count(&state),
        ok: true,
        session_id,
        request_id,
        steps: steps.clone(),
        step_index,
        instruction: steps[step_index].instruction.clone(),
        located,
        needs_input,
        provider,
        model: None, // local advance, no AI call — frontend keeps the prior routed model
        input_tokens: None,
        output_tokens: None,
        error: None,
        debug_screenshot_path: None,
        chat_thumb_b64: None,
        locate_trace,
        ai_bbox,
        suggested_tasks: Vec::new(), // local advance — no AI call, no new guesses
        hint_shown,
        candidates: shown_candidates,
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
    })
}

/// B5 (llm-finetuning-eval.md §5c): LOCAL re-locate of the current step after a
/// ✗ Wrong — no AI call, no request consumed. The frontend routes here first when
/// the failing layer was plausibly the locator (final_decision HitA11y/HitOcr/
/// HitTemplate for "Wrong spot"; a Miss for "Can't find it" — where the lazy a11y
/// tree has had seconds to warm since the original attempt), accumulating every
/// rejected pointer bbox in `avoid_bboxes` so no rejected spot can be re-picked
/// by ANY pass. Returns `located: None` when no new gate-passing candidate exists
/// ("no pointer beats wrong pointer" holds for retries) — the frontend then falls
/// through to `send_correction`, avoid list attached.
#[tauri::command]
async fn retry_locate(
    app: AppHandle,
    state: State<'_, AppState>,
    step_index: usize,
    // Target-tagged rejections (locator::candidates::AvoidEntry) — filtered to the
    // entries recorded for THIS step's target below (scoped_avoid doc comment).
    avoid_bboxes: Vec<locator::candidates::AvoidEntry>,
) -> Result<GuideResponse, String> {
    // Session export: the pointer currently recorded for this step is the one the
    // user just rejected. Promote it to Corrected now, so the rejected rect is
    // preserved when the replacement lands (§0.4) — a control the locator got wrong
    // once is usually one that looks like something else on screen, which is
    // exactly the ambiguity worth writing about.
    state.export.lock().mark_rejected(step_index);
    // Flow A: a second "Wrong spot" while candidates are showing means the user did
    // NOT click any of them — resolve (likely unresolved, honest) before re-arming.
    resolve_pending_candidates(&app, &state, true).await;
    let (steps, session_id, needs_input, provider, capture_rect, context_elements, request_id) = {
        let g = state.guidance.lock();
        (
            g.steps.clone(),
            g.session_id.clone().unwrap_or_default(),
            g.needs_input,
            g.provider.clone(),
            g.capture_rect,
            g.context_elements.clone(),
            // Attribute to the request whose response produced this step — same
            // contract as next_step (LocateTrace doc comment).
            g.request_id.clone(),
        )
    };

    if step_index >= steps.len() {
        return Err(format!(
            "step_index {step_index} out of range ({})",
            steps.len()
        ));
    }
    let avoid_bboxes = locator::candidates::scoped_avoid(
        &avoid_bboxes,
        steps[step_index].target_text.as_deref(),
    );

    let (log_trace, training_enabled, debug_screenshot_enabled, bbox_decisive, used_model) = {
        let router = state.ai_router.lock().await;
        let used_model = router
            .get_managed_routed_model()
            .unwrap_or_else(|| router.active_model());
        (
            router.config.debug_log_files_enabled,
            router.config.training_capture_enabled,
            router.config.debug_screenshot_enabled,
            ai::bbox::bbox_is_decisive(&used_model, &router.config.bbox_distrust_models),
            used_model,
        )
    };
    let stored_hwnd = {
        let g = state.guidance.lock();
        g.pinned_hwnd.or(g.target_hwnd)
    };

    // Clear the rejected pointer before the locator's fresh OCR capture — unlike
    // next_step (whose old pointer sits at an unrelated spot), the retry's OCR
    // would otherwise read our own brackets at exactly the region under
    // scrutiny. Same clear + DWM-composite wait as guide().
    state.tracker.clear();
    if let Ok(update) = overlay::make_update(overlay::OverlayKind::None, None, None) {
        let _ = overlay::emit_update(&app, update);
    }
    tokio::time::sleep(std::time::Duration::from_millis(33)).await;

    let debug_ocr_path = if debug_screenshot_enabled {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
        app.path()
            .navisual_data_dir()
            .ok()
            .map(|p| p.join("debug").join(format!("ocr_retry_{ts}.png")))
    } else {
        None
    };
    let ai_bbox = compute_ai_bbox_for_step(&steps[step_index], capture_rect, &provider);
    let prev_pointer = last_pointer_before(&state, step_index);

    // Flow A — candidate collection. Run the primary locate, then up to 2 more with
    // the previous winners added to the avoid list: each pass's own ranking yields the
    // "next-best distinct match", exactly the sequence repeated Wrong-spot presses
    // would have walked one rejection at a time. IoU-dedupe (a large overlapper can
    // survive the centre-based avoid veto), then show ALL of them at once — the user
    // is never asked to choose; their next real click in the app resolves it.
    let (primary, primary_trace) = locate_for_step(
        &steps[step_index],
        stored_hwnd,
        debug_ocr_path,
        ai_bbox,
        bbox_decisive,
        avoid_bboxes.clone(),
        &state.packs,
        context_elements.clone(),
        None, // fresh OCR re-capture — the screen may have changed since the AI saw it
        prev_pointer,
    );
    let mut candidate_boxes: Vec<capture::Rect> = Vec::new();
    if let Some(ref w1) = primary {
        candidate_boxes.push(w1.bbox);
        let mut extra_avoid = avoid_bboxes.clone();
        for _ in 0..2 {
            extra_avoid.extend(candidate_boxes.iter().copied());
            let (next, _t) = locate_for_step(
                &steps[step_index],
                stored_hwnd,
                None, // debug OCR image only for the primary run
                ai_bbox,
                bbox_decisive,
                extra_avoid.clone(),
                &state.packs,
                context_elements.clone(),
                None,
                prev_pointer,
            );
            match next {
                Some(r) => candidate_boxes.push(r.bbox),
                None => break,
            }
        }
        candidate_boxes = locator::candidates::dedupe_candidates(candidate_boxes);
    }

    let (located, mut locate_trace, hint_shown, shown_candidates, _drawn_rect) = execute_step(
        &app,
        &steps[step_index],
        stored_hwnd,
        None, // locate already ran above (precomputed) — no second OCR debug image
        &state.tracker,
        &state.last_overlay,
        ai_bbox,
        bbox_decisive,
        avoid_bboxes,
        capture_rect,
        None,
        &state.packs,
        context_elements,
        Some((primary, primary_trace)),
        &candidate_boxes,
        // next_step(): a local advance through steps already recorded by guide().
        Some(step_index),
        None, // no AI capture on this path — see execute_step's pre_export
        prev_pointer, // unused: the locate is precomputed
    )
    .unwrap_or((None, None, false, Vec::new(), None));
    remember_pointer(&state, step_index, located.as_ref());

    // Arm the state-readback on whatever was actually drawn — the Flow A collection,
    // or (when the collection came up short and the retry's own locate missed on a
    // recorded tie) a Flow B ambiguity set.
    arm_candidates_if_shown(
        &state,
        request_id.clone(),
        steps[step_index].target_text.as_deref(),
        &shown_candidates,
        stored_hwnd,
    )
    .await;
    if let Some(ref mut t) = locate_trace {
        t.request_id = request_id.clone();
        t.local_retry = true;
        t.model = Some(used_model.clone());
        t.provider = Some(provider.clone());
        t.app_name = trace_app_name(stored_hwnd);
        maybe_log_trace(&app, t, log_trace, training_enabled);
    }

    let _ = anchor_autopilot_baseline(&state).await;

    Ok(GuideResponse {
        last_click: None,
        goal: session_goal(&state),
        plan_outline: session_plan_outline(&state),
        plan_completed_count: session_plan_completed_count(&state),
        ok: true,
        session_id,
        request_id,
        steps: steps.clone(),
        step_index,
        instruction: steps[step_index].instruction.clone(),
        located,
        needs_input,
        provider,
        model: None, // no AI call — frontend keeps the prior routed model
        input_tokens: None,
        output_tokens: None,
        error: None,
        debug_screenshot_path: None,
        chat_thumb_b64: None,
        locate_trace,
        ai_bbox,
        suggested_tasks: Vec::new(),
        hint_shown,
        candidates: shown_candidates,
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
    })
}

async fn send_correction_inner(
    app: AppHandle,
    state: State<'_, AppState>,
    note: Option<String>,
    // "Wrong spot" memory: every bbox a rejected pointer occupied this step,
    // TAGGED with the target it was rejected for. The correction's AI response may
    // re-target, so the filter runs AFTER the response arrives, against the new
    // step's own target_text — a rejection of "the heading" must not blanket-veto
    // a later 'Save' whose best answer sits inside that heading (live 2026-07-18).
    avoid_bboxes: Option<Vec<locator::candidates::AvoidEntry>>,
    // Session export (§0.7): the ✗ Wrong reason chip, verbatim from the picker
    // ("wrong_spot", "cant_find", …). It is passed explicitly rather than inferred
    // from `note`, because the note carries a steering HINT for the model, not the
    // category — guessing the category back out of prose would be a fabrication
    // sitting in an exported record that reads as fact.
    reason: Option<String>,
    // The step on screen when ✗ Wrong was pressed (the panel's index into the steps).
    step_index: Option<usize>,
) -> Result<GuideResponse, String> {
    // Remember what is being rejected, for this correction's prompt and its answer's check.
    {
        let mut g = state.guidance.lock();
        if let Some(step) = step_index.and_then(|i| g.steps.get(i)).cloned() {
            g.rejected_steps.push(crate::ai::prompts::RejectedStep {
                instruction: step.instruction,
                target: step.target_text.unwrap_or_default(),
                reason: reason.clone(),
            });
        }
    }
    // Flow A: resolve any on-screen candidate boxes before the correction reshapes
    // the step (a "None of these" Wrong press lands here — resolves unresolved).
    resolve_pending_candidates(&app, &state, true).await;
    // H7b: ✗ Wrong on the step on screen -- a contradiction of the note behind it, if any.
    {
        let hwnd = {
            let g = state.guidance.lock();
            g.pinned_hwnd.or(g.target_hwnd)
        };
        if let Some(a) = learned_app(hwnd) {
            // Clicks made before the press are not matched against anything: they answer the
            // step being rejected, and must not be read later as answering the corrected one.
            learned_skip_clicks(&state);
            state.learned.lock().wrong(&a, &learned_today());
        }
    }
    let session_id = {
        let g = state.guidance.lock();
        g.session_id.clone()
    };
    let session_id = session_id.ok_or("no active session")?;

    // Clear the stored HWND so the correction capture re-discovers the currently
    // focused window. If the first guide pointed at the wrong app, the user can
    // switch focus to the right app then press Wrong and the next capture will
    // find the correct window. That rediscovery logic is for AUTO-DETECT only —
    // an explicit 📌 pin is a user-set capture scope that a correction must
    // honor exactly like guide() does (audit 2026-07-12 F3: corrections used to
    // capture whatever was foreground, sending a different app's pixels to the
    // AI despite the pin). In sticky "Entire desktop" mode (full_screen_mode)
    // the capture grabs the whole virtual desktop instead.
    let (pinned_hwnd, is_fs, fs_monitor) = {
        let mut g = state.guidance.lock();
        g.target_hwnd = None;
        (g.pinned_hwnd, g.full_screen_mode, g.full_screen_monitor)
    };

    // Same refuse-don't-leak guard as guide(): a fully occluded pinned target
    // would BitBlt as an all-grey image (the occlusion mask fails safe) — a
    // wasted request and a confused AI reply instead of a clear error.
    //
    // Still pinned-only here, and deliberately so rather than by oversight: the
    // lines above null `target_hwnd` precisely so an auto-detect correction
    // re-discovers the foreground window at capture time. There is therefore no
    // auto-detect handle to test yet, and the window that WILL be chosen is the
    // foreground one, which cannot be fully occluded by definition. guide() is
    // different because it reads a handle that was stored earlier and can be stale.
    #[cfg(windows)]
    if !is_fs {
        if let Some(hwnd) = pinned_hwnd {
            if let Some(code) = pinned_window_refusal(hwnd) {
                return Err(code.to_string());
            }
            if capture::window_fully_occluded(hwnd) {
                let app_name = capture::get_window_info_for_hwnd(hwnd)
                    .map(|i| i.app_name)
                    .unwrap_or_else(|| "The pinned app".to_string());
                return Err(format!(
                    "{app_name} is hidden behind another window, so Navisual can't see it. \
                     Bring it to the front (click it in the taskbar), or pick a different \
                     app with the target selector (🎯), then try again."
                ));
            }
        }
    }

    let exclude = capture::get_panel_rects();

    let router = state.ai_router.lock().await;
    let debug_screenshot_enabled = router.config.debug_screenshot_enabled;
    let training_enabled = router.config.training_capture_enabled;
    drop(router); // Release lock before blocking capture

    // Training-data join key — same contract as guide()'s. prev_request_id here is
    // the request whose response the user just rejected: (prev, this) becomes a
    // (rejected, chosen) preference pair once this retry is accepted (§5b).
    let request_id = uuid::Uuid::new_v4().to_string();
    let prev_request_id = state.guidance.lock().request_id.clone();

    let debug_dir = app.path().navisual_data_dir().map(|p| p.join("debug")).ok();

    // Clear the previous pointer before capture.
    state.tracker.clear();
    if let Ok(update) = overlay::make_update(overlay::OverlayKind::None, None, None) {
        let _ = overlay::emit_update(&app, update);
    }
    tokio::time::sleep(std::time::Duration::from_millis(33)).await;

    // Developer-gated, same as guide().
    let export_on = export_enabled(&state);
    let export_on_inner = export_on;

    // Fresh capture — no stored HWND, always walks z-order to the focused window.
    #[allow(clippy::type_complexity)]
    let (
        screenshot_b64,
        new_capture_rect,
        new_hwnd,
        debug_screenshot_path,
        chat_thumb_b64,
        full_jpeg_opt,
        pre_hash,
        pre_ocr,
        pre_export,
    ): (
        String,
        Option<capture::Rect>,
        Option<usize>,
        Option<String>,
        Option<String>,
        Option<Vec<u8>>,
        Option<u64>,
        Option<(Vec<u8>, capture::Rect)>,
        Option<capture::RawExportFrame>,
    ) = tokio::task::spawn_blocking(move || {
        // Full desktop (sticky "Entire desktop" user choice), the pinned app
        // (explicit 📌 scope — honored here exactly like guide() does), or the
        // focused window (auto-detect rediscovery).
        let captured: Option<(Vec<u8>, capture::Rect, Option<usize>)> = if is_fs {
            match fs_monitor {
                Some(r) => capture::capture_region_jpeg(r, 75, &exclude),
                None => capture::capture_virtual_desktop_jpeg(75, &exclude),
            }
            .ok()
            .map(|(bytes, rect)| (bytes, rect, None))
        } else if let Some(hwnd_raw) = pinned_hwnd {
            // A pin is never replaced by whatever is in front (`capture::pinned_window_state`);
            // the refusal above catches a closed or minimized pin, so this fails only if the
            // window went in between.
            capture::recapture_window_jpeg(hwnd_raw, 75, &exclude)
                .ok()
                .map(|(bytes, rect)| (bytes, rect, Some(hwnd_raw)))
        } else {
            capture::capture_active_window_jpeg(75, &exclude)
                .ok()
                .map(|(bytes, rect, hwnd)| (bytes, rect, Some(hwnd)))
        };
        if let Some((bytes, rect, hwnd_opt)) = captured {
            let final_bytes = bytes;
            // Native-res OCR image, captured now (overlay cleared, before the streamed subtitle)
            // so the locator's OCR never reads our own caption — see guide(). In full-screen
            // mode there's no single window, so OCR re-captures the SAME region the AI saw
            // (chosen monitor / whole desktop) so its coordinate space matches the AI image.
            let pre_ocr = match hwnd_opt {
                Some(hwnd) => capture::recapture_window_raw(hwnd, &exclude)
                    .ok()
                    .and_then(|(raw, r)| capture::encode_png_for_ocr(&raw).ok().map(|png| (png, r))),
                None => capture::capture_region_raw(rect, &exclude)
                    .ok()
                    .and_then(|raw| capture::encode_png_for_ocr(&raw).ok().map(|png| (png, rect))),
            };

            let debug_path = if debug_screenshot_enabled {
                if let Some(ref dir) = debug_dir {
                    let _ = std::fs::create_dir_all(dir);
                    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
                    let path = dir.join(format!("screenshot_corr_{ts}.jpg"));
                    let txt_path = dir.join(format!("screenshot_corr_{ts}.txt"));

                    #[cfg(windows)]
                    if let Some(hwnd) = hwnd_opt {
                        let info = capture::get_window_info(hwnd);
                        let _ = std::fs::write(&txt_path, info);
                    }

                    if std::fs::write(&path, &final_bytes).is_ok() {
                        Some(path.to_string_lossy().into_owned())
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let thumb_b64 = make_chat_thumbnail(&final_bytes);
            // Same-pipeline stale baseline as the guide() path (raw recapture, not the JPEG) —
            // see the note there. Kills the File-Explorer false-positive banner.
            let pre_hash = ahash_of_screen(hwnd_opt);
            let b64 = capture::to_base64(&final_bytes);
            (
                b64,
                Some(rect),
                hwnd_opt,
                debug_path,
                thumb_b64,
                Some(final_bytes),
                pre_hash,
                pre_ocr,
                // Clean instant: overlay down, no caption, no boundary flash yet.
                if export_on_inner {
                    session_export::capture_frame_raw(Some(rect))
                } else {
                    None
                },
            )
        } else {
            (String::new(), None, None, None, None, None, None, None, None)
        }
    })
    .await
    .map_err(|e| format!("capture task join: {e}"))?;

    let mut training_shot_file: Option<String> = None;
    if let Some(bytes) = full_jpeg_opt {
        if training_enabled {
            let base = app.path().navisual_data_dir().ok();
            training_shot_file = save_training_shot(base.as_deref(), &request_id, &bytes);
        }
        keep_full_shot(&state, &request_id, bytes);
    }

    // Phase 0.2 — show shared-app boundary on correction too.
    if let Some(hwnd_raw) = new_hwnd {
        state.guidance.lock().last_announced_hwnd = Some(hwnd_raw);
        announce_shared_app(&app, Some(hwnd_raw), true);
    }

    // Finish the frame captured in the closure above, while the AI is thinking.
    // Same reasoning as guide(): the pixels must be read at the clean instant, the
    // encode must not be on the critical path.
    let export_task = pre_export.map(|(img, rect)| {
        tokio::task::spawn_blocking(move || session_export::encode_frame(img, rect))
    });

    // S.1 — fresh Structured-Context snapshot for the correction capture (the retry
    // may be looking at a different window/state than the original guide()). Skipped for
    // the managed free tier — see the matching gate + rationale in guide().
    let sc_enabled = state.ai_router.lock().await.structured_context_enabled();
    let context_elements: Option<std::sync::Arc<Vec<locator::ContextElement>>> =
        match (is_fs, new_hwnd, sc_enabled) {
            (false, Some(hwnd), true) => enumerate_context_snapshot_bounded(hwnd)
                .await
                .map(std::sync::Arc::new),
            _ => None,
        };

    let mut router = state.ai_router.lock().await;

    // A correction is a step like any other, and it re-captures: without this the frame was
    // read for OCR and dropped, so a session advanced by ✗ Wrong reopened with holes in it
    // that its own transcript did not explain. Same shape as guide() -- written before the
    // session below is borrowed mutably, and a failed write costs the frame, never the
    // session. `pre_ocr` is the masked, native-resolution frame the locator read.
    let keep_frames = router.config.session_screenshots;
    let correction_frame = if keep_frames {
        match (&router.session_manager.current_session, pre_ocr.as_ref()) {
            (Some(session), Some((png, _))) => router.session_manager.save_frame(
                &session.id.to_string(),
                session.conversation.len(),
                png,
            ),
            _ => None,
        }
    } else {
        None
    };

    let summary = {
        let g = state.guidance.lock();
        g.state_summary.clone()
    };

    let rejected = state.guidance.lock().rejected_steps.clone();
    let mut user_text_owned = crate::ai::prompts::CORRECTION_CONTEXT.to_string();
    let rejected_block = crate::ai::prompts::rejected_steps_block(&rejected);
    if !rejected_block.is_empty() {
        user_text_owned.push('\n');
        user_text_owned.push_str(&rejected_block);
    }
    // The note stays last: the list of earlier screens reads it from after "User note: ".
    if let Some(n) = note.as_deref().filter(|n| !n.trim().is_empty()) {
        user_text_owned.push_str(if rejected_block.is_empty() { " User note: " } else { "\nUser note: " });
        user_text_owned.push_str(n);
    }

    let info = new_hwnd.map(capture::get_window_prompt_info);
    let focus = guide_focus(note.as_deref().unwrap_or(""), router.session_manager.current_session.as_ref());
    let session_key = router.session_manager.current_session.as_ref().map(|s| s.id.to_string()).unwrap_or_default();
    let pack_context = new_hwnd
        .map(|hwnd| active_pack_context(&state, hwnd, &focus, &session_key))
        .unwrap_or_default();
    let elements_block = match (context_elements.as_deref(), new_capture_rect) {
        (Some(els), Some(rect)) => ai::prompts::elements_context_block_with(els, rect, router.config.list_states),
        _ => String::new(),
    };
    let os_line = os_context_line();
    // L1 app state — same as guide()'s capture path.
    let app_state_text = app_state_snapshot(new_hwnd);
    let keys_line = held_keys::take_note();
    let timing = timing_line(std::time::Instant::now(), false, last_click::last_click_at());
    let timing = join_lines(timing, hung_line(new_hwnd));
    if let Some(t) = &timing {
        log::info!("[timing] {}", t.trim());
    }
    let keys_line = join_lines(keys_line, timing);
    let window_context = window_context_text(
        info.as_deref(),
        &pack_context,
        &elements_block,
        os_line,
        app_state_text.as_deref(),
        keys_line.as_deref(),
    );
    let window_context = with_session_memory(
        window_context,
        router.session_manager.current_session.as_ref(),
        router.config.earlier_screens,
        recall_offered(&router),
    );

    // Same language + goal anchor as guide()'s continuation turns — a correction is a
    // multi-turn continuation, equally prone to the Chinese-drift feedback loop. `router`
    // is already locked above (line ~2108); reuse it, don't re-lock (tokio Mutex isn't
    // re-entrant — a second lock().await here would deadlock).
    let original_task = router
        .session_manager
        .current_session
        .as_ref()
        .map(|s| s.task_description.clone())
        .unwrap_or_default();
    // Honor the sticky session language sample here too (a correction is a continuation).
    let reply_sample = state.guidance.lock().reply_lang_sample.clone();
    let anchor = crate::ai::prompts::reply_language_directive(
        reply_sample.as_deref(),
        &original_task,
        &router.config.voice_language,
    );

    let final_user_text = if !window_context.is_empty() {
        format!("{user_text_owned}\n{window_context}{anchor}")
    } else {
        format!("{user_text_owned}{anchor}")
    };
    let user_text = final_user_text.as_str();

    // Streaming-first surfacing: as the instruction streams in token-by-token,
    // push it to BOTH the panel (stream_chunk) and the on-screen caption
    // (overlay Subtitle). The caption used to appear only after the full
    // response + locate (~7-10 s); now it forms live so perceived latency drops
    // to first-token (~1-2 s). The overlay honours subtitle_enabled, so this is
    // a no-op when captions are off. execute_step later replaces this transient
    // caption with the real pointer + final instruction.
    let app_clone = app.clone();
    let mut streamed = String::new();
    // Warm the target window's UIA tree on first stream chunk (see guide()).
    let prime_hwnd = new_hwnd;
    let mut primed = false;
    // First-token timestamp. The caption streams, so this — not the full round-trip — is
    // when the user stops staring at nothing. Recorded as an Instant rather than a delta
    // because `ai_started` is declared below; the difference is taken after the call.
    let ttft_at: std::sync::Arc<parking_lot::Mutex<Option<std::time::Instant>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(None));
    let ttft_setter = ttft_at.clone();
    // Post side of the stale comparison, sampled at first token — see guide().
    let stale_hwnd = if is_fs { None } else { new_hwnd };
    let stale_post: std::sync::Arc<parking_lot::Mutex<Option<u64>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(None));
    let stale_post_setter = stale_post.clone();
    let on_chunk = move |chunk: &str, steps_seen: usize| {
        // The request stalled mid-answer and is being sent again (streaming::STREAM_RESET):
        // what streamed so far is void, in the panel and in the caption.
        if steps_seen == crate::ai::streaming::STREAM_RESET {
            streamed.clear();
            let _ = app_clone.emit("stream_reset", ());
            if let Ok(update) =
                overlay::make_update(overlay::OverlayKind::Subtitle, None, Some(String::new()))
            {
                let _ = overlay::emit_update(&app_clone, update);
            }
            return;
        }
        if !primed {
            primed = true;
            *ttft_setter.lock() = Some(std::time::Instant::now());
            // Stale, post side — before the caption this closure emits. See guide().
            {
                let setter = stale_post_setter.clone();
                std::thread::spawn(move || {
                    *setter.lock() = ahash_of_screen(stale_hwnd);
                });
            }
            #[cfg(windows)]
            if let Some(h) = prime_hwnd {
                std::thread::spawn(move || crate::locator::a11y::prime(h));
                // Keep the target's a11y tree built for the whole session — an active UIA
                // subscription so lazy apps (Qt/VLC, Chromium past its ~30s fade) expose their
                // tree to our locator. Idempotent; re-targets when the focused app changes.
                crate::locator::keepwarm::warm(h);
            }
            #[cfg(not(windows))]
            let _ = prime_hwnd;
        }
        streamed.push_str(chunk);
        let _ = app_clone.emit(
            "stream_chunk",
            StreamChunkPayload {
                delta: chunk.to_string(),
                steps_seen,
            },
        );
        if let Ok(update) =
            overlay::make_update(overlay::OverlayKind::Subtitle, None, Some(streamed.clone()))
        {
            let _ = overlay::emit_update(&app_clone, update);
        }
    };

    set_look_sources(
        &mut router,
        new_hwnd,
        new_capture_rect,
        pre_ocr.as_ref().map(|(png, _)| png.as_slice()),
    )
    .await;

    let timing_provider = router.config.api_provider.clone();
    let ai_started = std::time::Instant::now();

    let resp = router
        .send_guidance_request(user_text, Some(&screenshot_b64), Some(&summary), on_chunk)
        .await;

    let ai_elapsed_ms = ai_started.elapsed().as_millis();
    let ai_ttft_ms = ttft_at
        .lock()
        .map(|t| t.saturating_duration_since(ai_started).as_millis());
    log::info!(
        "[latency] ttft={} ms  full={ai_elapsed_ms} ms  (caption at ttft; pointer only AFTER the locate that follows, which is not in either number)",
        ai_ttft_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".into())
    );
    {
        // Rule 1: a memory change that cannot be observed from outside is a memory change
        // nobody can check. One line per request, naming the size of the window that was
        // actually sent -- the full text is in the payload dump when debug captures are on.
        let history = router.get_last_conversation();
        let turns = router.get_last_conversation_turns();
        let with_actions = history.matches("[What the user did:").count();
        log::info!(
            "[memory] sent {turns} turn(s) of history, {with_actions} carrying a user action"
        );
    }

    let (timing_ok, timing_steps) = match &resp {
        Ok(r) => (true, r.steps.len()),
        Err(_) => (false, 0),
    };
    let used_model = router
        .get_managed_routed_model()
        .unwrap_or_else(|| router.active_model());
    let (in_tok, out_tok) = router.get_last_usage();
    let app_version = app.package_info().version.to_string();
    let resp_err_str = resp.as_ref().err().map(|e| e.to_string());
    maybe_log_prompt(
        &app,
        router.config.debug_log_files_enabled,
        training_enabled,
        prompt_log::PromptLogFields {
            session_id: &session_id,
            request_id: Some(&request_id),
            prev_request_id: prev_request_id.as_deref(),
            app_version: Some(&app_version),
            call_kind: "correction",
            provider: &timing_provider,
            model: &used_model,
            has_screenshot: true,
            screenshot_file: training_shot_file.as_deref(),
            prompt: user_text,
            response: resp
                .as_ref()
                .ok()
                .and_then(|r| serde_json::to_value(r).ok()),
            response_error: resp_err_str.as_deref(),
        },
    );
    log_model_timing(
        &app,
        &timing_provider,
        &used_model,
        ai_elapsed_ms,
        timing_ok,
        timing_steps,
    );

    if let Some(remaining) = router.get_managed_free_remaining() {
        if remaining <= 5 {
            log::info!("[quota] free requests left: {remaining}");
        }
        let _ = app.emit("balance_update", remaining);
    }
    if let Some(coins) = router.get_managed_coin_balance() {
        let _ = app.emit("coin_balance_update", coins);
    }
    if let Some(price) = router.get_managed_digest_part_price() {
        let _ = app.emit("digest_price_update", price);
    }
    // A digest's prices by size, and what the one just read was charged (relay `digest.ts`).
    if let Some(p) = router.get_managed_digest_prices() {
        let _ = app.emit("digest_prices_update", p.micro);
    }
    if let Some(charged) = router.take_managed_digest_charged() {
        let _ = app.emit("digest_charged", charged);
    }
    if let Some(price) = router.get_managed_video_minute_price() {
        let _ = app.emit("video_price_update", price);
    }
    if let Some((tier, price_micro)) = router.take_managed_tier_auto_selected() {
        let _ = app.emit("tier_auto_selected", (tier, price_micro));
    }

    let response = match resp {
        Ok(r) => r,
        Err(e) => {
            let err_str = panel_error(&e.to_string(), &router.config.api_provider);
            if err_str == "free_trial_exhausted" {
                let _ = app.emit("trial_exhausted", ());
                // The code goes out untranslated BY DESIGN: the panel maps it to a
                // dictionary key. Rust was converting a perfectly good code INTO
                // English, which is how a Chinese user met an English sentence.
                return Err("free_trial_exhausted".to_string());
            } else if err_str == "insufficient_coins" {
                let _ = app.emit("insufficient_coins", ());
                return Err("insufficient_coins".to_string());
            }
            return Err(err_str);
        }
    };

    let mut steps = response.steps;
    // Rule-14 defense in depth — same sanitation as guide().
    ai::types::sanitize_steps(&mut steps);
    // A step the user already rejected on this screen is not offered again, whatever the
    // prompt said: the panel says there is no other suggestion and asks what they see.
    let no_new_step = steps.first().is_some_and(|s| {
        crate::ai::prompts::repeats_rejected(&s.instruction, s.target_text.as_deref().unwrap_or(""), &rejected)
    });
    if no_new_step {
        log::info!(
            "[wrong] the correction gave back a rejected step ({:?}, target {:?}); not shown -- {} rejected on this screen",
            steps[0].instruction,
            steps[0].target_text.as_deref().unwrap_or(""),
            rejected.len()
        );
        steps.clear();
    }
    let steps = steps;
    let state_summary = response.state_summary;
    let response_goal = response.goal.clone();
    let response_app_note = response.app_note.clone();
    let response_plan_outline = response.plan_outline.clone();
    let response_plan_completed_count = response.plan_completed_count;
    // No new step: the user is asked what they see, so the panel waits for words.
    let needs_input = response.needs_input || no_new_step;
    // Workstream P: same source-gating as guide().
    let suggested_tasks = if router.config.task_suggestions {
        response.suggested_tasks
    } else {
        Vec::new()
    };
    let provider = router.config.api_provider.clone();
    let bbox_distrust = router.config.bbox_distrust_models.clone();

    let remember_screens = router.config.recall;
    if let Some(session) = &mut router.session_manager.current_session {
        // The model owns the goal (stage 2). Empty means "unchanged", so a model that ignores
        // the field leaves the stored goal alone rather than wiping it — the failure mode here
        // must be inaction, never destruction.
        if !response_goal.trim().is_empty() && response_goal.trim() != session.task_description {
            log::info!(
                "[memory] goal (model): {:?} -> {:?}",
                session.task_description,
                response_goal
            );
            session.set_task_description(response_goal.trim().to_string());
        }
        // Same contract as guide() — see the comment there.
        if !response_plan_outline.is_empty() {
            session.set_plan_outline(response_plan_outline);
        }
        if let Some(count) = response_plan_completed_count {
            session.set_plan_completed_count(count);
        }
        note_tutorial_step(session, response.tutorial_step);
        session.update_state(state_summary.clone());
        // Stored as `correction`, not `user`. It maps to the same `Role::User` with the same
        // content for the model (see `get_conversation_for_api_exchanges`), so nothing about
        // the prompt changes -- but the panel can then tell a correction from something the
        // user typed. Without it, reopening rendered this turn's content, which is the
        // model's own instruction text, inside a user bubble as if they had written it.
        // `user_text_owned`, NOT `user_text`. The latter is `final_user_text`: the whole
        // composed prompt, with [Current Window Info], [App Guide], [Screen Elements] and
        // the language anchor glued on. Storing that meant every correction turn carried a
        // full element dump into the conversation window and replayed it to the model
        // verbatim on every later request -- and rendered as a wall of machine text when
        // the session was reopened, which is how it was spotted (2026-09-19, pre-release
        // live check).
        //
        // `guide()` has always stored the user's own words (`task` / "Next"); this is the
        // same rule, finally applied on this path. The context blocks describe the screen
        // at the moment of THAT correction and are stale by the next turn anyway.
        session.add_turn("correction", user_text_owned.clone(), None);
        if remember_screens {
            session.remember_screen(screenshot_b64.clone());
        }
        // No `clicked` / `advanced_by`: a correction is the user saying the last step was
        // wrong, which is neither a click in the guided app nor something that advanced the
        // step. The frame is the part worth keeping.
        session.set_last_user_turn_facts(None, None, correction_frame.clone());
        let content = if no_new_step {
            "(No new step: the answer repeated a step the user had already rejected, so the user \
was asked what they see.)"
                .to_string()
        } else {
            steps
                .iter()
                .map(|s| s.instruction.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        session.add_turn("assistant", content, Some("...".to_string()));
        router.session_manager.save_session(None);
        router.session_manager.prune(SESSION_HISTORY_KEEP);
    }

    // Release the Mutex before execute_step — same pattern as guide().
    // The locator runs blocking UIA/OCR calls that can take 1-3 s; holding the
    // Mutex during that time would deadlock any concurrent Tauri command.
    drop(router);

    {
        let mut g = state.guidance.lock();
        g.steps = steps.clone();
        g.state_summary = state_summary;
        g.needs_input = needs_input;
        g.capture_rect = new_capture_rect;
        g.target_hwnd = new_hwnd;
        // Stored even when None — a skipped enumeration must clear the previous
        // snapshot, or next_step would resolve ids against a stale list.
        g.context_elements = context_elements.clone();
        // These steps came from THIS request — see guide()'s matching line.
        g.request_id = Some(request_id.clone());
    }

    if steps.is_empty() {
        // The refused step streamed into the caption while the model wrote it; take it down.
        if no_new_step {
            if let Ok(update) = overlay::make_update(overlay::OverlayKind::None, None, None) {
                let _ = overlay::emit_update(&app, update);
            }
        }
        // Decoupled like guide()'s empty-steps branch: block-sig baseline, and a stale
        // sample taken at first token (see on_chunk) — overlay-clean like pre_hash.
        anchor_autopilot_baseline(&state).await;
        emit_stale_if_drifted(&app, pre_hash, *stale_post.lock(), ai_elapsed_ms);
        return Ok(GuideResponse {
        last_click: None,
            goal: session_goal(&state),
            plan_outline: session_plan_outline(&state),
            plan_completed_count: session_plan_completed_count(&state),
            ok: true,
            session_id,
            request_id: Some(request_id),
            steps,
            step_index: 0,
            instruction: String::new(),
            located: None,
            needs_input,
            provider,
            model: Some(used_model.clone()),
            input_tokens: Some(in_tok),
            output_tokens: Some(out_tok),
            error: None,
            debug_screenshot_path,
            chat_thumb_b64,
            locate_trace: None,
            ai_bbox: None,
            suggested_tasks,
            hint_shown: false,
            candidates: Vec::new(),
            no_target: false,
            tutorial: session_tutorial_card(&state),
            no_new_step,
        });
    }

    let (log_trace, debug_screenshot_enabled) = {
        let cfg = &state.ai_router.lock().await.config;
        (
            cfg.debug_log_files_enabled,
            cfg.debug_screenshot_enabled,
        )
    };
    let debug_ocr_path = if debug_screenshot_enabled {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
        app.path()
            .navisual_data_dir()
            .ok()
            .map(|p| p.join("debug").join(format!("ocr_{ts}.png")))
    } else {
        None
    };
    let ai_bbox = compute_ai_bbox_for_step(&steps[0], new_capture_rect, &provider);
    let bbox_decisive = ai::bbox::bbox_is_decisive(&used_model, &bbox_distrust);

    // Stale detection — see guide(). The post sample was taken at first token, before
    // this turn drew anything; the window matches the one the correction captured (C5).
    emit_stale_if_drifted(&app, pre_hash, *stale_post.lock(), ai_elapsed_ms);

    // Session export (§0.7): a correction is the highest-value turn there is. It
    // marks the place the obvious answer was wrong, which is the paragraph an
    // article most needs and the one no session of pure → Next turns can supply.
    if export_on {
        push_export_turn(
            &state,
            session_export::UserInput::correction(note.clone(), reason.clone()),
            &steps,
            needs_input,
        );
    }

    // Scope the rejections to the NEW step's target — the AI may have re-targeted,
    // and only rejections recorded against this exact target still apply.
    let scoped = locator::candidates::scoped_avoid(
        avoid_bboxes.as_deref().unwrap_or(&[]),
        steps[0].target_text.as_deref(),
    );
    let learned_target = learned_app(new_hwnd);
    if let Some(a) = &learned_target {
        state.learned.lock().attach_line(a, &response_app_note, &learned_today());
    }
    let learned_list: Option<Vec<String>> =
        context_elements.as_ref().map(|els| els.iter().map(|e| e.name.clone()).collect());
    let (located, mut locate_trace, hint_shown, shown_candidates, _drawn_rect) = execute_step(
        &app,
        &steps[0],
        new_hwnd,
        debug_ocr_path,
        &state.tracker,
        &state.last_overlay,
        ai_bbox,
        bbox_decisive,
        scoped,
        new_capture_rect,
        pre_ocr,
        &state.packs,
        context_elements,
        None,
        &[],
        // send_correction(): first step of the correction turn just pushed.
        if export_on { Some(0) } else { None },
        match export_task {
            Some(h) => h.await.ok().flatten(),
            None => None,
        },
        None, // an answer's first step
    )
    .unwrap_or((None, None, false, Vec::new(), None));
    remember_pointer(&state, 0, located.as_ref());
    learned_step_shown(&state, learned_target.as_ref(), &steps[0], located.is_some(), learned_list.as_deref());
    arm_candidates_if_shown(
        &state,
        Some(request_id.clone()),
        steps[0].target_text.as_deref(),
        &shown_candidates,
        new_hwnd,
    )
    .await;
    if let Some(ref mut t) = locate_trace {
        t.request_id = Some(request_id.clone());
        t.model = Some(used_model.clone());
        t.provider = Some(provider.clone());
        t.input_tokens = Some(in_tok);
        t.output_tokens = Some(out_tok);
        t.ai_elapsed_ms = Some(ai_elapsed_ms as u32);
        t.ai_ttft_ms = ai_ttft_ms.map(|v| v as u32);
        t.app_name = trace_app_name(new_hwnd);
        maybe_log_trace(&app, t, log_trace, training_enabled);
    }

    // Anchor the autopilot baseline AFTER the pointer is drawn (pointer-inclusive).
    let _ = anchor_autopilot_baseline(&state).await;

    Ok(GuideResponse {
        last_click: None,
        goal: session_goal(&state),
        plan_outline: session_plan_outline(&state),
        plan_completed_count: session_plan_completed_count(&state),
        ok: true,
        session_id,
        request_id: Some(request_id),
        steps: steps.clone(),
        step_index: 0,
        instruction: steps[0].instruction.clone(),
        located,
        needs_input,
        provider,
        model: Some(used_model),
        input_tokens: Some(in_tok),
        output_tokens: Some(out_tok),
        error: None,
        debug_screenshot_path,
        chat_thumb_b64,
        locate_trace,
        ai_bbox,
        suggested_tasks,
        hint_shown,
        candidates: shown_candidates,
        no_target: false,
        tutorial: session_tutorial_card(&state),
        no_new_step: false,
    })
}

#[tauri::command]
fn speak(
    text: String,
    lang: Option<String>,
    // The user's ORIGINAL request text — in "auto" mode its script outranks the OS
    // locale when the reply itself is Latin-ambiguous (the LANGUAGE rule pins the reply
    // language to the request; design suggestion #7). Reply script still wins when strong.
    request_hint: Option<String>,
    // OS UI locale (navigator.language) — the last-resort fallback when both the reply
    // and the request are Latin script (script detection can't tell en/fr/es/de apart). C7.
    fallback_locale: Option<String>,
    state: State<'_, AppState>,
) {
    state.tts.speak(
        text,
        lang.unwrap_or_default(),
        request_hint.unwrap_or_default(),
        fallback_locale.unwrap_or_default(),
    );
}

/// Focus give-back (locator-testing.md 2026-07-17): after the user interacts
/// with the PANEL by mouse (task submit, → Next click), hand OS focus straight
/// back to the target window so their next physical click on the target acts
/// immediately instead of being consumed by activation (the "click once for
/// focus, then click again" annoyance the Ctrl+~ hotkey never had). Safe to
/// call unconditionally: `focus_window_if_own_foreground` is a no-op unless a
/// window of our own process currently holds the foreground — so the hotkey
/// and autopilot paths (target already focused) are untouched by construction.
#[tauri::command]
fn focus_target_window(state: State<'_, AppState>) {
    let hwnd = {
        let g = state.guidance.lock();
        if g.full_screen_mode {
            None // no single target to hand focus to
        } else {
            g.pinned_hwnd.or(g.target_hwnd)
        }
    };
    if let Some(h) = hwnd {
        let _ = capture::focus_window_if_own_foreground(h);
    }
}

#[tauri::command]
async fn clear_overlay(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.tracker.clear();
    match overlay::make_update(overlay::OverlayKind::None, None, None) {
        Ok(update) => overlay::emit_update(&app, update).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// The panel's goldfish, in CSS px of the panel's client area, measured by the panel
/// itself whenever its layout can have moved it (mount, resize, collapse). `None`: no
/// goldfish on screen. The pointer's flight starts there (`overlay::emit_update`).
#[derive(serde::Deserialize)]
struct PanelMarkRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[tauri::command]
fn set_panel_mark(rect: Option<PanelMarkRect>) {
    overlay::set_panel_mark(rect.map(|r| (r.x, r.y, r.width, r.height)));
}

#[tauri::command]
async fn restore_overlay(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let last = match state.last_overlay.lock().clone() {
        Some(l) => l,
        None => return Ok(()),
    };
    let update =
        overlay::make_update_with_ai_bbox(last.kind, last.bbox, last.text.clone(), last.ai_bbox)
            .map_err(|e| e.to_string())?;
    overlay::emit_update(&app, update).map_err(|e| e.to_string())?;
    // Re-arm the tracker — clear_overlay stopped it, so without this the pointer would
    // no longer follow the window or auto-hide/redraw with the target's visibility.
    if let Some(b) = last.bbox {
        state.tracker.start(
            &b,
            last.kind,
            last.text,
            app.clone(),
            last.target_hwnd,
            true,
        );
    }
    Ok(())
}

/// Item 5 — enumerate installed TTS voices for the Settings voice picker.
#[tauri::command]
fn list_tts_voices(state: State<'_, AppState>) -> Vec<tts::VoiceInfo> {
    state.tts.list_voices()
}

/// Item 1 — enumerate candidate windows for the target-picker dropdown.
#[tauri::command]
fn list_target_windows() -> Vec<capture::TargetWindowInfo> {
    #[cfg(windows)]
    {
        capture::list_target_windows()
    }
    #[cfg(not(windows))]
    {
        vec![]
    }
}

/// Item 1 — pin a specific window as the guidance target. Survives new tasks;
/// only cleared by `unpin_target_window` or when the window is no longer valid.
///
/// Returns whether the window is usable. The picker can offer a MINIMIZED window
/// (see `is_listable_window`) and picking one restores it — the user just said
/// this is the app they want help with, and an app they cannot find in the list
/// is a worse answer than one that comes back when chosen. False means the
/// restore did not take, and the caller should say so rather than let the next
/// capture come back blank.
#[tauri::command]
fn pin_target_window(app: AppHandle, state: State<'_, AppState>, hwnd: usize) -> bool {
    // Before anything reads pixels from it.
    #[cfg(windows)]
    let usable = capture::restore_window(hwnd);
    #[cfg(not(windows))]
    let usable = true;
    log::info!(
        "[target] pinned {hwnd:#x} ({}), usable={usable}",
        capture::get_window_info_for_hwnd(hwnd).map(|i| i.exe_name).unwrap_or_default()
    );
    {
        let mut g = state.guidance.lock();
        g.pinned_hwnd = Some(hwnd);
        g.target_hwnd = Some(hwnd);
        g.full_screen_mode = false; // a specific window and full-screen are mutually exclusive
        g.full_screen_monitor = None;
        g.last_announced_hwnd = Some(hwnd);
    }
    // Deliberately pinning a target is the user telling us the world changed. Warm the new
    // one and drop every other entry rather than let a snapshot for an app they just left
    // survive its TTL (item 0c).
    #[cfg(windows)]
    {
        context_cache::invalidate_all();
        context_cache_refresh_in_background(hwnd);
    }
    #[cfg(windows)]
    announce_shared_app(&app, Some(hwnd), true);
    #[cfg(not(windows))]
    let _ = app;
    usable
}

/// Select a full-screen capture target — the user-initiated replacement for the old
/// AI-requested full-screen consent flow. `monitor_index` (from `list_monitors`) pins a
/// single screen; `None` shares the whole virtual desktop (single-monitor systems). On a
/// multi-monitor setup the picker only offers individual screens — a stitched all-screens
/// capture is downscaled past the point of usefulness. Sticky like a pin: every
/// subsequent capture grabs this scope until the user picks a window or Auto-detect.
#[tauri::command]
fn pin_full_screen_target(
    app: AppHandle,
    state: State<'_, AppState>,
    monitor_index: Option<usize>,
) {
    #[cfg(windows)]
    let monitor: Option<capture::Rect> = monitor_index.and_then(capture::monitor_rect);
    #[cfg(not(windows))]
    let monitor: Option<capture::Rect> = {
        let _ = monitor_index;
        None
    };
    // Rule 1. Which screen a full-screen capture actually covers was invisible from
    // outside: the chip shows it until the next render and nothing wrote it down, so
    // "which screen did it pick?" could not be answered from a log afterwards.
    match monitor {
        Some(r) => log::info!(
            "[target] full-screen scope = monitor index {:?} at {},{} {}x{}",
            monitor_index, r.x, r.y, r.width, r.height
        ),
        None => log::info!(
            "[target] full-screen scope = ENTIRE virtual desktop (index {monitor_index:?}) \
             -- expected only on a single-monitor machine"
        ),
    }
    {
        let mut g = state.guidance.lock();
        g.full_screen_mode = true;
        g.full_screen_monitor = monitor;
        g.pinned_hwnd = None;
    }
    // A pin is a discrete event, so it gets the box -- exactly as pinning a window does
    // (`pin_target_window` -> `announce_shared_app(.., true)`). This path drew nothing,
    // and the picker's hover flash hid that for the per-screen rows: the box was already
    // up when the click landed. The "Entire desktop" row has no hover flash -- it is the
    // only full-screen row a one-monitor machine is offered -- so choosing it showed
    // nothing at all (reported 2026-10-02). The whole-desktop rect also tells the truth
    // in the case the log line above warns about: if it ever spans two screens, the box
    // shows the user that it does.
    #[cfg(windows)]
    {
        let rect = monitor.unwrap_or_else(capture::virtual_desktop_rect);
        if let Ok(update) = overlay::make_update(
            overlay::OverlayKind::AppBoundary,
            Some(rect),
            Some(fs_label(monitor)),
        ) {
            let _ = overlay::emit_update(&app, update);
        }
    }
    #[cfg(not(windows))]
    let _ = app;
}

/// Light up one monitor so the picker can answer "which screen is this?" the way the
/// Identify button in Display Settings does -- by marking the actual panel, rather than
/// asking someone to trust a number. `None` clears it (pointer left the row, or the
/// picker closed).
///
/// Reuses the capture-indicator box, which already knows how to outline a screen rect.
/// It fades on its own after APP_BOUNDARY_DURATION_MS, which suits an identify flash:
/// long enough to look up, gone before it becomes clutter.
#[tauri::command]
fn flash_monitor(app: AppHandle, monitor_index: Option<usize>) {
    #[cfg(windows)]
    {
        let rect = monitor_index.and_then(capture::monitor_rect);
        let label = rect.map(|_| "Screen".to_string());
        if let Ok(update) = overlay::make_update(overlay::OverlayKind::AppBoundary, rect, label) {
            let _ = overlay::emit_update(&app, update);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (app, monitor_index);
    }
}

/// List connected monitors for the target picker's per-screen "share this screen" choices.
#[tauri::command]
fn list_monitors() -> Vec<capture::MonitorInfo> {
    #[cfg(windows)]
    {
        capture::list_monitors()
    }
    #[cfg(not(windows))]
    {
        vec![]
    }
}

// ─── Side-by-side docking ───────────────────────────────────────────────────

/// Where the panel and its docked partner sit after a dock. Both rects are
/// **visible frames** in virtual-desktop pixels, so the frontend can report the
/// real split without re-measuring.
#[derive(Debug, Clone, Copy, serde::Serialize)]
struct DockLayout {
    panel: capture::Rect,
    partner: capture::Rect,
}

/// Fraction of the work area the panel takes when docking. A quarter is wide
/// enough for the instruction panel at 100 % and leaves three quarters — the
/// useful part — to the app being guided.
const DOCK_PANEL_FRACTION: f64 = 0.25;
/// Never leave the partner a sliver. Independent of the panel's own minimum,
/// which the window manager enforces for us (see `dock_split` on why the
/// panel's *actual* rect, not the requested one, drives the split).
const DOCK_MIN_PARTNER_W: u32 = 320;

/// Split `work` at the panel's inner edge: the panel keeps `panel_w` on `side`,
/// the partner gets the remainder, both full work-area height.
fn dock_split(work: capture::Rect, side: &str, panel_w: u32) -> DockLayout {
    let panel_w = panel_w
        .max(1)
        .min(work.width.saturating_sub(DOCK_MIN_PARTNER_W).max(1));
    let partner_w = work.width.saturating_sub(panel_w);
    let dock_left = side.eq_ignore_ascii_case("left");
    DockLayout {
        panel: capture::Rect {
            x: if dock_left {
                work.x
            } else {
                work.x + partner_w as i32
            },
            y: work.y,
            width: panel_w,
            height: work.height,
        },
        partner: capture::Rect {
            x: if dock_left {
                work.x + panel_w as i32
            } else {
                work.x
            },
            y: work.y,
            width: partner_w,
            height: work.height,
        },
    }
}

/// The work area the panel currently lives on, plus the panel's live frame.
fn dock_context() -> Option<(capture::Rect, capture::Rect, usize)> {
    let panel_hwnd = capture::own_panel_hwnd()?;
    let panel = capture::window_frame(panel_hwnd)?;
    let work = capture::work_area_containing(
        panel.x + panel.width as i32 / 2,
        panel.y + panel.height as i32 / 2,
    )?;
    Some((work, panel, panel_hwnd))
}

/// Dock the panel to `side` ("left" / "right") — a quarter of the work area's
/// width by default, full height — and report the space left over for a partner
/// app. `width` (physical px) restores a split the user has since dragged to
/// their own taste, so re-docking after a collapse or a restart doesn't snap
/// back to the default quarter.
///
/// The returned `panel` rect is measured **after** the move, not predicted:
/// `tauri.conf.json`'s `minWidth` is a *logical* size, so on a scaled display
/// the window manager can hand back a window wider than a physical quarter.
/// Deriving the partner's rect from the panel's real frame keeps the two edges
/// flush at any DPI instead of silently overlapping.
#[tauri::command]
fn dock_panel(side: String, width: Option<u32>) -> Option<DockLayout> {
    let (work, _panel, panel_hwnd) = dock_context()?;
    let want_w = width
        .filter(|w| *w > 0)
        .unwrap_or((work.width as f64 * DOCK_PANEL_FRACTION) as u32);
    let want = dock_split(work, &side, want_w);
    capture::set_window_frame(panel_hwnd, want.panel);

    let actual = capture::window_frame(panel_hwnd).unwrap_or(want.panel);
    // A clamped panel would otherwise overlap the partner: re-split on the real width.
    let settled = dock_split(work, &side, actual.width);
    if settled.panel != actual {
        capture::set_window_frame(panel_hwnd, settled.panel);
    }
    Some(settled)
}

/// Show or hide Windows 11's accent border on the panel.
///
/// Called on collapse/expand rather than set once, because the right answer differs
/// by state: the border is how a Windows window looks and belongs on the expanded
/// panel, but around the 56px collapsed icon it draws a box about a floating fish.
#[tauri::command]
fn set_panel_border(enabled: bool) {
    #[cfg(windows)]
    if let Some(h) = capture::own_panel_hwnd() {
        capture::set_panel_border(h, enabled);
    }
    #[cfg(not(windows))]
    let _ = enabled;
}

/// Is the panel still actually sitting in its dock?
///
/// "Moving the panel should undock it" cannot be implemented as "any move undocks",
/// because **the divider drag is itself a move**: pulling the inner edge of a
/// right-docked panel changes both its x and its width. What separates the two is
/// what stays put — a divider drag leaves the panel flush against its screen edge
/// and spanning the full work-area height, while dragging it away by the titlebar,
/// or resizing it from the top, bottom or outer edge, breaks exactly that.
///
/// So the invariant is the test: outer edge on the work area's edge, top and height
/// spanning it. The tolerance absorbs DPI rounding, nothing more — it is far tighter
/// than any deliberate drag.
#[tauri::command]
fn dock_is_intact(side: String) -> bool {
    let Some((work, panel, _)) = dock_context() else {
        return true; // can't tell — never undock on a failed measurement
    };
    dock_invariant_holds(work, panel, &side)
}

/// The invariant itself, split out from the measurement so it can be tested: is
/// `panel` still occupying `side` of `work` as a dock, rather than merely sitting
/// somewhere on screen? Tolerance absorbs DPI rounding and nothing more.
fn dock_invariant_holds(work: capture::Rect, panel: capture::Rect, side: &str) -> bool {
    const EDGE_TOLERANCE: i32 = 4;
    let full_height = (panel.y - work.y).abs() <= EDGE_TOLERANCE
        && (panel.height as i32 - work.height as i32).abs() <= EDGE_TOLERANCE;
    let outer_edge_pinned = if side.eq_ignore_ascii_case("left") {
        (panel.x - work.x).abs() <= EDGE_TOLERANCE
    } else {
        ((panel.x + panel.width as i32) - (work.x + work.width as i32)).abs() <= EDGE_TOLERANCE
    };
    full_height && outer_edge_pinned
}

/// Put `hwnd` in the space beside the docked panel.
///
/// This is both halves of the divider: the frontend calls it once when the user
/// picks which app fills the rest, and again on every panel resize while docked,
/// so dragging the panel's inner edge drags the shared border. Windows' own
/// joint resize can't do this job — it only drives windows inside a snap group,
/// which excludes always-on-top windows and, at a quarter width, isn't a layout
/// Windows offers in the first place (see `capture::win::work_area_containing`).
#[tauri::command]
fn dock_fill(hwnd: usize, side: String) -> Option<capture::Rect> {
    let (work, panel, _) = dock_context()?;
    // Split at the panel's live inner edge, so a drag mid-flight is honoured.
    let layout = dock_split(work, &side, panel.width);
    if capture::set_window_frame(hwnd, layout.partner) {
        Some(layout.partner)
    } else {
        None
    }
}

/// Measurement only: `NAVISUAL_TUTORIAL_ASK_YES=1` in the process environment answers the
/// panel's question "read it" for every page that would be asked about, so L1 can run the
/// tutorial tasks on sites that are not on the known list without clicking the question.
fn ask_answers_yes() -> bool {
    std::env::var("NAVISUAL_TUTORIAL_ASK_YES").is_ok_and(|v| v == "1")
}

/// The end of reading a tutorial, for the panel: it stops saying "reading the tutorial" and,
/// unless the code is `tutorial_ready`, says in one line what happened (codes translated there).
fn tutorial_stage_done(app: &AppHandle, code: &str) {
    let _ = app.emit("tutorial_stage", serde_json::json!({ "stage": "done", "code": code }));
}

/// Keep the tutorial's pictures its steps show with the session, beside its frames, so the
/// card can show a step's own picture (plan 3.3) after a restart or a reopen, with no second
/// download; they go when the session is pruned. Returns the numbers kept.
fn keep_tutorial_pictures(router: &ai::router::AiRouter, page: &tutorial::ReadPage, wanted: &[u32]) -> Vec<u32> {
    let Some(id) = router.session_manager.current_session.as_ref().map(|s| s.id.to_string()) else {
        return Vec::new();
    };
    let kept: Vec<u32> = wanted
        .iter()
        .copied()
        .filter(|&n| {
            page.picture_jpeg(n).is_some_and(|jpeg| {
                let name = tutorial::route::Followed::picture_file(n);
                router.session_manager.save_frame_named(&id, &name, jpeg).is_some()
            })
        })
        .collect();
    if !wanted.is_empty() {
        log::info!("[tutorial] kept {} of the {} pictures its steps show", kept.len(), wanted.len());
    }
    kept
}

/// The tutorial's own picture `n`, kept with the current session ([`keep_tutorial_pictures`]),
/// as base64 JPEG for the panel's lightbox; None when it was not kept.
#[tauri::command]
async fn tutorial_picture(state: State<'_, AppState>, n: u32) -> Result<Option<String>, String> {
    use base64::Engine as _;
    let path = {
        let router = state.ai_router.lock().await;
        let Some(s) = router.session_manager.current_session.as_ref() else { return Ok(None) };
        if !s.tutorial.as_ref().is_some_and(|f| f.pictures.contains(&n)) {
            return Ok(None);
        }
        router.session_manager.frames_dir(&s.id.to_string()).join(tutorial::route::Followed::picture_file(n))
    };
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(base64::engine::general_purpose::STANDARD.encode(bytes))),
        Err(e) => {
            log::warn!("[tutorial] picture {n} not readable: {e}");
            Ok(None)
        }
    }
}

/// The page read alongside the capture, made into what goes in front of this request
/// (`tutorial::first_turn_block`), with the panel told how it ended. Turn 1 and a typed reply
/// mid-task (plan 3.4) both come here. A page that was read and meant to be followed -- digested,
/// or sent as text when no digest could be had -- replaces the tutorial the session followed;
/// the replaced one's block is returned, since this turn's context already carries it and must
/// lose it. A page that could not be read, or is not a tutorial, leaves the old one in place.
async fn tutorial_for_turn(
    app: &AppHandle,
    router: &mut ai::router::AiRouter,
    reading: Option<tutorial::Reading>,
    mid_task: bool,
) -> (String, Option<String>) {
    let Some(mut h) = reading else { return (String::new(), None) };
    match (&mut h.0).await {
        Ok((url, Ok(page))) => {
            log::info!(
                "[tutorial] read {} chars, {} images from {} (title {:?}){}",
                page.doc.text_len(),
                page.doc.images().count(),
                tutorial::for_log(&url),
                page.doc.source.title,
                if mid_task { ", sent mid-task" } else { "" }
            );
            // Shared: a long page is kept for reading its later parts (`MoreFrom::Text`).
            let page = std::sync::Arc::new(page);
            let (mut block, followed, outcome) = tutorial::first_turn_block(router, &page).await;
            tutorial_stage_done(app, outcome.code());
            if matches!(outcome, tutorial::Outcome::NotTutorial | tutorial::Outcome::YoutubeNeedsGemini) {
                return (block, None);
            }
            if mid_task && outcome == tutorial::Outcome::Ready {
                block.push_str(
                    "The user sent this page in the middle of the task, so some of it may already be \
done: work out from the screen and the conversation where they are.\n\n",
                );
            }
            let mut followed = followed;
            if let Some(f) = followed.as_mut() {
                f.pictures = keep_tutorial_pictures(router, &page, &f.step_pictures());
            }
            let Some(session) = router.session_manager.current_session.as_mut() else { return (block, None) };
            let old = std::mem::replace(&mut session.tutorial, followed);
            let stale = old.map(|o| {
                log::info!("[tutorial] {} replaces {}", tutorial::for_log(&url), o.url);
                o.turn_block()
            });
            (block, stale.filter(|b| !b.is_empty()))
        }
        Ok((url, Err(e))) => {
            log::warn!("[tutorial] could not read {}: {e} [{}]", tutorial::for_log(&url), e.code());
            tutorial_stage_done(app, e.code());
            (tutorial::stopgap_failure(&url, &e.to_string()), None)
        }
        Err(e) => {
            log::warn!("[tutorial] fetch task failed: {e}");
            tutorial_stage_done(app, "tutorial_unreachable");
            (String::new(), None)
        }
    }
}

#[derive(serde::Serialize)]
struct TutorialEntry {
    /// `read` (a known tutorial site), `ask` (the panel asks first) or `skip` (never read: the
    /// user's own network, a download, a document file).
    entry: &'static str,
    host: String,
    /// A YouTube video on managed: the seconds the first request watches (its length up to 15
    /// minutes; 15 when YouTube did not say), for the price the panel asks with.
    video_s: Option<u64>,
}

/// What a new task's first web address will get, so the panel can ask before anything is sent
/// (plan 3.5: asking first saves a request, and the first step never comes before the tutorial).
/// None when the task names no address.
#[tauri::command]
async fn tutorial_entry(state: State<'_, AppState>, task: String) -> Result<Option<TutorialEntry>, String> {
    let Some(url) = tutorial::entry::find_urls(&task).into_iter().next() else { return Ok(None) };
    let Some(host) = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string())) else {
        return Ok(None);
    };
    // A video site's video page is never read (`entry::video_site`): no question and no price,
    // the request goes and the panel says why (the founder's matrix review, 2026-12-11: it was
    // asked about at a part's price, then not read).
    if tutorial::entry::video_site(&url) {
        return Ok(Some(TutorialEntry { entry: "video", host, video_s: None }));
    }
    let entry = match tutorial::entry::classify(&url) {
        tutorial::entry::Entry::Read => "read",
        tutorial::entry::Entry::Ask if ask_answers_yes() => "read",
        tutorial::entry::Entry::Ask => "ask",
        tutorial::entry::Entry::Skip(_) => "skip",
    };
    let video_s = if entry == "skip" { None } else { managed_youtube_seconds(&state, &url).await };
    Ok(Some(TutorialEntry { entry, host, video_s }))
}

/// The seconds of a YouTube video at `url` that managed would watch, which is what it charges by
/// the minute (relay `video.ts`): its length from YouTube's page (no cookies), at most one
/// stretch, a whole stretch when the length is unknown. `None` off managed, on the mainland's way
/// (YouTube is not watched there; a price would ask for coins it then does not take), and for any
/// address that is not a YouTube video -- that page is priced as a part. For a typed address, a
/// pasted page and the page open in the browser alike: the founder's test of 2026-12-11 read a
/// YouTube page from Chrome, priced at a part's 24 coins and charged a minute's 6.
async fn managed_youtube_seconds(state: &State<'_, AppState>, url: &str) -> Option<u64> {
    let v = tutorial::watch::youtube_address(url)?;
    {
        let router = state.ai_router.lock().await;
        if router.config.api_provider != "managed" || router.managed_mainland {
            return None;
        }
    }
    let clips = tutorial::watch::clips(&[v]).await;
    let budget = tutorial::watch::WATCH_BUDGET_S;
    Some(clips.first().and_then(|c| c.length_s).map(|l| l.min(budget)).unwrap_or(budget))
}

#[derive(serde::Serialize)]
struct PastedPage {
    title: Option<String>,
    /// The file's name, for a file; `None` for a pasted page.
    file: Option<String>,
    /// The page's site, from the address the browser wrote with it; empty when it gave none.
    host: String,
    chars: usize,
    pictures: usize,
    /// Read from the page open in the user's browser (`read_open_page`).
    browser: bool,
    /// A video whose narration was not written down: `video_not_heard` (the model in use is
    /// not sent sound) or `video_heard_failed`. The panel says so; `None` otherwise.
    video_note: Option<&'static str>,
    /// A video longer than one stretch: the minutes taken in when the request goes, the rest on
    /// the card's "keep watching". The chip says so, since the percent shown while attaching is
    /// only the preparing (the founder read 100% as the whole video, 2026-12-09).
    video_first_min: Option<u64>,
    /// A video's stretch taken in when the request goes, in seconds: on managed the chip shows
    /// its price by the minute (relay `video.ts`).
    video_s: Option<u64>,
}

/// A copied page larger than this is not read: a page download stops at 3 MB too (plan 5).
const MAX_PASTE_BYTES: usize = 3_000_000;

/// The task box received a paste that looks like a page (plan 4.2: Ctrl+A, Ctrl+C in the user's
/// own browser). Reads the clipboard's HTML here, where its pictures' addresses and the page's
/// own address survive, converts it as a downloaded page is (with text hidden from the reader
/// dropped) and keeps it for the next request. `None` when the clipboard holds no page -- no HTML,
/// or too little text -- and the panel pastes the plain text as usual. Nothing is sent or logged
/// here; the page goes with the request, as a read address does.
#[tauri::command]
async fn paste_tutorial(state: State<'_, AppState>) -> Result<Option<PastedPage>, String> {
    #[cfg(windows)]
    {
        let (html, source) = match tutorial::paste::read_clipboard_html() {
            Ok(Some(v)) => v,
            Ok(None) => {
                log::info!("[tutorial] paste: no HTML on the clipboard");
                return Ok(None);
            }
            Err(e) => {
                log::warn!("[tutorial] paste: {e:#}");
                return Ok(None);
            }
        };
        if html.len() > MAX_PASTE_BYTES {
            log::info!("[tutorial] paste: {} bytes of HTML, over {MAX_PASTE_BYTES}; pasted as text", html.len());
            return Ok(None);
        }
        let base = source
            .as_deref()
            .and_then(|s| url::Url::parse(s).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .unwrap_or_else(|| url::Url::parse("about:blank").expect("a valid address"));
        let (parsed, dropped) = tutorial::web::parse_pasted(&html, &base);
        // Rule 1: a wrong drop would be invisible otherwise.
        for d in &dropped {
            let shown: String = d.chars().take(80).collect();
            log::info!("[tutorial] paste: hidden text dropped: {shown:?}");
        }
        let doc = match tutorial::web::checked_pasted(parsed) {
            Ok(doc) => doc,
            Err(e) => {
                log::info!("[tutorial] paste: not a page ({e}); pasted as text");
                return Ok(None);
            }
        };
        if tutorial::entry::video_site(&doc.source.url) {
            log::info!("[tutorial] paste: a video site's video page; pasted as text");
            return Ok(None);
        }
        let video_s = managed_youtube_seconds(&state, &doc.source.url).await;
        let page = PastedPage {
            title: doc.source.title.clone(),
            file: None,
            host: base.host_str().unwrap_or("").trim_start_matches("www.").to_string(),
            chars: doc.text_len(),
            pictures: doc.images().count(),
            browser: false,
            video_note: None,
            video_first_min: None,
            video_s,
        };
        log::info!(
            "[tutorial] paste: {} chars, {} pictures, {} hidden passages dropped, from {} (title {:?})",
            page.chars,
            page.pictures,
            dropped.len(),
            tutorial::for_log(base.as_str()),
            page.title
        );
        *state.pasted_page.lock() = Some(tutorial::Attached { doc, taken: Default::default(), prepared: None, more: None, inline: None, video_s: None });
        Ok(Some(page))
    }
    #[cfg(not(windows))]
    {
        let _ = state;
        Ok(None)
    }
}

/// The tutorial file dialog's own memory of the last folder (`pick_file_of`).
const TUTORIAL_PICKER: u128 = 0x6e3b1c9a_4d2f_4b7e_9a51_2c8f0d7e1a43;

/// The site of the page open in window `hwnd`, when it is a browser showing a web page: the
/// panel then offers to follow that page (plan 3.4). `None` for any other window.
#[tauri::command]
async fn browser_page_offer(hwnd: u64) -> Result<Option<serde_json::Value>, String> {
    #[cfg(windows)]
    {
        // Only a page that reads like a guide (founder, 2026-12-12: offered on every page, a web
        // app's console included, it was a nuisance). One log line when a page's verdict changes:
        // this runs after every answer.
        static LAST: parking_lot::Mutex<Option<(String, bool)>> = parking_lot::Mutex::new(None);
        let address = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let a = tutorial::open_page::address_of(hwnd as usize)?;
            let address_ms = started.elapsed().as_millis();
            let guide = tutorial::open_page::looks_like_guide(hwnd as usize, &a);
            let mut last = LAST.lock();
            if last.as_ref() != Some(&(a.clone(), guide)) {
                log::info!(
                    "[tutorial] open page {}: {} (address {} ms, page {} ms)",
                    tutorial::for_log(&a),
                    if guide { "reads like a guide, offered" } else { "not a guide, not offered" },
                    address_ms,
                    started.elapsed().as_millis() - address_ms
                );
                *last = Some((a.clone(), guide));
            }
            guide.then_some(a)
        })
        .await
        .ok()
        .flatten();
        // The address too, so the panel can leave out the page it is already following.
        Ok(address.and_then(|a| {
            let host = url::Url::parse(&a).ok()?.host_str()?.trim_start_matches("www.").to_string();
            Some(serde_json::json!({ "host": host, "address": a }))
        }))
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Ok(None)
    }
}

/// The page open in the user's browser window `hwnd`, kept like a pasted page for the next
/// request (plan 4.2 item 3). Read as the browser shows it (text, headings, picture
/// descriptions); the address is downloaded too when that is safe -- a public page, no query
/// string (a one-time or signed link would be spent or leaked, plan 3.5) -- and the download,
/// which carries the pictures, is kept unless it has under half the text the user sees (a
/// sign-in wall, a page built by its scripts). Error codes for `ERROR_CODES`.
#[tauri::command]
async fn read_open_page(state: State<'_, AppState>, hwnd: u64) -> Result<PastedPage, String> {
    #[cfg(windows)]
    {
        let hwnd = hwnd as usize;
        let started = std::time::Instant::now();
        let Some(address) = tokio::task::spawn_blocking(move || tutorial::open_page::address_of(hwnd)).await.ok().flatten()
        else {
            return Err("open_page_none".into());
        };
        if tutorial::entry::video_site(&address) {
            log::info!("[tutorial] open page {}: a video site's video page; not read", tutorial::for_log(&address));
            return Err("open_page_video_site".into());
        }
        let a = address.clone();
        let shown = match tokio::task::spawn_blocking(move || tutorial::open_page::read(hwnd, &a)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                log::info!("[tutorial] open page: {e}");
                return Err("open_page_unreadable".into());
            }
            Err(_) => return Err("open_page_unreadable".into()),
        };
        let shown_chars = shown.doc.text_len();
        let safe = url::Url::parse(&address).is_ok_and(|u| u.query().is_none())
            && !matches!(tutorial::entry::classify(&address), tutorial::entry::Entry::Skip(_));
        let (doc, how) = if !safe {
            (shown.doc, "as shown (not downloaded: a local, file or query address)".to_string())
        } else {
            match tutorial::web::read(&address).await {
                Ok(d) if d.text_len() * 2 >= shown_chars => {
                    let how = format!("downloaded ({} chars; the browser shows {shown_chars})", d.text_len());
                    (d, how)
                }
                Ok(d) => {
                    let how = format!("as shown (the download had {} chars of {shown_chars})", d.text_len());
                    (shown.doc, how)
                }
                Err(e) => (shown.doc, format!("as shown (the download met {e})")),
            }
        };
        let host = url::Url::parse(&address)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
            .unwrap_or_default();
        let video_s = managed_youtube_seconds(&state, &doc.source.url).await;
        let page = PastedPage {
            title: doc.source.title.clone().or(Some(shown.title.clone())).filter(|t| !t.is_empty()),
            file: None,
            host,
            chars: doc.text_len(),
            pictures: doc.images().count(),
            browser: true,
            video_note: None,
            video_first_min: None,
            video_s,
        };
        log::info!(
            "[tutorial] open page {}: {how}; {} chars, {} pictures, {} elements read in {} ms, {} ms in all",
            tutorial::for_log(&address),
            page.chars,
            page.pictures,
            shown.elements,
            shown.millis,
            started.elapsed().as_millis()
        );
        *state.pasted_page.lock() = Some(tutorial::Attached { doc, taken: Default::default(), prepared: None, more: None, inline: None, video_s: None });
        Ok(page)
    }
    #[cfg(not(windows))]
    {
        let _ = (state, hwnd);
        Err("open_page_none".into())
    }
}

/// The panel's 📎: the file dialog, its filter named in the panel's language by `label`. `None`
/// when it was cancelled. Apart from reading, so the panel can say it is reading while a PDF's
/// pages are read (about half a second a page).
#[tauri::command]
async fn pick_tutorial_file(label: String) -> Result<Option<String>, String> {
    let picked = tokio::task::spawn_blocking(move || {
        session_export::pick_file_of(None, &label, &tutorial::picker_extensions(), Some(TUTORIAL_PICKER))
    })
    .await
    .ok()
    .flatten();
    Ok(picked.map(|p| p.to_string_lossy().into_owned()))
}

/// A file as a tutorial (plan 4.3), from the 📎 (`pick_tutorial_file`) or dropped on the panel.
/// Read and converted here, kept like a pasted page for the next request. An unreadable file is
/// an error code the panel translates (`ERROR_CODES`). Nothing is sent or logged anywhere but
/// the local log, which names the file and never its folder.
#[tauri::command]
async fn attach_tutorial_file(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<Option<PastedPage>, String> {
    let path = std::path::PathBuf::from(path);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let started = std::time::Instant::now();
    #[cfg(windows)]
    if tutorial::is_video(&path) {
        return attach_tutorial_video(&app, &state, path, name).await;
    }
    let read = tokio::task::spawn_blocking(move || tutorial::file::read_file(&path))
        .await
        .map_err(|_| "file_unreadable".to_string())?;
    let f = match read {
        Ok(f) => f,
        Err(e) => {
            log::info!("[tutorial] file {name:?}: {e}");
            return Err(e.code().to_string());
        }
    };
    for d in &f.dropped {
        let shown: String = d.chars().take(80).collect();
        log::info!("[tutorial] file: hidden text dropped: {shown:?}");
    }
    let page = PastedPage {
        title: f.doc.source.title.clone(),
        file: Some(name.clone()),
        host: String::new(),
        chars: f.doc.text_len(),
        pictures: f.doc.images().count(),
        browser: false,
        video_note: None,
        video_first_min: None,
        video_s: None,
    };
    log::info!(
        "[tutorial] file {name:?}: {} chars, {} blocks, {} pictures ({} unpacked), {} hidden passages dropped, {} ms (title {:?})",
        page.chars,
        f.doc.blocks.len(),
        page.pictures,
        f.taken.len(),
        f.dropped.len(),
        started.elapsed().as_millis(),
        page.title
    );
    *state.pasted_page.lock() = Some(tutorial::Attached { doc: f.doc, taken: f.taken, prepared: None, more: None, inline: None, video_s: None });
    Ok(Some(page))
}

/// A video as a tutorial (plan 4.4): sent whole when the model in use watches video (BYOK
/// Qwen-omni), else its frames read here and its narration written down by the model in use when
/// that model hears (`tutorial::read_video_file`); then kept like a file. The panel is told how
/// far it has got and can stop it (`cancel_video_read`). Logged locally: the name, never the
/// folder.
#[cfg(windows)]
async fn attach_tutorial_video(
    app: &AppHandle,
    state: &State<'_, AppState>,
    path: std::path::PathBuf,
    name: String,
) -> Result<Option<PastedPage>, String> {
    let started = std::time::Instant::now();
    // On managed a video is read with coins only, by the minute (the founder, 2026-12-08): a
    // signed-out or free account is told before anything is read or sent.
    {
        let r = state.ai_router.lock().await;
        if r.config.api_provider == "managed" && r.managed_billing_paid() == Some(false) {
            log::info!("[tutorial] video {name:?} not read: managed without coins");
            return Err("video_needs_coins".into());
        }
    }
    let progress = video_progress(app, &state.video_cancel);
    let (attached, video_note) = match tutorial::read_video_file(&state.ai_router, path, progress).await {
        Ok(r) => r,
        Err(code) => {
            if code == "video_cancelled" {
                log::info!("[tutorial] video {name:?}: the user stopped reading it");
            }
            return Err(code.into());
        }
    };
    let page = PastedPage {
        title: attached.doc.source.title.clone(),
        file: Some(name.clone()),
        host: String::new(),
        chars: attached.doc.text_len(),
        pictures: attached.doc.images().count(),
        browser: false,
        video_note,
        video_first_min: attached.more.as_ref().map(|m| m.watched_s.div_ceil(60)),
        video_s: attached.video_s,
    };
    log::info!(
        "[tutorial] video {name:?}: attached, {} chars, {} screens, {} ms in all",
        page.chars,
        page.pictures,
        started.elapsed().as_millis()
    );
    *state.pasted_page.lock() = Some(attached);
    Ok(Some(page))
}

/// How far reading a video has got, for the panel (`tutorial-video-progress`, a percent, sent
/// when it changes), and whether to go on: false once the panel's ✕ is pressed. Clears the ✕.
fn video_progress(app: &AppHandle, cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> tutorial::Progress {
    use std::sync::atomic::{AtomicU32, Ordering};
    cancel.store(false, Ordering::Relaxed);
    let (app, cancel) = (app.clone(), cancel.clone());
    let last = AtomicU32::new(u32::MAX);
    std::sync::Arc::new(move |p| {
        if last.swap(p, Ordering::Relaxed) != p {
            let _ = app.emit("tutorial-video-progress", p);
        }
        !cancel.load(Ordering::Relaxed)
    })
}

/// The panel's ✕ while a video is read: the reading stops at its next frame.
#[tauri::command]
fn cancel_video_read(state: State<'_, AppState>) {
    state.video_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    log::info!("[tutorial] the user asked to stop reading the video");
}

/// The attached tutorial's ✕: it goes with nothing.
#[tauri::command]
fn drop_pasted_tutorial(state: State<'_, AppState>) {
    if state.pasted_page.lock().take().is_some() {
        log::info!("[tutorial] the user removed the attached tutorial");
    }
}

/// The card's "Not a tutorial": the session stops carrying the list and is guided as an
/// ordinary task from the next turn (plan 3.5, the user's correction).
#[tauri::command]
async fn drop_tutorial(state: State<'_, AppState>) -> Result<(), String> {
    let mut router = state.ai_router.lock().await;
    if let Some(session) = router.session_manager.current_session.as_mut() {
        if let Some(f) = session.tutorial.take() {
            log::info!("[tutorial] the user said {} is not a tutorial to follow; dropped", f.url);
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct WatchedOnReply {
    card: tutorial::route::Card,
    added: usize,
    /// The stretch taken in, in seconds of video counted together.
    from_s: u64,
    to_s: u64,
    /// A long page's part just read and its parts in all; None for a video.
    part: Option<[usize; 2]>,
}

/// The card's "watch on" (`tutorial::watch_on`; the founder, 2026-12-08): the next stretch of the
/// tutorial's videos taken in and its steps added to the list later turns carry. Returns the card
/// as it now stands; an error is a code the panel translates. The router is not held while a
/// video file is read, so a turn can run meanwhile; the result is dropped when the task or its
/// tutorial changed in the meantime.
#[tauri::command]
async fn watch_on_tutorial(app: AppHandle, state: State<'_, AppState>) -> Result<WatchedOnReply, String> {
    let (id, mut followed) = {
        let router = state.ai_router.lock().await;
        let Some(s) = router.session_manager.current_session.as_ref() else { return Err("tutorial_more_none".into()) };
        let Some(f) = s.tutorial.clone() else { return Err("tutorial_more_none".into()) };
        (s.id, f)
    };
    let progress = video_progress(&app, &state.video_cancel);
    let done = tutorial::watch_on(&state.ai_router, &mut followed, progress).await.map_err(str::to_string)?;
    let mut router = state.ai_router.lock().await;
    let same = router
        .session_manager
        .current_session
        .as_ref()
        .is_some_and(|s| s.id == id && s.tutorial.as_ref().is_some_and(|t| t.url == followed.url));
    if !same {
        log::info!("[tutorial] the task or its tutorial changed while watching on; the new steps are dropped");
        return Err("tutorial_more_stale".into());
    }
    if let Some(page) = &done.page {
        let wanted: Vec<u32> = followed.step_pictures().into_iter().filter(|n| !followed.pictures.contains(n)).collect();
        let kept = keep_tutorial_pictures(&router, page, &wanted);
        followed.pictures.extend(kept);
    }
    let session = router.session_manager.current_session.as_mut().expect("checked");
    // A part chosen on the card meanwhile stays chosen, and the step a turn reported meanwhile
    // stays the user's.
    if let Some(now) = session.tutorial.as_ref() {
        followed.chosen = now.chosen;
        followed.at_step = now.at_step;
    }
    let card = followed.card();
    session.tutorial = Some(followed);
    router.session_manager.save_session(None);
    // Keep reading spent coins outside a guided turn, whose emits would otherwise carry them.
    if let Some(coins) = router.get_managed_coin_balance() {
        let _ = app.emit("coin_balance_update", coins);
    }
    if let Some(price) = router.get_managed_digest_part_price() {
        let _ = app.emit("digest_price_update", price);
    }
    // A digest's prices by size, and what the one just read was charged (relay `digest.ts`).
    if let Some(p) = router.get_managed_digest_prices() {
        let _ = app.emit("digest_prices_update", p.micro);
    }
    if let Some(charged) = router.take_managed_digest_charged() {
        let _ = app.emit("digest_charged", charged);
    }
    if let Some(price) = router.get_managed_video_minute_price() {
        let _ = app.emit("video_price_update", price);
    }
    Ok(WatchedOnReply { card, added: done.added, from_s: done.from_s, to_s: done.to_s, part: done.part })
}

/// The part of a tutorial with alternative parts the user chose on the card (plan 3.6), or
/// `None` to let the model pick from the screen again. Later turns carry only that part. Returns
/// the card as it now stands, or None when nothing changed.
#[tauri::command]
async fn choose_tutorial_part(state: State<'_, AppState>, part: Option<u32>) -> Result<Option<tutorial::route::Card>, String> {
    let mut router = state.ai_router.lock().await;
    let Some(f) = router.session_manager.current_session.as_mut().and_then(|s| s.tutorial.as_mut()) else {
        return Ok(None);
    };
    if !f.choose(part) {
        log::warn!("[tutorial] no part {part:?} in {}", f.url);
        return Ok(None);
    }
    log::info!("[tutorial] the user chose part {part:?} of {}", f.url);
    Ok(Some(f.card()))
}

/// Reset target_hwnd (and session state) when the user explicitly starts a new task.
/// Called by the "＋ New task" button in the panel. Preserves pinned_hwnd — the user
/// explicitly chose that window and it should survive a session reset.
#[tauri::command]
fn new_session(state: State<'_, AppState>) {
    state.pasted_page.lock().take();
    // §3.1: the ring buffer's lifetime is a stated rule, not an accident. A new
    // task is a new subject, and the previous session's screenshots have no
    // business outliving it in memory.
    state.export.lock().clear();
    let mut g = state.guidance.lock();
    g.session_id = None;
    g.steps = vec![];
    g.state_summary = String::new();
    g.target_hwnd = None;
    g.rejected_steps.clear();
    // A click from the abandoned task is not "what the user just did" for the new one —
    // it would be reported as fresh context on the first turn and steer the opening answer.
    last_click::clear();
    drop(g);
    // H7b: a path of guided clicks does not run on into the next task.
    state.learned.lock().end();

    // Drop the abandoned session itself, not just the id. `session_goal` /
    // `session_plan_outline` read straight off `current_session`, and every
    // GuideResponse carries them — so until the new task's first answer replaces
    // the session, any response built in between (a locate, a restore, a cheap
    // local advance) would hand the frontend the FINISHED task's goal back and
    // re-populate the card the frontend just cleared. `create_session` on the
    // next `guide` repopulates this, and both readers already treat None as "".
    if let Ok(mut router) = state.ai_router.try_lock() {
        router.session_manager.current_session = None;
    }
}

/// H7b in Settings: the learned guides, one row per app.
#[tauri::command]
fn list_learned_guides(state: State<'_, AppState>) -> Vec<packs::learn::GuideInfo> {
    state.learned.lock().list()
}

/// Open an app's learned guide in Notepad, to read or edit it. Notepad rather than the `.md`
/// association: on most machines `.md` opens nothing, or asks. Edits are picked up while the
/// app runs (`packs::learn`).
#[tauri::command]
fn open_learned_guide(state: State<'_, AppState>, exe: String) -> Result<(), String> {
    let path = state.learned.lock().path_of(&exe).ok_or("learned_guide_missing")?;
    std::process::Command::new("notepad.exe")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| {
            log::warn!("[guide] could not open {} in Notepad: {e}", path.display());
            "learned_guide_open_failed".to_string()
        })
}

/// Delete an app's learned guide; the file goes to the Recycle Bin.
#[tauri::command]
fn delete_learned_guide(state: State<'_, AppState>, exe: String) -> Result<(), String> {
    state.learned.lock().delete(&exe).map_err(|e| {
        log::warn!("[guide] could not delete the guide for {exe}: {e}");
        "learned_guide_delete_failed".to_string()
    })
}

/// How many sessions the store keeps.
///
/// Exists so the panel can SAY the number rather than repeat it. The list tells the user the
/// store is bounded, and a sentence naming a number owned by other code is the drift this
/// project keeps paying for -- the constant is the one place it lives.
#[tauri::command]
fn session_keep_count() -> usize {
    SESSION_HISTORY_KEEP
}

/// The stored sessions, newest first, for the history overlay. Read-only: the
/// manager orders them, the UI renders them.
#[tauri::command]
async fn list_sessions(state: State<'_, AppState>) -> Result<Vec<SessionSummary>, String> {
    Ok(state
        .ai_router
        .lock()
        .await
        .session_manager
        .list_sessions())
}

/// Load a stored session back as the current one.
///
/// A session is not a document — it is a position in a task on a machine whose
/// screen has since changed (plan §3.3). What is restored: the conversation,
/// task description, plan outline and state summary, via `SessionManager`. What is
/// deliberately NOT restored: the auto-detected target HWND (a stored handle outlives
/// its window — the exact failure v0.7.25 spent a release on), and the step
/// sequence/index (they describe a screen that no longer exists; the next request
/// re-captures and re-plans). The export ring is cleared like `new_session` clears it:
/// it holds the PREVIOUS session's frames, and exporting after a load must not write
/// them under the loaded conversation.
///
/// A target the user PINNED survives, exactly as it survives `new_session`: they chose
/// that window, and reopening a task is not them un-choosing it. Only `target_hwnd`, the
/// handle auto-detect happened to be holding, is dropped.
#[tauri::command]
async fn load_session(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<Option<Session>, String> {
    let session = {
        let mut router = state.ai_router.lock().await;
        match router.session_manager.load_session(&session_id) {
            Some(s) => s,
            // Not an error: the file may have been pruned or archived since the
            // list was drawn, and the UI's answer to either is the same message.
            None => {
                log::warn!("[sessions] load {session_id}: no longer on disk");
                return Ok(None);
            }
        }
    };

    adopt_session_state(&state, &session);
    log::info!(
        "[sessions] loaded {} ({} turns, {} plan steps)",
        session.id,
        session.conversation.len(),
        session.plan_outline.len()
    );
    Ok(Some(session))
}

/// One row in the export preview.
#[derive(serde::Serialize)]
struct ExportStepInfo {
    /// Flattened index across all turns — what `export_session` expects back in
    /// `redacted_steps`, so the preview and the writer cannot disagree about
    /// which step is which.
    index: usize,
    turn: usize,
    instruction: String,
    has_frame: bool,
    /// `hit` / `hint` / `miss` / `corrected`. Surfaced because a `miss` is the row
    /// the user may want to place a pointer on, and a `corrected` row carries a
    /// rejected rect worth knowing about (§0.4).
    pointer: String,
    /// What kind of user input produced the turn this step belongs to, and whether
    /// a person actually typed anything for it (§0.7).
    user_kind: String,
    user_typed: bool,
}

/// What the export UI needs to decide whether, and what, to export.
#[derive(serde::Serialize)]
struct ExportStatus {
    turns: usize,
    steps: usize,
    /// Steps that actually hold a frame — the ones that can become figures.
    frames: usize,
    /// Empty when nothing has been recorded yet, which is the one state where the
    /// export UI should offer nothing at all rather than an empty folder.
    empty: bool,
    detail: Vec<ExportStepInfo>,
    app: Option<String>,
    /// A derived title the user is expected to edit. Derived from the first real
    /// task, because that is the question in the words someone actually used.
    suggested_title: String,
    suggested_slug: String,
    /// §0.7's publishability signal. Present when the session ran straight through
    /// with no corrections, questions or follow-ups. Advisory only — §10 settled
    /// that a thin session still exports, because replay and personal records have
    /// no publishing quality bar.
    thin_warning: Option<String>,
    /// Where an export would land by default (§9.0: default first, then remembered).
    destination: String,
}

#[tauri::command]
fn export_status(state: State<'_, AppState>) -> ExportStatus {
    let buf = state.export.lock();
    let title = buf
        .turns()
        .iter()
        .find(|t| t.user.kind == session_export::UserInputKind::Task)
        .and_then(|t| t.user.text.clone())
        .or_else(|| buf.turns().front().map(|t| t.assistant.instruction.clone()))
        .unwrap_or_default();
    let dest = state
        .export_dest
        .lock()
        .clone()
        .unwrap_or_else(session_export::default_destination);
    let mut detail = Vec::new();
    let mut flat = 0usize;
    for turn in buf.turns() {
        for step in &turn.assistant.steps {
            detail.push(ExportStepInfo {
                index: flat,
                turn: turn.n,
                instruction: step.instruction.clone(),
                has_frame: step.frame.is_some(),
                pointer: step.pointer.label().to_string(),
                user_kind: format!("{:?}", turn.user.kind).to_lowercase(),
                user_typed: turn.user.typed,
            });
            flat += 1;
        }
    }

    ExportStatus {
        turns: buf.turn_count(),
        steps: buf.step_count(),
        frames: detail.iter().filter(|d| d.has_frame).count(),
        empty: buf.is_empty(),
        detail,
        app: buf.app_name.clone(),
        suggested_slug: session_export::slugify(&title),
        suggested_title: title,
        thin_warning: buf.thinness_warning(),
        destination: dest.display().to_string(),
    }
}

/// Open the native folder picker, starting where the last export went.
/// Returns `None` when the user cancels, which is the normal path.
/// Whether the export UI is available. Developer-gated (`SESSION_EXPORT_ENABLED`).
///
/// The GATE IS ON THE UI, NOT THE RING BUFFER. The buffer keeps recording for
/// everyone, because §3.1's whole premise is that "that one was worth keeping" is
/// a decision made after the fact — a gate on capture would mean switching the
/// toggle on gives you an empty session, which is the opposite of the point. The
/// buffer is memory-only, so nothing reaches disk for a user who never enables
/// this.
fn export_enabled(state: &State<'_, AppState>) -> bool {
    state
        .ai_router
        .try_lock()
        .map(|r| r.config.session_export_enabled)
        .unwrap_or(false)
}

#[tauri::command]
async fn pick_export_folder(state: State<'_, AppState>) -> Result<Option<String>, String> {
    if !export_enabled(&state) {
        return Err("export_disabled".into());
    }
    let start = state
        .export_dest
        .lock()
        .clone()
        .or_else(|| Some(session_export::default_destination()));
    let picked = session_export::pick_folder(start);
    if let Some(p) = &picked {
        *state.export_dest.lock() = Some(p.clone());
    }
    Ok(picked.map(|p| p.display().to_string()))
}

/// Write the export folder and return its path.
///
/// This is the ONLY function in the app that puts session screenshots on disk.
/// Everything before it is memory-only, which is what makes the shipped privacy
/// promise ("nothing is written unless you choose to save it") true rather than
/// aspirational.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn export_session(
    state: State<'_, AppState>,
    destination: Option<String>,
    title: String,
    slug: Option<String>,
    crop_to_app: bool,
    save_clean: bool,
    draw_pointer: bool,
    draw_caption: bool,
    redacted_steps: Vec<usize>,
) -> Result<String, String> {
    // Checked here too, not only in the UI: this is the one command in the app
    // that writes screenshots of a real screen to disk, so the guard belongs
    // beside the write rather than only in front of the button.
    if !export_enabled(&state) {
        return Err("export_disabled".into());
    }
    let dest = destination
        .map(std::path::PathBuf::from)
        .or_else(|| state.export_dest.lock().clone())
        .unwrap_or_else(session_export::default_destination);
    std::fs::create_dir_all(&dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;

    let opts = session_export::ExportOptions {
        crop_to_app,
        crop_steps: Vec::new(),
        save_clean,
        draw_pointer,
        draw_caption,
        title: title.clone(),
        slug: slug.unwrap_or_default(),
        // The exported pointer is meant to be the same picture as the on-screen one,
        // so it honours the user's Pointer thickness instead of assuming the default.
        stroke_scale: session_export::stroke_scale(
            state
                .ai_router
                .try_lock()
                .map(|r| r.config.overlay_thickness)
                .unwrap_or(4),
        ),
    };

    let mut buf = state.export.lock();
    // Redaction is applied to the buffer so the preview and the written folder
    // cannot disagree about what was dropped (§4.4).
    let mut flat = 0usize;
    for turn in buf.turns_mut() {
        for step in turn.assistant.steps.iter_mut() {
            step.redacted = redacted_steps.contains(&flat);
            flat += 1;
        }
    }
    let out = buf.write_folder(&dest, &opts).map_err(|e| e.to_string())?;
    drop(buf);

    // Remember where it went — §9.0's "start from the default, then remember".
    *state.export_dest.lock() = Some(dest);
    log::info!("[export] wrote {}", out.display());
    Ok(out.display().to_string())
}

/// Item 1 — clear the pinned window and return to auto-detection.
#[tauri::command]
fn unpin_target_window(app: AppHandle, state: State<'_, AppState>) {
    log::info!("[target] unpinned: back to auto-detect");
    {
        let mut g = state.guidance.lock();
        g.pinned_hwnd = None;
        g.full_screen_mode = false; // back to the active-window default
        g.full_screen_monitor = None;
        // target_hwnd retains the last auto-discovered window for the current session.
    }
    #[cfg(windows)]
    refresh_active_window(&app);
}

/// Phase 0.2: structured info about the window being shared with the AI.
/// Used by the panel to show the "Shared: <App>" header chip.
#[tauri::command]
fn get_shared_app_info(state: State<'_, AppState>) -> Option<SharedAppInfoPayload> {
    #[cfg(windows)]
    {
        let (stored, pinned) = {
            let g = state.guidance.lock();
            (g.pinned_hwnd.or(g.target_hwnd), g.pinned_hwnd.is_some())
        };
        let info = match stored {
            // A pin's chip names the pinned window or nothing, never the app in front.
            Some(hwnd) if pinned => {
                if pinned_window_gone(hwnd) {
                    None
                } else {
                    capture::get_window_info_for_hwnd(hwnd)
                }
            }
            Some(hwnd) => {
                capture::get_window_info_for_hwnd(hwnd).or_else(capture::get_active_window_info)
            }
            None => capture::get_active_window_info(),
        };
        info.map(|i| SharedAppInfoPayload {
            hwnd: i.hwnd as u64,
            rect: i.rect,
            app_name: i.app_name,
            exe_name: i.exe_name,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = state;
        None
    }
}

#[tauri::command]
async fn ping_sidecar(_state: State<'_, AppState>) -> Result<String, String> {
    Ok("pong".to_string())
}

#[tauri::command]
async fn sidecar_echo(text: String, _state: State<'_, AppState>) -> Result<String, String> {
    Ok(text)
}

#[tauri::command]
async fn capture_screen(quality: Option<u8>) -> Result<CaptureResult, String> {
    let q = quality.unwrap_or(80);
    let start = std::time::Instant::now();
    let bytes = tokio::task::spawn_blocking(move || capture::capture_primary_monitor_jpeg(q))
        .await
        .map_err(|e| format!("task join: {e}"))?
        .map_err(|e| e.to_string())?;
    let (w, h) = image::load_from_memory(&bytes)
        .map(|img| (img.width(), img.height()))
        .unwrap_or((0, 0));
    Ok(CaptureResult {
        jpeg_base64: capture::to_base64(&bytes),
        width: w,
        height: h,
        crop_rect: None,
        bytes: bytes.len(),
        elapsed_ms: start.elapsed().as_millis(),
    })
}

fn emit_box_overlay(app: &AppHandle, result: &locator::LocateResult) {
    match overlay::make_update(overlay::OverlayKind::Box, Some(result.bbox), None) {
        Ok(update) => {
            if let Err(e) = overlay::emit_update(app, update) {
                log::warn!("overlay emit failed: {e}");
            }
        }
        Err(e) => log::warn!("overlay make_update failed: {e}"),
    }
}

#[tauri::command]
async fn locate_a11y(
    app: AppHandle,
    text: String,
    role: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<Option<locator::LocateResult>, String> {
    #[cfg(windows)]
    {
        let opts = locator::orchestrator::LocateOptions {
            role,
            nearby_text: None,
            ai_bbox: None,
            bbox_decisive: false,
            avoid_bboxes: Vec::new(),
            a11y_timeout_ms: timeout_ms.unwrap_or(1500),
            min_confidence: 0.5,
            target_hwnd: None,
            debug_ocr_image_path: None,
            icon_templates: Vec::new(),
            icon_region: None,
            icon_target: false,
            icon_authoring_scale: 1.0,
            context_elements: None,
            selected_element_id: None,
            screen_scope: None,
            app_windows: None,
            prev_pointer: None,
        };
        let (result, _trace) =
            tokio::task::spawn_blocking(move || locator::a11y::find_element(&text, &opts))
                .await
                .map_err(|e| format!("task join: {e}"))?
                .map_err(|e| e.to_string())?;
        if let Some(ref r) = result {
            emit_box_overlay(&app, r);
        }
        Ok(result)
    }
    #[cfg(not(windows))]
    {
        let _ = (app, text, role, timeout_ms);
        Err("A11y only implemented for Windows".to_string())
    }
}

#[tauri::command]
async fn locate_element(
    app: AppHandle,
    text: String,
    role: Option<String>,
    nearby_text: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<Option<locator::LocateResult>, String> {
    #[cfg(windows)]
    {
        let opts = locator::orchestrator::LocateOptions {
            role,
            nearby_text,
            ai_bbox: None,
            bbox_decisive: false,
            avoid_bboxes: Vec::new(),
            a11y_timeout_ms: timeout_ms.unwrap_or(500),
            min_confidence: 0.5,
            target_hwnd: None,
            debug_ocr_image_path: None,
            icon_templates: Vec::new(),
            icon_region: None,
            icon_target: false,
            icon_authoring_scale: 1.0,
            context_elements: None,
            selected_element_id: None,
            screen_scope: None,
            app_windows: None,
            prev_pointer: None,
        };
        let (result, _trace) =
            tokio::task::spawn_blocking(move || locator::orchestrator::locate(&text, &opts, None))
                .await
                .map_err(|e| format!("task join: {e}"))?
                .map_err(|e| e.to_string())?;
        if let Some(ref r) = result {
            emit_box_overlay(&app, r);
        }
        Ok(result)
    }
    #[cfg(not(windows))]
    {
        let _ = (app, text, role, nearby_text, timeout_ms);
        Err("locate_element only implemented for Windows".to_string())
    }
}

#[tauri::command]
async fn capture_active_window(quality: Option<u8>) -> Result<CaptureResult, String> {
    let q = quality.unwrap_or(80);
    let start = std::time::Instant::now();
    let (bytes, rect, _hwnd) = tokio::task::spawn_blocking(move || {
        let exclude = capture::get_panel_rects();
        capture::capture_active_window_jpeg(q, &exclude)
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
    .map_err(|e| e.to_string())?;
    let (w, h) = image::load_from_memory(&bytes)
        .map(|img| (img.width(), img.height()))
        .unwrap_or((0, 0));
    Ok(CaptureResult {
        jpeg_base64: capture::to_base64(&bytes),
        width: w,
        height: h,
        crop_rect: Some(rect),
        bytes: bytes.len(),
        elapsed_ms: start.elapsed().as_millis(),
    })
}

/// Open the debug screenshot folder in Windows Explorer (creates it if missing).
/// Gated behind NAVISUAL_DEV — public installs reject the call.
#[tauri::command]
async fn open_debug_folder(app: AppHandle) -> Result<(), String> {
    if !developer_mode_enabled() {
        return Err("Developer mode not enabled".into());
    }
    let dir = app
        .path()
        .navisual_data_dir()
        .map_err(|e| format!("app_local_data_dir: {e}"))?
        .join("debug");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create_dir: {e}"))?;
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("explorer: {e}"))?;
    }
    Ok(())
}

/// List the models installed on an Ollama server (`GET /api/tags`) so the
/// Settings → Ollama model dropdown can offer the user's actual pulled models
/// instead of a hardcoded guess. Returns sorted model names (e.g. "gemma4:e4b").
/// Best-effort: returns an error string the UI shows inline when the server is
/// unreachable, so the user falls back to typing the name.
#[tauri::command]
async fn list_ollama_models(base_url: String) -> Result<Vec<String>, String> {
    let url = format!("{}/api/tags", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Ollama server returned {}", resp.status()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    let mut models: Vec<String> = body
        .get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    models.sort();
    Ok(models)
}

/// One row of the Settings → Usage panel: token totals + estimated cost for a model.
#[derive(serde::Serialize)]
struct UsageRow {
    provider: String,
    model: String,
    daily_in: u64,
    daily_out: u64,
    monthly_in: u64,
    monthly_out: u64,
    /// Estimated USD: Some(0.0)=free (local), Some(n)=priced BYOK, None=managed or unknown model.
    daily_cost: Option<f64>,
    monthly_cost: Option<f64>,
    free: bool,
}

#[derive(serde::Serialize)]
struct UsagePayload {
    rows: Vec<UsageRow>,
    /// Managed free-tier requests remaining (the metric that matters there, not tokens).
    managed_free_remaining: Option<u32>,
}

/// Per-(provider, model) token usage + estimated cost for the Settings → Usage panel.
/// Costs are estimates from list pricing (see `ai/pricing.rs`); the UI discloses this.
#[tauri::command]
async fn get_usage(state: State<'_, AppState>) -> Result<UsagePayload, String> {
    let mut router = state.ai_router.lock().await;
    let breakdown = router.cost_tracker.breakdown();
    let managed_free_remaining = router.get_managed_free_remaining();
    let rows = breakdown
        .into_iter()
        .map(|(key, u)| {
            let (provider, model) = key.split_once('|').unwrap_or(("", key.as_str()));
            UsageRow {
                provider: provider.to_string(),
                model: model.to_string(),
                daily_in: u.daily_in,
                daily_out: u.daily_out,
                monthly_in: u.monthly_in,
                monthly_out: u.monthly_out,
                daily_cost: crate::ai::pricing::estimate_cost(
                    provider,
                    model,
                    u.daily_in,
                    u.daily_out,
                ),
                monthly_cost: crate::ai::pricing::estimate_cost(
                    provider,
                    model,
                    u.monthly_in,
                    u.monthly_out,
                ),
                free: provider == "ollama",
            }
        })
        .collect();
    Ok(UsagePayload {
        rows,
        managed_free_remaining,
    })
}

/// Clear all recorded token usage (Settings → Usage → Reset).
#[tauri::command]
async fn reset_usage(state: State<'_, AppState>) -> Result<(), String> {
    state.ai_router.lock().await.cost_tracker.reset();
    Ok(())
}

/// Build the settings payload the UI edits from a Config.
///
/// Shared by `get_settings` (the live config) and `get_default_settings`
/// (`Config::default()`), so the values Reset writes cannot drift from the
/// values the app ships with. They HAD drifted: the frontend kept its own
/// hand-copied SETTINGS_DEFAULTS, and Reset was quietly installing
/// claude-sonnet-4-6, gemini-2.5-flash, gpt-5.5 and qwen3.6-plus over the
/// current defaults -- gemini-2.5-flash is not even in its own dropdown.
fn payload_from_config(c: &Config) -> SettingsPayload {
    // `None` travels as "" so the frontend has one falsy value to mean "provider default",
    // rather than distinguishing null from empty in a <select>.
    let reasoning_effort = c.reasoning_effort.clone().unwrap_or_default();
    SettingsPayload {
        api_provider: c.api_provider.clone(),
        anthropic_api_key: c.anthropic_api_key.clone().unwrap_or_default(),
        anthropic_model: c.anthropic_model.clone(),
        anthropic_fast_model: c.anthropic_fast_model.clone(),
        gemini_api_key: c.gemini_api_key.clone().unwrap_or_default(),
        reasoning_effort,
        gemini_model: c.gemini_model.clone(),
        gemini_fast_model: c.gemini_fast_model.clone(),
        ollama_base_url: c.ollama_base_url.clone(),
        ollama_model: c.ollama_model.clone(),
        openai_api_key: c.openai_api_key.clone().unwrap_or_default(),
        openai_model: c.openai_model.clone(),
        deepseek_api_key: c.deepseek_api_key.clone().unwrap_or_default(),
        deepseek_model: c.deepseek_model.clone(),
        qwen_api_key: c.qwen_api_key.clone().unwrap_or_default(),
        qwen_model: c.qwen_model.clone(),
        qwen_base_url: c.qwen_base_url.clone(),
        custom_api_key: c.custom_api_key.clone().unwrap_or_default(),
        custom_model: c.custom_model.clone(),
        custom_base_url: c.custom_base_url.clone(),
        managed_tier: c.managed_tier.clone(),
        overlay_color: c.overlay_color.clone(),
        overlay_thickness: c.overlay_thickness,
        subtitle_enabled: c.subtitle_enabled,
        auto_advance: c.auto_advance,
        autopilot_min_cells: c.autopilot_min_cells,
        tts_enabled: c.tts_enabled,
        tts_voice: c.tts_voice.clone(),
        voice_input_enabled: c.voice_input_enabled,
        voice_language: c.voice_language.clone(),
        ui_language: c.ui_language.clone(),
        hotkey_next: c.hotkey_next.clone(),
        hotkey_wrong: c.hotkey_wrong.clone(),
        hotkey_pause: c.hotkey_pause.clone(),
        hotkey_icon: c.hotkey_icon.clone(),
        hotkey_talk: c.hotkey_talk.clone(),
        debug_screenshot_enabled: c.debug_screenshot_enabled,
        debug_diagnostics_enabled: c.debug_diagnostics_enabled,
        debug_log_files_enabled: c.debug_log_files_enabled,
        training_capture_enabled: c.training_capture_enabled,
        task_suggestions: c.task_suggestions,
        session_export_enabled: c.session_export_enabled,
        log_request_text: c.log_request_text,
        session_screenshots: c.session_screenshots,
        developer_mode: developer_mode_enabled(),
    }
}

/// The settings the app ships with, for Reset all settings.
/// Put text on the clipboard. Uses the same `arboard` path `execute_step` already
/// uses for a step's clipboard payload, rather than `navigator.clipboard`, which
/// depends on the WebView's secure-context and permission state.
#[tauri::command]
async fn copy_text(text: String) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut cb| cb.set_text(text))
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_default_settings() -> Result<SettingsPayload, String> {
    Ok(payload_from_config(&Config::default()))
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<SettingsPayload, String> {
    let router = state.ai_router.lock().await;
    Ok(payload_from_config(&router.config))
}

/// Returns true when the process was launched with NAVISUAL_DEV=true or =1.
/// Read live so unsetting + relaunching reverts the gate without a save.
fn developer_mode_enabled() -> bool {
    matches!(
        std::env::var("NAVISUAL_DEV").as_deref(),
        Ok("true") | Ok("1")
    )
}

#[tauri::command]
async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    payload: SettingsPayload,
) -> Result<(), String> {
    let env_path = state.env_path.clone();

    // Always-written settings (non-sensitive)
    let mut updates: Vec<(String, String)> = vec![
        ("API_PROVIDER".into(), payload.api_provider.clone()),
        ("ANTHROPIC_MODEL".into(), payload.anthropic_model.clone()),
        (
            "ANTHROPIC_FAST_MODEL".into(),
            payload.anthropic_fast_model.clone(),
        ),
        ("REASONING_EFFORT".into(), payload.reasoning_effort.clone()),
        ("GEMINI_MODEL".into(), payload.gemini_model.clone()),
        (
            "GEMINI_FAST_MODEL".into(),
            payload.gemini_fast_model.clone(),
        ),
        ("OLLAMA_BASE_URL".into(), payload.ollama_base_url.clone()),
        ("OLLAMA_MODEL".into(), payload.ollama_model.clone()),
        ("OPENAI_MODEL".into(), payload.openai_model.clone()),
        ("DEEPSEEK_MODEL".into(), payload.deepseek_model.clone()),
        ("QWEN_MODEL".into(), payload.qwen_model.clone()),
        ("QWEN_BASE_URL".into(), payload.qwen_base_url.clone()),
        ("CUSTOM_MODEL".into(), payload.custom_model.clone()),
        ("CUSTOM_BASE_URL".into(), payload.custom_base_url.clone()),
        ("MANAGED_TIER".into(), payload.managed_tier.clone()),
        ("OVERLAY_COLOR".into(), payload.overlay_color.clone()),
        (
            "OVERLAY_THICKNESS".into(),
            payload.overlay_thickness.to_string(),
        ),
        (
            "SUBTITLE_ENABLED".into(),
            payload.subtitle_enabled.to_string(),
        ),
        ("AUTO_ADVANCE".into(), payload.auto_advance.to_string()),
        (
            "AUTOPILOT_MIN_CELLS".into(),
            payload.autopilot_min_cells.clamp(4, 200).to_string(),
        ),
        ("TTS_ENABLED".into(), payload.tts_enabled.to_string()),
        ("TTS_VOICE".into(), payload.tts_voice.clone()),
        (
            "VOICE_INPUT_ENABLED".into(),
            payload.voice_input_enabled.to_string(),
        ),
        ("VOICE_LANGUAGE".into(), payload.voice_language.clone()),
        ("UI_LANGUAGE".into(), payload.ui_language.clone()),
        ("HOTKEY_NEXT".into(), payload.hotkey_next.clone()),
        ("HOTKEY_WRONG".into(), payload.hotkey_wrong.clone()),
        ("HOTKEY_PAUSE".into(), payload.hotkey_pause.clone()),
        ("HOTKEY_ICON".into(), payload.hotkey_icon.clone()),
        ("HOTKEY_TALK".into(), payload.hotkey_talk.clone()),
        (
            "DEBUG_SCREENSHOT_ENABLED".into(),
            payload.debug_screenshot_enabled.to_string(),
        ),
        (
            "DEBUG_DIAGNOSTICS_ENABLED".into(),
            payload.debug_diagnostics_enabled.to_string(),
        ),
        (
            "DEBUG_LOG_FILES_ENABLED".into(),
            payload.debug_log_files_enabled.to_string(),
        ),
        (
            "TRAINING_CAPTURE_ENABLED".into(),
            payload.training_capture_enabled.to_string(),
        ),
        (
            "TASK_SUGGESTIONS".into(),
            payload.task_suggestions.to_string(),
        ),
        (
            "SESSION_EXPORT_ENABLED".into(),
            payload.session_export_enabled.to_string(),
        ),
        (
            "SESSION_SCREENSHOTS".into(),
            payload.session_screenshots.to_string(),
        ),
        (
            "LOG_REQUEST_TEXT".into(),
            payload.log_request_text.to_string(),
        ),
    ];

    // API keys: only overwrite if the user actually typed something. A typed key
    // goes to the Windows Credential Manager; .env gets the sentinel (see
    // credvault.rs). If the vault write fails, fall back to plaintext .env so
    // the key is never lost — Config::load handles both forms.
    for (env_name, typed) in [
        ("ANTHROPIC_API_KEY", &payload.anthropic_api_key),
        ("GEMINI_API_KEY", &payload.gemini_api_key),
        ("OPENAI_API_KEY", &payload.openai_api_key),
        ("DEEPSEEK_API_KEY", &payload.deepseek_api_key),
        ("QWEN_API_KEY", &payload.qwen_api_key),
        ("CUSTOM_API_KEY", &payload.custom_api_key),
    ] {
        let typed = typed.trim();
        if typed.is_empty() || typed == credvault::SENTINEL {
            // Nothing typed (or the masked sentinel round-tripped) — leave as-is.
            continue;
        }
        if credvault::store(env_name, typed) {
            updates.push((env_name.into(), credvault::SENTINEL.into()));
        } else {
            updates.push((env_name.into(), typed.into()));
        }
    }

    // Atomic write to .env
    let refs: Vec<(&str, &str)> = updates
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    update_env_file(&env_path, &refs)?;

    // Propagate to current process so Config::load() picks them up
    for (key, value) in &updates {
        std::env::set_var(key, value);
    }

    // Reload config and reinitialize the AI client
    let new_config = Config::load(Some(&env_path));
    {
        let mut router = state.ai_router.lock().await;
        router.reload_config(new_config);
    }

    // Apply TTS voice immediately (no restart required).
    state.tts.set_voice(payload.tts_voice.clone());

    // Notify the overlay canvas of the new theme (broadcasts to all webview windows).
    let _ = app.emit(
        "overlay:theme",
        OverlayThemePayload {
            color: payload.overlay_color,
            thickness: payload.overlay_thickness,
            subtitle_enabled: payload.subtitle_enabled,
        },
    );

    Ok(())
}

#[derive(serde::Serialize)]
struct SessionStatus {
    signed_in: bool,
    free_remaining: Option<u32>,
}

/// Sign in anonymously to Supabase (managed provider). Idempotent — if a
/// session is already loaded (from `supabase_session.json` or a previous
/// call), this returns immediately. Without this guard every onMount would
/// mint a brand-new anon user (and a fresh 50-request quota), defeating
/// the trial cap. Refresh of expired sessions is handled by ensure_token()
/// before each AI call.
#[tauri::command]
async fn sign_in_anon(state: State<'_, AppState>) -> Result<SessionStatus, String> {
    // Already have a session (from disk or a prior call)? Don't mint another.
    {
        let sess = state.supabase_session.lock().await;
        if sess.is_some() {
            let router = state.ai_router.lock().await;
            return Ok(SessionStatus {
                signed_in: true,
                free_remaining: router.get_managed_free_remaining(),
            });
        }
    }

    let (supabase_url, anon_key) = {
        let router = state.ai_router.lock().await;
        let url = router
            .config
            .supabase_url
            .clone()
            .ok_or("SUPABASE_URL not configured")?;
        let key = router
            .config
            .supabase_anon_key
            .clone()
            .ok_or("SUPABASE_ANON_KEY not configured")?;
        (url, key)
    };

    let new_session = server::sign_in_anonymously(&supabase_url, &anon_key)
        .await
        .map_err(|e| e.to_string())?;

    server::save_session(&state.supabase_session_path, &new_session);
    save_app_session(&state, new_session.clone()).await;

    Ok(SessionStatus {
        signed_in: true,
        free_remaining: None,
    })
}

/// Fetch the managed-provider balance (tier, free_remaining, coin_balance_microdollars).
#[tauri::command]
async fn get_balance(state: State<'_, AppState>) -> Result<server::BalanceResponse, String> {
    let (supabase_url, access_token) = {
        let (url, _key) = managed_url_key(&state).await?;
        let token = acct_session_token(&state).await?;
        (url, token)
    };
    let balance = server::get_balance(&supabase_url, &access_token)
        .await
        .map_err(|e| e.to_string())?;
    // Record the billing tier so Structured-Context can be gated off for the managed
    // free tier before the first request even runs (the startup balance fetch sets it).
    state
        .ai_router
        .lock()
        .await
        .set_managed_billing_tier(&balance.tier);
    // Whether this connection takes the mainland's way, where a video's frames are read rather
    // than uploaded for Gemini (relay `video.ts`). An older relay does not say: false.
    {
        let mut r = state.ai_router.lock().await;
        if r.managed_mainland != balance.mainland {
            log::info!("[video] the relay says the mainland's way applies: {}", balance.mainland);
        }
        r.managed_mainland = balance.mainland;
    }

    // Rule 1, on a path where the two outcomes are indistinguishable from outside. A
    // signed-in user on a machine that has already claimed sees nothing -- correctly --
    // and a promotion that is silently broken also shows nothing. Live-reported on the
    // first real test (2026-09-19): a second account signed in, no message appeared, and
    // the only way to tell which had happened was to query the database.
    //
    // The decision itself is the relay's, so this reports what came back rather than why:
    // the offer that was advertised, and the grant if there was one.
    log::info!(
        "[promo] balance: tier={} offer={} granted={} purchased={:?}",
        balance.tier,
        balance
            .promo_offer
            .as_ref()
            .map(|o| format!("{} coins", o.coins))
            .unwrap_or_else(|| "none live".to_string()),
        balance.promo_coins_granted,
        balance.purchased,
    );
    Ok(balance)
}

/// Stop waiting for a Google sign-in without sitting out the full budget.
///
/// Dropping the armed sender wakes `wait()` at once, so `start_google_oauth` returns
/// and the panel gets its button back. Without it the button is disabled for the whole
/// `OAUTH_CALLBACK_TIMEOUT_SECS` — and the case that produces is not rare: a network
/// that cannot reach `accounts.google.com` at all makes EVERY attempt take the maximum.
/// Measured live from mainland China 2026-09-27, confirmed to the second in the log
/// (`opening the Google consent page` 01:11:02 → `no callback within 240 s` 01:15:02).
///
/// Leaves exactly the state a timeout leaves: attempt disarmed, port still listening, so
/// a late redirect still lands on a page rather than a connection error.
#[tauri::command]
fn cancel_google_oauth() {
    // 9876 to match `generate_pkce(9876)` in the two flows that arm this server.
    match server::oauth_callback_server(9876) {
        Ok(cb) => {
            cb.disarm();
            log::info!("[oauth] sign-in cancelled by the user");
        }
        // Never bound means nothing is waiting, so there is nothing to cancel.
        Err(e) => log::debug!("[oauth] cancel: no callback server ({e})"),
    }
}

/// Sign in with Google via PKCE OAuth in the system browser.
///
/// **In-place identity linking (S.2.1 §4).** Opens the Google consent page in the
/// default browser, waits for the callback on the process-wide loopback server
/// (port 9876 — see `server::OAuthCallbackServer`, which keeps listening after this
/// command gives up so a late redirect still gets a page rather than a connection
/// error), exchanges the code for a session, and emits `oauth_complete` +
/// `account_changed`.
///
/// The flow tries to **link** the Google identity onto the *current* (anonymous)
/// user first — preserving its `user_profiles` row (free-request count + coins),
/// matching the email-upgrade path. It falls back to the original **replace**
/// sign-in (a fresh session for the Google account) when in-place linking can't
/// apply:
///   * "Manual linking" is disabled in the dashboard, or there is no session to
///     link onto → the link init fails before the browser opens; or
///   * the Google identity already belongs to a *different* Navisual account
///     (a returning user) → GoTrue reports it on the callback. We then sign them
///     into that existing account (their coins live there, not on the throwaway
///     anon session); Google usually skips the second prompt since consent was
///     just granted.
#[tauri::command]
async fn start_google_oauth(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let (supabase_url, anon_key) = managed_url_key(&state).await?;

    let pkce = server::generate_pkce(9876);

    // Getting the server binds the port on first use, so a genuine conflict still
    // fails fast — before the user is sent to Google. One server serves every
    // round-trip, including the in-place-link → replace fallback's second one.
    let callback = server::oauth_callback_server(pkce.port).map_err(|e| e.to_string())?;

    // A Bearer token for the current session is required to link in place. With no
    // session yet, there's nothing to preserve → go straight to replace.
    let access_token = acct_session_token(&state).await.ok();
    let Some(access_token) = access_token else {
        log::info!("[oauth] no current session to link onto; using the replace flow");
        return google_oauth_replace(&state, &app, &supabase_url, &anon_key, &callback).await;
    };

    // 1) Ask GoTrue for the in-place link consent URL (Bearer = current session).
    let consent_url = match server::link_identity_url(
        &supabase_url,
        &anon_key,
        &access_token,
        "google",
        &pkce,
    )
    .await
    {
        Ok(url) => url,
        Err(e) => {
            // Manual linking off / not linkable → degrade to the replace sign-in so
            // Google sign-in still works (without the in-place row-preserve benefit).
            log::warn!("[oauth] in-place link unavailable ({e}); using replace flow");
            return google_oauth_replace(&state, &app, &supabase_url, &anon_key, &callback).await;
        }
    };

    // Claim the next callback BEFORE the browser opens, so a fast redirect can
    // never arrive with nothing waiting for it.
    let pending = callback
        .arm_with_state(Some(pkce.state.clone()))
        .map_err(|e| e.to_string())?;

    log::info!("[oauth] opening the Google consent page (in-place link)");
    if let Err(e) = tauri_plugin_opener::open_url(&consent_url, None::<&str>) {
        // Nothing will ever answer this claim — release it, or every later
        // sign-in this session reports "already in progress".
        callback.disarm();
        return Err(format!("Failed to open browser: {e}"));
    }

    match callback.wait(pending).await.map_err(|e| e.to_string())? {
        server::OAuthCallback::Code(code) => {
            // Same user id, now carrying the Google identity → the row is preserved.
            let session =
                server::exchange_pkce_code(&supabase_url, &anon_key, &code, &pkce.verifier)
                    .await
                    .map_err(|e| {
                        log::warn!("[oauth] in-place link code exchange failed: {e}");
                        e.to_string()
                    })?;
            log::info!("[oauth] in-place link complete, the account row is preserved");
            server::save_session(&state.supabase_session_path, &session);
            save_app_session(&state, session).await;
            let _ = app
                .get_webview_window("panel")
                .map(|w| w.emit("oauth_complete", ()));
            emit_account_changed(&app);
            Ok(())
        }
        server::OAuthCallback::Error { error, description } => {
            // Surface the exact GoTrue error so a returning-user/conflict callback is
            // diagnosable live (and confirms the heuristic below matched its wording).
            log::info!("[oauth] link callback returned error: {error} — {description}");
            if oauth_link_conflict(&format!("{error} {description}")) {
                // The conflict is someone else's -- either this Google account is
                // attached to a DIFFERENT Navisual account, or the email behind it is.
                // Either way the account exists, so sign into it (replace) rather than
                // failing, arming the still-listening callback server for a second
                // round-trip.
                //
                // The message below used to say "google identity already linked
                // elsewhere", which is only ONE of the two things this branch catches
                // and was simply false for the other: measured 2026-09-13, an account
                // created with email+password and no Google identity at all lands here
                // on "A user with this email address has already been registered". A
                // log line that names the wrong cause is worse than a vague one --
                // it is the instrument a later session reasons from.
                log::info!("[oauth] in-place link refused ({error}: {description}); signing in to the account that owns it");
                // One press of "Continue with Google" is about to become a SECOND
                // trip to Google, and the user has already finished with the first
                // one and looked back at the panel. The new window can open behind
                // it, and the panel gives no hint it exists. Measured live on
                // 2026-09-10: unnoticed, it burned the whole 240 s budget; acted on,
                // the same fallback finished in 9 s. Only this branch emits — the
                // other two replace paths open the FIRST window, not a second.
                let _ = app
                    .get_webview_window("panel")
                    .map(|w| w.emit("oauth_second_window", ()));
                google_oauth_replace(&state, &app, &supabase_url, &anon_key, &callback).await
            } else {
                Err(oauth_error_message(&error, &description))
            }
        }
    }
}

/// The original "replace the session" Google sign-in. Used as the fallback from
/// `start_google_oauth` when in-place linking can't apply (manual linking off, no
/// session to link onto, or the identity already belongs to another account).
/// Loads/mints the Google account's OWN session, replacing the current one.
/// Arms the caller's already-bound callback server for a second round-trip.
async fn google_oauth_replace(
    state: &State<'_, AppState>,
    app: &tauri::AppHandle,
    supabase_url: &str,
    anon_key: &str,
    callback: &std::sync::Arc<server::OAuthCallbackServer>,
) -> Result<(), String> {
    let pkce = server::generate_pkce(9876);
    let auth_url = server::google_oauth_url(supabase_url, &pkce);

    let pending = callback
        .arm_with_state(Some(pkce.state.clone()))
        .map_err(|e| e.to_string())?;

    log::info!("[oauth] opening the Google sign-in page (replace flow)");
    if let Err(e) = tauri_plugin_opener::open_url(&auth_url, None::<&str>) {
        callback.disarm();
        return Err(format!("Failed to open browser: {e}"));
    }

    let code = match callback.wait(pending).await.map_err(|e| e.to_string())? {
        server::OAuthCallback::Code(c) => c,
        server::OAuthCallback::Error { error, description } => {
            return Err(oauth_error_message(&error, &description));
        }
    };

    let new_session = server::exchange_pkce_code(supabase_url, anon_key, &code, &pkce.verifier)
        .await
        .map_err(|e| {
            log::warn!("[oauth] replace-flow code exchange failed: {e}");
            e.to_string()
        })?;
    log::info!("[oauth] replace sign-in complete");

    server::save_session(&state.supabase_session_path, &new_session);
    save_app_session(state, new_session).await;
    let _ = app
        .get_webview_window("panel")
        .map(|w| w.emit("oauth_complete", ()));
    emit_account_changed(app);
    Ok(())
}

/// True when an OAuth callback error means the provider identity is already
/// attached to a different account (so an in-place link can't proceed and we
/// should sign into that existing account instead).
/// Does this GoTrue callback error mean "you cannot link, but that account exists
/// and you can sign into it"?
///
/// It matches TWO different conflicts, which is why it is not named for either:
///
///   the Google identity is already attached to another Navisual account
///     -- the returning-user case (verified 2026-06-20)
///   the EMAIL is already registered to another Navisual account, with no Google
///     identity on it at all -- someone who signed up with a password first, then
///     pressed Continue with Google. Verified live 2026-09-13 with the verbatim
///     string `invalid_request - A user with this email address has already been
///     registered`, which reaches this via "already" + "regist".
///
/// Both end the same way, which is what makes one matcher legitimate: the replace
/// flow signs into the account that already owns the conflict. In the second case
/// GoTrue links Google onto that account on the way through, so the user ends up
/// with ONE row carrying both identities and keeps their coins -- measured, not
/// assumed (`server-plan.md` §4).
fn oauth_link_conflict(haystack: &str) -> bool {
    let h = haystack.to_lowercase();
    h.contains("already")
        && (h.contains("link")
            || h.contains("regist")
            || h.contains("exist")
            || h.contains("identit"))
}

/// Human-readable message for a non-recoverable OAuth callback error.
fn oauth_error_message(error: &str, description: &str) -> String {
    let detail = if description.is_empty() { error } else { description };
    if detail.is_empty() {
        "Google sign-in failed.".to_string()
    } else {
        format!("Google sign-in failed: {detail}")
    }
}

/// Open a Stripe Checkout session for a coin top-up.
/// Returns the checkout URL. The frontend is responsible for opening it
/// (via tauri-plugin-opener) so the system browser handles the payment page.
#[tauri::command]
async fn create_checkout(
    state: State<'_, AppState>,
    amount_usd: f64,
) -> Result<String, String> {
    let (supabase_url, access_token) = {
        let (url, _key) = managed_url_key(&state).await?;
        let token = acct_session_token(&state).await?;
        (url, token)
    };

    let amount = if amount_usd > 0.0 { amount_usd } else { 20.0 };
    server::create_checkout_session(&supabase_url, &access_token, amount)
        .await
        .map_err(|e| e.to_string())
}

// ── Email / password auth + account management (S.2.1) ───────────────────────

/// (supabase_url, anon_key) from config. Lightweight — no token needed
/// (used by calls that authenticate with the anon key only: sign-in, verify,
/// recover, fresh anonymous sign-in).
async fn managed_url_key(state: &State<'_, AppState>) -> Result<(String, String), String> {
    let router = state.ai_router.lock().await;
    let url = router
        .config
        .supabase_url
        .clone()
        .ok_or("SUPABASE_URL not configured")?;
    let key = router
        .config
        .supabase_anon_key
        .clone()
        .ok_or("SUPABASE_ANON_KEY not configured")?;
    Ok((url, key))
}

/// Store a Supabase session in the provider-independent AppState slot AND sync
/// it to the router's ManagedClient (if present) so relay requests use it too.
async fn save_app_session(state: &State<'_, AppState>, session: server::SupabaseSession) {
    *state.supabase_session.lock().await = Some(session.clone());
    let mut router = state.ai_router.lock().await;
    router.set_managed_session(session);
}

/// (supabase_url, anon_key, access_token) — provider-independent.
/// Uses the AppState session (not the router's ManagedClient) so account
/// commands work regardless of which `API_PROVIDER` is active.
async fn managed_auth_ctx(
    state: &State<'_, AppState>,
) -> Result<(String, String, String), String> {
    let (url, key) = managed_url_key(state).await?;
    let token = acct_session_token(state).await?;
    Ok((url, key, token))
}

/// Get the current Supabase access token from the AppState session, refreshing
/// it first if expired. This is provider-independent — works whether the active
/// AI provider is `managed`, `gemini`, `anthropic`, etc.
async fn acct_session_token(
    state: &State<'_, AppState>,
) -> Result<String, String> {
    let mut sess_guard = state.supabase_session.lock().await;
    match sess_guard.as_ref() {
        Some(s) if !s.is_expired() => Ok(s.access_token.clone()),
        Some(s) => {
            // Expired — try refreshing.
            let refresh_token = s.refresh_token.clone();
            let (url, key) = {
                let router = state.ai_router.lock().await;
                let url = router.config.supabase_url.clone()
                    .ok_or("SUPABASE_URL not configured")?;
                let key = router.config.supabase_anon_key.clone()
                    .ok_or("SUPABASE_ANON_KEY not configured")?;
                (url, key)
            };
            let refreshed = server::refresh_session(&url, &key, &refresh_token)
                .await
                .map_err(|e| format!("Session refresh failed: {e}"))?;
            server::save_session(&state.supabase_session_path, &refreshed);
            let token = refreshed.access_token.clone();
            // Sync to ManagedClient if active so relay requests use the fresh token.
            {
                let mut router = state.ai_router.lock().await;
                router.set_managed_session(refreshed.clone());
            }
            *sess_guard = Some(refreshed);
            Ok(token)
        }
        None => Err("Not signed in".to_string()),
    }
}

/// Replace the on-disk + in-memory session with a fresh anonymous one (used after
/// sign-out and account deletion so the free tier keeps working). Returns the
/// new free-remaining count.
///
/// Re-anonymizing is SAFE against free-tier farming because the free quota is
/// enforced per-device server-side (the relay keys the 50-request cap on the
/// `X-Device-Hash` it receives, not on the throwaway anonymous user id — see
/// `server::device_hash` + the `device_free_usage` table). So a new anon on the
/// same machine inherits the same remaining count (e.g. 47 left), and cannot
/// reset to a fresh 50 by signing out.
async fn reset_to_anonymous(
    state: &State<'_, AppState>,
    url: &str,
    key: &str,
) -> Result<Option<u32>, String> {
    {
        let mut r = state.ai_router.lock().await;
        r.clear_managed_session();
    }
    *state.supabase_session.lock().await = None;
    // Both halves: the file AND the Credential Manager entry. A vault entry that
    // outlives its file is a refresh token nobody can see but anyone with the
    // machine can still use.
    server::clear_session(&state.supabase_session_path);
    let new_session = server::sign_in_anonymously(url, key)
        .await
        .map_err(|e| e.to_string())?;
    server::save_session(&state.supabase_session_path, &new_session);
    save_app_session(state, new_session).await;
    let r = state.ai_router.lock().await;
    Ok(r.get_managed_free_remaining())
}

fn emit_account_changed(app: &tauri::AppHandle) {
    let _ = app
        .get_webview_window("panel")
        .map(|w| w.emit("account_changed", ()));
}

/// A failed auth call as the panel receives it: the stable code it translates
/// (`email_code_wrong`, `email_code_too_soon`, ...) when GoTrue's answer has one,
/// otherwise GoTrue's own words.
fn auth_err(e: anyhow::Error) -> String {
    match e.downcast_ref::<server::AuthError>().and_then(|a| a.ui_code()) {
        Some(code) => code.to_string(),
        None => e.to_string(),
    }
}

/// Email sign-in, one box for both cases (v0.8.2; there is no password any more).
/// An email that has an account gets a sign-in code. One that does not is added to
/// the current anonymous user in place -- the old sign-up, minus the password -- so
/// the free-request count and anything else on that user stay. Returns which it was,
/// `"sign_in"` or `"sign_up"`, for `verify_email_code` and `resend_email_code`.
///
/// An account made on the website (a code sign-up there, no anonymous user behind it)
/// signs in here by the first branch; that is what lets the site offer sign-up at all.
#[tauri::command]
async fn send_email_code(state: State<'_, AppState>, email: String) -> Result<String, String> {
    let email = email.trim().to_string();
    if email.is_empty() || !email.contains('@') {
        return Err("email_invalid".to_string());
    }
    let (url, key) = managed_url_key(&state).await?;
    if server::send_sign_in_code(&url, &key, &email).await.map_err(auth_err)? {
        log::info!("[auth] email code sent: sign_in");
        return Ok("sign_in".to_string());
    }
    let (url, key, token) = managed_auth_ctx(&state).await?;
    // The in-place upgrade writes the email onto whoever the session is. Only ever
    // an anonymous user: on a signed-in account the same call would change its email.
    let info = server::get_account_info(&url, &key, &token)
        .await
        .map_err(|e| e.to_string())?;
    if !info.is_anonymous {
        log::warn!("[auth] email code refused: session is already an account");
        return Err("already_signed_in".to_string());
    }
    match server::add_email_to_anonymous(&url, &key, &token, &email).await {
        Ok(()) => {
            log::info!("[auth] email code sent: sign_up");
            Ok("sign_up".to_string())
        }
        Err(e) => {
            let code = auth_err(e);
            // GoTrue found no email account a moment ago, yet the address is taken:
            // it belongs to an account that signs in with Google only.
            let code = if code == "email_taken" { "email_google_only".to_string() } else { code };
            log::warn!("[auth] email code not sent (sign_up): {}", code);
            Err(code)
        }
    }
}

/// A fresh code for the same email and the same kind (the previous one is voided).
#[tauri::command]
async fn resend_email_code(
    state: State<'_, AppState>,
    email: String,
    kind: String,
) -> Result<(), String> {
    let email = email.trim().to_string();
    if kind == "sign_in" {
        let (url, key) = managed_url_key(&state).await?;
        return match server::send_sign_in_code(&url, &key, &email).await.map_err(auth_err)? {
            true => Ok(()),
            // The account went away between the two sends (deleted elsewhere).
            false => Err("email_code_wrong".to_string()),
        };
    }
    let (url, key, token) = managed_auth_ctx(&state).await?;
    server::resend_signup_otp(&url, &key, &token, &email)
        .await
        .map_err(auth_err)
}

/// Check the emailed code and adopt the session it returns. GoTrue's OTP `type`
/// differs by flow and, historically, by version, so each kind tries its candidates
/// in order (a failed verify does not consume the token):
/// - `sign_in`: `email` (the Magic Link template's code), then `magiclink`, then
///   `signup` (an account made on the website whose email was never confirmed gets
///   the Confirm signup letter instead).
/// - `sign_up`: `email_change` first -- the anonymous-to-email upgrade fires GoTrue's
///   email-change flow (validated live 2026-06-19) -- then `signup` and `email`.
#[tauri::command]
async fn verify_email_code(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    email: String,
    token: String,
    kind: String,
) -> Result<(), String> {
    let (url, key) = managed_url_key(&state).await?;
    let email = email.trim();
    let token = token.trim();
    let types: [&str; 3] = if kind == "sign_in" {
        ["email", "magiclink", "signup"]
    } else {
        ["email_change", "signup", "email"]
    };
    let mut codes: Vec<String> = Vec::new();
    let mut diags: Vec<String> = Vec::new();
    for otp_type in types {
        match server::verify_email_otp(&url, &key, email, token, otp_type).await {
            Ok(session) => {
                server::save_session(&state.supabase_session_path, &session);
                save_app_session(&state, session).await;
                emit_account_changed(&app);
                log::info!("[auth] email code verified: {} (type {})", kind, otp_type);
                return Ok(());
            }
            Err(e) => {
                diags.push(format!("{}={}", otp_type, e));
                codes.push(auth_err(e));
            }
        }
    }
    // Identical messages across all types mean the token is not stored for any of
    // them (mistyped, superseded or expired); a differing one points at a flow mismatch.
    log::warn!("[auth] email code not verified ({}): {}", kind, diags.join(" | "));
    if codes.iter().any(|c| c == "email_code_too_soon") {
        return Err("email_code_too_soon".to_string());
    }
    if codes.iter().all(|c| c == "email_code_wrong") {
        return Err("email_code_wrong".to_string());
    }
    Err(diags.join("  |  "))
}

/// Sign out: revoke the session server-side (best-effort), clear it locally, and
/// seed a fresh anonymous session so the free tier keeps working.
#[tauri::command]
async fn sign_out(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<SessionStatus, String> {
    if let Ok((url, key, token)) = managed_auth_ctx(&state).await {
        let _ = server::sign_out(&url, &key, &token).await;
    }
    let (url, key) = managed_url_key(&state).await?;
    let free_remaining = reset_to_anonymous(&state, &url, &key).await?;
    emit_account_changed(&app);
    Ok(SessionStatus {
        signed_in: true,
        free_remaining,
    })
}

/// Current account email + anonymous flag, for the Account UI.
#[tauri::command]
async fn get_account_info(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<server::AccountInfo, String> {
    let (url, key, token) = managed_auth_ctx(&state).await?;
    match server::get_account_info(&url, &key, &token).await {
        Ok(info) => Ok(info),
        Err(e) if e.downcast_ref::<server::AuthError>().is_some_and(|a| a.session_gone()) => {
            // Ended elsewhere: every call with it fails, signing out included, and the
            // panel could neither send a code nor sign out (2026-12-16). Start over as
            // a fresh anonymous user, as signing out here would have.
            log::warn!("[auth] this device's session was ended elsewhere ({e}); starting over signed out");
            reset_to_anonymous(&state, &url, &key).await?;
            emit_account_changed(&app);
            let token = acct_session_token(&state).await?;
            server::get_account_info(&url, &key, &token)
                .await
                .map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Permanently delete the account (service-role Edge Function), then fall back to
/// a fresh anonymous session. Coins are NOT refunded.
#[tauri::command]
async fn delete_account(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
) -> Result<SessionStatus, String> {
    let (url, _key, token) = managed_auth_ctx(&state).await?;
    server::delete_account(&url, &token)
        .await
        .map_err(|e| e.to_string())?;
    let (url, key) = managed_url_key(&state).await?;
    let free_remaining = reset_to_anonymous(&state, &url, &key).await?;
    emit_account_changed(&app);
    Ok(SessionStatus {
        signed_in: true,
        free_remaining,
    })
}

/// Called from the frontend after `downloadAndInstall()` has spawned the NSIS
/// installer in the background. NSIS is waiting for us to exit so it can
/// replace the locked binary; it re-launches the new app itself via /UPDATE.
///
/// Do NOT re-spawn current_exe() here — it would lock the (still-old) binary
/// again before NSIS could replace it, leaving the user on the old version.
#[tauri::command]
fn exit_for_update(app: tauri::AppHandle) {
    log::info!("exit_for_update invoked — exiting so NSIS can replace binary");
    app.exit(0);
}

/// Whether this process is running under MSIX **package identity** (a Microsoft
/// Store / sideloaded MSIX install) rather than as a plain unpackaged binary
/// (the NSIS installer, or `cargo run` in dev).
///
/// One binary serves both distribution channels — deliberately NOT two build
/// variants. The only behavioural difference the Store requires is that the app
/// must not update itself (updates flow through the Store), and that is a
/// *runtime* decision this answers directly. Store policy is about behaviour, so
/// leaving the updater plugin registered-but-never-invoked is fine; what matters
/// is that a packaged install never phones home. Verified live during the MSIX
/// spike (2026-08-31, navisual-internal/docs/msix-store-spike.md): the packaged
/// build logged `checking for updates https://github.com/...` on launch, which is
/// exactly what this gate exists to stop.
///
/// `GetCurrentPackageFullName` is the documented way to ask: it returns
/// `ERROR_SUCCESS` under package identity and `APPMODEL_ERROR_NO_PACKAGE` (15700)
/// when unpackaged. We only need the classification, not the name, so the buffer
/// stays empty and `ERROR_INSUFFICIENT_BUFFER` also counts as "packaged" (it means
/// a real name existed and simply didn't fit).
#[cfg(windows)]
fn running_packaged() -> bool {
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    let mut len: u32 = 0;
    // SAFETY: passing a null name buffer with len=0 is the documented probe form —
    // the API reports the required length instead of writing anything.
    let rc = unsafe { GetCurrentPackageFullName(&mut len, None) };
    rc == ERROR_SUCCESS || rc == ERROR_INSUFFICIENT_BUFFER
}

#[cfg(not(windows))]
fn running_packaged() -> bool {
    false
}

/// Frontend gate for the self-updater — see [`running_packaged`].
#[tauri::command]
fn is_packaged() -> bool {
    let packaged = running_packaged();
    log::info!("[packaging] running_packaged={packaged} (self-updater {} )", if packaged { "DISABLED — Store build" } else { "enabled" });
    packaged
}

/// A debug build (`npm run tauri dev`) never self-updates. It runs whatever branch is checked
/// out, often one cut before the latest release, so the updater offered that release to a dev
/// build (seen 2026-11-23: a branch at 0.7.42 offered 0.7.46) -- and "Install & restart" runs
/// the real installer over the installed app. Debug only: a `--no-bundle` release build keeps
/// the updater, since it is how a release is exercised before tagging.
#[tauri::command]
fn is_dev_build() -> bool {
    cfg!(debug_assertions)
}

/// Epoch-millis stamp taken as the first statement of `run()`, so a webview
/// timestamp can be expressed as an offset from process start.
static PROCESS_START_MS: std::sync::OnceLock<u128> = std::sync::OnceLock::new();

fn process_start_ms() -> u128 {
    *PROCESS_START_MS.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    })
}

/// Boot-timing report from the webview, for one open question: a dev build takes
/// ~24 s from process start to its first invoke while release takes ~1 s, and
/// measurement has ruled out every workload explanation -- Chrome loads the
/// identical dev page in 1.36 s, the warm module graph serves in 151 ms, the
/// whole Svelte compile is 918 ms -- as well as a stale WebView2 lock, the
/// localhost/::1 resolution order, and proxy auto-detection. The distribution is
/// bimodal with nothing at all between 5 s and 10 s, which is the shape of a
/// wait rather than of work.
///
/// `process->navigationStart` is the number that splits the remaining space: if
/// it carries the delay, the time went on window/WebView2 creation before the
/// page began loading; if it is small and the later marks are large, the load
/// itself is slow inside WebView2 in a way it is not in Chrome.
///
/// Takes no `State` on purpose -- it has to answer during the very startup race
/// it is measuring, before `manage()` has run.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn report_boot_timing(
    phase: String,
    time_origin_ms: f64,
    connect_ms: f64,
    ttfb_ms: f64,
    dom_interactive_ms: f64,
    dom_content_loaded_ms: f64,
    load_event_end_ms: f64,
    now_ms: f64,
) {
    let nav_start = time_origin_ms - process_start_ms() as f64;
    log::info!(
        "[boot:{phase}] process->navigationStart {nav_start:.0} ms | then, ms after navigationStart: connect {connect_ms:.0} ttfb {ttfb_ms:.0} domInteractive {dom_interactive_ms:.0} DCL {dom_content_loaded_ms:.0} loadEnd {load_event_end_ms:.0} report {now_ms:.0}"
    );
}

/// Called by the overlay's own script once it mounts. This is the second of the
/// two keys that let the overlay window become visible at all — see
/// `overlay::mark_configured` for why an unverified overlay is dangerous.
#[tauri::command]
fn overlay_script_alive(app: tauri::AppHandle) {
    match app.get_webview_window("overlay") {
        Some(win) => overlay::mark_script_alive(&win),
        None => log::error!("overlay_script_alive: no overlay window"),
    }
}

/// Readiness probe for the frontend's cold-start gate.
///
/// `handle.manage(AppState)` is the LAST thing `setup()` does, and `setup()` can
/// start long after the webview is already invoking commands — the panel's
/// WebView2 boots and runs `onMount` while the main thread is still creating the
/// overlay window. Measured on a real launch (2026-09-07): the first frontend
/// invoke logged at 08:11:34, `manage()` at 08:11:52. Every state-touching call
/// in between fails with "state not managed for field `state`".
///
/// This command takes `State` and does nothing else, so it answers exactly one
/// question — has `manage()` run? — with no locks to contend for and no side
/// effects. Any other state-taking command would answer it too, but would also
/// be free to grow a job later that makes it a bad probe.
#[tauri::command]
fn backend_ready(_state: State<'_, AppState>) -> bool {
    // Runs exactly once per session: Tauri rejects the call before it reaches this
    // body while state is unmanaged, and the frontend memoises the gate once it
    // succeeds. Its timestamp against "AiRouter ready" is what tells us, from a
    // shipped log alone, whether a launch lost the race and how long the gate held.
    log::info!("[startup] backend_ready probe answered — AppState is managed");
    true
}

/// Return whether the app currently has a Supabase session.
#[tauri::command]
async fn get_session_status(state: State<'_, AppState>) -> Result<SessionStatus, String> {
    let router = state.ai_router.lock().await;
    let free_remaining = router.get_managed_free_remaining();
    let signed_in = state.supabase_session.lock().await.is_some();
    Ok(SessionStatus {
        signed_in,
        free_remaining,
    })
}

/// Apply the opt-out and the length cap to a typed request.
///
/// Split out of `submit_feedback` so it can be tested: this is the whole of what
/// the privacy policy promises about `task_prompt`, and "gated by construction
/// and not verified" has been wrong every time it was said on this project.
/// Returns `None` whenever nothing should be stored.
fn clamp_logged_request(text: Option<String>, enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let t = text?;
    let trimmed = t.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Count CHARS, not bytes: truncating a byte range would split a multi-byte
    // character and panic, and the real logs are full of Chinese task text.
    if trimmed.chars().count() > MAX_LOGGED_REQUEST_CHARS {
        Some(trimmed.chars().take(MAX_LOGGED_REQUEST_CHARS).collect())
    } else {
        Some(trimmed.to_string())
    }
}

/// Longest typed request stored on a feedback row. A task is a sentence; this is
/// generous on purpose, so the cap only ever catches a pasted wall of text.
const MAX_LOGGED_REQUEST_CHARS: usize = 500;

/// One test-user feedback row: a "worked" success ping (sent on → Next) or a
/// categorized "wrong" report. Mirrors the Supabase `feedback` table columns.
#[derive(serde::Serialize, serde::Deserialize)]
struct FeedbackPayload {
    kind: String,
    note: Option<String>,
    app_version: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    /// The task the user typed. Filled since 2026-09-19; before that the field
    /// existed and was deliberately always null, which the privacy policy
    /// promised. Gated by `log_request_text` and capped in `submit_feedback`.
    task_prompt: Option<String>,
    instruction: Option<String>,
    target_text: Option<String>,
    located: Option<bool>,
    locate_role: Option<String>,
    locate_conf: Option<f32>,
    app_window: Option<String>,
    session_id: Option<String>,
    /// Training-data join key (llm-finetuning-eval.md §5b) — the AI request this
    /// feedback is about. LOCAL-ONLY: stripped before the Supabase insert (the
    /// `feedback` table has no such column, and the join lives on the dev machine
    /// where the prompt/response/screenshot records are anyway); with training
    /// capture on, the full payload is mirrored to `training/feedback.jsonl`.
    request_id: Option<String>,
}

/// Insert a feedback row into Supabase. Best-effort: the frontend ignores
/// failures (offline / not configured / not signed in). Uses the managed JWT
/// when present so `user_id` is attributed, else the anon role. With training
/// capture on, the row (incl. `request_id`) is also mirrored to the local
/// `training/feedback.jsonl` FIRST — the human worked/wrong signal is the
/// training label, and it must not depend on network reachability.
#[tauri::command]
async fn submit_feedback(
    app: AppHandle,
    state: State<'_, AppState>,
    payload: FeedbackPayload,
) -> Result<(), String> {
    // Cap and gate what the user typed BEFORE anything writes it anywhere: the task, and
    // the note typed with a ✗ Wrong report (the same box, so the same switch -- founder,
    // 2026-10-27; the note had gone up whatever the switch said).
    //
    // `request_text_loggable()` is two gates: the user has not opted out, AND the
    // AI answering them is not running on their own machine or private network
    // (Ollama on localhost, LM Studio on a LAN box). Keyed on the configured URL,
    // not the provider name -- see the note on `endpoint_is_local`. A local AI also
    // stops the whole row below, not just the text.
    //
    // All of it lives here rather than in App.svelte because the UI is not a
    // security boundary -- every Tauri command is callable from the page, which
    // is the same reasoning that moved the (since removed) change_password check server-side in
    // v0.7.26. A frontend that forgets the toggle, or a page that calls this
    // command directly, still cannot send more than the user allowed.
    let (training_enabled, log_request_text, ai_local) = {
        let r = state.ai_router.lock().await;
        (
            r.config.training_capture_enabled,
            r.config.request_text_loggable(),
            r.config.ai_runs_locally(),
        )
    };
    let mut payload = payload;
    payload.task_prompt = clamp_logged_request(payload.task_prompt.take(), log_request_text);
    payload.note = clamp_logged_request(payload.note.take(), log_request_text);
    let payload = payload;

    if training_enabled {
        if let Ok(dir) = app.path().navisual_data_dir() {
            let mut local = serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null);
            if let Some(obj) = local.as_object_mut() {
                obj.insert(
                    "timestamp_ms".into(),
                    serde_json::json!(std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)),
                );
            }
            let path = dir.join("training").join("feedback.jsonl");
            if let Err(e) = jsonl_log::append_line(&path, &local.to_string(), true) {
                log::warn!("training feedback.jsonl write failed: {e}");
            }
        }
    }

    // A local AI: no row leaves the machine (founder, 2026-10-27). Returned before the
    // session lookup too, which may renew an expired sign-in with our server.
    if ai_local {
        log::info!("[feedback] {} row not logged: the AI runs on this machine or network", payload.kind);
        return Ok(());
    }

    let (supabase_url, anon_key, token) = {
        let (url, key) = managed_url_key(&state).await?;
        let token = acct_session_token(&state).await.ok();
        (url, key, token)
    };
    let mut row = serde_json::to_value(&payload).map_err(|e| e.to_string())?;
    // Strip the local-only join key — the server table has no request_id column,
    // and PostgREST rejects inserts with unknown fields.
    if let Some(obj) = row.as_object_mut() {
        obj.remove("request_id");
    }
    // The page swallows this command's error (feedback is best-effort), so without this line
    // a row the server refuses -- a kind the table's constraint does not list yet -- is lost
    // with no trace anywhere. The kind and the outcome only, never the row.
    let result = server::submit_feedback(&supabase_url, &anon_key, token.as_deref(), &row).await;
    match &result {
        Ok(()) => log::info!("[feedback] {} row sent", payload.kind),
        Err(e) => log::warn!("[feedback] {} row refused: {e}", payload.kind),
    }
    result.map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // First statement, so every later webview timestamp has a process-relative origin.
    let _ = process_start_ms();
    // A test run's isolated folder holds the WebView2 storage too. WebView2 reads this variable
    // when the webview is created, ahead of the folder the host passes.
    if let Some(dir) = isolated_data_dir() {
        std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dir.join("EBWebView"));
    }
    let log_target = match isolated_data_dir() {
        Some(dir) => tauri_plugin_log::TargetKind::Folder { path: dir.join("logs"), file_name: None },
        None => tauri_plugin_log::TargetKind::LogDir { file_name: None },
    };
    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                .level_for("tauri_plugin_updater", log::LevelFilter::Debug)
                // `Builder::new()` already ships DEFAULT_LOG_TARGETS (Stdout + LogDir) and
                // `.target()` APPENDS — adding them again wrote every record to the file (and
                // stdout) TWICE. `.targets()` REPLACES the set, so we get exactly these two.
                .targets([
                    tauri_plugin_log::Target::new(log_target),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                ])
                .max_file_size(2_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepAll)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let _ = APP_HANDLE.set(app.handle().clone());
            #[cfg(windows)]
            crate::locator::ocr::keep_mta();
            // Show panel after a short delay — the JS onMount also calls show() once
            // it has positioned the window, but this Rust fallback ensures the panel
            // is visible even if the WebView2 JS execution is delayed (production builds).
            let panel_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Some(win) = panel_handle.get_webview_window("panel") {
                    let _ = win.show();
                    log::info!("panel window shown from Rust setup");
                    // After show(), because the hook finds the panel by enumerating
                    // VISIBLE own-process windows — and on the main thread, because
                    // SetWindowSubclass has to run on the thread that owns the window.
                    #[cfg(windows)]
                    let _ = panel_handle.run_on_main_thread(|| {
                        capture::intercept_panel_minimize();
                        // The panel opens EXPANDED and never passes through
                        // expandToPanel() on the way, so the border has to be put
                        // into its expanded state explicitly here or the first
                        // collapse/expand cycle would be the only thing that ever
                        // set it.
                        if let Some(h) = capture::own_panel_hwnd() {
                            capture::set_panel_border(h, true);
                        }
                    });
                }
            });

            let overlay_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(2000)).await;
                if let Some(win) = overlay_handle.get_webview_window("overlay") {
                    match overlay::configure(&win) {
                        Ok(()) => {
                            log::info!("overlay window configured");
                            // Shows only if the overlay's script has already
                            // checked in; otherwise `overlay_script_alive` does.
                            overlay::mark_configured(&win);
                        }
                        Err(e) => log::error!("overlay configure failed — NOT showing: {e}"),
                    }
                    // Watchdog: a page that never loads now leaves the overlay hidden,
                    // which is the right outcome but a silent one. The bound has to clear
                    // a real dev cold start -- measured 18s from configure to the script
                    // checking in, on a launch that was working perfectly -- or this fires
                    // on every dev run and stops meaning anything. Release checks in in
                    // about a second, so 45s accuses nobody who is merely slow.
                    tokio::time::sleep(Duration::from_secs(45)).await;
                    if !overlay::is_shown() {
                        log::error!("overlay still hidden 45s after configure — its page did not load, so screen guidance will not draw this session (the window is deliberately NOT shown: an unloaded overlay is a full-screen always-on-top error page)");
                    }
                } else {
                    log::error!("overlay window not found from tauri.conf.json!");
                }
            });

            let handle = app.handle().clone();
            let tts = tts::TtsEngine::new();
            let tracker = track::WindowTracker::new();

            // Resolve the local app data directory (machine-specific, never roams).
            // Falls back to CWD so dev builds with no installation still work.
            let app_data_dir = app
                .path()
                .navisual_data_dir()
                .unwrap_or_else(|_| PathBuf::from("."));
            std::fs::create_dir_all(&app_data_dir).ok();
            if let Some(dir) = isolated_data_dir() {
                // The line that says this run cannot touch the installed app's data.
                log::info!("[data] isolated data folder: {} (NAVISUAL_DATA_DIR)", dir.display());
            }
            // One-time migration: move files written to Roaming AppData before v0.5.24.
            if let (None, Ok(old_roaming)) = (isolated_data_dir(), app.path().app_data_dir()) {
                migrate_roaming_to_local(&old_roaming, &app_data_dir);
            }
            cleanup_old_debug_artifacts(&app_data_dir);
            let env_path = app_data_dir.join(".env");
            // One-time (per key) migration: any plaintext BYOK key still in .env
            // moves into the Windows Credential Manager, its line replaced by the
            // sentinel. Runs BEFORE Config::load so the very first load already
            // resolves through the vault. A hand-pasted raw key keeps working —
            // it just gets migrated here on the next launch.
            migrate_env_secrets_to_credvault(&env_path);

            // Init AI Router
            let config = Config::load(Some(&env_path));
            // Apply configured TTS voice (if set) now that config is loaded.
            if !config.tts_voice.is_empty() {
                tts.set_voice(config.tts_voice.clone());
            }
            let cost_tracker = CostTracker::new(Some(app_data_dir.join("usage.json")));
            let session_manager = SessionManager::new(app_data_dir.join("sessions"));
            // History is bounded from launch one: the corpus accumulated unbounded
            // before this existed, and the first prune archives rather than deletes.
            session_manager.prune(SESSION_HISTORY_KEEP);
            let supabase_session_path = app_data_dir.join("supabase_session.json");

            // A session written before the tokens moved into the Credential Manager is
            // rewritten here, so the plaintext window is one launch at most — the same
            // shape as `migrate_env_secrets` does for BYOK keys.
            server::migrate_session_to_vault(&supabase_session_path);

            // Load the Supabase session from disk so account identity survives
            // restarts — regardless of which AI provider is active.
            let initial_session = server::load_session(&supabase_session_path);

            let router = AiRouter::new(
                config,
                cost_tracker,
                session_manager,
                Some(supabase_session_path.clone()),
            );
            log::info!("AiRouter ready (provider: {})", router.config.api_provider);

            // Nav-Packs: user packs (writable app-data dir) shadow bundled packs (Tauri
            // resource). Both dirs are optional — a missing dir just yields fewer packs.
            let user_packs_dir = app_data_dir.join("packs");
            // Bundled packs live in the Tauri resource dir for a release build. In debug
            // (`tauri dev`) read them straight from the source tree instead: Tauri only re-copies
            // resources on a rebuild, so a pack-data-only edit wouldn't otherwise appear until the
            // next Rust rebuild. `CARGO_MANIFEST_DIR` is `src-tauri/`, baked at compile time.
            let bundled_packs_dir = if cfg!(debug_assertions) {
                Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packs"))
            } else {
                app.path().resource_dir().ok().map(|r| r.join("packs"))
            };
            let packs = packs::PackRegistry::load(
                Some(user_packs_dir.as_path()),
                bundled_packs_dir.as_deref(),
            );
            let learned = if router.config.learned_notes {
                packs::learn::Learned::load(user_packs_dir.join("learned"))
            } else {
                packs::learn::Learned::disabled(user_packs_dir.join("learned"))
            };

            handle.manage(AppState {
                ai_router: tokio::sync::Mutex::new(router),
                guidance: parking_lot::Mutex::new(GuidanceState::default()),
                tts,
                tracker,
                last_overlay: parking_lot::Mutex::new(None),
                env_path,
                supabase_session_path,
                supabase_session: tokio::sync::Mutex::new(initial_session),
                screen_sig: parking_lot::Mutex::new(None),
                chat_full_jpegs: parking_lot::Mutex::new(std::collections::VecDeque::new()),
                packs,
                learned: parking_lot::Mutex::new(learned),
                learned_click_gen: std::sync::atomic::AtomicU64::new(0),
                export: parking_lot::Mutex::new(session_export::ExportBuffer::new()),
                export_dest: parking_lot::Mutex::new(None),
                pasted_page: parking_lot::Mutex::new(None),
                video_cancel: Default::default(),
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the panel quits the whole app. Use app_handle().exit()
            // rather than std::process::exit() so Tauri can close all windows
            // (including the overlay) and WebView2 gets time to release its
            // user data folder lock — preventing the 30–40 s stale-lock delay
            // on the next launch.
            if window.label() == "panel" {
                if let tauri::WindowEvent::CloseRequested { .. } = event {
                    // chat_full_jpegs live only in process memory — exiting
                    // drops it. No disk files to clean up.
                    window.app_handle().exit(0);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            set_panel_mark,
            list_learned_guides,
            open_learned_guide,
            delete_learned_guide,
            ping_sidecar,
            sidecar_echo,
            capture_screen,
            capture_active_window,
            locate_a11y,
            locate_element,
            guide,
            tutorial_entry,
            paste_tutorial,
            drop_pasted_tutorial,
            pick_tutorial_file,
            browser_page_offer,
            read_open_page,
            attach_tutorial_file,
            watch_on_tutorial,
            cancel_video_read,
            drop_tutorial,
            choose_tutorial_part,
            tutorial_picture,
            next_step,
            retry_locate,
            send_correction,
            focus_target_window,
            check_screen_changed,
            clear_overlay,
            restore_overlay,
            get_shared_app_info,
            get_pack_starters,
            blender_addon_status,
            combos_held_elsewhere,
            log_hotkeys,
            log_voice,
            log_update,
            install_blender_addon,
            speak,
            get_settings,
            save_settings,
            get_default_settings,
            copy_text,
            list_ollama_models,
            get_usage,
            reset_usage,
            open_debug_folder,
            sign_in_anon,
            get_balance,
            get_session_status,
            start_google_oauth,
            cancel_google_oauth,
            create_checkout,
            send_email_code,
            resend_email_code,
            verify_email_code,
            sign_out,
            get_account_info,
            delete_account,
            submit_feedback,
            exit_for_update,
            is_packaged,
            is_dev_build,
            backend_ready,
            report_boot_timing,
            overlay_script_alive,
            list_target_windows,
            list_monitors,
            pin_target_window,
            pin_full_screen_target,
            flash_monitor,
            unpin_target_window,
            set_panel_border,
            set_clipboard_note,
            dock_panel,
            dock_fill,
            dock_is_intact,
            new_session,
            list_sessions,
            load_session,
            export_status,
            pick_export_folder,
            export_session,
            list_tts_voices,
            get_chat_full_screenshot,
            session_frame,
            export_sessions_html,
            open_session_file,
            session_keep_count,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
