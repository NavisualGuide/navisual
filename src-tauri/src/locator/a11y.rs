//! Windows UI Automation element locator — port of the v0.3
//! `src/locator/a11y_engine.py` with the same matching semantics:
//!
//! - Unicode dash normalisation so "A — B" matches "A - B".
//! - Case-insensitive name match anchored with `^[\W_]*<target>[\W_]*$` so
//!   "← my claims" matches target "my claims" but "Insert Space" does NOT
//!   match target "insert".
//! - Optional role filter mapped from our schema (`button`, `tab`, `link`…)
//!   to UIA `ControlType`.
//! - Reject container/window roles (`Window`, `TitleBar`, `Pane`) even when
//!   their name happens to contain the target substring.
//! - If the foreground window belongs to AI Navigator itself (e.g. the user
//!   just clicked our Next button), walk the desktop's top-level windows
//!   and search each one that belongs to a different process.
//! - Reject elements with obviously bogus coordinates (|x|,|y| > 10 000 px).

use super::trace::{A11yCandidate, A11yTrace, BboxProbe};
use super::LocateResult;
use crate::capture::Rect;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use regex::Regex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use uiautomation::controls::ControlType;
use uiautomation::core::UICondition;
use uiautomation::types::{Point, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::Foundation::{FALSE, HWND, LPARAM, RECT, TRUE};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetAncestor, GetForegroundWindow, GetTopWindow, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WindowFromPoint,
    GA_ROOT,
    GWL_STYLE, GW_CHILD, GW_HWNDNEXT, GW_OWNER, WS_CAPTION, WS_POPUP,
};

/// Chromium/Electron windows build their UIA tree lazily; on a 0-candidate first pass
/// we wait this long before walking again (the first query wakes the build).
const CHROMIUM_RETRY_DELAY_MS: u64 = 250;

/// True when `hwnd_raw`'s window is a Chromium/Electron host (`Chrome_WidgetWin_1`) —
/// these build their UIA tree lazily, so a 0-candidate first pass is worth retrying.
pub(crate) fn window_class_is_chromium(hwnd_raw: usize) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    if class_is_chromium(hwnd) {
        return true;
    }
    // WebView2 hybrids (new Outlook "olk", Teams 2.0, Tauri apps) host Chromium
    // in a CHILD window while the top-level class and UIA FrameworkId both read
    // as native (Win32/XAML) — so a top-level-only check misroutes them to the
    // Eager path and they never get primed/kept-warm. Verified on new Outlook:
    // child classes include Chrome_WidgetWin_0/1.
    has_chromium_child(hwnd)
}

fn class_is_chromium(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    unsafe {
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut buf);
        n > 0 && String::from_utf16_lossy(&buf[..n as usize]).starts_with("Chrome_WidgetWin")
    }
}

fn has_chromium_child(hwnd: HWND) -> bool {
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let found = &mut *(lparam.0 as *mut bool);
        if class_is_chromium(hwnd) {
            *found = true;
            return FALSE; // stop enumeration
        }
        TRUE
    }
    let mut found = false;
    unsafe {
        // EnumChildWindows walks ALL descendants, not just direct children.
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(callback),
            LPARAM(&mut found as *mut bool as isize),
        );
    }
    found
}

/// UI framework of the target window, which decides the locate strategy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Framework {
    /// Chromium/Electron/Edge — lazy a11y tree → prime + a single cached deep find.
    Chrome,
    /// WPF / WinForms / WinUI / Win32 — eager tree → the standard matcher + manual walk.
    Eager,
    /// Unknown framework — treated like `Eager` (no prime).
    Other,
}

/// Classify the target window's framework via the Chromium window class (fast, catches
/// Electron/Chrome/Edge) then UIA `FrameworkId` (catches eager frameworks so we can skip
/// priming). Used to route the locate and gate the prime.
fn framework_of(automation: &UIAutomation, hwnd_raw: usize) -> Framework {
    if hwnd_raw == 0 {
        return Framework::Other;
    }
    if window_class_is_chromium(hwnd_raw) {
        return Framework::Chrome;
    }
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let fid = automation
        .element_from_handle(hwnd.into())
        .ok()
        .and_then(|el| el.get_framework_id().ok())
        .unwrap_or_default();
    match fid.as_str() {
        "Chrome" => Framework::Chrome,
        "WPF" | "WinForm" | "Win32" | "XAML" | "DirectUI" => Framework::Eager,
        _ => Framework::Other,
    }
}

/// Map our schema roles → UIA ControlType. `None` means "any role".
fn role_to_control_type(role: &str) -> Option<ControlType> {
    match role.to_ascii_lowercase().as_str() {
        "button" => Some(ControlType::Button),
        // TabItem covers classic WinForms/WPF tabs; ListItem covers WinUI
        // NavigationView items (Task Manager, Settings, etc.). Returning None
        // lets Pass 2 handle the ambiguity rather than blocking on the wrong type.
        "tab" => None,
        "link" => Some(ControlType::Hyperlink),
        "textbox" => Some(ControlType::Edit),
        "menuitem" => Some(ControlType::MenuItem),
        "checkbox" => Some(ControlType::CheckBox),
        "radio" => Some(ControlType::RadioButton),
        "combobox" => Some(ControlType::ComboBox),
        "slider" => Some(ControlType::Slider),
        "image" => Some(ControlType::Image),
        "heading" => Some(ControlType::Text),
        _ => None,
    }
}

/// Unicode dashes apps embed in accessible names (em-dash, en-dash, figure
/// dash, box-drawing horizontal, minus sign, hyphen…).
const DASH_CHARS: &[char] = &[
    '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}', '\u{2500}',
];

fn norm_dashes(s: &str) -> String {
    s.chars()
        .map(|c| if DASH_CHARS.contains(&c) { '-' } else { c })
        .collect()
}

/// Whether two (x, y, w, h) rects overlap at all. Degenerate (zero/negative-extent)
/// rects overlap nothing. Used by the off-window candidate filter in `find_element`.
fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    aw > 0 && ah > 0 && bw > 0 && bh > 0 && ax < bx + bw && ax + aw > bx && ay < by + bh && ay + ah > by
}

/// Strip a trailing keyboard accelerator / mnemonic that menus append to the accessible name —
/// `"Playback Alt+I"` → `"Playback"`, `"Save\tCtrl+S"` → `"Save"`, `"文件(&F)"` → `"文件"`. Many
/// Win32/Qt menu bars expose the shortcut as part of the UIA Name, which defeats the anchored
/// `^target$` match (VLC's menu bar, confirmed via Accessibility Insights). Conservative: requires
/// a real modifier+key or a `(&X)` mnemonic so ordinary labels are never truncated.
fn strip_accelerator(s: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(?:[\s\u{00a0}]+(?:alt|ctrl|shift|win|cmd|meta)\+\S+|\s*\(&\w\))\s*$")
            .unwrap()
    });
    re.replace(s, "").trim().to_string()
}

/// Strip ONE trailing parenthesized suffix from an accessible name —
/// `"Auto (Bridge View)"` → `"Auto"`. Adobe's custom toolkit (Lightroom,
/// Photoshop family) suffixes every exposed element name with its view class,
/// which defeats the anchored `^target$` match. Conservative: only a trailing
/// `( … )` group is removed, so names with internal parens are untouched.
fn strip_paren_suffix(s: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\s*\([^()]*\)\s*$").unwrap());
    re.replace(s, "").trim().to_string()
}

/// Whether `target` leaves anything to anchor a UIA name match on.
///
/// Only false for a target that is empty once trimmed. A punctuation-only target
/// like `"..."` IS matchable — see the exact-match branch in [`build_name_regex`].
pub(crate) fn target_has_matchable_name(target: &str) -> bool {
    let (core, _) = super::strip_trailing_ellipsis(target);
    !core.trim().is_empty()
}

/// Build the anchored regex used for name matching.
/// `^[\W_]*<escaped_target>[\W_]*$`, case-insensitive.
///
/// **Punctuation-only targets get EXACT anchoring instead**, with no `[\W_]*`
/// padding. Those targets are real — File Explorer's toolbar overflow button is
/// labelled `"..."` — but the padded form is dangerous for them: the padding is
/// made of the same character class as the target, so `^[\W_]*\.\.\.[\W_]*$`
/// happily matches `"...."`, `". . ."` and other punctuation soup. Requiring the
/// name to equal the target keeps such a button findable while matching nothing
/// else.
///
/// Errors only when nothing is left to anchor on. That is unreachable via
/// `find_element` (which checks [`target_has_matchable_name`] first) and exists so
/// a future caller cannot rebuild a match-everything pattern by accident.
fn build_name_regex(target: &str, shell_scope: bool) -> Result<Regex> {
    // Truncated labels (model copied a clipped "…" name) become a prefix match:
    // UIA accessible names are never visually truncated, so anchoring with `$`
    // on the clipped text would never match the real full name.
    let (core, prefix) = super::strip_trailing_ellipsis(target);
    let target_norm = norm_dashes(&core.to_ascii_lowercase());
    if target_norm.trim().is_empty() {
        return Err(anyhow!(
            "target {target:?} leaves nothing to anchor on — a pattern built from it \
             would match every unnamed element in the tree"
        ));
    }
    let escaped = regex::escape(&target_norm);
    let has_word_char = target_norm.chars().any(|c| c.is_alphanumeric());
    let pattern = if prefix {
        format!(r"(?i)^[\W_]*{}", escaped)
    } else if shell_scope && has_word_char {
        // Shell surfaces label a control with its app name PLUS state: "Excel - 1
        // running window", "Microsoft Edge pinned". The `$`-anchored form below cannot
        // match any of them, so on an empty desktop the name pass was structurally
        // incapable of finding the one thing the user can click. Allow a separator and
        // anything after it -- which still refuses "Excelsior", because the character
        // right after the target has to be a non-word one.
        format!(r"(?i)^[\W_]*{}(?:[\W_].*)?$", escaped)
    } else if has_word_char {
        format!(r"(?i)^[\W_]*{}[\W_]*$", escaped)
    } else {
        // Punctuation-only: the usual padding is the same character class as the
        // target, so it would stop distinguishing the target from its neighbours.
        format!(r"(?i)^{escaped}$")
    };
    Regex::new(&pattern).context("compile name regex")
}

/// Container roles we never return even when their name substring-matches.
fn is_container_role(ct: ControlType) -> bool {
    matches!(
        ct,
        ControlType::Window | ControlType::TitleBar | ControlType::Pane
    )
}

/// Off-screen / bogus coordinate guard (minimised windows report ~-32000).
fn rect_is_onscreen(left: i32, top: i32) -> bool {
    left.abs() <= 10_000 && top.abs() <= 10_000
}

/// Interactive (clickable / focusable) control types — the probe accepts only these.
/// Mirrors `hit_test::is_interactive`.
fn is_interactive_ct(ct: ControlType) -> bool {
    matches!(
        ct,
        ControlType::Button
            | ControlType::Hyperlink
            | ControlType::MenuItem
            | ControlType::TabItem
            | ControlType::ListItem
            | ControlType::CheckBox
            | ControlType::RadioButton
            | ControlType::ComboBox
            | ControlType::SplitButton
            | ControlType::TreeItem
    )
}

/// Does the resolved control type satisfy the AI's requested role? Exact match, plus a lenient
/// "button" family — web UIs surface buttons inconsistently as Button / Hyperlink / SplitButton /
/// MenuItem. All other roles must match exactly (so a textbox request can't accept a button).
fn ct_family_matches(resolved: ControlType, want: ControlType) -> bool {
    resolved == want
        || (want == ControlType::Button
            && matches!(
                resolved,
                ControlType::Button
                    | ControlType::SplitButton
                    | ControlType::Hyperlink
                    | ControlType::MenuItem
            ))
}

/// True when `b`'s centre is outside `ai` expanded ±300% on each side (a 7× keep-box).
/// Mirrors the OCR ai-bbox filter — generous enough that a slightly-off bbox doesn't reject a
/// real match, but a stray same-named element across the screen is caught.
fn center_outside_expanded(b: Rect, ai: Rect) -> bool {
    let pad_x = ai.width as f32 * 3.0;
    let pad_y = ai.height as f32 * 3.0;
    let cx = b.x as f32 + b.width as f32 / 2.0;
    let cy = b.y as f32 + b.height as f32 / 2.0;
    cx < ai.x as f32 - pad_x
        || cx > (ai.x + ai.width as i32) as f32 + pad_x
        || cy < ai.y as f32 - pad_y
        || cy > (ai.y + ai.height as i32) as f32 + pad_y
}

/// The best name match is a static `Text` while the model asked for a control of a known type,
/// and the two boxes do not touch: the label is likely a heading or caption that happens to begin
/// with the control's name, and the control itself is at the model's box under another name.
fn label_apart_from_box(best: &LocateResult, desired_ct: Option<ControlType>, ai: Rect) -> bool {
    let b = best.bbox;
    let apart = b.x + b.width as i32 <= ai.x
        || ai.x + ai.width as i32 <= b.x
        || b.y + b.height as i32 <= ai.y
        || ai.y + ai.height as i32 <= b.y;
    desired_ct.is_some_and(|ct| ct != ControlType::Text) && best.role == "Text" && apart
}

/// The static text `label` is the state word of the control `hit` ("Off" beside a switch): the
/// control is named for the model's `nearby` label (equal once case, spaces and punctuation are
/// dropped, or one inside the other), that name is not the target itself, and the two sit side by
/// side on one line, no further apart than twice the label's height.
fn state_label_of(label: &LocateResult, hit: &LocateResult, nearby: Option<&str>, target: &str) -> bool {
    let squash = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let (Some(nearby), name) = (nearby.map(squash).filter(|n| n.chars().count() >= 3), squash(&hit.name)) else {
        return false;
    };
    if name.chars().count() < 3 || nearby == squash(target) {
        return false;
    }
    if !(name == nearby || name.contains(&nearby) || nearby.contains(&name)) {
        return false;
    }
    let (a, b) = (label.bbox, hit.bbox);
    let (acy, bcy) = (a.y + a.height as i32 / 2, b.y + b.height as i32 / 2);
    let same_line = (acy - bcy).abs() <= a.height.max(b.height) as i32 / 2;
    let gap = (a.x.max(b.x) - (a.x + a.width as i32).min(b.x + b.width as i32)).max(0);
    same_line && gap <= 2 * a.height.max(10) as i32
}

/// Find a Button inside a composite item (the close X is a child of a browser TabItem, not
/// reachable by walking up from a point on the tab body). Returns the first Button descendant,
/// preferring one whose name mentions "close". Control-type id 50000 = Button.
fn find_button_descendant(automation: &UIAutomation, parent: &UIElement) -> Option<UIElement> {
    let cond = automation
        .create_property_condition(UIProperty::ControlType, Variant::from(50000i32), None)
        .ok()?;
    let buttons = parent.find_all(TreeScope::Descendants, &cond).ok()?;
    let mut first: Option<UIElement> = None;
    for b in buttons {
        if b.get_name()
            .map(|n| n.to_ascii_lowercase().contains("close"))
            .unwrap_or(false)
        {
            return Some(b);
        }
        if first.is_none() {
            first = Some(b);
        }
    }
    first
}

/// AI-bbox hit-test probe — the name-agnostic fallback. `ElementFromPoint` is a *spatial*
/// query: it reaches on-screen controls the role-family `find_all` can miss (a browser tab's
/// close button) and sidesteps name mismatches (Chrome names it "Close", the AI said "Close
/// tab"). The bbox is NOT trusted blindly — we VERIFY the element it lands on: walk up to the
/// nearest interactive control, then accept only if its role matches the AI's requested family
/// and its rect is control-sized (≤ 20× the bbox area, on-screen). A bad bbox lands on the
/// wrong thing / a container and is rejected → no pointer (the safe outcome).
/// Whether the element the AI-bbox probe resolved may stand for `target` by name.
///
/// The probe verifies role and size, which is what lets it find a control whose accessible name
/// differs from what the model wrote -- an unnamed button, a glyph target such as "..." for "More
/// options". It is also what let it accept the wrong control whenever the model's box landed on
/// a neighbour of the same role. So: an element with no name, or a target with no letter or digit
/// (a glyph), cannot be judged by name and passes; a named element must share a word with the
/// target -- for text with Chinese, Japanese or Korean in it, which does not separate words with
/// spaces, one must contain the other once spaces are dropped ("确 定" is "确定").
///
/// Measured on the founder's locate log, 2026-10-11: of 20 accepted probes, 4 pointed at the
/// wrong control -- "OK" -> "End of Quick Access - Screenshots", "云服务器 ECS" -> "轻量应用服务器
/// SAS…", taskbar "Excel" -> "Word", "Format" -> "File" -- and those 4 are exactly what this
/// refuses; the 16 others, unnamed buttons and glyphs among them, still pass.
fn probe_name_agrees(target: &str, resolved: Option<&str>) -> bool {
    let Some(name) = resolved.map(str::trim).filter(|n| !n.is_empty()) else {
        return true;
    };
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let target_words = words(target);
    if target_words.is_empty() {
        return true;
    }
    let name_words = words(name);
    if target_words.iter().any(|w| name_words.contains(w)) {
        return true;
    }
    let cjk = |s: &str| {
        s.chars().any(|c| {
            matches!(c as u32, 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF)
        })
    };
    if cjk(target) || cjk(name) {
        let squash = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
        let (t, n) = (squash(target), squash(name));
        return t.chars().count() >= 2 && n.chars().count() >= 2 && (n.contains(&t) || t.contains(&n));
    }
    false
}

/// Refuse a probe hit whose name does not agree with the target, and say so in the trace.
fn probe_by_name(
    hit: Option<LocateResult>,
    probe: &mut BboxProbe,
    target_text: &str,
) -> Option<LocateResult> {
    let hit = hit?;
    if probe_name_agrees(target_text, probe.resolved_name.as_deref()) {
        return Some(hit);
    }
    probe.accepted = false;
    probe.detail = format!(
        "refused: resolved {:?}, which shares no word with {target_text:?} (rule 14)",
        probe.resolved_name.as_deref().unwrap_or("")
    );
    log::info!("[a11y] bbox probe refused: {}", probe.detail);
    None
}

fn ai_bbox_probe(
    automation: &UIAutomation,
    ai_bbox: Rect,
    desired_ct: Option<ControlType>,
) -> (Option<LocateResult>, BboxProbe) {
    let mut probe = BboxProbe {
        attempted: true,
        ..Default::default()
    };
    let cx = ai_bbox.x + ai_bbox.width as i32 / 2;
    let cy = ai_bbox.y + ai_bbox.height as i32 / 2;

    let Ok(mut el) = automation.element_from_point(Point::new(cx, cy)) else {
        probe.detail = "element_from_point failed".to_string();
        return (None, probe);
    };
    // The deepest element under the point is often a Text/Image run inside the control —
    // walk up to the first interactive ancestor, stopping at a container (Window/Pane).
    let walker = automation.get_control_view_walker().ok();
    let mut found_ct: Option<ControlType> = None;
    for _ in 0..4 {
        let Ok(ct) = el.get_control_type() else { break };
        if is_interactive_ct(ct) {
            found_ct = Some(ct);
            break;
        }
        if is_container_role(ct) {
            break; // reached a window/pane before any interactive ancestor
        }
        match walker.as_ref().and_then(|w| w.get_parent(&el).ok()) {
            Some(parent) => el = parent,
            None => break,
        }
    }

    let Some(mut ct) = found_ct else {
        probe.detail = "no interactive control under bbox".to_string();
        return (None, probe);
    };

    // Descend for a "close the tab" target. The AI asks for a `button` and points at the tab,
    // but the X is a *child* of the TabItem — ElementFromPoint on the tab body resolves the
    // TabItem, and the X is off to the side, so walking UP can't reach it. When we wanted a
    // Button but landed on a composite item (tab / list row / tree row), descend to a Button
    // inside it (Chrome's tab close button is a child Button named "Close").
    let mut descended = false;
    if desired_ct == Some(ControlType::Button)
        && matches!(
            ct,
            ControlType::TabItem | ControlType::ListItem | ControlType::TreeItem
        )
    {
        if let Some(btn) = find_button_descendant(automation, &el) {
            el = btn;
            ct = ControlType::Button;
            descended = true;
        }
    }

    probe.resolved_role = Some(format!("{ct:?}"));
    probe.resolved_name = el.get_name().ok().filter(|s| !s.is_empty());

    // Role-family validation: when the AI named a role, the resolved control must match it
    // (so a bbox that drifted onto the whole TabItem can't satisfy a "button" request).
    //
    // Composite-item exception for "button" targets: a tab / list row / tree row with NO
    // Button child (the descend above found none) is itself the clickable control —
    // icon-grid items (Krita brush presets, palette swatches, toolbox tools) are ListItems
    // that models universally call buttons. Live 2026-07-16: ListItem "686" at the trusted
    // 60×58 bbox WAS the requested brush preset, rejected only on "ListItem ≠ Button".
    // Safety here comes from the bbox-trust gate + interactivity + the size guard below —
    // not exact role equality (the probe is name-agnostic by design for the same reason);
    // and a wrong accept is now recoverable free via the B5 local retry, which vetoes it.
    let composite_as_button = desired_ct == Some(ControlType::Button)
        && matches!(
            ct,
            ControlType::TabItem | ControlType::ListItem | ControlType::TreeItem
        );
    // A Windows switch (WinUI ToggleSwitch) is a Button that toggles, and models call it a
    // checkbox: Settings > Night light, 2026-12-12, "role mismatch: Button ≠ CheckBox" on the
    // Schedule night light switch the model had boxed. Only a Button that answers the toggle
    // pattern counts, so a plain button beside a checkbox still does not.
    let toggle_as_checkbox = desired_ct == Some(ControlType::CheckBox)
        && ct == ControlType::Button
        && el
            .get_pattern::<uiautomation::patterns::UITogglePattern>()
            .and_then(|p| p.get_toggle_state())
            .is_ok();
    if let Some(want) = desired_ct {
        if !ct_family_matches(ct, want) && !composite_as_button && !toggle_as_checkbox {
            probe.detail = format!("role mismatch: {ct:?} ≠ {want:?}");
            return (None, probe);
        }
    }

    let Ok(rect) = el.get_bounding_rectangle() else {
        probe.detail = "element has no rect".to_string();
        return (None, probe);
    };
    let (left, top) = (rect.get_left(), rect.get_top());
    let (w, h) = (rect.get_width().max(0) as u32, rect.get_height().max(0) as u32);
    if w == 0 || h == 0 || !rect_is_onscreen(left, top) {
        probe.detail = "element rect off-screen/empty".to_string();
        return (None, probe);
    }
    // Size guard: a real control is ~bbox-sized; a far larger rect means the probe walked up
    // into a container (or landed on a big element the AI didn't mean).
    let bbox_area = (ai_bbox.width.max(1) as u64) * (ai_bbox.height.max(1) as u64);
    if (w as u64) * (h as u64) > bbox_area.saturating_mul(20) {
        probe.detail = format!(
            "rect too large ({w}×{h} vs bbox {}×{})",
            ai_bbox.width, ai_bbox.height
        );
        return (None, probe);
    }

    probe.accepted = true;
    probe.detail = if descended {
        "accepted (descended item → close Button)".to_string()
    } else if composite_as_button {
        format!("accepted (composite {ct:?} as the button-role target)")
    } else if toggle_as_checkbox {
        "accepted (a Button that toggles, as the checkbox-role target)".to_string()
    } else {
        "accepted".to_string()
    };
    let result = LocateResult {
        bbox: Rect {
            x: left,
            y: top,
            width: w,
            height: h,
        },
        name: probe.resolved_name.clone().unwrap_or_default(),
        role: format!("{ct:?}"),
        confidence: 1.0,
    };
    (Some(result), probe)
}

// ---------------------------------------------------------------------------
// S.1 / S.3 — Structured-Context Locator (v0.7 Workstream S)
// ---------------------------------------------------------------------------

/// S.1 cap: more surviving elements than this → the whole block is skipped, never
/// truncated (Decision 4 — a partial list biases the model toward "the answer must
/// be in here"). Raised from 80 (2026-07-05): a live VS Code window with a busy
/// Explorer tree + an extension side panel measured 125 qualifying elements at
/// ~$0.001/request extra cost even at 2-3x that — token cost is negligible here,
/// so the cap is sized for real-world headroom, not budget.
/// Raised 200 → 300 (2026-07-15): a live Jira session in Chrome measured 209–213
/// qualifying elements with an issue-detail + share dialog open (147–165 on normal
/// board views) — 4 over-cap skips, each falling back to A11y. Complex SPA dialogs
/// are exactly where Selection helps most, and the enumeration TIME was fine
/// (~100–400 ms; the budget bounds that separately) — only the token cap fired.
/// Worst-case prompt add at 300 ≈ +1–1.2k tokens, still dwarfed by the screenshot.
pub const CONTEXT_ELEMENTS_CAP: usize = 300;
/// Below this many filtered elements, the bulk result is treated as implausible and the
/// materialising walk rescue runs (see the rescue block in `enumerate_context_elements`).
/// From measurement: a lazy-state Word bulk-filters to 15–33 while the same window healthy
/// yields 139–148; VS Code runs ~101; a genuinely tiny window (Search host: 1) walks in
/// single-digit milliseconds, so a false trigger on small-but-honest windows costs nothing.
pub(crate) const CONTEXT_WALK_RESCUE_FLOOR: usize = 40;
/// S.1 hard budget; exceeded → skip the block (the AI call proceeds without it).
/// Raised 300→500 (2026-07-05, VS Code's raw query alone measured ~287 ms) then
/// 500→1000 (2026-07-06): a live SolidWorks session crept from ~400 ms early on to
/// 520/780 ms later as the FeatureManager tree grew with the design, tipping over
/// the 500 ms floor with no engine change — headroom against normal tree growth,
/// not a new failure mode. Still well under the multi-second AI call this precedes.
///
/// 1000→1500 (2026-08-15) — and this value is now the ONLY one; the separate, larger
/// Excel budget is folded in here. The reason is **variance, not tree size**. Word was
/// gating itself out of Structured-Context, and the same query against the same window,
/// seconds apart in one session, measured **388 / 445 / 3,087 ms** — an 8× spread with
/// no input change at all. The tree itself is stable and unremarkable: ~200 control-view
/// elements, of which the ribbon is 118 **and identical across documents**; the document
/// surface (`_WwF`) contributes only 10–27 (five `page`, five `edit`, one `document`,
/// scrollbars) because Word exposes body text through `TextPattern` on one element rather
/// than as a per-paragraph subtree. So the driver is a provider that is *occasionally*
/// very slow, not one that is *persistently* slow, and a tight budget simply converts
/// those unlucky draws into permanent session-level gating (two strikes).
///
/// Excel already ran at 1500 ms, so unifying both widens Word's margin and deletes an
/// app-identity special case, which is the direction this module is supposed to move in
/// (see `context_window_is_slow`). The downside is bounded and paid only by windows that
/// were going to fall through anyway: at most ~500 ms more, against an AI call measured
/// at ~3.2 s to first token.
///
/// **Do not read this as "Word is fixed".** Measured through *this* code path
/// (`context_budget_headroom_live`, 40 sequential runs on a real Word window): an element
/// block is produced **19 of 40 times at 1500 ms**, against ~14 of 40 at the old 1000 ms.
/// The raise roughly +35 %'d availability; it did not buy full coverage, and 6 consecutive
/// over-budget runs were observed, which is more than enough to trip the two-strike gate in
/// a live session. Raising further is not the answer either — the distribution is bimodal
/// with a gap around 1.5–2.1 s, so 1500 already sits near the natural split and the next
/// meaningful threshold is ~4 s, which no request can afford up front. **The real fix is
/// the snapshot cache** (plan item 0c): at ~47 % per-attempt success, one success cached
/// covers the rest of the session, and pre-warming at pin time hides the slow mode entirely.
///
/// Historical note, because it misled this investigation: the in-app figures previously
/// cited for Word ("344–749 ms, median 493") were **survivorship-biased**. They came from
/// the success-only log line, so every slow run was invisible by construction — which is
/// exactly why Word looked like it had modest headroom when it actually spends about half
/// its attempts past any affordable budget.
///
/// Note for anyone tempted to shrink the *result* instead: a control-type filter does not
/// help. Measured, whole-window: filtering to the 12 interactive types returned **70 % of
/// the elements for 99 % of the time** — UIA walks the entire raw tree to evaluate the
/// condition, so a filter shrinks the answer and never the walk. Only pruning a subtree
/// cuts real cost, and the only prunable subtree here (`_WwF`) is worth 50–90 ms.
///
/// This bound is *advisory only* for the general (non-Excel) bulk path below — it's
/// checked after `find_all_build_cache` already returned, so it can decide to keep or
/// discard a result but can never cut the underlying blocking COM call short (Lightroom
/// Classic measured 2.2-5.7s here regardless of this value; see `context_window_is_slow`
/// for the mechanism that actually bounds wall-clock wait time).
pub(crate) const CONTEXT_BUDGET_MS: u128 = 1500;

/// S.1 adaptive skip — windows whose enumeration has already proven itself unproductive
/// this session. Deliberately identity-agnostic: no window class, no app name, no
/// executable check. It reacts only to *observed behaviour* (did the bulk query finish in
/// time on this specific window), so it automatically covers any app with this pathology —
/// discovered or not — and can't be broken by a vendor renaming a window class out from
/// under a hardcoded check the way `is_excel`/`EXCEL_MAIN_WINDOW_CLASS` could be.
///
/// Root cause this exists for (2026-07-07, Lightroom Classic): its ~370 UIA nodes are all
/// `Pane`/`IsControlElement=false` (confirmed live), so `find_all_build_cache`'s control-view
/// filter can only ever return empty — but the underlying COM enumeration still has to
/// physically walk the whole raw tree to determine that, so the cost (2.2-5.7s measured)
/// scales with tree size even though the result never does. Raising `CONTEXT_BUDGET_MS`
/// doesn't help this case (see its doc comment) since the call itself can't be shortened,
/// only abandoned — which is exactly what the timeout in `enumerate_context_snapshot_bounded`
/// (lib.rs) does, recording the outcome here.
static CONTEXT_SLOW_WINDOWS: OnceLock<Mutex<HashMap<usize, SlowWindow>>> = OnceLock::new();

/// Enumerations that are still executing, keyed by window. `true` = a call we already stopped
/// waiting for is **still running**.
///
/// Abandoning a call does not stop it — COM calls cannot be cancelled, so a timed-out
/// enumeration keeps walking the tree on its own thread. **Measured 2026-08-15: three
/// in-flight enumerations make the next one 1.9× slower (415 ms → 790 ms), returning to
/// exactly baseline the moment they drain.** That is the cascade: one call exceeds the budget →
/// abandoned but still running → the next is slower because of it → also times out → two are
/// running → and so on, ending only when the process dies. Live this pinned Word at ~2,500 ms
/// (from ~225 ms) for days across app restarts; killing every Navisual process restored it
/// instantly, which is what identified it.
///
/// Refusing to start a new enumeration while one is outstanding breaks the loop at step two.
/// This matters MORE than the strike/backoff gate above, because that gate's probes were
/// themselves adding in-flight calls — feeding the thing they were probing.
static CONTEXT_INFLIGHT: OnceLock<Mutex<HashMap<usize, std::sync::Arc<std::sync::atomic::AtomicBool>>>> =
    OnceLock::new();

/// Clears the in-flight flag when the blocking call ACTUALLY returns — including on panic,
/// hence a Drop guard rather than a store at the end of the closure. A flag stuck `true` would
/// disable enumeration for that window for the rest of the session.
pub(crate) struct DrainGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for DrainGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Is a previous enumeration for `hwnd` still executing?
pub(crate) fn context_is_inflight(hwnd: usize) -> bool {
    let cell = CONTEXT_INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock()
        .get(&hwnd)
        .map(|f| f.load(std::sync::atomic::Ordering::Acquire))
        .unwrap_or(false)
}

/// Mark an enumeration started. The returned guard must be moved INTO the blocking closure, so
/// the flag clears when the work really finishes — not when the caller gives up waiting.
pub(crate) fn context_begin_inflight(hwnd: usize) -> DrainGuard {
    let cell = CONTEXT_INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cell.lock();
    let flag = map
        .entry(hwnd)
        .or_insert_with(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))
        .clone();
    flag.store(true, std::sync::atomic::Ordering::Release);
    DrainGuard(flag)
}

/// Per-window skip state. Was a bare strike count until 2026-08-12, when the count alone
/// proved to be a **one-way door**: `enumerate_context_snapshot_bounded` returns early on a
/// slow window *before* it can reach `context_window_mark_fast`, so a window that timed out
/// twice was never measured again and could therefore never be un-marked. Measured
/// consequence on Word (locator-testing.md §II, 2026-08-11 human session): locates went from
/// 5-52 ms `hit_selection` to 2426-5969 ms with a miss, silently, for the whole session —
/// while the *same* Word ran healthy in the session before and after.
///
/// **A strike now means "produced nothing usable", NOT "was slow" (2026-08-15).** The two were
/// conflated because a timeout was the trigger, and once the snapshot cache landed that became
/// actively harmful: Word produces 147 elements every time and merely takes 452-3,731 ms to do
/// it, so two slow-but-successful calls gated it — and being gated then blocked the very
/// enumeration the cache needed to refill, so a single `hit_selection` was followed by nothing
/// at all (reported from a live session). Meanwhile the case this gate actually exists for,
/// Lightroom Classic, is unproductive by construction: its ~370 nodes are all `Pane`, so the
/// control-view filter can only ever return empty however long it runs.
///
/// So the decision moved to where the outcome is known — the blocking closure in
/// `enumerate_context_snapshot_bounded`, which runs to completion even when its caller has
/// given up waiting. Productive clears the strikes, unproductive adds one, and a timeout on
/// its own says nothing either way. Slow-but-productive is precisely what the cache absorbs.
#[derive(Default, Clone, Copy)]
struct SlowWindow {
    /// Consecutive *unproductive* completions. At/above `CONTEXT_SLOW_THRESHOLD` the window
    /// is gated. (Was consecutive timeouts until 2026-08-15 — see the type docs.)
    strikes: u32,
    /// Requests skipped since the last probe was allowed through.
    skipped: u32,
    /// Skips to wait before letting the next probe through; doubles on each failed probe.
    backoff: u32,
}

/// Consecutive timeouts required before a window is gated. Kept above 1 so a single
/// transient blip (a GC pause, a disk hiccup) on an otherwise-fine window can't gate it —
/// Lightroom Classic timed out 5/5 times by a wide margin (2.2-5.7s vs a 1s budget), so a
/// threshold of 2 still catches the real case almost immediately.
const CONTEXT_SLOW_THRESHOLD: u32 = 2;
/// Skips before the first probe once a window is gated. Small, so a transiently-slow window
/// (Word) rejoins the fast path within a few requests instead of losing the session.
const CONTEXT_PROBE_BACKOFF_START: u32 = 4;
/// Ceiling on the doubling. At 64 a permanently-dead window (Lightroom's all-`Pane` tree)
/// costs ~6 probe timeouts across a 200-request session — the deliberate price of never
/// writing off a window that might recover.
const CONTEXT_PROBE_BACKOFF_MAX: u32 = 64;

/// What to do about `hwnd` on this request.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum ContextGate {
    /// Not gated — enumerate normally.
    Enumerate,
    /// Gated, but this request is the periodic canary; enumerate and let the result decide.
    Probe,
    /// Gated; skip. `next_probe_in` requests remain until the next canary.
    Skip { next_probe_in: u32 },
}

/// Decide whether to enumerate `hwnd`. **Mutating** — a `Skip` advances the probe counter,
/// so this must be called exactly once per request.
pub(crate) fn context_window_gate(hwnd: usize) -> ContextGate {
    let cell = CONTEXT_SLOW_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cell.lock();
    let Some(st) = map.get_mut(&hwnd) else {
        return ContextGate::Enumerate;
    };
    if st.strikes < CONTEXT_SLOW_THRESHOLD {
        return ContextGate::Enumerate;
    }
    st.skipped += 1;
    if st.skipped >= st.backoff {
        st.skipped = 0;
        ContextGate::Probe
    } else {
        ContextGate::Skip {
            next_probe_in: st.backoff.saturating_sub(st.skipped),
        }
    }
}

/// Record that enumeration against `hwnd` didn't finish inside the wait budget.
pub(crate) fn context_window_mark_slow(hwnd: usize) {
    let cell = CONTEXT_SLOW_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cell.lock();
    let st = map.entry(hwnd).or_insert_with(|| SlowWindow {
        backoff: CONTEXT_PROBE_BACKOFF_START,
        ..Default::default()
    });
    st.strikes += 1;
    if st.strikes > CONTEXT_SLOW_THRESHOLD {
        // A failed *probe* (not one of the initial strikes) — back off further.
        st.backoff = (st.backoff.saturating_mul(2)).min(CONTEXT_PROBE_BACKOFF_MAX);
    }
}

/// Record that enumeration against `hwnd` completed within budget, clearing any prior
/// strikes — a window that's fast now shouldn't stay penalised by an old, unrelated blip.
/// This is also what a successful probe calls, which is the whole recovery path; it further
/// self-heals the latent `HWND`-reuse case, where Windows recycles a handle value and a new
/// window inherits a dead one's strikes.
pub(crate) fn context_window_mark_fast(hwnd: usize) {
    let cell = CONTEXT_SLOW_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()));
    cell.lock().remove(&hwnd);
}

/// Interactive control types enumerated for the Structured-Context list — the
/// CLICKABLE family from `role_control_type_ids` plus Edit/Slider (inputs a "textbox"/
/// "slider" target selects). Deliberately excludes bulk Text/Pane — they're what
/// blows the cap (S.1).
const CONTEXT_CT_IDS: &[i32] = &[
    50000, // Button
    50019, // TabItem
    50007, // ListItem
    50011, // MenuItem
    50005, // Hyperlink
    50004, // Edit
    50003, // ComboBox
    50002, // CheckBox
    50013, // RadioButton
    50015, // Slider
    50031, // SplitButton
    50024, // TreeItem
];

/// The control types [`CONTEXT_CT_IDS`] enumerates — the walk-up stop set for the
/// live verification. `is_interactive_ct` plus Edit/Slider.
fn is_context_ct(ct: ControlType) -> bool {
    is_interactive_ct(ct) || matches!(ct, ControlType::Edit | ControlType::Slider)
}

/// Accessible name as the snapshot stores/compares it: trimmed, paren-suffix +
/// accelerator stripped (reuses the matcher's normalisers).
fn context_display_name(raw: &str) -> String {
    strip_accelerator(&strip_paren_suffix(raw.trim()))
}

/// S.3 role-family agreement between the live element and the snapshot entry. Exact
/// control type, or both within the lenient button family (web UIs surface buttons
/// inconsistently as Button/SplitButton/Hyperlink/MenuItem — mirrors `ct_family_matches`).
fn context_role_compatible(live: &str, snapshot: &str) -> bool {
    const BUTTON_FAMILY: &[&str] = &["Button", "SplitButton", "Hyperlink", "MenuItem"];
    live == snapshot || (BUTTON_FAMILY.contains(&live) && BUTTON_FAMILY.contains(&snapshot))
}

/// Excel's ribbon/scrollbar automation provider class — its own `FindAll(Descendants)`
/// never terminates correctly. Confirmed live 2026-07-06: sampled "Line up" instances at
/// array positions 0/15/30/45/60 (of 61 total) all shared one identical RuntimeId,
/// ClassName, rect, and zero children — not 61 real siblings, the same element returned 61
/// times. Word and OneNote expose the exact same `NetUI*`/`NUIScrollbar` framework classes
/// with zero duplication, so this is specific to Excel's scrollbar, not the shared Office
/// ribbon chrome.
///
/// It's worse than a single bad branch, though: the scrollbar pane's own container (a small
/// `NetUIHWNDElement`) contains ANOTHER copy of the same `[NUIScrollbar, NUIScrollbar,
/// XLCTL, ExcelGrid]` group nested inside itself — a self-referential structure, not a
/// fixed depth. So a plain `find_all(Descendants)` explodes to 1,200+ duplicate nodes and
/// blows the budget (1.8–4 s). [`excel_collect_candidates`] instead does a pruned collecting
/// walk: it skips the `NUIScrollbar` branch outright and stops recursing into any
/// (ClassName, rect) signature already visited (which breaks the self-nesting loop), while
/// collecting each context-type node as it goes.
pub(crate) const EXCEL_BROKEN_SCROLLBAR_CLASS: &str = "NUIScrollbar";
/// Excel's main window class (`XLMAIN`) — gates the workaround below to Excel specifically,
/// so every other app's enumeration takes the original single-bulk-search path, unchanged.
pub(crate) const EXCEL_MAIN_WINDOW_CLASS: &str = "XLMAIN";
/// The worksheet grid pane's class — a sibling of the broken scrollbar panes under `XLDESK`,
/// not their descendant. Its own children (incl. the sheet-tab strip) are only exposed via a
/// true `Descendants` traversal, not `Children` — see `excel_pruned_walk`.
pub(crate) const EXCEL_GRID_CLASS: &str = "ExcelGrid";
/// Safety bound on the collecting-walk depth, independent of the (class, rect) dedup (which
/// is what actually stops the self-nesting) — just prevents runaway recursion if some other,
/// truly-infinite pattern is ever found. Excel's real tree is < 8 deep.
pub(crate) const SCROLLBAR_SCAN_DEPTH: u32 = 12;
/// (ClassName, (left, top, width, height)) — a structural signature for the walk's dedup.
pub(crate) type ClassRectSignature = (String, (i32, i32, i32, i32));

/// Shared pruned walk for Excel: one cached round-trip per container
/// (`find_all_build_cache(Children)`), visiting every descendant self-inclusively while
/// pruning (a) the broken [`EXCEL_BROKEN_SCROLLBAR_CLASS`] branch and (b) any (ClassName,
/// rect) signature already visited (breaks the self-nested `NetUIHWNDElement` loop). The
/// requested `cache` rides along on every element `visit` receives, so callers read cached
/// props with zero further COM. Calls `visit(element, class_name)` for every surviving node
/// before recursing into it.
///
/// `ExcelGrid` gets a special case: it's a sibling of the broken scrollbar panes (not their
/// descendant, confirmed live), but its own children are only exposed via a true
/// `Descendants` COM traversal, not step-by-step `Children` queries — a plain `Children` walk
/// finds 0, silently missing content that lives inside it (e.g. the sheet-tab strip: Sheet1,
/// Add Sheet, Scroll Left/Right). Since `ExcelGrid` itself is outside the broken branch, one
/// bounded `find_all_build_cache(Descendants, gc, cache)` scoped to just that node is safe —
/// verified live (172 ms, no explosion). Pass `grid_cond: Some(cond)` to run that supplement
/// (each match also visited); `None` skips it (e.g. the cell adapter only needs the
/// `ExcelGrid` node itself, not what's inside it).
///
/// `pub(crate)` so both the Structured-Context enumeration (this module) and the Excel cell
/// adapter (`adapters::excel`) share the exact same pruning — they hit the identical
/// broken-scrollbar problem via their own tree walks, and duplicating this logic in two
/// places would only need to drift out of sync once to reintroduce the bug in one of them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn excel_pruned_walk(
    el: &UIElement,
    depth_budget: u32,
    true_cond: &UICondition,
    grid_cond: Option<&UICondition>,
    cache: &uiautomation::core::UICacheRequest,
    seen: &mut std::collections::HashSet<ClassRectSignature>,
    deadline: Instant,
    visit: &mut impl FnMut(&UIElement, &str),
) {
    if depth_budget == 0 || Instant::now() >= deadline {
        return;
    }
    let Ok(children) = el.find_all_build_cache(TreeScope::Children, true_cond, cache) else {
        return;
    };
    for child in children {
        let class_name = child.get_cached_classname().unwrap_or_default();
        if class_name == EXCEL_BROKEN_SCROLLBAR_CLASS {
            continue; // known-broken scrollbar — never recurse into it
        }
        if class_name == EXCEL_GRID_CLASS {
            if let Some(gc) = grid_cond {
                if let Ok(els) = child.find_all_build_cache(TreeScope::Descendants, gc, cache) {
                    for el in &els {
                        let cn = el.get_cached_classname().unwrap_or_default();
                        visit(el, &cn);
                    }
                }
            }
        }
        if let Ok(r) = child.get_cached_bounding_rectangle() {
            let key = (
                class_name.clone(),
                (r.get_left(), r.get_top(), r.get_width(), r.get_height()),
            );
            if !seen.insert(key) {
                continue; // same (class, rect) already visited — the self-nested repeat
            }
        }
        visit(&child, &class_name);
        excel_pruned_walk(
            &child,
            depth_budget - 1,
            true_cond,
            grid_cond,
            cache,
            seen,
            deadline,
            visit,
        );
    }
}

/// S.1 — enumerate the interactive, named, on-screen elements of `hwnd_raw`'s window
/// (+ its owned dialogs/popups) for the Structured-Context prompt block. One batched
/// `find_all_build_cache` per root over [`CONTEXT_CT_IDS`] (Decision 5 — the
/// `deep_role_match` machinery: native OR-condition, cached Name/ControlType/Rect/
/// IsOffscreen, zero per-element COM). `Err(reason)` ⇒ the caller skips the whole
/// block (never truncates): framework `Other` (Lightroom's all-Pane tree, Photoshop's
/// 1-node tree — exactly where the list would be empty/garbage), over-cap, over-budget,
/// or no roots. Rects are virtual-desktop physical pixels.
pub fn enumerate_context_elements(hwnd_raw: usize) -> Result<Vec<super::ContextElement>, String> {
    let started = Instant::now();
    if hwnd_raw == 0 {
        return Err("no target window".to_string());
    }
    let automation = UIAutomation::new().map_err(|e| format!("UIAutomation init: {e}"))?;
    let framework = framework_of(&automation, hwnd_raw);
    if framework == Framework::Other {
        return Err("framework Other".to_string());
    }

    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut win_rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut win_rect).map_err(|e| format!("GetWindowRect: {e}"))?;
    }
    let win_w = (win_rect.right - win_rect.left).max(1) as i64;
    let win_h = (win_rect.bottom - win_rect.top).max(1) as i64;

    // Roots: owned dialogs/popups first (the active interaction surface), then the
    // main window — the same root set `find_element` searches.
    let mut roots: Vec<UIElement> = Vec::new();
    unsafe {
        for popup in collect_owned_popups(hwnd) {
            roots.extend(popup_root_elements(&automation, popup));
        }
    }
    // The leading roots are popups; what they yield is marked `in_popup`.
    let popup_roots = roots.len();
    unsafe {
        if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
            if let Ok(el) = automation.element_from_handle(hwnd.into()) {
                roots.push(el);
            }
        }
    }
    if roots.is_empty() {
        return Err("no search roots".to_string());
    }

    // Excel's scrollbar provider makes a bulk `find_all(Descendants)` explode into 1,200+
    // duplicate nodes (see EXCEL_BROKEN_SCROLLBAR_CLASS) — detect it and use the pruned
    // collecting walk instead. Every other app keeps the fast bulk path. The budget is the
    // same for both since 2026-08-15 (see CONTEXT_BUDGET_MS): heavy trees are not an Excel
    // property, so they don't get an Excel-shaped exception.
    // Guard 1 of 2: would a bulk `FindAll(Descendants)` DETONATE on this window?
    //
    // This is the one surviving app-identity check in the enumeration path, and it is
    // irreducible with today's UIA API rather than a shortcut. Excel's broken `NUIScrollbar`
    // provider self-nests, so a bulk Descendants returns **23,320 duplicate NetUIRepeatButton
    // over 138 s** and zero useful elements. A bulk query is ONE uncancellable COM call that
    // yields nothing until it returns, so there is no way to try-and-abort: abandoning the wait
    // still leaves a 138-second thread holding the drain flag, which would starve the window for
    // over two minutes. Detecting it behaviourally would therefore require detonating first.
    //
    // Kept as a LIST, not an `is_excel` bool, so a newly-discovered detonator is one entry rather
    // than a new branch — and so the name says what the property is (bulk is unsafe here), not
    // which vendor happens to have it. Everything else in this module stays behavioural.
    const BULK_UNSAFE_CLASSES: &[&str] = &[EXCEL_MAIN_WINDOW_CLASS];
    let bulk_detonates = roots.iter().any(|r| {
        matches!(r.get_classname(), Ok(c) if BULK_UNSAFE_CLASSES.iter().any(|u| c == *u))
    });
    let budget_ms = CONTEXT_BUDGET_MS;

    let cond = {
        let mut cond = None;
        for &id in CONTEXT_CT_IDS {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .map_err(|e| format!("condition: {e}"))?;
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation
                    .create_or_condition(prev, c)
                    .map_err(|e| format!("or-condition: {e}"))?,
            });
        }
        cond.ok_or_else(|| "empty condition".to_string())?
    };
    let cache = automation
        .create_cache_request()
        .map_err(|e| format!("cache request: {e}"))?;
    let _ = cache.add_property(UIProperty::Name);
    let _ = cache.add_property(UIProperty::ControlType);
    let _ = cache.add_property(UIProperty::BoundingRectangle);
    let _ = cache.add_property(UIProperty::IsOffscreen);
    let _ = cache.add_property(UIProperty::ClassName); // for the Excel walk's dedup
    let _ = cache.add_property(UIProperty::IsEnabled); // greyed-out marker for the prompt
    // States for `ContextElement::state`; read only where the pattern is reported.
    for p in [
        UIProperty::ToggleToggleState,
        UIProperty::IsTogglePatternAvailable,
        UIProperty::SelectionItemIsSelected,
        UIProperty::IsSelectionItemPatternAvailable,
        UIProperty::ValueValue,
        UIProperty::IsValuePatternAvailable,
    ] {
        let _ = cache.add_property(p);
    }

    // ONE gather pipeline with two independent guards (restructured 2026-08-16). It used to be
    // two mutually-exclusive branches — "Excel walks INSTEAD, everyone else bulks" — and then
    // the walk rescue bolted a third case on top ("...and sometimes bulk ALSO walks"), which
    // made a simple thing read as a special case with an exception. There is really only:
    //
    //     candidates = bulk (unless the bulk query would detonate) + walk (if either guard says so)
    //
    // Both gathers yield the SAME 12 context control types through the SAME filter below, so
    // merging is safe by construction and the union is never worse than either half.
    let gather_started = Instant::now();
    let mut candidates: Vec<(UIElement, bool)> = Vec::new();
    if !bulk_detonates {
        for (i, root) in roots.iter().enumerate() {
            // A dead popup root must not kill the main window's list.
            if let Ok(els) = root.find_all_build_cache(TreeScope::Descendants, &cond, &cache) {
                candidates.extend(els.into_iter().map(|e| (e, i < popup_roots)));
            }
        }
    }
    let bulk_ms = gather_started.elapsed().as_millis();

    // NOTE (2026-08-15): there used to be a `budget exceeded → return Err` check right here.
    // It fired *after* the expensive COM enumeration had fully returned and `candidates` was
    // populated, and *before* the filter pass below — which is the microsecond part (cached
    // property reads, zero round trips, plus the dedup). So a 3,000 ms enumeration completed,
    // sat in hand, and was thrown away to save microseconds of filtering. It was also redundant
    // for its stated purpose: the real wall-clock bound on the *caller* is the outer
    // `tokio::time::timeout` in `enumerate_context_snapshot_bounded`, which this could never
    // shorten (one blocking COM call yields nothing until it returns).
    //
    // Now a completed enumeration always produces its elements. The caller decides whether it
    // still wants them — and if it has already given up waiting, it banks them in the snapshot
    // cache so the *next* request gets a list instead of nothing. `budget_ms` still bounds the
    // collecting walk above, which genuinely can stop early.
    let _ = budget_ms;

    // Single filter pass over the cached candidates (name / on-screen / geometry / dedup).
    // Expressed as a closure because the walk rescue below feeds a SECOND batch through the
    // identical filter, sharing the same dedup set and cap accounting.
    let mut out: Vec<super::ContextElement> = Vec::new();
    let mut seen: std::collections::HashSet<(String, (i32, i32, u32, u32))> =
        std::collections::HashSet::new();
    let mut total_qualifying: usize = 0;
    type SeenKey = (String, (i32, i32, u32, u32));
    let apply_filter = |el: &UIElement,
                        in_popup: bool,
                        out: &mut Vec<super::ContextElement>,
                        seen: &mut std::collections::HashSet<SeenKey>,
                        total_qualifying: &mut usize| {
        // Non-empty display name (a glyph-only control has nothing to select by).
        let Ok(raw_name) = el.get_cached_name() else {
            return;
        };
        let name = context_display_name(&raw_name);
        if name.is_empty() {
            return;
        }
        // On-screen: UIA's own flag (scrolled-out list items) + rect ∩ window.
        if el.is_cached_offscreen().unwrap_or(false) {
            return;
        }
        let Ok(ct) = el.get_cached_control_type() else {
            return;
        };
        let Ok(rect) = el.get_cached_bounding_rectangle() else {
            return;
        };
        let (left, top) = (rect.get_left(), rect.get_top());
        let (w, h) = (
            rect.get_width().max(0) as u32,
            rect.get_height().max(0) as u32,
        );
        if w == 0 || h == 0 || !rect_is_onscreen(left, top) {
            return;
        }
        if left + (w as i32) <= win_rect.left
            || left >= win_rect.right
            || top + (h as i32) <= win_rect.top
            || top >= win_rect.bottom
        {
            return;
        }
        // Control-sized: >90% of the window in either axis is a container.
        if (w as i64) * 10 > win_w * 9 || (h as i64) * 10 > win_h * 9 {
            return;
        }
        // Dedupe exact (name, rect) repeats (Chrome doubles names; the walk rescue re-visits
        // elements the bulk query already returned).
        if !seen.insert((name.clone(), (left, top, w, h))) {
            return;
        }
        // Keep counting past the cap (cheap — the candidates are already cached) so an
        // over-cap skip reports the true qualifying count, not just ">CAP". Stop building
        // `out` at the cap since an over-cap result is always discarded by the caller
        // (Decision 4 — skip the whole block, never truncate).
        *total_qualifying += 1;
        if out.len() < CONTEXT_ELEMENTS_CAP {
            out.push(super::ContextElement {
                id: out.len() as u32 + 1,
                name,
                role: format!("{ct:?}"),
                rect: Rect {
                    x: left,
                    y: top,
                    width: w,
                    height: h,
                },
                // Unreadable property → assume enabled: the marker is advisory, and
                // wrongly calling a live control "disabled" would steer the model away
                // from a valid target (the worse error of the two).
                enabled: el.is_cached_enabled().unwrap_or(true),
                state: cached_state(el, ct),
                in_popup,
            });
        }
    };
    for (el, in_popup) in &candidates {
        apply_filter(el, *in_popup, &mut out, &mut seen, &mut total_qualifying);
    }

    // Guard 2 of 2: run the materialising walk — either because bulk never ran, or because what
    // it returned is implausibly small.
    //
    // WHY A WALK MATERIALISES ANYTHING (2026-08-15, found live on Word): Word builds its UIA
    // tree per-subtree ON DEMAND. A bulk `FindAll` reads what is already built and materialises
    // nothing, so it returned 15–33 elements with the ribbon entirely absent while that ribbon
    // was fully painted on screen — yet Pass 1 A11y (which primes, retries, walks and
    // point-probes, all of which materialise what they touch) resolved those same ribbon
    // controls seconds later. That is exactly the "we have a11y info when grounding but never
    // sent it" asymmetry reported from live use. One children-scoped query per container forces
    // each level to materialise, which is the cure — and it also happens to be immune to Word's
    // exploded Navigation pane, whose ~11k phantom nodes exist only in the Descendants index and
    // are reachable by no parent→child path (see locator-testing.md item 0f).
    //
    // WHY BOTH, NOT EITHER: measured, they miss different things. On a lazy tree the walk
    // materialises unbuilt chrome that bulk cannot see; on a healthy tree bulk is a strict
    // superset (Word 122 vs 108) because the walk is depth-capped and misses built-but-deep
    // content. On Chromium the walk is nearly blind for the same reason (VS Code: bulk 70 names,
    // walk 3) — which is precisely why this is gated rather than unconditional.
    //
    // THE TRIGGER is behavioural and carries no app identity: an implausibly small filtered
    // result. A genuinely tiny window walks in single-digit milliseconds (Explorer: 12 ms), so a
    // false trigger costs nothing measurable.
    if bulk_detonates || out.len() < CONTEXT_WALK_RESCUE_FLOOR {
        if let Ok(true_cond) = automation.create_true_condition() {
            let before = out.len();
            let mut walk_seen: std::collections::HashSet<ClassRectSignature> =
                std::collections::HashSet::new();
            // A fresh budget slice, not the bulk pass's remainder: the walk is the productive
            // pass precisely when the bulk pass was slow, and the caller's wait is bounded by
            // the outer timeout regardless (an over-budget completion still banks its result).
            let deadline = Instant::now() + Duration::from_millis(budget_ms as u64);
            for (i, root) in roots.iter().enumerate() {
                let in_popup = i < popup_roots;
                // grid_cond: None DISABLES the ExcelGrid flat-Descendants escape hatch here
                // (audit 2026-07-13, confirmed by `excel_enum_histogram_live` against a live
                // 209-cell CSV). That hatch is a raw Descendants query on the ExcelGrid pane and
                // never prunes the broken scrollbar the way this walk's own body does, so it
                // re-detonates the very explosion this path exists to avoid. Cost: the sheet-tab
                // strip, reachable only through that hatch, drops out of the enumerated list — a
                // rare target that falls back to A11y/OCR, an acceptable trade for never
                // exploding. The Excel *adapter*'s find_grid keeps the hatch, because its
                // grid_cond targets one XLSpreadsheetGrid rather than the 12 context types and
                // therefore cannot collect the scrollbar's buttons.
                excel_pruned_walk(
                    root,
                    SCROLLBAR_SCAN_DEPTH,
                    &true_cond,
                    None,
                    &cache,
                    &mut walk_seen,
                    deadline,
                    &mut |el, _class_name| {
                        if matches!(el.get_cached_control_type(), Ok(ct) if is_context_ct(ct)) {
                            apply_filter(el, in_popup, &mut out, &mut seen, &mut total_qualifying);
                        }
                    },
                );
            }
            let why = if bulk_detonates {
                "bulk skipped (unsafe on this window class)"
            } else {
                "bulk result implausibly small"
            };
            log::info!(
                "[context] materialising walk ran — {why}: {before} filtered (floor {CONTEXT_WALK_RESCUE_FLOOR}, \
                 bulk {bulk_ms} ms) — walk added {} more, {} ms total so far",
                out.len() - before,
                started.elapsed().as_millis()
            );
        }
    }
    if total_qualifying > CONTEXT_ELEMENTS_CAP {
        return Err(format!(
            "over cap ({total_qualifying} > {CONTEXT_ELEMENTS_CAP})"
        ));
    }
    Ok(out)
}

/// S.3 — live verification of a selected context element (the `ai_bbox_probe` pattern):
/// `ElementFromPoint` at the snapshot rect's centre must resolve — walking up past text
/// runs — to a context-type control whose role family and name agree with the snapshot
/// (name equal, or one contains the other: badge/suffix drift). Returns the element's
/// **live** rect, so a control that scrolled/moved since capture resolves to something
/// else, fails the name check, and the caller falls back to the normal pipeline —
/// a stale snapshot can never place a pointer ("no pointer beats wrong pointer").
/// H3 `ui_tree` (harness-plan.md): every on-screen element of a window -- popups first, as
/// `enumerate_context_elements` roots them -- with role, name, rect, enabled, and toggle state,
/// value, selection and expansion where the element has them. No cap and no control-type filter:
/// the tool reads one region of it. An element with neither a name nor a state is left out (a
/// bare container says nothing). Not for Excel's main window, whose bulk query detonates (see
/// `BULK_UNSAFE_CLASSES`); that returns an error rather than two minutes of duplicates. Read live
/// for the tool when `UI_TREE` is on (`set_look_sources` in lib.rs).
pub fn snapshot_ui_tree(hwnd_raw: usize) -> Result<Vec<super::UiNode>, String> {
    if hwnd_raw == 0 {
        return Err("no target window".to_string());
    }
    let automation = UIAutomation::new().map_err(|e| format!("UIAutomation init: {e}"))?;
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    let mut roots: Vec<UIElement> = Vec::new();
    for popup in collect_owned_popups(hwnd) {
        roots.extend(unsafe { popup_root_elements(&automation, popup) });
    }
    if let Ok(el) = automation.element_from_handle(hwnd.into()) {
        roots.push(el);
    }
    if roots.iter().any(|r| matches!(r.get_classname(), Ok(c) if c == EXCEL_MAIN_WINDOW_CLASS)) {
        return Err("Excel's main window: a bulk query would detonate".to_string());
    }
    // Popups are rooted by PID, and every UWP app's frame belongs to ApplicationFrameHost -- the
    // first Settings capture came back with Calculator's tree in it. Only what lies inside the
    // window counts, as `enumerate_context_elements` already filters.
    let mut win_rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut win_rect).map_err(|e| format!("GetWindowRect: {e}"))?;
    }
    let cond = automation.create_true_condition().map_err(|e| format!("condition: {e}"))?;
    let cache = automation
        .create_cache_request()
        .map_err(|e| format!("cache request: {e}"))?;
    for p in [
        UIProperty::Name,
        UIProperty::ControlType,
        UIProperty::BoundingRectangle,
        UIProperty::IsOffscreen,
        UIProperty::IsEnabled,
        UIProperty::ToggleToggleState,
        UIProperty::ValueValue,
        UIProperty::SelectionItemIsSelected,
        UIProperty::ExpandCollapseExpandCollapseState,
        UIProperty::IsTogglePatternAvailable,
        UIProperty::IsValuePatternAvailable,
        UIProperty::IsSelectionItemPatternAvailable,
        UIProperty::IsExpandCollapsePatternAvailable,
    ] {
        let _ = cache.add_property(p);
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in &roots {
        let Ok(els) = root.find_all_build_cache(TreeScope::Descendants, &cond, &cache) else {
            continue;
        };
        for el in els {
            if el.is_cached_offscreen().unwrap_or(false) {
                continue;
            }
            let (Ok(ct), Ok(rect)) = (el.get_cached_control_type(), el.get_cached_bounding_rectangle()) else {
                continue;
            };
            let r = [rect.get_left(), rect.get_top(), rect.get_width(), rect.get_height()];
            if r[2] < 4 || r[3] < 4 || !rect_is_onscreen(r[0], r[1]) {
                continue;
            }
            if r[0] + r[2] <= win_rect.left || r[0] >= win_rect.right || r[1] + r[3] <= win_rect.top || r[1] >= win_rect.bottom {
                continue;
            }
            let name = el.get_cached_name().map(|n| n.trim().to_string()).unwrap_or_default();
            // A pattern property read from an element without that pattern comes back as the
            // property's DEFAULT (toggle "indeterminate", not selected, an empty value) -- the first
            // capture showed every button "mixed". So each is read only where the element says
            // it has the pattern.
            let has = |p| -> bool {
                el.get_cached_property_value(p).ok().and_then(|v| TryInto::<bool>::try_into(v).ok()).unwrap_or(false)
            };
            let int = |p| -> Option<i32> { el.get_cached_property_value(p).ok().and_then(|v| v.try_into().ok()) };
            let toggled = match int(UIProperty::ToggleToggleState).filter(|_| has(UIProperty::IsTogglePatternAvailable)) {
                Some(0) => Some("off".to_string()),
                Some(1) => Some("on".to_string()),
                Some(2) => Some("mixed".to_string()),
                _ => None,
            };
            let expanded = match int(UIProperty::ExpandCollapseExpandCollapseState)
                .filter(|_| has(UIProperty::IsExpandCollapsePatternAvailable))
            {
                Some(0) => Some(false),
                Some(1) | Some(2) => Some(true),
                _ => None,
            };
            let selected: Option<bool> = el
                .get_cached_property_value(UIProperty::SelectionItemIsSelected)
                .ok()
                .and_then(|v| v.try_into().ok())
                .filter(|_| has(UIProperty::IsSelectionItemPatternAvailable));
            let value: Option<String> = el
                .get_cached_property_value(UIProperty::ValueValue)
                .ok()
                .filter(|_| has(UIProperty::IsValuePatternAvailable))
                .and_then(|v| TryInto::<String>::try_into(v).ok())
                .map(|v| v.trim().chars().take(120).collect::<String>())
                .filter(|v| !v.is_empty());
            if name.is_empty() && toggled.is_none() && value.is_none() && selected != Some(true) {
                continue;
            }
            let role = format!("{ct:?}");
            if !seen.insert((role.clone(), name.clone(), r)) {
                continue;
            }
            out.push(super::UiNode {
                role,
                name: name.chars().take(120).collect(),
                rect: r,
                enabled: el.is_cached_enabled().unwrap_or(true),
                toggled,
                value,
                selected,
                expanded,
            });
            if out.len() >= 5000 {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// `ContextElement::state` from cached properties. A pattern property read from an element without
/// the pattern returns its default (toggle "indeterminate", not selected), so each is read only
/// where the element reports the pattern. A value is kept only for a combo box, slider or spinner:
/// an edit box's value is typed content, and the screenshot already shows what is visible of it.
fn cached_state(el: &UIElement, ct: ControlType) -> Option<String> {
    let has = |p| -> bool {
        el.get_cached_property_value(p).ok().and_then(|v| TryInto::<bool>::try_into(v).ok()).unwrap_or(false)
    };
    let mut parts: Vec<String> = Vec::new();
    if has(UIProperty::IsTogglePatternAvailable) {
        let t: Option<i32> = el.get_cached_property_value(UIProperty::ToggleToggleState).ok().and_then(|v| v.try_into().ok());
        match t {
            Some(0) => parts.push("OFF".into()),
            Some(1) => parts.push("ON".into()),
            _ => {}
        }
    }
    if has(UIProperty::IsSelectionItemPatternAvailable) {
        let s: Option<bool> = el.get_cached_property_value(UIProperty::SelectionItemIsSelected).ok().and_then(|v| v.try_into().ok());
        if s == Some(true) {
            parts.push("SELECTED".into());
        }
    }
    if matches!(ct, ControlType::ComboBox | ControlType::Slider | ControlType::Spinner)
        && has(UIProperty::IsValuePatternAvailable)
    {
        let v: Option<String> = el.get_cached_property_value(UIProperty::ValueValue).ok().and_then(|v| TryInto::<String>::try_into(v).ok());
        if let Some(v) = v.map(|v| v.trim().chars().take(40).collect::<String>()).filter(|v| !v.is_empty()) {
            parts.push(format!("value=\"{v}\""));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" | "))
}

pub fn verify_context_element(snap: &super::ContextElement) -> (Option<Rect>, String) {
    let Ok(automation) = UIAutomation::new() else {
        return (None, "UIAutomation init failed".to_string());
    };
    let cx = snap.rect.x + snap.rect.width as i32 / 2;
    let cy = snap.rect.y + snap.rect.height as i32 / 2;
    let Ok(mut el) = automation.element_from_point(Point::new(cx, cy)) else {
        return (None, "element_from_point failed".to_string());
    };
    let walker = automation.get_control_view_walker().ok();
    let mut found: Option<(ControlType, String)> = None;
    for _ in 0..4 {
        let Ok(ct) = el.get_control_type() else { break };
        if is_context_ct(ct) {
            found = Some((ct, el.get_name().unwrap_or_default()));
            break;
        }
        if is_container_role(ct) {
            break; // reached a window/pane before any context-type ancestor
        }
        match walker.as_ref().and_then(|w| w.get_parent(&el).ok()) {
            Some(parent) => el = parent,
            None => break,
        }
    }
    let Some((ct, live_raw)) = found else {
        return (None, "no interactive control at snapshot point".to_string());
    };
    let live_role = format!("{ct:?}");
    if !context_role_compatible(&live_role, &snap.role) {
        return (
            None,
            format!("role mismatch: live {live_role} ≠ snapshot {}", snap.role),
        );
    }
    let live_name = context_display_name(&live_raw).to_lowercase();
    let snap_name = snap.name.to_lowercase();
    if live_name.is_empty()
        || !(live_name == snap_name
            || live_name.contains(&snap_name)
            || snap_name.contains(&live_name))
    {
        return (
            None,
            format!(
                "name mismatch: live {:?} ≠ snapshot {:?}",
                live_raw, snap.name
            ),
        );
    }
    let Ok(rect) = el.get_bounding_rectangle() else {
        return (None, "live element has no rect".to_string());
    };
    let (left, top) = (rect.get_left(), rect.get_top());
    let (w, h) = (
        rect.get_width().max(0) as u32,
        rect.get_height().max(0) as u32,
    );
    if w == 0 || h == 0 || !rect_is_onscreen(left, top) {
        return (None, "live element rect off-screen/empty".to_string());
    }
    (
        Some(Rect {
            x: left,
            y: top,
            width: w,
            height: h,
        }),
        "verified".to_string(),
    )
}

/// The label a small control really has, when its accessible name belongs to some other text.
///
/// OrcaSlicer's Create Filament dialog (a web page in a WebView) names each checkbox and radio
/// after the text BEFORE it: the checkbox under "Vendor" is called "Vendor", the first radio
/// "Filament Preset" (the row's caption), the second "Create Based on Current Filament" (the
/// first radio's text). A search by name then lands on the wrong control, and the pointer sat on
/// the checkbox for "type into Vendor" in the founder's own tests (2026-12-06/07).
///
/// What a person reads as a toggle's label is the text right beside it. So: for a control of
/// toggle size, read the Text element just to its right on the same row; when that text is not
/// the control's name, AND the control's name is itself the name of a Text element elsewhere in
/// the window, the name is borrowed and the text beside it is the label. Both must hold: an icon
/// button whose name differs from a neighbouring caption ("Bold" beside "Font size") has no Text
/// named "Bold" anywhere, and keeps its name. No app identity (rule 16): two UIA reads, any app.
///
/// `Some(label)` when the name is borrowed; `None` when it is the control's own, or unknown.
pub fn borrowed_toggle_label(control: Rect, name: &str) -> Option<String> {
    if control.width == 0 || control.height == 0 || control.width > 32 || control.height > 32 {
        return None;
    }
    let own = context_display_name(name).to_lowercase();
    if own.is_empty() {
        return None;
    }
    let automation = UIAutomation::new().ok()?;
    let top = control.y;
    let bottom = control.y + control.height as i32;
    let cy = top + control.height as i32 / 2;
    let right = control.x + control.width as i32;
    let reach = (control.width as i32 * 3 / 2).max(24);
    // The control must be what is on screen at its own centre: one scrolled out of a list keeps
    // its rect, and the row read beside it is then some other text ("Select visible" beside a
    // vendor checkbox scrolled under the toolbar, OrcaSlicer's filament picker, 2026-12-07).
    let cx = control.x + control.width as i32 / 2;
    let at_centre = automation.element_from_point(Point::new(cx, cy)).ok()?;
    let r = at_centre.get_bounding_rectangle().ok()?;
    if (r.get_left() - control.x).abs() > 2
        || (r.get_top() - control.y).abs() > 2
        || (r.get_width() - control.width as i32).abs() > 2
        || (r.get_height() - control.height as i32).abs() > 2
    {
        return None;
    }
    let mut label: Option<String> = None;
    for dx in [6, reach / 2, reach] {
        let Ok(el) = automation.element_from_point(Point::new(right + dx, cy)) else {
            continue;
        };
        if !matches!(el.get_control_type(), Ok(ControlType::Text)) {
            continue;
        }
        let text = context_display_name(&el.get_name().unwrap_or_default());
        if text.is_empty() {
            continue;
        }
        let Ok(r) = el.get_bounding_rectangle() else {
            continue;
        };
        let (l, t, b) = (r.get_left(), r.get_top(), r.get_top() + r.get_height());
        // Starts beside the control (not a text the point merely falls inside of, running in
        // from the left), and shares its row.
        if l < right - 2 || l > right + reach || b <= top || t >= bottom {
            continue;
        }
        label = Some(text);
        break;
    }
    let label = label?;
    let l = label.to_lowercase();
    // The name is the control's own when its label is that name or starts with it ("Wrap" beside
    // "Wrap text"). A word inside the label is not: "Vendor" sits in "Can't find vendor I want",
    // and is the caption above.
    if l.starts_with(&own) || own.starts_with(&l) {
        return None;
    }
    // Is the control's name some other text's? Searched in the control's own top-level window.
    let root_hwnd = unsafe {
        let h = WindowFromPoint(windows::Win32::Foundation::POINT { x: control.x + 2, y: cy });
        GetAncestor(h, GA_ROOT)
    };
    if root_hwnd.0.is_null() {
        return None;
    }
    let root = automation.element_from_handle(root_hwnd.into()).ok()?;
    let wanted = own.clone();
    let elsewhere = automation
        .create_matcher()
        .from_ref(&root)
        .depth(30)
        .timeout(100)
        .filter_fn(Box::new(move |el: &UIElement| {
            let n = el.get_name().unwrap_or_default();
            if n.is_empty() || context_display_name(&n).to_lowercase() != wanted {
                return Ok(false);
            }
            Ok(matches!(el.get_control_type(), Ok(ControlType::Text)))
        }))
        .find_first()
        .is_ok();
    elsewhere.then_some(label)
}

/// Our own process ID (for "foreground is us" detection).
fn own_pid() -> u32 {
    std::process::id()
}

/// PID owning the current foreground HWND (or 0 on failure).
fn foreground_pid() -> (HWND, u32) {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return (hwnd, 0);
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
        (hwnd, pid)
    }
}

/// Class-name blocklist for system shell / IME / overlay windows.
///
/// **Module-level, because more than one root-collection path needs it.** It used
/// to live inside `collect_visible_top_windows` only, and `collect_owned_popups`
/// — which selects by PID — never consulted it. That gap is invisible for almost
/// every app and severe for one: **File Explorer runs inside `explorer.exe`, the
/// same process as the taskbar, the tray and the Start menu**, so a File Explorer
/// session pulled all of the shell's popup windows in as search roots (13 of them,
/// live 2026-09-04) and matched an element in the notification area on another
/// monitor.
/// Never a search root, at any scope: an input-method window has nothing a person can
/// click, so admitting it only spends the per-root time budget.
const IME_SKIP_CLASSES: &[&str] = &["IME", "MSCTFIME UI", "Default IME"];

/// The shell's own surfaces. Skipped when the scope is a WINDOW, because then the
/// question is "which app is the user working in?" and these are noise. Admitted when
/// the scope is a whole SCREEN, because then the question is "what can the user click?"
/// and on an empty desktop these are the entire answer -- the taskbar alone exposes 29
/// named buttons with bounding rects (measured 2026-10-01).
const SHELL_SURFACE_CLASSES: &[&str] = &[
    "Progman",       // Desktop window (its icon list is virtualised -- see below)
    "WorkerW",       // Desktop worker
    "Shell_TrayWnd", // Taskbar
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland", // Win11 tray overflow flyout
    "Windows.UI.Core.CoreWindow",          // Xaml islands, Start menu, widgets
];

/// Whether `hwnd` is a system shell / IME / overlay window we must never treat as
/// a search root. See [`SHELL_SKIP_CLASSES`].
#[cfg(windows)]
fn is_shell_window(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..n as usize]);
    IME_SKIP_CLASSES.iter().any(|c| class == *c)
        || SHELL_SURFACE_CLASSES.iter().any(|c| class == *c)
}

/// Windows that never make sense as a search root, whatever the scope.
#[cfg(windows)]
fn is_never_root(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..n as usize]);
    IME_SKIP_CLASSES.iter().any(|c| class == *c)
}

/// Enumerate visible, non-minimised, reasonably-sized top-level windows
/// in z-order (topmost first). Excludes AI Navigator's own windows, system
/// shell windows, and overlay-style utility windows.
fn collect_visible_top_windows(our_pid: u32, max: usize, scope: Option<Rect>) -> Vec<HWND> {

    let mut out = Vec::new();
    unsafe {
        let mut hwnd = GetTopWindow(None).unwrap_or(HWND(std::ptr::null_mut()));
        while !hwnd.0.is_null() && out.len() < max {
            if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                let mut pid: u32 = 0;
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
                if pid != 0 && pid != our_pid {
                    let mut rect = RECT::default();
                    if GetWindowRect(hwnd, &mut rect).is_ok() {
                        let w = rect.right - rect.left;
                        let h = rect.bottom - rect.top;
                        // A whole-screen capture asks a different question, so it gets
                        // different filters: the shell's surfaces are admitted, the size
                        // floor drops to something a taskbar (~1920x48) or a gadget can
                        // clear, and a root must actually intersect the screen that was
                        // captured -- otherwise a two-monitor setup would offer controls
                        // from the screen the user did not share.
                        let keep = match scope {
                            Some(region) => {
                                w > 32
                                    && h > 16
                                    && !is_never_root(hwnd)
                                    && rect_intersects(&rect, &region)
                            }
                            None => w > 100 && h > 100 && !is_shell_window(hwnd),
                        };
                        if keep {
                            out.push(hwnd);
                        }
                    }
                }
            }
            match GetWindow(hwnd, GW_HWNDNEXT) {
                Ok(next) => hwnd = next,
                Err(_) => break,
            }
        }
    }
    out
}

/// Whether a box's centre lies on the screen region.
fn centre_inside(b: &Rect, region: &Rect) -> bool {
    let cx = b.x + b.width as i32 / 2;
    let cy = b.y + b.height as i32 / 2;
    cx >= region.x && cx < region.x + region.width as i32 && cy >= region.y && cy < region.y + region.height as i32
}

/// Does a window rect overlap the captured screen region at all?
#[cfg(windows)]
fn rect_intersects(w: &RECT, region: &Rect) -> bool {
    let rx2 = region.x + region.width as i32;
    let ry2 = region.y + region.height as i32;
    w.left < rx2 && w.right > region.x && w.top < ry2 && w.bottom > region.y
}

/// Convert a UIA element to LocateResult, filtering out containers + off-screen.
fn element_to_result(el: &UIElement) -> Option<LocateResult> {
    let ct = el.get_control_type().ok()?;
    if is_container_role(ct) {
        return None;
    }
    let rect = el.get_bounding_rectangle().ok()?;
    let left = rect.get_left();
    let top = rect.get_top();
    let width = rect.get_width().max(0) as u32;
    let height = rect.get_height().max(0) as u32;
    if width == 0 || height == 0 || !rect_is_onscreen(left, top) {
        return None;
    }
    Some(LocateResult {
        bbox: Rect {
            x: left,
            y: top,
            width,
            height,
        },
        name: el.get_name().unwrap_or_default(),
        role: format!("{:?}", ct),
        confidence: 1.0,
    })
}

/// Like `element_to_result` but reads **cached** properties (Name/ControlType/Rect) populated
/// by `find_all_build_cache` — zero per-element COM round-trips. The cached rect is moments old
/// (the find just ran), so it's used directly.
fn element_to_result_cached(el: &UIElement) -> Option<LocateResult> {
    let ct = el.get_cached_control_type().ok()?;
    if is_container_role(ct) {
        return None;
    }
    let rect = el.get_cached_bounding_rectangle().ok()?;
    let left = rect.get_left();
    let top = rect.get_top();
    let width = rect.get_width().max(0) as u32;
    let height = rect.get_height().max(0) as u32;
    if width == 0 || height == 0 || !rect_is_onscreen(left, top) {
        return None;
    }
    Some(LocateResult {
        bbox: Rect {
            x: left,
            y: top,
            width,
            height,
        },
        name: el.get_cached_name().unwrap_or_default(),
        role: format!("{:?}", ct),
        confidence: 1.0,
    })
}

/// The end of `hwnd`'s owner chain, by `GW_OWNER`. `GetAncestor(GA_ROOTOWNER)` walks `GetParent`,
/// which returns the owner of a POPUP window only: GIMP's dialogs are overlapped windows owned by
/// the image window, so it answered with the dialog itself, and the dialog was taken for a window
/// of its own -- never searched, never the window in front (live 2026-12-07, Export Image).
unsafe fn root_owner_of(hwnd: HWND) -> HWND {
    let mut h = hwnd;
    for _ in 0..16 {
        match GetWindow(h, GW_OWNER) {
            Ok(o) if !o.0.is_null() => h = o,
            _ => break,
        }
    }
    h
}

/// Collect visible, non-minimised top-level windows that are OWNED by another
/// window and belong to the same process as `target` — i.e. modal dialogs and
/// popups (Excel's "PivotTable from table or range", Word's Find/Font/Save As,
/// etc.). These are separate top-level windows, NOT children of the main
/// window's UIA element, so a subtree walk rooted at the main window never
/// reaches their controls. Without searching them, dialog buttons like "OK"
/// and "Cancel" are reported NOT LOCATED and the locator falls back to the AI
/// bbox hint. Mirrors the owned-window handling in `capture::pid_union_rect`.
fn collect_owned_popups(target: HWND) -> Vec<HWND> {
    let mut target_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut target_pid));
    }
    if target_pid == 0 {
        return Vec::new();
    }

    struct State {
        pid: u32,
        target: isize,
        hwnds: Vec<HWND>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if hwnd.0 as isize == state.target {
            return TRUE; // the main window is added separately
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != state.pid {
            return TRUE;
        }
        // Same PID is not the same APPLICATION. File Explorer lives in
        // `explorer.exe` alongside the taskbar, the tray and the Start menu, so
        // selecting popups by PID alone hands the locator the entire Windows shell
        // as search roots — 13 of them in a live 2026-09-04 session, one of which
        // supplied the match that landed a pointer on the wrong monitor.
        //
        // The blocklist this consults is the same one `collect_visible_top_windows`
        // has always used; it simply was never applied here.
        if is_shell_window(hwnd) {
            return TRUE;
        }
        // Two kinds of separate top-level windows the main window's subtree walk can't reach:
        //  - Owned windows (GW_OWNER non-null) — modal dialogs (OK/Cancel, Find, Save As).
        //  - WS_POPUP windows — open menus / dropdowns / combo lists. VLC's Qt menu popups are
        //    WS_POPUP WITHOUT an owner, so the owner check alone missed the open submenu (Speed).
        // And neither may be ANOTHER window of the same process -- see `is_targets_popup`.
        let owned = GetWindow(hwnd, GW_OWNER)
            .map(|o| !o.0.is_null())
            .unwrap_or(false);
        let root_owner = root_owner_of(hwnd);
        let owned_by_target = root_owner.0 as isize == state.target;
        let owner_visible = owned && IsWindowVisible(root_owner).as_bool();
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let is_popup = style & WS_POPUP.0 != 0;
        let has_caption = style & WS_CAPTION.0 == WS_CAPTION.0;
        if is_targets_popup(owned, owned_by_target, owner_visible, is_popup, has_caption) {
            state.hwnds.push(hwnd);
        }
        TRUE
    }

    let mut state = State {
        pid: target_pid,
        target: target.0 as isize,
        hwnds: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.hwnds
}

/// The target and its own windows (`is_targets_popup`, the set `find_element` searches), top of
/// the z-order first, with where each is and whether it is a dialog -- for `front::AppWindows`.
/// `None` when the target is gone or hidden.
pub(crate) fn app_windows(target_raw: usize) -> Option<super::front::AppWindows> {
    use super::front::{AppWindow, AppWindows};
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    let target = HWND(target_raw as *mut _);
    let mut target_pid: u32 = 0;
    unsafe {
        if target.0.is_null() || !IsWindowVisible(target).as_bool() || IsIconic(target).as_bool() {
            return None;
        }
        GetWindowThreadProcessId(target, Some(&mut target_pid));
    }
    if target_pid == 0 {
        return None;
    }
    struct State {
        pid: u32,
        target: isize,
        stack: Vec<AppWindow>,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let is_target = hwnd.0 as isize == state.target;
        if !is_target {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return TRUE;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != state.pid || is_shell_window(hwnd) || crate::capture::is_cloaked(hwnd) {
                return TRUE;
            }
        }
        let owner = GetWindow(hwnd, GW_OWNER).ok().filter(|o| !o.0.is_null());
        let owned = owner.is_some();
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let has_caption = style & WS_CAPTION.0 == WS_CAPTION.0;
        if !is_target {
            let root_owner = root_owner_of(hwnd);
            let owned_by_target = root_owner.0 as isize == state.target;
            let owner_visible = owned && IsWindowVisible(root_owner).as_bool();
            let is_popup = style & WS_POPUP.0 != 0;
            if !is_targets_popup(owned, owned_by_target, owner_visible, is_popup, has_caption) {
                return TRUE;
            }
        }
        let Some(rect) = crate::capture::frame_rect_of(hwnd) else {
            return TRUE;
        };
        // A shadow or a border strip: nothing to work in, nothing that covers.
        if !is_target && (rect.width < 24 || rect.height < 24) {
            return TRUE;
        }
        state.stack.push(AppWindow {
            hwnd: hwnd.0 as usize,
            rect,
            caption: has_caption,
            owned,
            enabled: IsWindowEnabled(hwnd).as_bool(),
        });
        TRUE
    }
    let mut state = State {
        pid: target_pid,
        target: target.0 as isize,
        stack: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    let main_disabled = state
        .stack
        .iter()
        .find(|w| w.hwnd == target_raw)
        .map(|w| !w.enabled)?;
    Some(AppWindows {
        stack: state.stack,
        main: target_raw,
        main_disabled,
    })
}

/// Whether a visible top-level window of the target's process is one of the target's own popups.
///
/// Same process is not same window. Every UWP app's frame -- Calculator, Settings -- belongs to
/// ApplicationFrameHost, and each frame is an **unowned WS_POPUP with a title bar**. Rooting by PID
/// and popup style made every other UWP frame a "popup" of the target, and the window-rect filter
/// cannot drop a frame stacked behind the target at the same rect: live 2026-10-10, two Calculators
/// stacked put the hidden one's 58 elements into [Screen Elements] where the visible one has 52.
/// `find_element` searches the same roots.
///
/// - An owned window (a dialog) belongs to whoever owns it: the target, or an invisible helper
///   window some apps own their dialogs from. A dialog of another visible window is that window's.
/// - An unowned popup is a menu, dropdown or combo list (VLC's Qt menus are exactly that) -- unless
///   it has a title bar, which makes it a window of its own.
///
/// Style-based, not identity-based (rule 16): no class or exe name is consulted.
fn is_targets_popup(owned: bool, owned_by_target: bool, owner_visible: bool, is_popup: bool, has_caption: bool) -> bool {
    if owned {
        return owned_by_target || !owner_visible;
    }
    is_popup && !has_caption
}

/// Roles ranked below a same-named control: they hold controls and are not what a step asks the
/// user to click. Wider than `is_container_role`, which removes a candidate outright; this only
/// orders. A List, Tree or Table stays out: those are targets in their own right ("the Entries box").
fn ranks_as_container(role: &str) -> bool {
    matches!(
        role,
        "Menu" | "MenuBar" | "ToolBar" | "Pane" | "Window" | "Group" | "Tab" | "StatusBar" | "TitleBar"
    )
}

/// The UIA roots for one popup window: its own element, or -- when that element is empty -- the
/// elements of its visible child windows.
///
/// Office's menus and galleries are an empty shell. The popup is a top-level window whose own
/// element has no children; the items sit on a child window, and UIA parents that child under
/// the ribbon control that opened the menu. Live 2026-10-12, Excel's open Freeze Panes menu: the
/// popup's element had 0 descendants and its child window 5 (the three items). The main window's
/// walk stops one level short of them (13 deep against `SCROLLBAR_SCAN_DEPTH`), so neither root
/// carried the menu. [Screen Elements] listed only the ribbon button that opened it, the model
/// asked for that button by id, and each click closed the menu (L1 `xl-freeze`, 1 of 9).
///
/// Structural, not by class (rule 16): any popup whose element is empty is read through its
/// child windows. One `GetFirstChild` per popup; a popup with content keeps its own root.
unsafe fn popup_root_elements(automation: &UIAutomation, popup: HWND) -> Vec<UIElement> {
    let Ok(el) = automation.element_from_handle(popup.into()) else {
        return Vec::new();
    };
    let empty = automation
        .get_raw_view_walker()
        .map(|w| w.get_first_child(&el).is_err())
        .unwrap_or(false);
    if !empty {
        return vec![el];
    }
    let mut roots = Vec::new();
    let mut child = GetWindow(popup, GW_CHILD).ok();
    while let Some(c) = child.filter(|c| !c.0.is_null()) {
        if IsWindowVisible(c).as_bool() {
            if let Ok(ce) = automation.element_from_handle(c.into()) {
                roots.push(ce);
            }
        }
        child = GetWindow(c, GW_HWNDNEXT).ok();
    }
    if roots.is_empty() {
        roots.push(el); // nothing better: keep the shell, as before
    }
    roots
}

/// The bbox probe's element under `front`'s rules. It is read at a point, so it is whatever is on
/// top there; a dialog in front can still rule it out (the model's box beside a modal dialog).
fn probe_in_front(opts: &super::orchestrator::LocateOptions, hit: &LocateResult, target_text: &str) -> bool {
    let Some(aw) = opts.app_windows.as_ref() else {
        return true;
    };
    let (ai, prev) = opts.front_evidence();
    let verdict = aw.judge(super::front::centre(&hit.bbox), super::front::Own::Unknown, ai);
    if verdict != super::front::Verdict::Keep {
        log::info!(
            "[front] a11y {target_text:?}: bbox probe {:?} at {:?} dropped, {}; {}",
            hit.name,
            hit.bbox,
            verdict.reason(),
            aw.describe(ai, prev)
        );
    }
    verdict == super::front::Verdict::Keep
}

/// Public entry point. Returns the first element whose accessible name
/// satisfies the anchored regex and whose role matches (when specified),
/// plus a trace recording every candidate considered.
///
/// `timeout_ms` caps both the UIA matcher's internal timeout and the
/// manual-walk fallback.
pub fn find_element(
    target_text: &str,
    opts: &super::orchestrator::LocateOptions,
) -> Result<(Option<LocateResult>, A11yTrace)> {
    let mut trace = A11yTrace {
        ran: true,
        ..Default::default()
    };

    if target_text.trim().is_empty() {
        return Ok((None, trace));
    }

    // A target the NAME matcher cannot anchor on. Same early return as an empty
    // target: A11y contributes nothing, and the pipeline falls through to OCR and
    // the AI bbox, which are the channels that can actually find a glyph.
    //
    // This is not hypothetical. Live 2026-09-04, File Explorer, `target_text: "..."`
    // for the toolbar overflow button. `build_name_regex` strips a trailing
    // ellipsis because a model copying a CLIPPED label ("Sum of Output…") must
    // still match the full UIA name — but when the target is ENTIRELY that marker,
    // stripping leaves nothing, and the pattern collapsed to `^[\W_]*[\W_]*$`.
    // That matches the empty string, so it matched five unnamed 17x17 `Text` nodes
    // in the notification area on the OTHER monitor, and `hit_a11y` returned one
    // of them 2,500 px from a correctly-grounded AI bbox. The user saw no pointer.
    if !target_has_matchable_name(target_text) {
        log::debug!(
            "[a11y] target {target_text:?} has no name-matchable substance — skipping the name pass"
        );
        return Ok((None, trace));
    }

    let started = Instant::now();
    let timeout_ms = if opts.a11y_timeout_ms == 0 {
        150
    } else {
        opts.a11y_timeout_ms
    };
    let automation = UIAutomation::new().map_err(|e| anyhow!("UIAutomation init: {e}"))?;
    let name_re = Arc::new(build_name_regex(target_text, opts.screen_scope.is_some())?);
    trace.regex_used = name_re.as_str().to_string();
    let target_norm_len = norm_dashes(target_text).chars().count();
    let desired_ct = opts.role.as_deref().and_then(role_to_control_type);

    // Decide which top-level window(s) to search.
    //
    // Priority: if the caller pinned a target HWND (the one the AI saw), use
    // it directly. This prevents focus changes between AI capture and locate
    // from redirecting us to the wrong window — common when the AI takes a
    // long time (e.g. local Ollama models) and the user switches focus.
    let our_pid = own_pid();
    // The window whose UI framework we classify. With a pinned target that's it; in
    // full-screen / no-pin mode it's the window we actually search (set below), so a Chrome
    // browser isn't mislabeled `Other` (which skipped the fast path and timed out).
    let mut framework_hwnd: Option<usize> = opts.target_hwnd;

    // How many of the leading search roots are owned popups/dialogs. Used to short-circuit the
    // root loop: once a modal dialog yields the target, the main window behind it must NOT be
    // searched — for Excel that trailing walk is a 22-26s pathological scan for a name ("OK")
    // that isn't in its tree at all (live 2026-07-23), while the dialog find itself is ~1s.
    let mut popup_root_count = 0usize;
    // The top-level window each root belongs to (0 = not known), for `front::AppWindows::judge`.
    let mut root_hwnds: Vec<usize> = Vec::new();
    let search_roots: Vec<UIElement> = if let Some(hwnd_raw) = opts.target_hwnd {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mut roots = Vec::new();
        unsafe {
            // Owned dialogs/popups first — they sit on top of the main window
            // and are the active interaction surface (e.g. an open "OK"/"Cancel"
            // dialog). They are separate top-level windows, so they must be
            // added as explicit search roots; the main window's subtree walk
            // does not reach them.
            for popup in collect_owned_popups(hwnd) {
                let els = popup_root_elements(&automation, popup);
                popup_root_count += els.len();
                root_hwnds.extend(std::iter::repeat_n(popup.0 as usize, els.len()));
                roots.extend(els);
            }
            if !hwnd.0.is_null() && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                if let Ok(el) = automation.element_from_handle(hwnd.into()) {
                    roots.push(el);
                    root_hwnds.push(hwnd_raw);
                }
            }
        }
        roots
    } else {
        let (fg_hwnd, fg_pid) = foreground_pid();
        // In screen scope the window in front counts only if it is on that screen. The
        // founder's run of 2026-12-08: the primary screen shared, the other screen's taskbar
        // in front, so it was the one root -- its Start button was the only "Start", and the
        // pointer went to the other screen while the model had boxed the right one.
        let fg_on_screen = opts.screen_scope.is_none_or(|s| {
            let mut r = RECT::default();
            unsafe { GetWindowRect(fg_hwnd, &mut r) }.is_ok() && rect_intersects(&r, &s)
        });
        if fg_pid != 0 && fg_pid != our_pid && !fg_on_screen {
            log::info!("[a11y] screen scope: the window in front is on another screen -- searching the shared screen's windows");
        }
        if fg_pid != 0 && fg_pid != our_pid && fg_on_screen {
            framework_hwnd = Some(fg_hwnd.0 as usize);
            match automation.element_from_handle(fg_hwnd.into()) {
                Ok(el) => vec![el],
                Err(_) => Vec::new(),
            }
        } else {
            // In screen scope the shell surfaces come back in z-order, taskbar first
            // and the desktop last, so the cap is raised a little to make sure Progman
            // is still reached behind a few gadgets.
            let wins = collect_visible_top_windows(
                our_pid,
                if opts.screen_scope.is_some() { 12 } else { 8 },
                opts.screen_scope,
            );
            framework_hwnd = wins.first().map(|h| h.0 as usize);
            wins.into_iter()
                .filter_map(|h| automation.element_from_handle(h.into()).ok())
                .collect()
        }
    };
    trace.search_roots_count = search_roots.len();
    root_hwnds.resize(search_roots.len(), 0);

    if search_roots.is_empty() {
        trace.elapsed_ms = started.elapsed().as_millis() as u32;
        return Ok((None, trace));
    }

    let framework = framework_hwnd
        .map(|h| framework_of(&automation, h))
        .unwrap_or(Framework::Other);
    let is_chrome = framework == Framework::Chrome;
    trace.framework = Some(format!("{framework:?}"));
    let per_root_ms = ((timeout_ms / search_roots.len() as u64).max(250)).min(timeout_ms);

    let mut candidates: Vec<LocateResult> = Vec::new();
    // The window each candidate came from (its root's), kept beside `candidates` until ranking.
    let mut cand_own: Vec<usize> = Vec::new();
    let mut cur_root_hwnd = 0usize;
    // Up to two attempts: Chromium/Electron apps build their UIA tree lazily, so the
    // first find can return 0 while the tree is still materialising — the query itself
    // wakes it. On a Chrome miss, wait briefly and find once more.
    for attempt in 0..2u8 {
        if attempt == 1 {
            if !is_chrome || !candidates.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(CHROMIUM_RETRY_DELAY_MS));
            trace.retried = true;
        }
        candidates.clear();
        cand_own.clear();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        for (root_idx, root) in search_roots.iter().enumerate() {
            if Instant::now() > deadline {
                trace.timed_out = true;
                break;
            }
            cur_root_hwnd = root_hwnds[root_idx];
            // For the off-window filter below: everything this root's passes add is
            // checked against the root's own on-screen rect.
            let candidates_before_root = candidates.len();
            let root_rect = root.get_bounding_rectangle().ok();
            if is_chrome {
                // Chrome/Electron: one cached native find. The tree is deep and the per-element
                // COM of the matcher/manual passes is too slow here; a control-type condition +
                // CacheRequest (batched Name/ControlType/Rect) reaches deep items (activity bar,
                // search box) fast. `deep_role_match` is now cached.
                let mut n = 0;
                candidates.extend(deep_role_match(
                    &automation,
                    root,
                    target_text,
                    opts.role.as_deref(),
                    &name_re,
                    &mut n,
                ));
                trace.element_count = Some(trace.element_count.unwrap_or(0).max(n));
                trace.cached = true;
                // Role-family miss → broad retry: the AI's role guess can disagree
                // with the app's actual control type (new Outlook's "To" is a
                // Button; the AI says textbox, so the TEXTUAL find never retrieves
                // it and the anchored name filter never sees it). Deep-find
                // analogue of the matcher's Pass 2.
                if candidates.is_empty() && role_restricts_types(opts.role.as_deref()) {
                    let mut n2 = 0;
                    candidates.extend(deep_role_match(
                        &automation,
                        root,
                        target_text,
                        None,
                        &name_re,
                        &mut n2,
                    ));
                    trace.element_count = Some(trace.element_count.unwrap_or(0).max(n2));
                }
            } else if !opts.icon_target {
                // Eager-tree frameworks (WPF/WinForms/WinUI/Win32): the standard matcher + manual
                // walk are fast and proven here. SKIPPED entirely for icon targets — a glyph has no
                // accessible name on an eager (non-Chrome) surface, and the UIA matcher is a
                // synchronous COM walk that overruns the budget (~1 s on Blender; COM-bound, so a
                // release build won't help), making it pure waste — the pack icon template locates
                // these. Chrome icon targets keep the matcher (their icons often do have names).
                // (lever c of the scoped A11y shorten)
                // Pass 1
                candidates.extend(match_in_subtree_all(
                    &automation,
                    root,
                    &name_re,
                    desired_ct,
                    per_root_ms,
                )?);
                if Instant::now() > deadline {
                    trace.timed_out = true;
                    break;
                }
                // Pass 2
                if desired_ct.is_some() {
                    candidates.extend(match_in_subtree_all(
                        &automation,
                        root,
                        &name_re,
                        None,
                        per_root_ms,
                    )?);
                }
                if Instant::now() > deadline {
                    trace.timed_out = true;
                    break;
                }
                // Pass 3
                candidates.extend(manual_walk_all(
                    root,
                    &norm_dashes(&target_text.to_ascii_lowercase()),
                    target_norm_len,
                    desired_ct,
                    deadline,
                ));
                // Fallback: deeply-nested items the depth-12 walk misses (e.g. VLC's Qt menu
                // items far down the tree) — the cached native deep find reaches them. Skipped
                // for known icon-only targets (a pack icon exists): a glyph has no accessible
                // name for this find to match, so it's wasted work — template matching is the path.
                if candidates.is_empty() && !opts.icon_target {
                    let mut n = 0;
                    candidates.extend(deep_role_match(
                        &automation,
                        root,
                        target_text,
                        opts.role.as_deref(),
                        &name_re,
                        &mut n,
                    ));
                    trace.element_count = Some(trace.element_count.unwrap_or(0).max(n));
                    trace.cached = true;
                    // Broad retry on a role-family miss (see the Chrome branch).
                    if candidates.is_empty() && role_restricts_types(opts.role.as_deref()) {
                        let mut n2 = 0;
                        candidates.extend(deep_role_match(
                            &automation,
                            root,
                            target_text,
                            None,
                            &name_re,
                            &mut n2,
                        ));
                        trace.element_count = Some(trace.element_count.unwrap_or(0).max(n2));
                    }
                }
            }
            // Off-window filter: drop candidates whose rect doesn't even INTERSECT
            // their own top-level window. Qt keeps ghost duplicates of every docker's
            // Tab/TabItem parked at a stale off-screen position (Krita: (-600,-507)
            // for ALL dockers, live 2026-07-13) — they carry perfect anchored names,
            // so they pollute ranking (their fake distance-to-bbox is meaningless)
            // and, when they win, the pointer draws off-screen. An element that isn't
            // inside its own window can't be pointed at, period. Per-root, so popup
            // roots (menus/dropdowns, separate WS_POPUP top-levels) are checked
            // against their own rect, never the main window's.
            if let Some(rr) = &root_rect {
                let mut i = candidates_before_root;
                while i < candidates.len() {
                    let b = candidates[i].bbox;
                    let overlaps = rects_overlap(
                        (b.x, b.y, b.width as i32, b.height as i32),
                        (
                            rr.get_left(),
                            rr.get_top(),
                            rr.get_right() - rr.get_left(),
                            rr.get_bottom() - rr.get_top(),
                        ),
                    );
                    if overlaps {
                        i += 1;
                    } else {
                        let c = candidates.remove(i);
                        trace.candidates.push(A11yCandidate {
                            name: c.name,
                            role: c.role,
                            bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
                            selected: false,
                            reject_reason: Some(
                                "outside its own window — stale/off-screen rect".to_string(),
                            ),
                        });
                    }
                }
            }
            cand_own.resize(candidates.len(), cur_root_hwnd);
            // Short-circuit: this root is an owned popup/dialog and it produced a surviving
            // candidate — that IS the target (the user is being guided within the dialog). Stop
            // before searching the main window behind it, whose tree is irrelevant here and, for
            // Excel, a ~25s pathological walk. Only fires when a POPUP matched, so a target that
            // genuinely lives in the main window (no dialog match) still searches it normally.
            if root_idx < popup_root_count && candidates.len() > candidates_before_root {
                break;
            }
        }
        // A deadline break mid-root leaves that root's candidates unrecorded.
        cand_own.resize(candidates.len(), cur_root_hwnd);
        if !candidates.is_empty() {
            break;
        }
    }

    // Last resort — Pane fallback (raw-view walk) for custom-toolkit apps whose
    // controls only exist in the raw view (Adobe Lightroom family). Only reached
    // when every pass above returned zero candidates, so normal apps never pay
    // for it; skipped on Chromium (its raw tree is huge and its controls are
    // properly typed, so the walk would cost seconds and find nothing new).
    // Skipped for known icon-only targets: a 2.5 s raw-view walk can't find a nameless glyph,
    // and template matching covers it — this is the bulk of the A11y-shorten win on sparse apps.
    if candidates.is_empty() && !is_chrome && !opts.icon_target {
        for (root, &root_hwnd) in search_roots.iter().zip(&root_hwnds) {
            let mut n = 0;
            candidates.extend(pane_fallback_match(&automation, root, &name_re, &mut n));
            cand_own.resize(candidates.len(), root_hwnd);
            trace.element_count = Some(trace.element_count.unwrap_or(0).max(n));
            if !candidates.is_empty() {
                break; // first root with a hit wins — don't pay for the rest
            }
        }
        if !candidates.is_empty() {
            trace.pane_fallback = true;
        }
    }

    // A dialog of the target app in front (`front`): drop what lies outside it while it is the
    // window being worked in, and what it covers.
    if let Some(aw) = opts.app_windows.as_ref().filter(|aw| aw.front().is_some()) {
        let (ai, prev) = opts.front_evidence();
        let known = cand_own.len() == candidates.len();
        let before = candidates.len();
        let mut kept = Vec::with_capacity(before);
        for (i, c) in candidates.into_iter().enumerate() {
            let own = match if known { cand_own[i] } else { 0 } {
                0 => super::front::Own::Unknown,
                h if h == aw.main => super::front::Own::Main,
                h => super::front::Own::Window(h),
            };
            let verdict = aw.judge(super::front::centre(&c.bbox), own, ai);
            if verdict == super::front::Verdict::Keep {
                kept.push(c);
            } else {
                trace.candidates.push(A11yCandidate {
                    name: c.name,
                    role: c.role,
                    bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
                    selected: false,
                    reject_reason: Some(verdict.reason().to_string()),
                });
            }
        }
        candidates = kept;
        log::info!(
            "[front] a11y {target_text:?}: {}; kept {} of {before} candidates",
            aw.describe(ai, prev),
            candidates.len()
        );
    }

    // In screen scope nothing off the shared screen is an answer, whatever root it came from.
    if let Some(scope) = opts.screen_scope {
        let (inside, outside): (Vec<_>, Vec<_>) =
            candidates.into_iter().partition(|c| centre_inside(&c.bbox, &scope));
        for c in outside {
            trace.candidates.push(A11yCandidate {
                name: c.name,
                role: c.role,
                bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
                selected: false,
                reject_reason: Some("off the shared screen".to_string()),
            });
        }
        candidates = inside;
    }

    // "Wrong spot" memory: drop candidates centred inside any bbox the user has
    // rejected this step (the list accumulates across retries — B5), so the
    // retry can surface the next-best match.
    if !opts.avoid_bboxes.is_empty() {
        candidates.retain(|c| {
            let cx = c.bbox.x + c.bbox.width as i32 / 2;
            let cy = c.bbox.y + c.bbox.height as i32 / 2;
            !opts.avoid_bboxes.iter().any(|av| {
                cx >= av.x
                    && cx < av.x + av.width as i32
                    && cy >= av.y
                    && cy < av.y + av.height as i32
            })
        });
    }

    if candidates.is_empty() {
        // Name search found nothing. Before giving up, try the AI-bbox probe: ElementFromPoint
        // at the AI's predicted point, verified by role + size (see `ai_bbox_probe`). Gated by
        // per-model bbox trust — not as the safety mechanism (the verification is), but to avoid
        // probing a known-unreliable bbox (free-tier Nemotron) that could land on a coincidental
        // small control. The outcome is recorded either way so the debug drawer shows it.
        // Skipped for icon targets: we have a template for the glyph, and the probe found "no
        // interactive control" on icon-only surfaces anyway — so it's wasted A11y time (part of
        // the scoped A11y shorten).
        if let Some(ai) = opts.ai_bbox {
            if opts.bbox_decisive && !opts.icon_target {
                let (probe_hit, mut probe) = ai_bbox_probe(&automation, ai, desired_ct);
                // Anywhere: a named control must agree with the target by name (rule 14).
                let probe_hit = probe_by_name(probe_hit, &mut probe, target_text);
                // On a shell surface the probe's role+size verification stops
                // discriminating: every taskbar button is the same role and the same
                // size, so a bbox guessed one icon off resolves to a neighbour and looks
                // just as "verified". Measured 2026-10-01 -- asked for Excel, probe
                // returned "Word - 1 running window" and it was accepted. In screen
                // scope the resolved NAME has to match the target as well, otherwise we
                // return nothing (rule 14: no pointer beats wrong pointer).
                let probe_hit = if opts.screen_scope.is_some() {
                    let agrees = probe
                        .resolved_name
                        .as_deref()
                        .is_some_and(|n| name_re.is_match(&norm_dashes(n)));
                    if !agrees && probe_hit.is_some() {
                        log::debug!(
                            "[a11y] bbox probe resolved {:?}, which does not match {target_text:?} \
                             on a shell surface — refusing it",
                            probe.resolved_name
                        );
                        // The trace said "accepted" here while the pointer fell back to the
                        // model's box (freedidi.com, 2026-12-11).
                        probe.accepted = false;
                        probe.detail = format!(
                            "refused: resolved {:?}, which does not match the target by name in a screen scope",
                            probe.resolved_name.as_deref().unwrap_or("")
                        );
                    }
                    probe_hit.filter(|_| agrees)
                } else {
                    probe_hit
                };
                trace.bbox_probe = Some(probe);
                // B5 veto: the probe lands at the AI's predicted point, which on a
                // retry is often exactly the spot the user just rejected.
                let probe_hit = probe_hit.filter(|hit| {
                    let cx = hit.bbox.x + hit.bbox.width as i32 / 2;
                    let cy = hit.bbox.y + hit.bbox.height as i32 / 2;
                    !opts.avoid_bboxes.iter().any(|av| {
                        cx >= av.x
                            && cx < av.x + av.width as i32
                            && cy >= av.y
                            && cy < av.y + av.height as i32
                    })
                });
                let probe_hit = probe_hit.filter(|hit| probe_in_front(opts, hit, target_text));
                if let Some(hit) = probe_hit {
                    trace.candidates.push(A11yCandidate {
                        name: hit.name.clone(),
                        role: hit.role.clone(),
                        bbox: (hit.bbox.x, hit.bbox.y, hit.bbox.width, hit.bbox.height),
                        selected: true,
                        reject_reason: None,
                    });
                    trace.elapsed_ms = started.elapsed().as_millis() as u32;
                    return Ok((Some(hit), trace));
                }
            } else {
                // Two distinct skip reasons share this branch — say which one it was (an icon
                // target skipping the probe was mis-reported as a distrusted model, which sent
                // a live debugging session chasing the trust list).
                let detail = if opts.icon_target {
                    "skipped — icon target (template is the path; the probe can't help a glyph)"
                } else {
                    "skipped — model bbox not trusted (BBOX_DISTRUST_MODELS)"
                };
                trace.bbox_probe = Some(BboxProbe {
                    attempted: false,
                    detail: detail.to_string(),
                    ..Default::default()
                });
            }
        }
        trace.elapsed_ms = started.elapsed().as_millis() as u32;
        return Ok((None, trace));
    }

    // Rank candidates: role agreement first (an Edit named "To" must beat Text
    // tooltips when the AI asked for a textbox), then ANCHORED name matches over
    // loose fragments (the manual walk admits partial names — "Layer", the singular
    // menubar menu, must not outrank the exact "Layers" the target asked for; live
    // Krita wrong-pointer 2026-07-13), then AI-bbox proximity. Both bboxes are
    // already in virtual-desktop physical pixels. The sort is stable, so without a
    // role or bbox the original pass order is preserved. Before proximity, a control
    // outranks a container that carries the same name: Office's open menu is a Menu
    // named after the button that opened it, around an item of that name, and pass
    // order put the whole menu first (live 2026-10-12, "Freeze Panes").
    let winner_anchored;
    {
        let desired_role = desired_ct.map(|ct| format!("{ct:?}"));
        let ai_center = opts
            .ai_bbox
            .map(|ai| (ai.x as f32 + ai.width as f32 / 2.0, ai.y as f32 + ai.height as f32 / 2.0));
        let mut decorated: Vec<(bool, LocateResult)> = candidates
            .into_iter()
            .map(|c| (candidate_name_anchored(&c.name, &name_re), c))
            .collect();
        decorated.sort_by(|(a_anch, a), (b_anch, b)| {
            let a_role_miss = desired_role.as_deref().is_some_and(|r| a.role != r);
            let b_role_miss = desired_role.as_deref().is_some_and(|r| b.role != r);
            a_role_miss
                .cmp(&b_role_miss)
                .then_with(|| b_anch.cmp(a_anch)) // anchored (true) first
                .then_with(|| ranks_as_container(&a.role).cmp(&ranks_as_container(&b.role)))
                .then_with(|| {
                    let Some((tx, ty)) = ai_center else {
                        return std::cmp::Ordering::Equal;
                    };
                    let acx = a.bbox.x as f32 + a.bbox.width as f32 / 2.0;
                    let acy = a.bbox.y as f32 + a.bbox.height as f32 / 2.0;
                    let bcx = b.bbox.x as f32 + b.bbox.width as f32 / 2.0;
                    let bcy = b.bbox.y as f32 + b.bbox.height as f32 / 2.0;
                    let da = (acx - tx).powi(2) + (acy - ty).powi(2);
                    let db = (bcx - tx).powi(2) + (bcy - ty).powi(2);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        winner_anchored = decorated.first().map(|(a, _)| *a).unwrap_or(false);
        candidates = decorated.into_iter().map(|(_, c)| c).collect();
    }

    // Trusted-bbox guard: if the best name match sits far outside a trusted AI bbox, it's
    // likely a stray same-named element (a Text "localhost:9876" in the screen corner, nowhere
    // near the tab the AI pointed at). Try the bbox probe and prefer its validated, in-bbox
    // element. Only fires for a trusted model + a name match well outside the bbox. If the
    // probe resolves nothing, what happens next depends on the match's strength: an ANCHORED
    // name match stands (strong name evidence beats a possibly-misgrounded bbox — the bbox is
    // a tiebreaker, never a veto), but a LOOSE fragment match is weak on BOTH signals, so it's
    // dropped and the pipeline falls through to OCR + its corroboration gate ("no pointer
    // beats wrong pointer"; live Krita 2026-07-13: target "Layers", only surviving candidate
    // the menubar's singular "Layer" 1,650 px from a correct trusted bbox — kept back then,
    // pointer landed on the menu bar; OCR would have read the docker title at the right spot).
    //
    // A static label standing in for a control is the second case worth a probe, near or far:
    // Settings > Default apps > Google Chrome, 2026-12-08 -- target button "Set default", boxed
    // on the button; the only names the regex matched were the heading "Set default file types
    // or link types" (Text, Group, List), and the Text's centre sat just inside the box grown
    // threefold, so the pointer went on the heading. The probe stands at the box, so it only
    // wins with a control of the asked-for role that agrees by name; else the label stands.
    if opts.bbox_decisive {
        if let Some(ai) = opts.ai_bbox {
            let far = center_outside_expanded(candidates[0].bbox, ai);
            let label_for_control = !far && label_apart_from_box(&candidates[0], desired_ct, ai);
            if far || label_for_control {
                if label_for_control {
                    log::info!(
                        "[a11y] {target_text:?}: best match is the label {:?} at {:?}, apart from the model's box -- probing the box",
                        candidates[0].name,
                        candidates[0].bbox
                    );
                }
                let (probe_hit, mut probe) = ai_bbox_probe(&automation, ai, desired_ct);
                let probed = probe_hit.clone();
                // A name match far away is not to be traded for a control that does not agree
                // with the target at all (rule 14).
                let mut probe_hit = probe_by_name(probe_hit, &mut probe, target_text);
                // ...unless the label is the control's own state word. Settings > Night light,
                // 2026-12-12: target "Off", nearby "Schedule night light"; the regex found only
                // the Text "Off" beside the switch, and the probe found the switch itself, named
                // "Schedule night light", and refused it for sharing no word with "Off". A
                // control named exactly what the model said is next to the target, touching the
                // label the model named, is the target.
                if probe_hit.is_none() && label_for_control {
                    if let Some(hit) = probed.filter(|h| {
                        state_label_of(&candidates[0], h, opts.nearby_text.as_deref(), target_text)
                    }) {
                        probe.accepted = true;
                        probe.detail = format!(
                            "accepted: {:?} is the control's state text; the control is named for \
                             the nearby label {:?}",
                            candidates[0].name, hit.name
                        );
                        log::info!("[a11y] bbox probe: {}", probe.detail);
                        probe_hit = Some(hit);
                    }
                }
                trace.bbox_probe = Some(probe);
                let probe_hit = probe_hit.filter(|hit| probe_in_front(opts, hit, target_text));
                if let Some(hit) = probe_hit {
                    for c in &candidates {
                        trace.candidates.push(A11yCandidate {
                            name: c.name.clone(),
                            role: c.role.clone(),
                            bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
                            selected: false,
                            reject_reason: Some(
                                if far {
                                    "far from AI bbox — probe preferred"
                                } else {
                                    "a label apart from the AI bbox — probe preferred"
                                }
                                .to_string(),
                            ),
                        });
                    }
                    trace.candidates.push(A11yCandidate {
                        name: hit.name.clone(),
                        role: hit.role.clone(),
                        bbox: (hit.bbox.x, hit.bbox.y, hit.bbox.width, hit.bbox.height),
                        selected: true,
                        reject_reason: None,
                    });
                    trace.elapsed_ms = started.elapsed().as_millis() as u32;
                    return Ok((Some(hit), trace));
                }
                if far && !winner_anchored {
                    for c in &candidates {
                        trace.candidates.push(A11yCandidate {
                            name: c.name.clone(),
                            role: c.role.clone(),
                            bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
                            selected: false,
                            reject_reason: Some(
                                "loose name match far from trusted AI bbox, probe found nothing \
                                 — dropped to OCR"
                                    .to_string(),
                            ),
                        });
                    }
                    trace.elapsed_ms = started.elapsed().as_millis() as u32;
                    return Ok((None, trace));
                }
            }
        }
    }

    // Record candidates in the trace. The first one is selected; the rest are
    // listed with their reject reason so the debug drawer can show why they
    // weren't chosen.
    for (i, c) in candidates.iter().enumerate() {
        trace.candidates.push(A11yCandidate {
            name: c.name.clone(),
            role: c.role.clone(),
            bbox: (c.bbox.x, c.bbox.y, c.bbox.width, c.bbox.height),
            selected: i == 0,
            reject_reason: if i == 0 {
                None
            } else if desired_ct.is_some() || opts.ai_bbox.is_some() {
                Some("ranked lower (role / anchored-name / AI-bbox distance)".to_string())
            } else {
                Some("ranked lower (anchored-name / pass order)".to_string())
            },
        });
    }

    trace.elapsed_ms = started.elapsed().as_millis() as u32;
    Ok((candidates.into_iter().next(), trace))
}

/// Warm a window's UIA tree so Chromium/Electron starts building its **lazy** accessibility
/// tree before the locate runs. Fire-and-forget (errors ignored). Meant to be called on a
/// background thread when the AI begins streaming, so by locate time (seconds later) the tree
/// is materialised and `find_element` hits. No-op for non-Chromium windows (they build eagerly).
pub fn prime(hwnd_raw: usize) {
    if !window_class_is_chromium(hwnd_raw) {
        return;
    }
    let Ok(automation) = UIAutomation::new() else {
        return;
    };
    let hwnd = HWND(hwnd_raw as *mut _);
    let Ok(root) = automation.element_from_handle(hwnd.into()) else {
        return;
    };
    // A deep FindFirst forces UIA to traverse *into* the renderer subtree — that traversal
    // is what actually triggers Chromium/Electron to build its lazy accessibility tree (a
    // shallow get_name walk doesn't reach the render widget, so the tree never materialises).
    // The filter never matches; we only want the traversal it performs. The build it kicks
    // off is ready by the time find_element runs (seconds later, once the AI finishes).
    let started = Instant::now();
    let _ = automation
        .create_matcher()
        .from_ref(&root)
        .depth(40)
        .timeout(1500)
        .filter_fn(Box::new(|_el: &UIElement| Ok(false)))
        .find_first();
    log::info!(
        "a11y::prime walked window {hwnd_raw:#x} in {} ms",
        started.elapsed().as_millis()
    );
}

fn match_in_subtree_all(
    automation: &UIAutomation,
    root: &UIElement,
    name_re: &Arc<Regex>,
    control_type: Option<ControlType>,
    timeout_ms: u64,
) -> Result<Vec<LocateResult>> {
    let re = name_re.clone();
    // Cap the UIA internal timeout at 100ms. The UIA matcher uses this as a
    // "wait for element to appear" poll; if set to the full budget it blocks
    // the whole allocation when nothing is found, starving Passes 2 and 3.
    // The outer deadline already enforces the total budget.
    let internal_timeout = timeout_ms.min(100);
    let matcher = automation
        .create_matcher()
        .from_ref(root)
        .depth(15)
        .timeout(internal_timeout)
        .filter_fn(Box::new(move |el: &UIElement| {
            let name = el.get_name().unwrap_or_default();
            if name.is_empty() {
                return Ok(false);
            }
            // Strip a trailing accelerator ("Playback Alt+I" → "Playback") so the anchored
            // regex matches menu items whose UIA name carries the shortcut suffix.
            let normed = strip_accelerator(&norm_dashes(&name));
            if !re.is_match(&normed) {
                return Ok(false);
            }
            // Control-type check lives HERE, not in `matcher.control_type(ct)`, because that
            // builder takes ONE exact type and so silently excluded the whole button *family*
            // before `ct_family_matches` could be lenient about it (D-4, locator-testing.md).
            // Word exposes every ribbon dropdown as MenuItem — Breaks, Margins, Orientation,
            // Size, Columns, Line Numbers, Hyphenation — while the AI calls them "button"
            // because visually they are, so an exact filter returned ZERO candidates for a
            // plainly visible control. 23 of Word's controls are MenuItem vs 45 Button.
            //
            // Ordered after the regex so the extra get_control_type() COM call is paid only
            // for the handful of elements whose name already matched, not the whole tree.
            match control_type {
                Some(want) => Ok(el
                    .get_control_type()
                    .map(|ct| ct_family_matches(ct, want))
                    .unwrap_or(false)),
                None => Ok(true),
            }
        }));
    match matcher.find_all() {
        Ok(els) => Ok(els
            .into_iter()
            .filter_map(|e| element_to_result(&e))
            .collect()),
        Err(_) => Ok(Vec::new()),
    }
}

/// Name-filter decision for the deep find, tiered by evidence strength:
/// `Some(true)` = anchored match (the name IS the target, modulo accelerator /
/// paren-suffix / keybinding-annotation decoration); `Some(false)` = loose
/// containment, allowed only when the name is **label-sized** relative to the
/// target; `None` = reject. The label-likeness cap is what keeps short targets
/// safe: "to" must match the field named "To", never the tooltip "Attach a file
/// to this item." — prose containing the target word is not a label (live Outlook
/// false hit).
/// Whether a candidate's accessible name is an ANCHORED match for the target — the
/// name IS the target (after accelerator/paren-suffix normalization, or as the
/// leading label before a " (keybinding)" annotation), not merely containing or
/// contained by it. Shared by `deep_name_filter`'s admission tiers and the final
/// candidate ranking: an anchored match ("Layers") must outrank a loose fragment
/// ("Layer", the singular menubar menu — live Krita wrong-pointer, 2026-07-13).
fn candidate_name_anchored(name: &str, name_re: &Regex) -> bool {
    let normed = strip_accelerator(&norm_dashes(name));
    if name_re.is_match(&normed) || name_re.is_match(&strip_paren_suffix(&normed)) {
        return true;
    }
    // Chromium activity-bar pattern (VS Code): the UIA Name is the label followed by a
    // " (keybinding)" annotation and an optional badge, and is sometimes DOUBLED — the live
    // name is `Extensions (Ctrl+Shift+X) - 4 require restart` repeated twice. The label is
    // the leading token before the first " (" annotation; anchored-match THAT. Still exact,
    // so a short target ("To") can't latch onto a longer leading label ("Tools (Ctrl+T)…").
    if let Some(lead) = normed.split(" (").next() {
        if lead != normed && name_re.is_match(lead) {
            return true;
        }
    }
    false
}

fn deep_name_filter(name: &str, needle: &str, name_re: &Regex) -> Option<bool> {
    if name.is_empty() {
        return None;
    }
    if candidate_name_anchored(name, name_re) {
        return Some(true);
    }
    let normed = strip_accelerator(&norm_dashes(name));
    let needle_len = needle.chars().count();
    let cap = (needle_len * 3).max(needle_len + 20);
    if normed.chars().count() <= cap && normed.to_ascii_lowercase().contains(needle) {
        return Some(false);
    }
    None
}

/// Deep, role-aware matcher for Chromium/Electron windows: finds far-down items (VS Code's
/// activity bar, search boxes, …) that the standard passes miss. Uses a **native** UIA
/// control-type OR-condition so `find_all` filters *in-process* — only the few matching
/// elements cross the COM boundary, instead of a per-element round-trip over the whole tree
/// (which made the manual approach take seconds). Restricts to the control types appropriate
/// for the AI's role (a "button" target ignores bulk Text content; a "textbox" target keeps
/// Edit/Text), then name-filters via [`deep_name_filter`] — anchored matches win outright;
/// loose containment ("Search Extensions in Marketplace" for "Search Extensions") only
/// counts when no anchored match exists.
fn deep_role_match(
    automation: &UIAutomation,
    root: &UIElement,
    target: &str,
    role: Option<&str>,
    name_re: &Regex,
    // Out: count of role-matching UIA elements seen before name-filtering (0 = tree not built).
    count: &mut usize,
) -> Vec<LocateResult> {
    let needle = norm_dashes(&target.to_ascii_lowercase());
    if needle.chars().count() < 2 {
        return Vec::new();
    }
    let mut cond = None;
    for &id in role_control_type_ids(role) {
        let Ok(c) =
            automation.create_property_condition(UIProperty::ControlType, Variant::from(id), None)
        else {
            continue;
        };
        cond = Some(match cond.take() {
            None => c,
            Some(prev) => match automation.create_or_condition(prev, c) {
                Ok(o) => o,
                Err(_) => return Vec::new(),
            },
        });
    }
    let Some(cond) = cond else {
        return Vec::new();
    };
    // CacheRequest: batch Name + ControlType + BoundingRectangle so the in-process filter
    // reads CACHED props with zero per-element COM round-trips — the dominant cost on huge
    // Electron trees (a per-element get_name walk took seconds; one batched call is ~ms).
    let cache = match automation.create_cache_request() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let _ = cache.add_property(UIProperty::Name);
    let _ = cache.add_property(UIProperty::ControlType);
    let _ = cache.add_property(UIProperty::BoundingRectangle);
    let els = match root.find_all_build_cache(TreeScope::Descendants, &cond, &cache) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    *count = els.len();
    let mut anchored: Vec<LocateResult> = Vec::new();
    let mut loose: Vec<LocateResult> = Vec::new();
    for el in els {
        let Ok(name) = el.get_cached_name() else {
            continue;
        };
        let Some(is_anchored) = deep_name_filter(&name, &needle, name_re) else {
            continue;
        };
        let Some(r) = element_to_result_cached(&el) else {
            continue;
        };
        if is_anchored {
            anchored.push(r);
        } else {
            loose.push(r);
        }
    }
    if anchored.is_empty() {
        loose
    } else {
        anchored
    }
}

/// Last-resort Pane fallback for custom-toolkit apps (Adobe Lightroom/Photoshop
/// family): their UIA tree types EVERY element as `ControlType.Pane` — layout
/// containers *and* real buttons (Lightroom's Auto button is
/// `Pane "Auto (Bridge View)" 48×19`). The role-family find returns 0 elements
/// there and the matcher rejects every node as a container, so the whole app
/// reads as A11y-opaque. This pass runs only when everything else produced zero
/// candidates and demands stronger evidence than normal elements need:
/// the suffix-stripped name must satisfy the anchored regex AND the rect must
/// be control-sized — a name+size-matched UIA rect is strictly better evidence
/// than the OCR text match we'd otherwise fall back to.
fn pane_fallback_match(
    automation: &UIAutomation,
    root: &UIElement,
    name_re: &Regex,
    // Out: raw-view nodes visited.
    count: &mut usize,
) -> Vec<LocateResult> {
    // Why a RAW-VIEW WALK and not FindAll: Lightroom's real controls are
    // invisible to COM FindAll/FindAllBuildCache — the find returned 273 panes
    // while the raw-view walker saw 603 nodes including the slider rows
    // ('Exposure', 'Vibrance' — verified live 2026-06-12; setting the cache
    // TreeFilter to a true condition changed nothing). Per-node COM is
    // affordable here: pane-world trees are small (~600 nodes ≈ 1.5 s), the
    // pass only runs when everything else returned zero, and a hard time
    // budget caps the worst case.
    const BUDGET_MS: u64 = 2500;
    const MAX_DEPTH: usize = 25;

    let Ok(walker) = automation.get_raw_view_walker() else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_millis(BUDGET_MS);
    let mut out = Vec::new();
    pane_walk(&walker, root, 0, MAX_DEPTH, deadline, name_re, count, &mut out);
    out
}

#[allow(clippy::too_many_arguments)]
fn pane_walk(
    walker: &uiautomation::UITreeWalker,
    el: &UIElement,
    depth: usize,
    max_depth: usize,
    deadline: Instant,
    name_re: &Regex,
    count: &mut usize,
    out: &mut Vec<LocateResult>,
) {
    // Control-sized caps in physical pixels: tall enough for a 200%-DPI button
    // (~4% of a 2160-px screen ≈ 86), wide enough for a long tab label, and a
    // floor that rejects degenerate slivers. Containers (panels: 266×163,
    // 1920×770…) fail the height cap.
    const PANE_MIN: u32 = 6;
    const PANE_MAX_W: u32 = 600;
    const PANE_MAX_H: u32 = 96;

    if depth > max_depth || Instant::now() > deadline {
        return;
    }
    *count += 1;
    if let Ok(name) = el.get_name() {
        let stripped = strip_paren_suffix(&name);
        if !stripped.is_empty() && name_re.is_match(&norm_dashes(&stripped)) {
            if let Ok(rect) = el.get_bounding_rectangle() {
                let left = rect.get_left();
                let top = rect.get_top();
                let width = rect.get_width().max(0) as u32;
                let height = rect.get_height().max(0) as u32;
                if (PANE_MIN..=PANE_MAX_W).contains(&width)
                    && (PANE_MIN..=PANE_MAX_H).contains(&height)
                    && rect_is_onscreen(left, top)
                {
                    let role = el
                        .get_control_type()
                        .map(|ct| format!("{ct:?}"))
                        .unwrap_or_else(|_| "Pane".to_string());
                    out.push(LocateResult {
                        bbox: Rect {
                            x: left,
                            y: top,
                            width,
                            height,
                        },
                        name,
                        role,
                        confidence: 1.0,
                    });
                }
            }
        }
    }
    if let Ok(child) = walker.get_first_child(el) {
        let mut cur = child;
        loop {
            pane_walk(
                walker, &cur, depth + 1, max_depth, deadline, name_re, count, out,
            );
            if Instant::now() > deadline {
                break;
            }
            match walker.get_next_sibling(&cur) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
}

/// True when the AI's role maps to a RESTRICTED control-type family (so a
/// broad retry is worthwhile on a miss). Roles that already map to the broad
/// set would just repeat the identical query.
fn role_restricts_types(role: Option<&str>) -> bool {
    matches!(
        role.map(|r| r.to_ascii_lowercase()).as_deref(),
        Some(
            "textbox"
                | "searchbox"
                | "combobox"
                | "button"
                | "tab"
                | "menuitem"
                | "checkbox"
                | "radio"
                | "link"
                | "listitem"
                | "treeitem"
        )
    )
}

/// UIA `UIA_*ControlTypeId` values to consider in the deep Chromium pass, by AI role family.
/// Clickable roles exclude bulk Text/Edit content; "textbox" keeps it; unknown is broad.
fn role_control_type_ids(role: Option<&str>) -> &'static [i32] {
    // Button 50000, CheckBox 50002, ComboBox 50003, Edit 50004, Hyperlink 50005,
    // ListItem 50007, MenuItem 50011, RadioButton 50013, TabItem 50019, Text 50020,
    // TreeItem 50024, SplitButton 50031.
    const CLICKABLE: &[i32] = &[
        50000, 50019, 50007, 50011, 50005, 50002, 50013, 50003, 50031, 50024,
    ];
    const TEXTUAL: &[i32] = &[50004, 50020, 50003];
    const BROAD: &[i32] = &[
        50000, 50019, 50007, 50011, 50005, 50002, 50013, 50003, 50031, 50024, 50004, 50020,
    ];
    match role.map(|r| r.to_ascii_lowercase()).as_deref() {
        Some("textbox") | Some("searchbox") | Some("combobox") => TEXTUAL,
        Some("button") | Some("tab") | Some("menuitem") | Some("checkbox") | Some("radio")
        | Some("link") | Some("listitem") | Some("treeitem") => CLICKABLE,
        _ => BROAD,
    }
}

fn manual_walk_all(
    root: &UIElement,
    target_norm_lower: &str,
    target_len: usize,
    desired_ct: Option<ControlType>,
    deadline: Instant,
) -> Vec<LocateResult> {
    // Create one UIAutomation + walker for the entire recursive walk instead of
    // one per visited node — the old per-node allocation consumed most of the
    // 100 ms budget before reaching deep WinUI 3 elements (e.g. NavigationViewItem).
    let automation = match UIAutomation::new() {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    let walker = match automation.get_control_view_walker() {
        Ok(w) => w,
        Err(_) => return Vec::new(),
    };
    let mut candidates = Vec::new();
    walk_recursive(
        root,
        &walker,
        0,
        12,
        deadline,
        target_norm_lower,
        target_len,
        desired_ct,
        &mut candidates,
    );
    candidates
        .into_iter()
        .filter_map(|e| element_to_result(&e))
        .collect()
}

/// Name-match decision for the manual walk — pure, unit-tested. Tiers: exact
/// (trimmed) equality → reverse containment (the name is a fragment of the target,
/// e.g. a "Layers" title inside target "Layers panel") → forward containment (the
/// target inside a longer name, word-boundary-guarded for short targets).
///
/// Reverse containment carries a SUBSTANCE gate: a whitespace/punctuation-only
/// name is contained in every multi-word target — live Krita 2026-07-16, an
/// element named `" "` (one space) was the sole "match" for "white canvas" (the
/// space between the words) and won the pointer. Proper-substring matches must
/// carry ≥2 alphanumeric chars; exact equality (a literal "+" button) stays
/// allowed via the equality arm.
fn walk_name_matches(name: &str, target_norm_lower: &str, target_len: usize) -> bool {
    if name.chars().count() > target_len.saturating_mul(4) {
        return false;
    }
    let name_norm = norm_dashes(name).to_ascii_lowercase();
    if name_norm.trim() == target_norm_lower.trim() {
        return true;
    }
    if target_norm_lower.contains(&name_norm) {
        let name_alnum = name_norm.chars().filter(|c| c.is_alphanumeric()).count();
        return name_alnum >= 2;
    }
    if name_norm.contains(target_norm_lower) {
        if target_len >= 4 {
            return true;
        }
        return regex::Regex::new(&format!(r"(?i)\b{}\b", regex::escape(target_norm_lower)))
            .map(|re| re.is_match(&name_norm))
            .unwrap_or(false);
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn walk_recursive(
    element: &UIElement,
    walker: &uiautomation::UITreeWalker,
    depth: u32,
    max_depth: u32,
    deadline: Instant,
    target_norm_lower: &str,
    target_len: usize,
    desired_ct: Option<ControlType>,
    candidates: &mut Vec<UIElement>,
) {
    if depth >= max_depth || Instant::now() > deadline {
        return;
    }

    if let Ok(name) = element.get_name() {
        if !name.is_empty() && walk_name_matches(&name, target_norm_lower, target_len) {
            if let Ok(ct) = element.get_control_type() {
                if !is_container_role(ct) {
                    if let Some(want) = desired_ct {
                        if ct == want {
                            candidates.push(element.clone());
                        }
                    } else {
                        candidates.push(element.clone());
                    }
                }
            }
        }
    }

    if let Ok(mut child) = walker.get_first_child(element) {
        loop {
            walk_recursive(
                &child,
                walker,
                depth + 1,
                max_depth,
                deadline,
                target_norm_lower,
                target_len,
                desired_ct,
                candidates,
            );
            if Instant::now() > deadline {
                break;
            }
            match walker.get_next_sibling(&child) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
}

// Silence unused-import warnings on non-windows targets (module is cfg-gated).
#[allow(dead_code)]
fn _scope_hint(_: TreeScope) {}

#[cfg(all(test, windows))]
mod incremental_walk_live_tests {
    //! "What would we have had at 600 ms / 1500 ms of a call that takes 3,000 ms?"
    //!
    //! On the bulk path that question has no answer: `find_all_build_cache(Descendants)` is
    //! ONE blocking COM call that yields nothing until it returns, which is exactly why the
    //! budget can abandon the wait but never shorten the work. Partial data only exists if
    //! the tree is walked incrementally — and `excel_pruned_walk` already does that, already
    //! takes a deadline, and is Excel-specific in name only.
    //!
    //! So this runs that walk against any window, stamping each context-type element with the
    //! moment it was discovered, and reports what a deadline at 600 / 1000 / 1500 / 2000 ms
    //! would have captured versus letting it run to completion. It also compares the walk's
    //! finished set against the bulk call's, since a cheaper partial is worthless if the walk
    //! finds different elements.
    //!
    //!   cargo test --lib incremental_walk_coverage_live -- --ignored --nocapture
    use super::*;

    #[test]
    #[ignore]
    fn incremental_walk_coverage_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");

        let automation = UIAutomation::new().expect("uia");
        let root = automation
            .element_from_handle((hwnd as isize).into())
            .expect("element_from_handle");
        let true_cond = automation.create_true_condition().expect("true cond");
        let cache = automation.create_cache_request().expect("cache");
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);
        let _ = cache.add_property(UIProperty::BoundingRectangle);
        let _ = cache.add_property(UIProperty::IsOffscreen);
        let _ = cache.add_property(UIProperty::ClassName);
        let _ = cache.add_property(UIProperty::IsEnabled);

        // --- the incremental walk, with a discovery timestamp per element ---------------
        let started = Instant::now();
        let far_deadline = started + Duration::from_secs(30);
        let mut seen: std::collections::HashSet<ClassRectSignature> =
            std::collections::HashSet::new();
        let mut found: Vec<(u128, String)> = Vec::new();
        excel_pruned_walk(
            &root,
            SCROLLBAR_SCAN_DEPTH,
            &true_cond,
            None,
            &cache,
            &mut seen,
            far_deadline,
            &mut |el, _class| {
                if matches!(el.get_cached_control_type(), Ok(ct) if is_context_ct(ct)) {
                    if let Ok(n) = el.get_cached_name() {
                        if !n.trim().is_empty() {
                            found.push((started.elapsed().as_millis(), n));
                        }
                    }
                }
            },
        );
        let walk_total = started.elapsed().as_millis();
        println!(
            "\n  incremental walk: {} named context elements in {} ms",
            found.len(),
            walk_total
        );
        for cut in [600u128, 1000, 1500, 2000, 3000] {
            let n = found.iter().filter(|(t, _)| *t <= cut).count();
            let pct = if found.is_empty() {
                0.0
            } else {
                100.0 * n as f64 / found.len() as f64
            };
            println!("    by {cut:>5} ms: {n:>4} elements ({pct:>5.1}% of the finished walk)");
        }

        // --- the bulk call, for the same window, to compare the finished sets ------------
        let bulk_started = Instant::now();
        let bulk = enumerate_context_elements(hwnd);
        let bulk_ms = bulk_started.elapsed().as_millis();
        match &bulk {
            Ok(v) => {
                let walk_names: std::collections::HashSet<&str> =
                    found.iter().map(|(_, n)| n.as_str()).collect();
                let bulk_names: std::collections::HashSet<&str> =
                    v.iter().map(|e| e.name.as_str()).collect();
                let only_bulk = bulk_names.difference(&walk_names).count();
                let only_walk = walk_names.difference(&bulk_names).count();
                println!("  bulk call:        {} elements in {} ms", v.len(), bulk_ms);
                println!("    names only the bulk call found: {only_bulk}");
                println!("    names only the walk found:      {only_walk}");
            }
            Err(e) => println!("  bulk call: FAILED in {bulk_ms} ms — {e}"),
        }
    }

    /// The single-shot test above suggested the pruned walk beats the bulk `Descendants`
    /// call outright on Word. That is a big enough claim to deserve an A/B rather than one
    /// sample: the bulk path is bimodal (~47 % over budget), so a single slow reading could
    /// be an unlucky draw, and running the walk first could plausibly warm something for it.
    ///
    /// Alternates the two, starting with the bulk call on even rounds so neither order is
    /// privileged, and reports both distributions plus set agreement.
    ///
    ///   cargo test --lib walk_vs_bulk_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn walk_vs_bulk_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let rounds: usize = std::env::var("NAVISUAL_TEST_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);

        let mut walk_ms: Vec<u128> = Vec::new();
        let mut bulk_ms: Vec<u128> = Vec::new();
        let mut bulk_fail = 0usize;
        let mut agreement: Vec<(usize, usize, usize)> = Vec::new(); // (walk, bulk, shared)

        for round in 1..=rounds {
            let bulk_first = round % 2 == 0;
            let do_walk = |out: &mut Vec<u128>| -> std::collections::HashSet<String> {
                let automation = UIAutomation::new().expect("uia");
                let root = automation
                    .element_from_handle((hwnd as isize).into())
                    .expect("handle");
                let true_cond = automation.create_true_condition().expect("cond");
                let cache = automation.create_cache_request().expect("cache");
                let _ = cache.add_property(UIProperty::Name);
                let _ = cache.add_property(UIProperty::ControlType);
                let _ = cache.add_property(UIProperty::BoundingRectangle);
                let _ = cache.add_property(UIProperty::IsOffscreen);
                let _ = cache.add_property(UIProperty::ClassName);
                let _ = cache.add_property(UIProperty::IsEnabled);
                let mut seen: std::collections::HashSet<ClassRectSignature> =
                    std::collections::HashSet::new();
                let mut names = std::collections::HashSet::new();
                let t = Instant::now();
                excel_pruned_walk(
                    &root,
                    SCROLLBAR_SCAN_DEPTH,
                    &true_cond,
                    None,
                    &cache,
                    &mut seen,
                    t + Duration::from_secs(30),
                    &mut |el, _c| {
                        if matches!(el.get_cached_control_type(), Ok(ct) if is_context_ct(ct)) {
                            if let Ok(n) = el.get_cached_name() {
                                if !n.trim().is_empty() {
                                    names.insert(n);
                                }
                            }
                        }
                    },
                );
                out.push(t.elapsed().as_millis());
                names
            };
            let do_bulk = |out: &mut Vec<u128>| -> Option<std::collections::HashSet<String>> {
                let t = Instant::now();
                let r = enumerate_context_elements(hwnd);
                out.push(t.elapsed().as_millis());
                r.ok().map(|v| v.into_iter().map(|e| e.name).collect())
            };

            let (w, b) = if bulk_first {
                let b = do_bulk(&mut bulk_ms);
                let w = do_walk(&mut walk_ms);
                (w, b)
            } else {
                let w = do_walk(&mut walk_ms);
                let b = do_bulk(&mut bulk_ms);
                (w, b)
            };
            match b {
                Some(b) => {
                    let shared = w.intersection(&b).count();
                    agreement.push((w.len(), b.len(), shared));
                    println!(
                        "  round {round:2} ({}): walk {:>5} ms / {:>3} names | bulk {:>5} ms / {:>3} names | shared {shared}",
                        if bulk_first { "bulk first" } else { "walk first" },
                        walk_ms.last().unwrap(),
                        w.len(),
                        bulk_ms.last().unwrap(),
                        b.len()
                    );
                }
                None => {
                    bulk_fail += 1;
                    println!(
                        "  round {round:2} ({}): walk {:>5} ms / {:>3} names | bulk {:>5} ms  OVER BUDGET",
                        if bulk_first { "bulk first" } else { "walk first" },
                        walk_ms.last().unwrap(),
                        w.len(),
                        bulk_ms.last().unwrap()
                    );
                }
            }
        }

        let med = |mut v: Vec<u128>| -> u128 {
            v.sort_unstable();
            v[v.len() / 2]
        };
        println!(
            "\n  walk: median {} ms, max {} ms",
            med(walk_ms.clone()),
            walk_ms.iter().max().unwrap()
        );
        println!(
            "  bulk: median {} ms, max {} ms, over budget {bulk_fail}/{rounds}",
            med(bulk_ms.clone()),
            bulk_ms.iter().max().unwrap()
        );
        if let Some((w, b, s)) = agreement.last() {
            println!("  last agreeing round: walk {w} names, bulk {b} names, {s} shared");
        }
    }

    /// Does the bulk query's RESULT COUNT fluctuate, not just its duration? Two measurements
    /// hours apart disagreed wildly on the identical root: 6 unique names one time, 148
    /// descendants another. If the count really does collapse, then "the walk finds more than
    /// the bulk query" is a statement about *when you asked*, and every comparison in item 0e
    /// has to be re-read in that light.
    ///
    /// Records count AND duration together, which no earlier probe did — the duration probes
    /// ignored the count and the coverage probes ignored the clock.
    ///
    ///   cargo test --lib bulk_stability_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bulk_stability_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let rounds: usize = std::env::var("NAVISUAL_TEST_RUNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20);
        let automation = UIAutomation::new().expect("uia");
        let root = automation
            .element_from_handle((hwnd as isize).into())
            .expect("handle");
        let cache = automation.create_cache_request().expect("cache");
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);
        let mut cond = None;
        for &id in CONTEXT_CT_IDS {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .expect("cond");
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation.create_or_condition(prev, c).expect("or"),
            });
        }
        let cond = cond.expect("cond");

        println!("  round      ms   elements");
        let mut counts = Vec::new();
        for i in 1..=rounds {
            let t = Instant::now();
            let n = root
                .find_all_build_cache(TreeScope::Descendants, &cond, &cache)
                .map(|v| v.len())
                .unwrap_or(0);
            let ms = t.elapsed().as_millis();
            counts.push((ms, n));
            println!("  {i:5}  {ms:6}  {n:9}");
            std::thread::sleep(Duration::from_millis(400));
        }
        let full = counts.iter().filter(|(_, n)| *n > 100).count();
        let empty = counts.iter().filter(|(_, n)| *n < 20).count();
        println!(
            "\n  rounds returning a full tree (>100): {full}/{rounds}\n  \
             rounds returning near-nothing (<20): {empty}/{rounds}"
        );
    }

    /// What ARE the popup roots, and how did another application's elements appear under a
    /// Word target? `collect_owned_popups` is PID-gated, so a foreign *window* should be
    /// structurally impossible — which means either the gate is not doing what it reads like,
    /// or the foreign names arrive through the UIA tree rather than through the root set.
    /// This dumps every root with its owning process and a sample of what its bulk query
    /// returns, so the answer is observed instead of reasoned about.
    ///
    ///   cargo test --lib popup_roots_diagnostic_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn popup_roots_diagnostic_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let automation = UIAutomation::new().expect("uia");

        let target = HWND(hwnd as *mut std::ffi::c_void);
        let mut target_pid = 0u32;
        unsafe { GetWindowThreadProcessId(target, Some(&mut target_pid)) };
        println!("  target hwnd={hwnd} pid={target_pid}");

        let popups = collect_owned_popups(target);
        println!("  collect_owned_popups returned {} window(s)", popups.len());

        let cache = automation.create_cache_request().expect("cache");
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);

        let mut cond = None;
        for &id in CONTEXT_CT_IDS {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .expect("cond");
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation.create_or_condition(prev, c).expect("or"),
            });
        }
        let cond = cond.expect("cond");

        let mut all: Vec<HWND> = popups.clone();
        all.push(target);
        for h in all {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
            let Ok(el) = automation.element_from_handle(h.into()) else {
                println!("  root {:?}: element_from_handle FAILED", h.0);
                continue;
            };
            let cls = el.get_classname().unwrap_or_default();
            let nm: String = el
                .get_name()
                .unwrap_or_default()
                .chars()
                .take(46)
                .collect();
            let n = el
                .find_all_build_cache(TreeScope::Descendants, &cond, &cache)
                .map(|v| v.len())
                .unwrap_or(0);
            println!(
                "  root hwnd={:?} pid={pid}{} class={cls:?}\n       name={nm:?}  bulk-descendants={n}",
                h.0,
                if pid == target_pid { "" } else { "  <-- FOREIGN PID" }
            );
            if let Ok(v) = el.find_all_build_cache(TreeScope::Descendants, &cond, &cache) {
                for e in v.iter().take(6) {
                    let en: String =
                        e.get_cached_name().unwrap_or_default().chars().take(52).collect();
                    if !en.trim().is_empty() {
                        println!("         · {en}");
                    }
                }
            }
        }
    }

    /// Speed is settled (walk ~491 ms median vs bulk ~2,065 ms, 8/8 over budget). **Coverage
    /// is the question that decides anything**, and it could not be answered above because the
    /// bulk call refuses to return its result once over budget — so this reimplements BOTH
    /// gather strategies inside the test, budget-free, over the identical root set, condition
    /// set and cache request. Any difference is then the strategy, not the plumbing.
    ///
    /// A 4x speedup that silently drops a fifth of the elements is not a win; it is a
    /// different bug.
    ///
    ///   cargo test --lib walk_vs_bulk_coverage_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn walk_vs_bulk_coverage_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");

        let automation = UIAutomation::new().expect("uia");
        // ONE root: the target window itself. The production path also searches owned popups,
        // but including them here polluted a first attempt with other applications' elements
        // ("Foxit PDF Editor - 1 running window", desktop shortcuts), which made the two sides
        // incomparable. Both strategies iterate roots identically, so the strategy question is
        // answered on a single root — and answering it on a clean one is the point.
        let roots: Vec<UIElement> = vec![automation
            .element_from_handle((hwnd as isize).into())
            .expect("handle")];
        for r in &roots {
            println!(
                "  root: class={:?} name={:?} ct={:?}",
                r.get_classname().unwrap_or_default(),
                r.get_name().unwrap_or_default().chars().take(40).collect::<String>(),
                r.get_control_type().map(|c| c as i32),
            );
        }
        // Per-control-type census through the SAME condition machinery, one type at a time.
        // If the OR of twelve returns 6 while the individual types return hundreds, the bug is
        // in how the condition is composed, not in the tree.
        for &id in CONTEXT_CT_IDS {
            if let Ok(c) =
                automation.create_property_condition(UIProperty::ControlType, Variant::from(id), None)
            {
                let n = roots[0]
                    .find_all(TreeScope::Descendants, &c)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if n > 0 {
                    println!("    ct {id}: {n}");
                }
            }
        }

        let cache = automation.create_cache_request().expect("cache");
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);
        let _ = cache.add_property(UIProperty::BoundingRectangle);
        let _ = cache.add_property(UIProperty::IsOffscreen);
        let _ = cache.add_property(UIProperty::ClassName);
        let _ = cache.add_property(UIProperty::IsEnabled);

        // --- bulk: the OR-of-12-control-types Descendants search, per root, no budget -----
        let mut cond = None;
        for &id in CONTEXT_CT_IDS {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .expect("cond");
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation.create_or_condition(prev, c).expect("or"),
            });
        }
        let cond = cond.expect("non-empty");
        let t = Instant::now();
        let mut bulk: std::collections::HashSet<String> = std::collections::HashSet::new();
        for root in &roots {
            if let Ok(v) = root.find_all_build_cache(TreeScope::Descendants, &cond, &cache) {
                for el in v {
                    if let Ok(n) = el.get_cached_name() {
                        if !n.trim().is_empty() {
                            bulk.insert(n);
                        }
                    }
                }
            }
        }
        let bulk_ms = t.elapsed().as_millis();

        // --- walk: the pruned children-scoped walk, same roots, no deadline pressure ------
        let true_cond = automation.create_true_condition().expect("true");
        let t = Instant::now();
        let mut walk: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut seen: std::collections::HashSet<ClassRectSignature> =
            std::collections::HashSet::new();
        for root in &roots {
            excel_pruned_walk(
                root,
                SCROLLBAR_SCAN_DEPTH,
                &true_cond,
                None,
                &cache,
                &mut seen,
                Instant::now() + Duration::from_secs(60),
                &mut |el, _c| {
                    if matches!(el.get_cached_control_type(), Ok(ct) if is_context_ct(ct)) {
                        if let Ok(n) = el.get_cached_name() {
                            if !n.trim().is_empty() {
                                walk.insert(n);
                            }
                        }
                    }
                },
            );
        }
        let walk_ms = t.elapsed().as_millis();

        // char-wise, not byte-wise: a first attempt panicked slicing a CJK name mid-character.
        let clip = |s: &str| -> String { s.chars().take(70).collect() };
        println!("  bulk: {:>4} unique names in {:>5} ms", bulk.len(), bulk_ms);
        println!("  walk: {:>4} unique names in {:>5} ms", walk.len(), walk_ms);
        let only_bulk: Vec<&String> = bulk.difference(&walk).collect();
        let only_walk: Vec<&String> = walk.difference(&bulk).collect();
        println!("  shared: {}", bulk.intersection(&walk).count());
        println!("  MISSED BY THE WALK ({}):", only_bulk.len());
        for n in only_bulk.iter().take(25) {
            println!("     {}", clip(n));
        }
        println!("  found only by the walk ({}):", only_walk.len());
        for n in only_walk.iter().take(15) {
            println!("     {}", clip(n));
        }
    }
}

#[cfg(test)]
mod probe_name_tests {
    use super::probe_name_agrees;

    /// Every accepted probe in the founder's locate log, 2026-10-11, and the live Notepad case.
    #[test]
    fn the_wrong_pointers_in_the_log_are_refused_and_the_rest_pass() {
        // Wrong control: refused.
        assert!(!probe_name_agrees("OK", Some("End of Quick Access - Screenshots")));
        assert!(!probe_name_agrees("云服务器 ECS", Some("轻量应用服务器 SAS 以经济高效的方式实时运行轻量级应用程序")));
        assert!(!probe_name_agrees("Excel", Some("Word - 1 running window")));
        assert!(!probe_name_agrees("Format", Some("File")));
        // Right control: still accepted.
        assert!(probe_name_agrees("...", Some("More options")), "a glyph cannot be judged by name");
        assert!(probe_name_agrees(">_", Some("复制 CLI 命令 Claude Code")), "nor can this one");
        assert!(probe_name_agrees("确定", Some("确 定")), "spaces inside a CJK label");
        assert!(probe_name_agrees("Printer", None), "an unnamed button is what the probe is for");
        assert!(probe_name_agrees("Continue", Some("Continue as someone")));
        assert!(probe_name_agrees("更多", Some("更多 down")));
        assert!(probe_name_agrees("Excel", Some("Excel - 1 running window")));
        assert!(probe_name_agrees("Updated+Estimate (1).PDF", Some("Updated+Estimate (1).PDF")));
        // Short Latin targets are not matched inside longer words.
        assert!(!probe_name_agrees("OK", Some("Bookmarks")));
    }
}

#[cfg(test)]
mod label_tests {
    use super::{label_apart_from_box, ControlType};
    use crate::capture::Rect;
    use crate::locator::LocateResult;

    fn found(role: &str, x: i32, y: i32, width: u32, height: u32) -> LocateResult {
        LocateResult { bbox: Rect { x, y, width, height }, name: "label".into(), role: role.into(), confidence: 1.0 }
    }

    /// Settings > Default apps, 2026-12-08, and the OrcaSlicer rows of the same shape.
    #[test]
    fn a_label_apart_from_the_box_of_a_control_is_probed() {
        let ai = Rect { x: 1100, y: 201, width: 127, height: 35 };
        let heading = found("Text", 395, 284, 851, 20);
        assert!(label_apart_from_box(&heading, Some(ControlType::Button), ai), "Set default -> the heading below the button");
        // OrcaSlicer: the box on the check box square, the label right of it.
        let ai = Rect { x: 631, y: 478, width: 28, height: 20 };
        let label = found("Text", 661, 479, 150, 17);
        assert!(label_apart_from_box(&label, Some(ControlType::CheckBox), ai));
        // A label the box touches stands: the model may have boxed the label itself.
        let ai = Rect { x: 650, y: 478, width: 40, height: 20 };
        assert!(!label_apart_from_box(&label, Some(ControlType::CheckBox), ai));
        // Not a label, no role asked for, or a heading asked for: nothing to probe for.
        let ai = Rect { x: 1100, y: 201, width: 127, height: 35 };
        assert!(!label_apart_from_box(&found("Button", 395, 284, 851, 20), Some(ControlType::Button), ai));
        assert!(!label_apart_from_box(&heading, None, ai));
        assert!(!label_apart_from_box(&heading, Some(ControlType::Text), ai));
    }

    /// Settings > Night light, 2026-12-12: the Text "Off" at the regex, the switch at the box,
    /// named for the row ("Schedule night light"), which is the model's nearby_text. On the
    /// Display page the same switch measured 73x41 around its "Off".
    #[test]
    fn a_state_word_beside_a_switch_named_for_the_nearby_label_is_the_switch() {
        let off = LocateResult { bbox: Rect { x: 1217, y: 338, width: 21, height: 20 }, name: "Off".into(), role: "Text".into(), confidence: 1.0 };
        let switch = |name: &str, x: i32| LocateResult { bbox: Rect { x, y: 328, width: 73, height: 41 }, name: name.into(), role: "Button".into(), confidence: 1.0 };
        let nearby = Some("Schedule night light");
        // Around the label, or just right of it.
        assert!(super::state_label_of(&off, &switch("Schedule night light", 1210), nearby, "Off"));
        assert!(super::state_label_of(&off, &switch("Schedule night light", 1246), nearby, "Off"));
        // Case and punctuation do not matter; a longer name holding the label still agrees.
        assert!(super::state_label_of(&off, &switch("schedule night light", 1246), Some("Schedule night light:"), "Off"));
        assert!(super::state_label_of(&off, &switch("Night light (off until 5:14 PM)", 1246), Some("Night light"), "Off"));
        // A control named for something else, no nearby label, or one too short: refused.
        assert!(!super::state_label_of(&off, &switch("Turn on now", 1246), nearby, "Off"));
        assert!(!super::state_label_of(&off, &switch("Schedule night light", 1246), None, "Off"));
        assert!(!super::state_label_of(&off, &switch("On", 1246), Some("On"), "Off"));
        // A nearby label that is the target itself says nothing new.
        assert!(!super::state_label_of(&off, &switch("Off", 1246), Some("Off"), "Off"));
        // Far along the line, or on another line: not this label's control.
        assert!(!super::state_label_of(&off, &switch("Schedule night light", 1300), nearby, "Off"));
        let below = LocateResult { bbox: Rect { x: 1210, y: 400, width: 73, height: 41 }, ..switch("Schedule night light", 1210) };
        assert!(!super::state_label_of(&off, &below, nearby, "Off"));
    }

    /// 2026-12-08: the primary screen shared, "Start" found on the other screen's taskbar.
    #[test]
    fn a_match_on_another_screen_is_off_the_shared_one() {
        let primary = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        assert!(!super::centre_inside(&Rect { x: -1290, y: 1032, width: 46, height: 49 }, &primary));
        assert!(super::centre_inside(&Rect { x: 630, y: 1032, width: 46, height: 49 }, &primary));
        // A box straddling the edge belongs where its centre is.
        assert!(!super::centre_inside(&Rect { x: -40, y: 10, width: 60, height: 20 }, &primary));
        assert!(super::centre_inside(&Rect { x: -10, y: 10, width: 60, height: 20 }, &primary));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_popup_is_the_targets_only_when_it_is_a_menu_or_the_targets_dialog() {
        // (owned, owned_by_target, owner_visible, is_popup, has_caption)
        assert!(!super::is_targets_popup(false, false, false, true, true), "another UWP frame: unowned popup with a title bar");
        assert!(super::is_targets_popup(false, false, false, true, false), "a menu or dropdown (VLC's Qt menus are unowned)");
        assert!(super::is_targets_popup(true, true, true, false, true), "the target's own dialog");
        assert!(super::is_targets_popup(true, false, false, false, true), "a dialog owned by an invisible helper window");
        assert!(!super::is_targets_popup(true, false, true, false, true), "another visible window's dialog");
        assert!(!super::is_targets_popup(false, false, false, false, true), "another plain top-level window");
    }

    /// Live probe for the popup roots: what [Screen Elements] would carry for the front-most window
    /// whose title contains NAVISUAL_LIVE_TITLE, and which roots it was gathered from.
    #[test]
    #[ignore = "reads a live window; run by name"]
    fn live_context_list_for_a_window() {
        let title = std::env::var("NAVISUAL_LIVE_TITLE").expect("NAVISUAL_LIVE_TITLE");
        let hwnd = crate::capture::find_window_by_title(&title, "").expect("no window with that title");
        let roots = super::collect_owned_popups(windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void));
        let automation = uiautomation::UIAutomation::new().expect("UIAutomation");
        let elements: usize = roots.iter().map(|&p| unsafe { super::popup_root_elements(&automation, p) }.len()).sum();
        let els = super::enumerate_context_elements(hwnd).expect("enumeration");
        println!(
            "\n[live] {} popup window(s) as {} UIA root(s); {} elements; names: {:?}",
            roots.len(),
            elements,
            els.len(),
            els.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()
        );
    }

    /// The roles `find_element` compares are `format!("{ct:?}")`; a renamed variant would make
    /// the container tiebreak silently match nothing.
    #[test]
    fn container_roles_are_spelled_as_the_ranking_formats_them() {
        use uiautomation::controls::ControlType as C;
        for ct in [C::Menu, C::MenuBar, C::ToolBar, C::Pane, C::Window, C::Group, C::Tab, C::StatusBar, C::TitleBar] {
            assert!(super::ranks_as_container(&format!("{ct:?}")), "{ct:?}");
        }
        for ct in [C::MenuItem, C::ListItem, C::Button, C::List, C::Tree, C::Table, C::Edit, C::Text] {
            assert!(!super::ranks_as_container(&format!("{ct:?}")), "{ct:?}");
        }
    }

    /// Live probe: the accessibility tree of the window whose title contains NAVISUAL_LIVE_TITLE,
    /// with its popups, through the app's own UIA client -- the managed .NET client a PowerShell
    /// probe uses sees a different tree in LibreOffice. NAVISUAL_LIVE_REGION="x,y,w,h" keeps only
    /// what overlaps it.
    #[test]
    #[ignore = "reads a live window; run by name"]
    fn live_ui_tree_for_a_window() {
        let title = std::env::var("NAVISUAL_LIVE_TITLE").expect("NAVISUAL_LIVE_TITLE");
        let hwnd = crate::capture::find_window_by_title(&title, "").expect("no window with that title");
        let region: Option<Vec<i32>> = std::env::var("NAVISUAL_LIVE_REGION")
            .ok()
            .map(|r| r.split(',').map(|s| s.trim().parse().unwrap()).collect());
        let nodes = super::snapshot_ui_tree(hwnd).expect("tree");
        println!("\n[live] {} node(s)", nodes.len());
        for n in nodes {
            let r = n.rect;
            if let Some(g) = &region {
                if r[0] + r[2] <= g[0] || r[0] >= g[0] + g[2] || r[1] + r[3] <= g[1] || r[1] >= g[1] + g[3] {
                    continue;
                }
            }
            println!("[live]   {} {:?} {:?} value={:?}", n.role, n.name, r, n.value);
        }
    }

    /// Live probe for Pass 1: where `find_element` lands NAVISUAL_LIVE_TARGET in the window whose
    /// title contains NAVISUAL_LIVE_TITLE -- with a menu open, its item rather than the ribbon
    /// control of the same name.
    #[test]
    #[ignore = "reads a live window; run by name"]
    fn live_find_element_in_a_window() {
        let title = std::env::var("NAVISUAL_LIVE_TITLE").expect("NAVISUAL_LIVE_TITLE");
        let target = std::env::var("NAVISUAL_LIVE_TARGET").expect("NAVISUAL_LIVE_TARGET");
        let hwnd = crate::capture::find_window_by_title(&title, "").expect("no window with that title");
        let opts = crate::locator::orchestrator::LocateOptions {
            target_hwnd: Some(hwnd),
            a11y_timeout_ms: 8000,
            ..Default::default()
        };
        let (hit, trace) = super::find_element(&target, &opts).expect("find_element");
        println!("\n[live] '{target}' -> {:?}", hit.map(|h| (h.bbox, h.role)));
        println!("[live] {} root(s); candidates:", trace.search_roots_count);
        for c in &trace.candidates {
            println!("[live]   {} '{}' {:?} selected={} {:?}", c.role, c.name, c.bbox, c.selected, c.reject_reason);
        }
    }

    use super::{build_name_regex, norm_dashes, strip_accelerator, walk_name_matches};
    use super::target_has_matchable_name;

    /// Live 2026-09-04, File Explorer. The AI asked for the toolbar overflow
    /// button by its visible label, "...". Every character is a non-word
    /// character, and the ellipsis stripper treated the WHOLE target as a
    /// truncation marker, so the anchored pattern became `^[\W_]*[\W_]*$` — which
    /// matches the EMPTY STRING. It matched five unnamed 17x17 Text nodes in the
    /// notification area on the other monitor and returned hit_a11y 2,500 px from
    /// a correctly-grounded AI bbox. The user saw no pointer.
    #[test]
    fn a_punctuation_only_target_matches_itself_and_nothing_else() {
        let re = build_name_regex("...", false).expect("\"...\" is a real label, not a truncation");
        assert!(re.is_match("..."), "an element literally named ... must be findable");
        assert!(!re.is_match(""), "THE BUG: an empty name must never match");
        assert!(!re.is_match("...."), "no loose padding for punctuation-only targets");
        assert!(!re.is_match(". . ."));
        assert!(!re.is_match("See more"));
    }

    #[test]
    fn stripping_never_consumes_the_whole_target() {
        // The stripper exists so a clipped label still matches the full UIA name.
        // It must not fire when the label IS the marker.
        let (core, prefix) = crate::locator::strip_trailing_ellipsis("...");
        assert_eq!(core, "...");
        assert!(!prefix);
        // The case it was built for still works.
        let (core, prefix) = crate::locator::strip_trailing_ellipsis("Sum of Output USD per…");
        assert_eq!(core, "Sum of Output USD per");
        assert!(prefix, "a long clipped label stays a prefix match");
    }

    #[test]
    fn ordinary_targets_are_unaffected() {
        for t in ["Insert", "OK", "2", "Sum of Output USD per…", "Layers"] {
            assert!(target_has_matchable_name(t));
            assert!(build_name_regex(t, false).is_ok(), "{t:?} must still build");
        }
        // Only a genuinely empty target has nothing to anchor on.
        assert!(!target_has_matchable_name("   "));
        assert!(build_name_regex("   ", false).is_err());
    }

    #[test]
    fn walk_match_rejects_insubstantial_fragment_names() {
        // Live Krita 2026-07-16: an element named " " was the sole "match" for
        // "white canvas" (the space between the words) and won the pointer.
        assert!(!walk_name_matches(" ", "white canvas", 12));
        assert!(!walk_name_matches("-", "auto-save", 9));
        assert!(!walk_name_matches("e", "eye icon", 8));
        // Substantial fragments still match (a "Layers" title for "Layers panel").
        assert!(walk_name_matches("Layers", "layers panel", 12));
        // Exact equality survives even for symbol-only names (the "+" add button).
        assert!(walk_name_matches("+", "+", 1));
        // Forward containment unchanged.
        assert!(walk_name_matches("Tool Options tab", "tool options", 12));
    }

    #[test]
    fn accelerator_suffix_is_stripped() {
        assert_eq!(strip_accelerator("Playback Alt+I"), "Playback");
        assert_eq!(strip_accelerator("Media Alt+M"), "Media");
        assert_eq!(strip_accelerator("Save\tCtrl+S"), "Save");
        assert_eq!(strip_accelerator("Zoom In Ctrl++"), "Zoom In");
        assert_eq!(strip_accelerator("文件(&F)"), "文件");
    }

    #[test]
    fn ordinary_labels_are_never_truncated() {
        // "Alt" as a word without "+key" must not trigger the strip.
        assert_eq!(strip_accelerator("Alt text label"), "Alt text label");
        assert_eq!(strip_accelerator("Cut"), "Cut");
        assert_eq!(strip_accelerator("Control Panel"), "Control Panel");
    }

    /// Shell surfaces label a control with its app name PLUS its state, so the
    /// `$`-anchored window-scope pattern can never match one. Live 2026-10-01: asking to
    /// open Excel on an empty desktop found nothing by name, fell through to the AI-bbox
    /// probe, and pointed at "Word - 1 running window" instead.
    #[test]
    fn shell_scope_matches_taskbar_button_names() {
        let re = build_name_regex("Excel", true).unwrap();
        // The real names Shell_TrayWnd exposes, measured on this machine.
        assert!(re.is_match(&norm_dashes("Excel - 1 running window")));
        assert!(re.is_match(&norm_dashes("Excel pinned")));
        assert!(re.is_match(&norm_dashes("Excel")));
        // Still a different app, not a longer word that merely starts the same: the
        // character after the target has to be a non-word one.
        assert!(!re.is_match(&norm_dashes("Excelsior")));
        assert!(!re.is_match(&norm_dashes("Word - 1 running window")));

        // Window scope is unchanged -- the suffixed form must NOT match there, or every
        // app would start matching its neighbours' labels.
        let strict = build_name_regex("Excel", false).unwrap();
        assert!(strict.is_match(&norm_dashes("Excel")));
        assert!(!strict.is_match(&norm_dashes("Excel - 1 running window")));
    }

    #[test]
    fn anchored_regex_rejects_partial_label() {
        let re = build_name_regex("insert", false).unwrap();
        assert!(re.is_match("Insert"));
        assert!(re.is_match("← Insert")); // leading non-word chars allowed
        assert!(!re.is_match("Insert Space")); // extra word → reject
        assert!(!re.is_match("InsertedText"));
    }

    #[test]
    fn truncated_target_becomes_prefix_match() {
        // Model copied a clipped "…" label; UIA names are never truncated,
        // so the core must prefix-match the full accessible name.
        let re = build_name_regex("Sum of Output USD per…", false).unwrap();
        assert!(re.is_match("Sum of Output USD per 1M tokens"));
        assert!(!re.is_match("Total Output"));
    }

    #[test]
    fn unicode_dashes_normalise_to_ascii() {
        assert_eq!(norm_dashes("a\u{2014}b"), "a-b"); // em dash
        assert_eq!(norm_dashes("a\u{2013}b"), "a-b"); // en dash
        assert_eq!(norm_dashes("a-b"), "a-b");
    }

    #[test]
    fn paren_suffix_strips_one_trailing_group() {
        use super::strip_paren_suffix;
        // Adobe-style view-class suffix (Lightroom's Pane names).
        assert_eq!(strip_paren_suffix("Auto (Bridge View)"), "Auto");
        // Only ONE trailing group — internal parens survive.
        assert_eq!(strip_paren_suffix("Copy (1) (Bridge View)"), "Copy (1)");
        // No suffix → unchanged.
        assert_eq!(strip_paren_suffix("Develop_BasicView"), "Develop_BasicView");
        assert_eq!(strip_paren_suffix("Auto"), "Auto");
    }

    // Live diagnostic: WebView2-hybrid detection (e.g. new Outlook). Pass the
    // target window handle as decimal in NAVISUAL_TEST_HWND.
    // Run: $env:NAVISUAL_TEST_HWND=<hwnd>; cargo test --lib chromium_detection_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn chromium_detection_live() {
        let hwnd: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        assert!(
            super::window_class_is_chromium(hwnd),
            "expected a Chromium (child) window to be detected"
        );
    }

    // Live diagnostic: every toggle-sized control in a window, and what `borrowed_toggle_label`
    // makes of its name. Made for OrcaSlicer's Create Filament dialog (2026-12-07). The window
    // must be on top: the label is read by point. Pass its handle (decimal) in NAVISUAL_TEST_HWND.
    // Run: $env:NAVISUAL_TEST_HWND=<hwnd>; cargo test --lib borrowed_label_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn borrowed_label_live() {
        use super::{ControlType, Rect, UIElement};
        use uiautomation::UIAutomation;
        use windows::Win32::Foundation::HWND;
        let hwnd_raw: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let automation = UIAutomation::new().unwrap();
        let root = automation
            .element_from_handle(HWND(hwnd_raw as *mut core::ffi::c_void).into())
            .unwrap();
        let els = automation
            .create_matcher()
            .from_ref(&root)
            .depth(40)
            .timeout(3000)
            .filter_fn(Box::new(|el: &UIElement| {
                let Ok(r) = el.get_bounding_rectangle() else {
                    return Ok(false);
                };
                let small = r.get_width() > 0 && r.get_width() <= 32 && r.get_height() > 0 && r.get_height() <= 32;
                Ok(small && !matches!(el.get_control_type(), Ok(ControlType::Text)))
            }))
            .find_all()
            .unwrap_or_default();
        eprintln!("{} toggle-sized controls", els.len());
        if let Ok(names) = std::env::var("NAVISUAL_TEST_NAMES") {
            for want in names.split('|') {
                let w = want.to_string();
                let found = automation
                    .create_matcher()
                    .from_ref(&root)
                    .depth(40)
                    .timeout(2000)
                    .filter_fn(Box::new(move |el: &UIElement| Ok(el.get_name().unwrap_or_default() == w)))
                    .find_all()
                    .unwrap_or_default();
                for el in &found {
                    eprintln!("  named {want:?}: {:?} {:?}", el.get_control_type(), el.get_bounding_rectangle());
                }
            }
        }
        if let Ok(pts) = std::env::var("NAVISUAL_TEST_POINTS") {
            for pt in pts.split(';') {
                let v: Vec<i32> = pt.split(',').filter_map(|x| x.parse().ok()).collect();
                if let Ok(el) = automation.element_from_point(uiautomation::types::Point::new(v[0], v[1])) {
                    eprintln!("  at {pt}: {:?} {:?} {:?}", el.get_control_type(), el.get_name(), el.get_bounding_rectangle());
                }
            }
        }
        for el in &els {
            let name = el.get_name().unwrap_or_default();
            let r = el.get_bounding_rectangle().unwrap();
            let rect = Rect {
                x: r.get_left(),
                y: r.get_top(),
                width: r.get_width() as u32,
                height: r.get_height() as u32,
            };
            let t = std::time::Instant::now();
            let got = super::borrowed_toggle_label(rect, &name);
            eprintln!(
                "  {:?} name={:?} at {:?} -> {:?} ({} ms)",
                el.get_control_type(),
                name,
                rect,
                got,
                t.elapsed().as_millis()
            );
        }
    }

    // Live diagnostic against a running Lightroom — not part of CI.
    // Run: cargo test --lib pane_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn pane_live_lightroom() {
        use uiautomation::UIAutomation;
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        let hwnd = unsafe { FindWindowW(w!("AgWinMainFrame"), None) }
            .expect("Lightroom not running?");
        let automation = UIAutomation::new().unwrap();
        let lr = automation.element_from_handle(hwnd.into()).unwrap();
        let re = build_name_regex("Vibrance", false).unwrap();
        let mut n = 0;
        let started = std::time::Instant::now();
        let hits = super::pane_fallback_match(&automation, &lr, &re, &mut n);
        eprintln!(
            "pane_fallback: {} panes scanned in {} ms, {} matched",
            n,
            started.elapsed().as_millis(),
            hits.len()
        );
        for h in &hits {
            eprintln!("  HIT name='{}' bbox={:?}", h.name, h.bbox);
        }
        assert!(!hits.is_empty(), "expected Pane 'Vibrance' to match");
    }

    // Live diagnostic: dump how a Chromium app (e.g. VS Code) exposes every element
    // whose UIA Name contains "ext" — the real Name / ControlType / tree-view of the
    // "Extensions" activity-bar item, which the deep find reports as 0 candidates.
    // `control-view` is exactly what the deep find scans; `raw-view` also catches
    // IsControlElement=false items the deep find can't see. Pass VS Code's window
    // handle (decimal) in NAVISUAL_TEST_HWND — e.g. PowerShell:
    //   (Get-Process code | ? { $_.MainWindowHandle -ne 0 } | select -First 1).MainWindowHandle
    // Run: $env:NAVISUAL_TEST_HWND=<hwnd>; cargo test --lib vscode_extensions_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn vscode_extensions_live() {
        use uiautomation::types::{TreeScope, UIProperty};
        use uiautomation::variants::Variant;
        use uiautomation::UIAutomation;
        use windows::Win32::Foundation::HWND;

        let hwnd_raw: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let automation = UIAutomation::new().unwrap();
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let root = automation.element_from_handle(hwnd.into()).unwrap();
        eprintln!("framework = {:?}", super::framework_of(&automation, hwnd_raw));

        // --- Control view: the BROAD clickable+text type set the deep find scans ---
        let mut cond = None;
        for &id in super::role_control_type_ids(None) {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .unwrap();
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation.create_or_condition(prev, c).unwrap(),
            });
        }
        let cache = automation.create_cache_request().unwrap();
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);
        let els = root
            .find_all_build_cache(TreeScope::Descendants, &cond.unwrap(), &cache)
            .unwrap_or_default();
        eprintln!("control-view scanned = {}", els.len());
        let mut ctrl = 0;
        for el in &els {
            let name = el.get_cached_name().unwrap_or_default();
            if name.to_ascii_lowercase().contains("ext") {
                ctrl += 1;
                eprintln!(
                    "  [control] {:<11} name='{}'",
                    el.get_cached_control_type()
                        .map(|c| format!("{c:?}"))
                        .unwrap_or_default(),
                    name
                );
            }
        }
        eprintln!("control-view 'ext' hits = {ctrl}");

        // --- Raw view: catches IsControlElement=false items the deep find can't see ---
        fn walk(
            w: &uiautomation::UITreeWalker,
            el: &uiautomation::UIElement,
            depth: usize,
            hits: &mut usize,
        ) {
            if depth > 40 {
                return;
            }
            let name = el.get_name().unwrap_or_default();
            if name.to_ascii_lowercase().contains("ext") {
                *hits += 1;
                eprintln!(
                    "  [raw d{:<2}] {:<11} name='{}'",
                    depth,
                    el.get_control_type()
                        .map(|c| format!("{c:?}"))
                        .unwrap_or_default(),
                    name
                );
            }
            if let Ok(child) = w.get_first_child(el) {
                let mut cur = child;
                loop {
                    walk(w, &cur, depth + 1, hits);
                    match w.get_next_sibling(&cur) {
                        Ok(next) => cur = next,
                        Err(_) => break,
                    }
                }
            }
        }
        let walker = automation.get_raw_view_walker().unwrap();
        let mut raw = 0;
        walk(&walker, &root, 0, &mut raw);
        eprintln!("raw-view 'ext' hits = {raw}");
    }

    // Live diagnostic for S.1 — dump the Structured-Context element list for a window,
    // with timing (the p50 < 50 ms warm target) and the skip reason when over cap /
    // framework Other. Pass the window handle (decimal) in NAVISUAL_TEST_HWND.
    // Run: $env:NAVISUAL_TEST_HWND=<hwnd>; cargo test --lib context_enumeration_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn context_enumeration_live() {
        let hwnd_raw: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let started = std::time::Instant::now();
        let result = super::enumerate_context_elements(hwnd_raw);
        let ms = started.elapsed().as_millis();
        match result {
            Ok(els) => {
                eprintln!("{} elements in {ms} ms", els.len());
                for e in &els {
                    eprintln!(
                        "  {:>3} | {:<12} | {:?} @ ({}, {}) {}x{}",
                        e.id, e.role, e.name, e.rect.x, e.rect.y, e.rect.width, e.rect.height
                    );
                }
            }
            Err(reason) => eprintln!("skipped in {ms} ms: {reason}"),
        }
    }

    // Live probe for the PowerPoint enumeration-instability signature (2026-07-18): a real
    // session logged 143 → 11 → 8 → 156 → 150 → 72 → 9 elements across 7 requests on the
    // same PPTFrameClass window — deflation/partial returns, NOT Excel's duplicate
    // explosion. Loops the enumeration to distinguish (a) transient busy-thread partiality
    // (counts bounce even idle), (b) deterministic state-dependence (edit mode reliably
    // small), and (c) which subtree survives a small run (ribbon missing = walk died
    // early). Run in different app states via NAVISUAL_TEST_HWND:
    // $env:NAVISUAL_TEST_HWND=<hwnd>; cargo test --lib context_enumeration_stability_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn context_enumeration_stability_live() {
        let hwnd_raw: usize = std::env::var("NAVISUAL_TEST_HWND")
            .expect("set NAVISUAL_TEST_HWND")
            .parse()
            .expect("decimal hwnd");
        let iterations: usize = std::env::var("NAVISUAL_TEST_ITER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(12);
        // NAVISUAL_TEST_CAPTURE=1 replicates the real request flow: guide() BitBlt-captures
        // the window (jpeg + raw OCR recapture) milliseconds before enumerating — a capture
        // an idle probe never performs, and a candidate trigger for the transient collapse.
        let capture_first = std::env::var("NAVISUAL_TEST_CAPTURE").as_deref() == Ok("1");
        // NAVISUAL_TEST_KEEPWARM=1 attaches the keep-warm StructureChanged subscription
        // first (the app does this after the first AI response) — testing whether OUR OWN
        // subscription is what slows a busy provider's enumeration (Word hypothesis
        // 2026-07-18: the session's only fast enum was the one BEFORE keep-warm attached).
        if std::env::var("NAVISUAL_TEST_KEEPWARM").as_deref() == Ok("1") {
            crate::locator::keepwarm::warm(hwnd_raw);
            eprintln!("keep-warm subscribed; settling 2 s");
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let t0 = std::time::Instant::now();
        for i in 0..iterations {
            if capture_first {
                let cap = std::time::Instant::now();
                let ok = crate::capture::recapture_window_raw(hwnd_raw, &[]).is_ok();
                eprintln!(
                    "      (capture ok={ok} in {} ms)",
                    cap.elapsed().as_millis()
                );
            }
            let started = std::time::Instant::now();
            let result = super::enumerate_context_elements(hwnd_raw);
            let ms = started.elapsed().as_millis();
            let at = t0.elapsed().as_millis();
            match result {
                Ok(els) => {
                    // Role histogram — a missing role class (e.g. zero ribbon buttons)
                    // pinpoints which subtree the walk lost.
                    let mut hist: std::collections::BTreeMap<&str, usize> =
                        std::collections::BTreeMap::new();
                    for e in &els {
                        *hist.entry(e.role.as_str()).or_default() += 1;
                    }
                    eprintln!("[{at:>6} ms] iter {i:>2}: {} elements in {ms} ms  {hist:?}", els.len());
                    if els.len() < 30 {
                        for e in &els {
                            eprintln!(
                                "      {:>3} | {:<12} | {:?} @ ({}, {}) {}x{}",
                                e.id, e.role, e.name, e.rect.x, e.rect.y, e.rect.width, e.rect.height
                            );
                        }
                    }
                }
                Err(reason) => eprintln!("[{at:>6} ms] iter {i:>2}: SKIPPED in {ms} ms: {reason}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
    }

    // Diagnose WHAT the Excel ExcelGrid-Descendants search returns (2026-07-13). A live log
    // showed a plain 209-cell data sheet (no PivotTable) yielding 559 context-type candidates
    // in ~7 s; this probe auto-finds the open Excel window and prints a (control_type,
    // class_name) histogram of that search plus its count/time in isolation. It confirmed the
    // real cause: 23,320 NetUIRepeatButton (scrollbar arrow-repeat buttons) across self-nested
    // ExcelGrid panes over 138 s, zero useful elements — the escape-hatch's flat Descendants
    // never prunes the broken scrollbar. Motivated switching enumeration to grid_cond=None
    // (see enumerate_context_elements above). Kept lean to re-verify any future regression.
    // Run (Excel open on the sheet): cargo test --lib excel_enum_histogram_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn excel_enum_histogram_live() {
        use super::{CONTEXT_CT_IDS, EXCEL_GRID_CLASS, EXCEL_MAIN_WINDOW_CLASS};
        use std::collections::BTreeMap;
        use std::time::Instant;
        use uiautomation::types::{TreeScope, UIProperty};
        use uiautomation::variants::Variant;
        use uiautomation::UIAutomation;
        use windows::Win32::Foundation::HWND;
        // Auto-find the Excel window by title; override with NAVISUAL_TEST_HWND if needed.
        let hwnd_raw: usize = std::env::var("NAVISUAL_TEST_HWND")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| crate::capture::find_window_by_title("excel", ""))
            .or_else(|| crate::capture::find_window_by_title(".csv", ""))
            .or_else(|| crate::capture::find_window_by_title(".xlsx", ""))
            .expect("no Excel window found (open the sheet, or set NAVISUAL_TEST_HWND)");
        eprintln!("Excel hwnd = {hwnd_raw:#x}");

        let automation = UIAutomation::new().expect("uia init");
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        let root = automation.element_from_handle(hwnd.into()).expect("root");

        // Same 12 context control-type OR-condition enumerate_context_elements builds.
        let mut cond = None;
        for &id in CONTEXT_CT_IDS {
            let c = automation
                .create_property_condition(UIProperty::ControlType, Variant::from(id), None)
                .unwrap();
            cond = Some(match cond.take() {
                None => c,
                Some(prev) => automation.create_or_condition(prev, c).unwrap(),
            });
        }
        let cond = cond.unwrap();
        let cache = automation.create_cache_request().unwrap();
        let _ = cache.add_property(UIProperty::Name);
        let _ = cache.add_property(UIProperty::ControlType);
        let _ = cache.add_property(UIProperty::BoundingRectangle);
        let _ = cache.add_property(UIProperty::ClassName);

        // Histogram every context node the ExcelGrid Descendants search returns by
        // (control_type, class_name), and time the call. This is the exact query the
        // (now-disabled) escape-hatch made; it reveals the NetUIRepeatButton scrollbar
        // explosion that motivated switching enumeration's excel_pruned_walk to grid_cond=None.
        let _ = EXCEL_MAIN_WINDOW_CLASS; // root IS the XLMAIN window; no child lookup needed
        let mut hist: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut grid_ms = 0u128;
        let mut grid_count = 0usize;
        // Find every ExcelGrid pane under the root, and time each one's context-type
        // Descendants search in isolation (this is the exact call the real walk makes).
        let grid_cond = automation
            .create_property_condition(
                UIProperty::ClassName,
                Variant::from(EXCEL_GRID_CLASS),
                None,
            )
            .unwrap();
        let grids = root
            .find_all_build_cache(TreeScope::Descendants, &grid_cond, &cache)
            .unwrap_or_default();
        eprintln!("ExcelGrid panes found: {}", grids.len());
        for g in &grids {
            let t0 = Instant::now();
            if let Ok(els) = g.find_all_build_cache(TreeScope::Descendants, &cond, &cache) {
                grid_ms += t0.elapsed().as_millis();
                grid_count += els.len();
                for el in &els {
                    let ct = el
                        .get_cached_control_type()
                        .map(|c| format!("{c:?}"))
                        .unwrap_or_default();
                    let ecn = el.get_cached_classname().unwrap_or_default();
                    *hist.entry((ct, ecn)).or_insert(0) += 1;
                }
            }
        }
        eprintln!(
            "ExcelGrid Descendants(context-types): {grid_count} elements in {grid_ms} ms"
        );
        eprintln!("Histogram (control_type | class_name | count), sorted:");
        let mut rows: Vec<_> = hist.clone().into_iter().collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.1));
        for ((ct, cn), n) in rows {
            eprintln!("  {n:>5} | {ct:<12} | {cn}");
        }
    }

    #[test]
    fn context_role_family_and_name_strip() {
        use super::{context_display_name, context_role_compatible};
        // Exact role always agrees; the lenient button family cross-matches.
        assert!(context_role_compatible("Button", "Button"));
        assert!(context_role_compatible("Hyperlink", "Button"));
        assert!(context_role_compatible("SplitButton", "MenuItem"));
        // Outside the family, roles must match exactly (a textbox pick can't verify
        // against a live TabItem).
        assert!(!context_role_compatible("TabItem", "Button"));
        assert!(!context_role_compatible("Edit", "ComboBox"));
        // Display name reuses the matcher's paren-suffix + accelerator strips.
        assert_eq!(context_display_name("Auto (Bridge View)"), "Auto");
        assert_eq!(context_display_name("Playback Alt+I"), "Playback");
        assert_eq!(context_display_name("  Save\u{00a0}Ctrl+S "), "Save");
    }

    #[test]
    fn deep_name_filter_tiers_short_targets_safely() {
        use super::{deep_name_filter, norm_dashes};
        let needle = norm_dashes("to");
        let re = build_name_regex("To", false).unwrap();
        // The field actually named "To" → anchored.
        assert_eq!(deep_name_filter("To", &needle, &re), Some(true));
        // Prose/tooltips containing the word "to" must be rejected outright —
        // the live new-Outlook false hit.
        assert_eq!(
            deep_name_filter("Attach a file to this item.", &needle, &re),
            None
        );
        assert_eq!(
            deep_name_filter("Restrict permission to this item.", &needle, &re),
            None
        );
    }

    #[test]
    fn anchored_name_outranks_loose_fragment() {
        // Live Krita wrong-pointer (2026-07-13): target "Layers", role "other" (no
        // desired_ct). The manual walk admitted the menubar's singular "Layer"
        // (reverse containment), and Qt's ghost docker tabs sat at stale off-screen
        // coords, so the distance sort picked "Layer" 1,650 px from the trusted
        // bbox. The anchored tier must rank the exact "Layers" above the fragment
        // "Layer" regardless of bbox distance.
        use super::candidate_name_anchored;
        let re = build_name_regex("Layers", false).unwrap();
        assert!(candidate_name_anchored("Layers", &re));
        assert!(!candidate_name_anchored("Layer", &re)); // singular fragment = loose
        // The anchored tiers still apply their normalizations.
        assert!(candidate_name_anchored("Layers\tCtrl+L", &re)); // accelerator strip
        assert!(candidate_name_anchored("Layers (docked)", &re)); // paren suffix
        // A random other label is neither.
        assert!(!candidate_name_anchored("Advanced Color Selector", &re));
    }

    #[test]
    fn off_window_rects_are_detected() {
        use super::rects_overlap;
        let krita_window = (0, 0, 1920, 1080);
        // Qt's ghost docker tabs (live Krita 2026-07-13): parked at (-600,-507),
        // entirely outside the window that owns them → no overlap.
        assert!(!rects_overlap((-600, -507, 101, 31), krita_window));
        // Real docker title inside the window → overlaps.
        assert!(rects_overlap((1682, 105, 193, 14), krita_window));
        // Partially overhanging (e.g. a dropdown at the window edge) still counts.
        assert!(rects_overlap((1900, 1070, 100, 100), krita_window));
        // A window on the left monitor (negative origin) works the same.
        let left_monitor_win = (-1920, 0, 1920, 1080);
        assert!(rects_overlap((-600, 200, 101, 31), left_monitor_win));
        assert!(!rects_overlap((10, 200, 101, 31), left_monitor_win));
        // Degenerate rects never overlap anything.
        assert!(!rects_overlap((0, 0, 0, 0), krita_window));
    }

    #[test]
    fn restrictive_roles_warrant_broad_retry() {
        use super::role_restricts_types;
        // Restricted families → a broad retry can find what the family missed.
        assert!(role_restricts_types(Some("textbox")));
        assert!(role_restricts_types(Some("button")));
        assert!(role_restricts_types(Some("Tab")));
        // Already-broad roles → a retry would repeat the identical query.
        assert!(!role_restricts_types(None));
        assert!(!role_restricts_types(Some("other")));
        assert!(!role_restricts_types(Some("heading")));
        assert!(!role_restricts_types(Some("slider")));
    }

    #[test]
    fn button_role_accepts_the_whole_clickable_family() {
        use super::ct_family_matches;
        use uiautomation::controls::ControlType as CT;
        // D-4 (2026-08-11, locator-testing.md): Word exposes EVERY ribbon dropdown as
        // MenuItem — Breaks, Margins, Orientation, Size, Columns, Line Numbers,
        // Hyphenation — while the AI calls them "button" because visually they are.
        // 23 of Word's controls are MenuItem against 45 Button, so excluding the family
        // makes roughly a third of the ribbon unreachable. This rule was already correct;
        // the bug was that `matcher.control_type(ct)` filtered to ONE exact type at query
        // time, so the family check never ran. The type test now lives in the matcher's
        // filter_fn — keep it that way.
        for resolved in [CT::Button, CT::SplitButton, CT::Hyperlink, CT::MenuItem] {
            assert!(
                ct_family_matches(resolved, CT::Button),
                "{resolved:?} must satisfy a button-role target"
            );
        }
        // Leniency is one-directional and button-only: a textbox request must never
        // accept a button, or "type in the search box" lands on a toolbar icon.
        assert!(!ct_family_matches(CT::Button, CT::Edit));
        assert!(!ct_family_matches(CT::MenuItem, CT::Edit));
        assert!(!ct_family_matches(CT::Button, CT::TabItem));
        // Exact matches still hold for every other role.
        assert!(ct_family_matches(CT::Edit, CT::Edit));
        assert!(ct_family_matches(CT::TabItem, CT::TabItem));
    }

    #[test]
    fn deep_name_filter_keeps_known_loose_matches() {
        use super::{deep_name_filter, norm_dashes};
        // VS Code activity bar: accelerator-suffixed name → anchored via the
        // paren-suffix strip.
        let needle = norm_dashes("extensions");
        let re = build_name_regex("Extensions", false).unwrap();
        assert_eq!(
            deep_name_filter("Extensions (Ctrl+Shift+X)", &needle, &re),
            Some(true)
        );
        // Marketplace search box: longer name, label-sized → loose containment.
        let needle = norm_dashes("search extensions");
        let re = build_name_regex("Search Extensions", false).unwrap();
        assert_eq!(
            deep_name_filter("Search Extensions in Marketplace", &needle, &re),
            Some(false)
        );

        // Live probe 2026-06-13: VS Code's real activity-bar Name is badged AND doubled.
        // The leading-label split (before the " (" keybinding) still anchors to "Extensions".
        let needle = norm_dashes("extensions");
        let re = build_name_regex("Extensions", false).unwrap();
        assert_eq!(
            deep_name_filter(
                "Extensions (Ctrl+Shift+X) - 4 require restart Extensions (Ctrl+Shift+X) - 4 require restart",
                &needle,
                &re,
            ),
            Some(true)
        );
        // The leading-label tier stays exact: a short target must NOT prefix-latch a
        // longer leading label.
        let needle = norm_dashes("to");
        let re = build_name_regex("To", false).unwrap();
        assert_eq!(deep_name_filter("Tools (Ctrl+T) - 2 issues", &needle, &re), None);
    }

    #[test]
    fn pane_name_matches_target_after_suffix_strip() {
        // End-to-end name check the Pane fallback performs: the suffix-stripped
        // Lightroom name must satisfy the anchored target regex.
        use super::strip_paren_suffix;
        let re = build_name_regex("Auto", false).unwrap();
        assert!(re.is_match(&norm_dashes(&strip_paren_suffix("Auto (Bridge View)"))));
        assert!(!re.is_match(&norm_dashes(&strip_paren_suffix("Auto Tone (Bridge View)"))));
        assert!(!re.is_match(&norm_dashes(&strip_paren_suffix("AgDevelop_navigatorPanel"))));
    }

    // Distinct, arbitrary hwnd values per test — CONTEXT_SLOW_WINDOWS is one process-wide
    // static, and Rust runs tests in parallel within a binary, so two tests sharing an hwnd
    // could interfere with each other.
    #[test]
    fn slow_window_tracking_requires_consecutive_strikes() {
        use super::{context_window_gate, context_window_mark_slow, ContextGate};
        let hwnd = 0xDEAD_0001;
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Enumerate,
            "fresh hwnd starts clean"
        );
        context_window_mark_slow(hwnd);
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Enumerate,
            "one strike alone must not gate — a single blip shouldn't cost anything"
        );
        context_window_mark_slow(hwnd);
        assert!(
            matches!(context_window_gate(hwnd), ContextGate::Skip { .. }),
            "two consecutive strikes (CONTEXT_SLOW_THRESHOLD) should gate the window"
        );
    }

    #[test]
    fn a_fast_result_clears_prior_strikes() {
        use super::{
            context_window_gate, context_window_mark_fast, context_window_mark_slow, ContextGate,
        };
        let hwnd = 0xDEAD_0002;
        context_window_mark_slow(hwnd);
        context_window_mark_fast(hwnd);
        context_window_mark_slow(hwnd);
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Enumerate,
            "mark_fast must reset the counter, not just decrement it — otherwise an old, \
             unrelated blip plus one new strike could wrongly cross the threshold"
        );
    }

    /// The regression that matters: before 2026-08-12 a gated window was skipped *forever*,
    /// because the caller returned before it could ever reach `mark_fast`. A transiently slow
    /// window (Word, measured live) therefore lost Structured-Context for the whole session.
    /// The drain flag must track the WORK, not the waiter. Abandoning a call does not stop it,
    /// and a still-running call slows the next one (measured 1.9× with 3 outstanding), so
    /// clearing the flag when the caller gives up would re-open the exact cascade this exists
    /// to prevent.
    #[test]
    fn inflight_clears_only_when_the_work_really_finishes() {
        use super::{context_begin_inflight, context_is_inflight};
        let hwnd = 0xDEAD_0005;
        assert!(!context_is_inflight(hwnd), "nothing running on a fresh hwnd");

        let guard = context_begin_inflight(hwnd);
        assert!(context_is_inflight(hwnd), "marked in-flight while the work runs");

        // Simulate the caller timing out and walking away — the guard lives on inside the
        // still-running closure, so the window must STILL read as busy.
        assert!(
            context_is_inflight(hwnd),
            "abandoning the wait must not clear the flag — the COM call is still executing"
        );

        drop(guard); // the blocking call actually returns (or panics — Drop runs either way)
        assert!(
            !context_is_inflight(hwnd),
            "flag must clear on real completion, or enumeration is disabled for the session"
        );
    }

    #[test]
    fn a_gated_window_is_probed_and_can_recover() {
        use super::{
            context_window_gate, context_window_mark_fast, context_window_mark_slow,
            ContextGate, CONTEXT_PROBE_BACKOFF_START,
        };
        let hwnd = 0xDEAD_0003;
        context_window_mark_slow(hwnd);
        context_window_mark_slow(hwnd);

        for i in 1..CONTEXT_PROBE_BACKOFF_START {
            assert!(
                matches!(context_window_gate(hwnd), ContextGate::Skip { .. }),
                "request {i} while gated should skip"
            );
        }
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Probe,
            "after CONTEXT_PROBE_BACKOFF_START skips, one probe must be let through"
        );

        // Probe succeeds -> full recovery, no lingering penalty.
        context_window_mark_fast(hwnd);
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Enumerate,
            "a successful probe must fully un-gate the window, not merely reduce its backoff"
        );
    }

    #[test]
    fn a_failed_probe_doubles_the_backoff_and_is_capped() {
        use super::{
            context_window_gate, context_window_mark_slow, ContextGate,
            CONTEXT_PROBE_BACKOFF_MAX, CONTEXT_PROBE_BACKOFF_START,
        };
        let hwnd = 0xDEAD_0004;
        context_window_mark_slow(hwnd);
        context_window_mark_slow(hwnd);

        // Reach the first probe, then fail it.
        for _ in 1..CONTEXT_PROBE_BACKOFF_START {
            let _ = context_window_gate(hwnd);
        }
        assert_eq!(context_window_gate(hwnd), ContextGate::Probe);
        context_window_mark_slow(hwnd);

        // The wait to the next probe must now be twice as long.
        for i in 1..(CONTEXT_PROBE_BACKOFF_START * 2) {
            assert!(
                matches!(context_window_gate(hwnd), ContextGate::Skip { .. }),
                "request {i} after a failed probe should still skip (backoff doubled)"
            );
        }
        assert_eq!(
            context_window_gate(hwnd),
            ContextGate::Probe,
            "the next probe arrives after 2x the previous backoff"
        );

        // Many more failures must not let the backoff run away — a permanently dead window
        // should settle at a fixed, cheap probe rate rather than an ever-growing one.
        for _ in 0..20 {
            context_window_mark_slow(hwnd);
        }
        let mut skips = 0u32;
        loop {
            match context_window_gate(hwnd) {
                ContextGate::Probe => break,
                _ => {
                    skips += 1;
                    assert!(
                        skips <= CONTEXT_PROBE_BACKOFF_MAX,
                        "backoff exceeded CONTEXT_PROBE_BACKOFF_MAX — a dead window would \
                         eventually stop being probed at all, reintroducing the one-way door"
                    );
                }
            }
        }
    }
}
