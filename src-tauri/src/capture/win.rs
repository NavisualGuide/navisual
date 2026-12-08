//! Windows-specific helpers for capture: pick the best target window (skipping
//! AI Navigator's own panel) and return its DWM extended frame bounds.
//!
//! When the panel is foreground (typical whenever the user clicks a button in
//! our UI), we walk the z-order and return the highest visible, non-self,
//! non-shell window instead. This keeps OCR working on whatever the user is
//! actually looking at — e.g. Task Manager — rather than capturing our own
//! panel contents.

use super::Rect;
use anyhow::{anyhow, Result};
use image::{ImageBuffer, Rgba};
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, FALSE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWINDOWATTRIBUTE,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDCW, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDIBits, GetMonitorInfoW, MonitorFromPoint, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST, SRCCOPY,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindowLongW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible,
    IsZoomed,
    SetForegroundWindow, SetWindowPos, ShowWindow, WindowFromPoint, GA_ROOT, GA_ROOTOWNER,
    GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN,
    HTCLIENT, SC_MINIMIZE, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE, WM_NCCALCSIZE, WM_NCHITTEST, WM_SYSCOMMAND, GetLayeredWindowAttributes, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

/// Class names we never treat as a capture target (shell, IME, overlays).
const SKIP_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "CEF-OSC-WIDGET",
    "IME",
    "MSCTFIME UI",
    "Default IME",
];

/// Validate that `hwnd` is still a usable capture target and return its current
/// DWM frame bounds. Returns None if the window was closed, minimised, or
/// otherwise unusable.
pub fn validate_hwnd(hwnd: HWND) -> Option<Rect> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
    }
    frame_rect_of(hwnd)
}

/// Convenience wrapper: validate a window by raw HWND value (usize).
pub fn validate_hwnd_raw(hwnd_raw: usize) -> Option<Rect> {
    validate_hwnd(HWND(hwnd_raw as *mut _))
}

/// See `capture::pinned_window_state`.
pub fn pinned_window_state(hwnd_raw: usize) -> super::PinnedWindow {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) {
            return super::PinnedWindow::Gone;
        }
        if IsIconic(hwnd).as_bool() {
            return super::PinnedWindow::Minimized;
        }
    }
    super::PinnedWindow::Usable
}

/// DWM-cloaked: WS_VISIBLE but not drawn -- on another virtual desktop, or a suspended UWP frame.
pub fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

pub fn get_window_info(hwnd_raw: usize) -> String {
    let hwnd = HWND(hwnd_raw as *mut _);
    let title_str = window_text(hwnd_raw);
    unsafe {
        let mut rect = windows::Win32::Foundation::RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect);

        // Class (Win32-internal name) and PID (random per-launch integer) were dropped long
        // ago — noise to the model. Since 2026-10-07 the model gets the title alone
        // (`get_window_prompt_info`); this title-and-frame form is for the debug dumps.
        super::format_window_info(&title_str, [rect.left, rect.top, rect.right, rect.bottom])
    }
}

/// The window's title as the prompt has always read it: up to 255 UTF-16 units. (Nav-pack
/// matching reads more, through `get_window_title`.) Shared by the prompt line and the debug
/// dump so the two cannot truncate differently.
pub fn window_text(hwnd_raw: usize) -> String {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let mut title = [0u16; 256];
        let len = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut title);
        String::from_utf16_lossy(&title[..len as usize])
    }
}

/// Raw, untruncated window title for `hwnd_raw` — used to match Nav-Pack title patterns.
pub fn get_window_title(hwnd_raw: usize) -> String {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let mut buf = [0u16; 512];
        let len = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut buf);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// True when the target window (`target_hwnd`) is **visible anywhere** within the
/// located rect `(x, y, w, h)` (physical pixels) — i.e. the pointer's target area
/// overlaps the part of the target window that isn't hidden behind another app.
///
/// Pure geometry, no sampling: take the located rect ∩ the target window's frame, then
/// subtract every higher-z window that belongs to a DIFFERENT app; if any area is left,
/// the target shows through → draw. If nothing is left, the spot is fully covered →
/// suppress. The target app's own windows and ALL of our own windows (the click-through
/// overlay AND the opaque panel) are exempt — only *another app* covering the target
/// suppresses the pointer. When our own panel is what sits over the target we still draw
/// (the topmost overlay renders the pointer over the panel), so the user sees the button is
/// there and moves the panel aside. Returns true (don't suppress) for degenerate inputs.
pub fn target_visible_in_rect(x: i32, y: i32, w: i32, h: i32, target_hwnd: usize) -> bool {
    if target_hwnd == 0 || w <= 0 || h <= 0 {
        return true;
    }
    let target = HWND(target_hwnd as *mut core::ffi::c_void);
    // A target that is closed, hidden or cloaked shows nowhere, so its pointer is not drawn,
    // whatever window now sits at the spot. Everything below asks only whether ANOTHER app
    // covers the spot, and a dead handle read as visible (pid 0 -> true): on 2026-10-15 a
    // finished task's pointer came back over a new Word document, because Word had hidden the
    // old window and opened the new one in the same place.
    unsafe {
        if !IsWindow(Some(target)).as_bool() || !IsWindowVisible(target).as_bool() {
            return false;
        }
    }
    if is_cloaked(target) {
        return false;
    }
    let mut target_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut target_pid));
    }
    if target_pid == 0 {
        return true;
    }
    let bbox = Rect {
        x,
        y,
        width: w as u32,
        height: h as u32,
    };
    // The part of the located rect that actually lies on the target window.
    let Some(tframe) = frame_rect_of(target) else {
        return true;
    };
    let target_area = rect_intersect(&tframe, &bbox);
    if target_area.width == 0 || target_area.height == 0 {
        return true; // located rect isn't on the target window — nothing to check
    }

    // Collect the rects of windows ABOVE the target in z-order that belong to a
    // DIFFERENT app. EnumWindows enumerates top→bottom, so we stop counting once we
    // reach the target; our own windows and the target app's own windows don't occlude.
    struct State {
        target: HWND,
        our_pid: u32,
        app: SameApp,
        area: Rect,
        reached_target: bool,
        occluders: Vec<Rect>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let st = &mut *(lparam.0 as *mut State);
        if st.reached_target {
            return TRUE;
        }
        if hwnd.0 == st.target.0 {
            st.reached_target = true;
            return TRUE;
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || st.app.matches(hwnd, pid) {
            return TRUE; // nothing, or the target app itself — not an occluder
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return TRUE;
        }
        // Our OWN windows never occlude the target. Occlusion detection is about ANOTHER app
        // hiding the button (where a pointer would mislead); our windows are not that. The
        // click-through overlay IS the pointer, and the opaque panel is ours — and trivially
        // movable by the user. Treating the panel as an occluder blanked the WHOLE overlay
        // (no pointer, no caption) and fired a useless "re-analyse" whenever our chrome happened
        // to sit over the target — worse than drawing the pointer over the panel so the user sees
        // the button is there and slides the panel aside (the user stays in control; we don't
        // move our own window out from under them).
        if pid == st.our_pid {
            return TRUE;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        // Other apps' tool windows (tooltips, helpers) aren't real occluders either.
        if (ex & WS_EX_TOOLWINDOW.0) != 0 {
            return TRUE;
        }
        if let Some(r) = frame_rect_of(hwnd) {
            let clipped = rect_intersect(&r, &st.area);
            if clipped.width > 0 && clipped.height > 0 {
                st.occluders.push(clipped);
            }
        }
        TRUE
    }

    let mut st = State {
        target,
        our_pid: std::process::id(),
        app: SameApp::of(target, target_pid),
        area: target_area,
        reached_target: false,
        occluders: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut st as *mut State as isize));
    }
    // Anything left of the target's area after subtracting other apps above it means
    // the target shows through somewhere in the located rect.
    !rect_subtract_many(target_area, &st.occluders).is_empty()
}

/// Phase 0.2: lightweight info about the window currently being captured.
/// Used for the "Shared: <App>" header chip and the animated boundary overlay.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveWindowInfo {
    pub hwnd: usize,
    pub rect: Rect,
    pub app_name: String,
    pub exe_name: String,
}

/// A candidate window the user can pin as the guidance target.
#[derive(serde::Serialize, Clone)]
pub struct TargetWindowInfo {
    pub hwnd: usize,
    pub title: String,
    pub exe_stem: String,
    pub display_name: String,
    /// Picking this one will restore it. The row says so rather than surprising
    /// the user with their own window reappearing.
    pub minimized: bool,
}

/// Map well-known exe stems to friendly display names.
fn friendly_exe_name(stem: &str) -> String {
    match stem.to_lowercase().as_str() {
        "olk" | "outlook" => "Outlook",
        "code" => "VS Code",
        "code - insiders" => "VS Code Insiders",
        "winword" => "Word",
        "excel" => "Excel",
        "powerpnt" => "PowerPoint",
        "onenote" => "OneNote",
        "msedge" => "Edge",
        "chrome" => "Chrome",
        "firefox" => "Firefox",
        "slack" => "Slack",
        "teams" => "Teams",
        "windowsterminal" | "wt" => "Terminal",
        "wechat" => "WeChat",
        "notion" => "Notion",
        "obsidian" => "Obsidian",
        "discord" => "Discord",
        "zoom" => "Zoom",
        "notepad" => "Notepad",
        "explorer" => "Explorer",
        other => return other.to_string(),
    }
    .to_string()
}

/// Read the process exe path for `pid`. Returns the full path or empty string.
fn exe_path_of_pid(pid: u32) -> String {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

/// PID owning `hwnd_raw`, or `None` if the window is gone. Used to scope the click hook to
/// the app being guided (clicks elsewhere are dropped in the hook, never stored).
/// Whether Windows marks the window "Not Responding" (its message queue has not been serviced
/// for about five seconds): a busy app, often one that is loading.
pub fn window_is_hung(hwnd_raw: usize) -> bool {
    hwnd_raw != 0 && unsafe { IsHungAppWindow(HWND(hwnd_raw as *mut core::ffi::c_void)).as_bool() }
}

pub fn pid_for_hwnd(hwnd_raw: usize) -> Option<u32> {
    if hwnd_raw == 0 {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(
            HWND(hwnd_raw as *mut core::ffi::c_void),
            Some(&mut pid as *mut u32),
        );
    }
    (pid != 0).then_some(pid)
}

/// Exe stem of the process owning `hwnd_raw` ("WINWORD", "chrome", …), lowercase-preserved
/// as on disk. Diagnostics only — the friendly-name mapping above is for UI; logs want the
/// raw stem so they group cleanly. Returns `None` if the window or process is gone.
pub fn exe_stem_for_hwnd(hwnd_raw: usize) -> Option<String> {
    if hwnd_raw == 0 {
        return None;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(
            HWND(hwnd_raw as *mut core::ffi::c_void),
            Some(&mut pid as *mut u32),
        );
    }
    if pid == 0 {
        return None;
    }
    let path = exe_path_of_pid(pid);
    std::path::Path::new(&path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// For UWP/Store apps (Microsoft To Do, OneNote, Mail, …) the process is the
/// shared `ApplicationFrameHost`, so the exe name is useless. Windows titles a
/// UWP window `"Document - App Name"` (or just the app name), so the **last**
/// ` - ` segment is the app name by convention — this reads cleanly in the
/// header chip and the "Show me around X" prompt, where the full title would
/// not: `"Bugs - OneNote"` → `"OneNote"`, `"Microsoft To Do"` → `"Microsoft To Do"`.
fn uwp_app_name_from_title(title: &str) -> &str {
    title.rsplit(" - ").next().unwrap_or(title).trim()
}

fn is_uwp_host(exe_path: &str) -> bool {
    std::path::Path::new(exe_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("ApplicationFrameHost"))
        .unwrap_or(false)
}

/// The guided app as a learned guide knows it (`packs::learn`): the process's file stem,
/// lowercase -- the hosted app's for a UWP frame, since every frame belongs to the frame host --
/// its display name, and that exe's file version. `None` when the window is gone.
pub fn app_identity(hwnd_raw: usize) -> Option<(String, String, String)> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    let frame_path = exe_path_of_pid(pid);
    let path = if is_uwp_host(&frame_path) {
        hosted_pid(hwnd).map(exe_path_of_pid).unwrap_or_else(|| frame_path.clone())
    } else {
        frame_path.clone()
    };
    let stem = std::path::Path::new(&path).file_stem()?.to_str()?.to_lowercase();
    if stem.is_empty() {
        return None;
    }
    Some((stem, resolve_app_name(hwnd, &frame_path), file_version(&path)))
}

/// An exe's file version ("11.2508.38.0"), cached per path; empty when it has none or cannot be
/// read (a packaged app's folder can refuse it).
fn file_version(path: &str) -> String {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static CACHE: OnceLock<parking_lot::Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(v) = cache.lock().get(path) {
        return v.clone();
    }
    let v = read_file_version(path).unwrap_or_default();
    cache.lock().insert(path.to_string(), v.clone());
    v
}

fn read_file_version(path: &str) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
    };
    if path.is_empty() {
        return None;
    }
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let root: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wide.as_ptr()), None, size, buf.as_mut_ptr() as *mut _).ok()?;
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        if !VerQueryValueW(buf.as_ptr() as *const _, PCWSTR(root.as_ptr()), &mut ptr, &mut len).as_bool()
            || ptr.is_null()
            || (len as usize) < mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = &*(ptr as *const VS_FIXEDFILEINFO);
        Some(format!(
            "{}.{}.{}.{}",
            info.dwFileVersionMS >> 16,
            info.dwFileVersionMS & 0xffff,
            info.dwFileVersionLS >> 16,
            info.dwFileVersionLS & 0xffff
        ))
    }
}

/// Whether `pid` is the shared UWP frame host, whose windows frame OTHER processes' apps.
fn pid_is_uwp_host(pid: u32) -> bool {
    pid != 0 && is_uwp_host(&exe_path_of_pid(pid))
}

/// The process of the content a UWP frame hosts: the first child window owned by a different
/// process (the app's CoreWindow), or `None` -- a suspended frame hosts nothing. Called only for
/// windows of the frame host, so an ordinary window never pays for the child walk.
fn hosted_pid(frame: HWND) -> Option<u32> {
    let mut frame_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(frame, Some(&mut frame_pid));
    }
    struct Find {
        frame_pid: u32,
        found: Option<u32>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let f = &mut *(lparam.0 as *mut Find);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 && pid != f.frame_pid {
            f.found = Some(pid);
            return FALSE;
        }
        TRUE
    }
    let mut find = Find { frame_pid, found: None };
    unsafe {
        let _ = EnumChildWindows(Some(frame), Some(cb), LPARAM(&mut find as *mut Find as isize));
    }
    find.found
}

/// The capture's "same application" test -- the window union, the keep-rect mask and the
/// occlusion check all ask it.
///
/// They used to ask "same process?", and for one process that is not the same question: every UWP
/// app's frame (Calculator, Settings, ...) belongs to the shared ApplicationFrameHost, while each
/// app's content runs in its own process. Live 2026-10-10, guiding a Calculator widened the capture
/// to the Settings window beside it and kept its pixels -- the account name and email included. So
/// for a frame-host target a window is the same app only when it hosts the same app's content;
/// every other target compares PIDs exactly as before. The host is recognised by its exe, as
/// `is_uwp_host` already does for the app's display name: it is the OS's frame host, not an app.
#[derive(Clone, Copy)]
struct SameApp {
    pid: u32,
    /// The target's hosted app process, when the target is a UWP frame.
    hosted: Option<u32>,
}

impl SameApp {
    fn of(target: HWND, pid: u32) -> SameApp {
        let hosted = if pid_is_uwp_host(pid) { hosted_pid(target) } else { None };
        SameApp { pid, hosted }
    }

    fn matches(&self, hwnd: HWND, pid: u32) -> bool {
        if pid != self.pid {
            return false;
        }
        match self.hosted {
            None => true,
            Some(app) => hosted_pid(hwnd) == Some(app),
        }
    }
}

/// Resolve a friendly app display name. Priority:
/// 1. Window title — for UWP apps, cleaned to just the app name (see above);
///    truncated to 60 chars
/// 2. Exe file basename minus `.exe`
fn resolve_app_name(hwnd: HWND, exe_path: &str) -> String {
    let uwp = is_uwp_host(exe_path);
    unsafe {
        let mut title = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut title) as usize;
        if len > 0 {
            let s = String::from_utf16_lossy(&title[..len]);
            let s = s.trim();
            if !s.is_empty() {
                let s = if uwp { uwp_app_name_from_title(s) } else { s };
                return if s.chars().count() > 60 {
                    s.chars().take(57).chain("...".chars()).collect()
                } else {
                    s.to_string()
                };
            }
        }
    }

    if !exe_path.is_empty() {
        let base = std::path::Path::new(exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown");
        return base.to_string();
    }

    "Unknown app".to_string()
}

/// Phase 0.2: gather info about the active capture target without actually
/// capturing pixels. Mirrors `get_foreground_target` HWND-selection logic.
pub fn get_active_window_info() -> Option<ActiveWindowInfo> {
    let (hwnd, rect) = get_foreground_target()?;
    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
    }
    let exe_path = exe_path_of_pid(pid);
    let exe_name = std::path::Path::new(&exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let app_name = resolve_app_name(hwnd, &exe_path);
    Some(ActiveWindowInfo {
        hwnd: hwnd.0 as usize,
        rect,
        app_name,
        exe_name,
    })
}

/// Phase 0.2: same as `get_active_window_info` but resolves an existing HWND
/// (used when `g.target_hwnd` is already known so the callsite doesn't have
/// to re-walk the z-order).
pub fn get_window_info_for_hwnd(hwnd_raw: usize) -> Option<ActiveWindowInfo> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let rect = frame_rect_of(hwnd)?;
    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
    }
    let exe_path = exe_path_of_pid(pid);
    let exe_name = std::path::Path::new(&exe_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let app_name = resolve_app_name(hwnd, &exe_path);
    Some(ActiveWindowInfo {
        hwnd: hwnd_raw,
        rect,
        app_name,
        exe_name,
    })
}

/// Enumerate all plausible capture targets visible on screen. Used by the
/// "target window picker" so the user can explicitly pin an app.
///
/// Deduplicates by (exe stem, title): multiple windows of the same app are
/// only collapsed to one entry when their titles are indistinguishable (equal
/// once trimmed + lowercased, including two blank titles) — otherwise every
/// distinctly-titled window is listed (e.g. two VS Code windows on different
/// projects both appear; the frontend renders `title` as the sub-line under
/// `display_name` whenever they differ). EnumWindows walks in z-order, so
/// among indistinguishable duplicates the one kept is always the topmost
/// (most recently active).
pub fn list_target_windows() -> Vec<TargetWindowInfo> {
    struct State {
        our_pid: u32,
        seen_keys: Vec<(String, String)>,
        results: Vec<TargetWindowInfo>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if !is_listable_window(hwnd, state.our_pid) {
            return TRUE;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf) as usize;
        let title = String::from_utf16_lossy(&buf[..len]).trim().to_string();

        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let exe_path = exe_path_of_pid(pid);
        let exe_stem = std::path::Path::new(&exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string();

        let minimized = unsafe { IsIconic(hwnd).as_bool() };

        // One entry per (app, distinguishable title) — skip only true duplicates.
        // EnumWindows walks z-order, so first-seen is normally the right one to
        // keep. The exception is a minimized twin: z-order does not reliably put a
        // shown window ahead of a minimized one with the same title, and keeping
        // the minimized hwnd would mean picking "Word" restores a window the user
        // can already see while leaving the one they meant untouched. A shown
        // window therefore replaces a minimized entry with the same key; nothing
        // else ever replaces anything.
        let key = (exe_stem.to_lowercase(), title.to_lowercase());
        if let Some(i) = state.seen_keys.iter().position(|k| *k == key) {
            if state.results[i].minimized && !minimized {
                state.results[i].hwnd = hwnd.0 as usize;
                state.results[i].minimized = false;
            }
            return TRUE;
        }
        state.seen_keys.push(key);

        // UWP/Store apps (Microsoft To Do, Mail, Calculator, ...) don't get their own
        // exe — they all run hosted inside the shared ApplicationFrameHost.exe process, so
        // exe_stem is useless for naming them (every UWP app looks identical by that
        // measure). Derive the app name from the window title (`uwp_app_name_from_title`),
        // matching the header chip / prompt; the picker still shows the full title as its
        // primary label (that's what the user sees), with this as the app-identity subtitle.
        let display_name = if exe_stem.eq_ignore_ascii_case("ApplicationFrameHost") {
            if title.is_empty() {
                exe_stem.clone()
            } else {
                uwp_app_name_from_title(&title).to_string()
            }
        } else {
            friendly_exe_name(&exe_stem)
        };
        state.results.push(TargetWindowInfo {
            hwnd: hwnd.0 as usize,
            title,
            exe_stem,
            display_name,
            minimized,
        });
        TRUE
    }

    let our_pid = std::process::id();
    let mut state = State {
        our_pid,
        seen_keys: Vec::new(),
        results: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    // Windows the user can actually SEE come first.
    //
    // Measured on a real desktop the moment minimized windows were allowed in: 18 of
    // 20 candidates were minimized, and z-order alone interleaved them -- the two
    // visible apps landed 1st and 10th in a list of 20. The point of this picker is
    // "which app do you want help with", and the answer is usually one that is in
    // front of you; burying it under everything merely open is a worse list than the
    // one that omitted them.
    //
    // A STABLE sort by the flag alone, so within each group the existing order
    // survives untouched -- EnumWindows walks z-order, which is what makes the most
    // recently active window the first shown entry.
    state.results.sort_by_key(|w| w.minimized);
    state.results
}

/// Restore `hwnd` if it is minimized, and report whether it is genuinely back.
///
/// Returns true when the window is usable (already shown, or successfully
/// restored). `ShowWindow` can be refused -- a window whose thread is hung, or one
/// an app minimizes by its own policy -- and the caller must not carry on to
/// capture a window that never came back: that turns a visible "the app is
/// minimized" into a blank screenshot, which is the harder failure to read.
///
/// Only ever called from an explicit user pick. Restoring a window nobody asked
/// about is the panel-nudging instinct this project discarded once already; doing
/// it because the user just chose that app is carrying out the instruction.
pub fn restore_window(hwnd_raw: usize) -> bool {
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        if !IsIconic(hwnd).as_bool() {
            return true;
        }
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let back = !IsIconic(hwnd).as_bool();
        if !back {
            log::warn!("[target] SW_RESTORE did not take on hwnd {hwnd_raw:#x}");
        }
        back
    }
}

/// Return the screen rect of `hwnd` without visibility checks — used to get
/// the panel's current position so it can be blanked from captures.
#[allow(dead_code)]
pub fn window_screen_rect(hwnd: HWND) -> Option<Rect> {
    frame_rect_of(hwnd)
}

/// Find the top-most visible candidate window whose title contains `needle` (case-insensitive)
/// and does NOT contain `exclude` (when non-empty). Returns its HWND as `usize`. Diagnostic /
/// nav-pack-authoring helper for capturing a *specific* app window (e.g. the main Blender window,
/// not its "Blender Preferences" dialog). EnumWindows walks top→bottom z-order, so the first
/// match is the front-most.
#[allow(dead_code)] // used by the nav-pack-authoring `#[ignore]` test harnesses
pub fn find_window_by_title(needle: &str, exclude: &str) -> Option<usize> {
    struct State {
        our_pid: u32,
        needle: String,
        exclude: String,
        found: Option<usize>,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if state.found.is_some() || !is_target_candidate(hwnd, state.our_pid) {
            return TRUE;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut buf) as usize;
        let title = String::from_utf16_lossy(&buf[..len]).to_lowercase();
        if title.contains(&state.needle)
            && (state.exclude.is_empty() || !title.contains(&state.exclude))
        {
            state.found = Some(hwnd.0 as usize);
            return FALSE; // stop — first (front-most) match
        }
        TRUE
    }
    let mut state = State {
        our_pid: std::process::id(),
        needle: needle.to_lowercase(),
        exclude: exclude.to_lowercase(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.found
}

/// Enumerate every connected monitor and return its rect in virtual-desktop
/// coordinates. Replaces ad-hoc `xcap::Monitor::all()` enumeration elsewhere
/// in the crate — we already have a per-monitor pipeline for capture, so
/// monitor enumeration goes through the same code path.
pub fn enumerate_monitor_rects() -> Vec<Rect> {
    collect_all_monitors()
        .iter()
        .map(|info| {
            let r = info.monitorInfo.rcMonitor;
            Rect {
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
            }
        })
        .collect()
}

/// A single connected monitor, for the target picker's per-screen "share this screen"
/// choices. `index` is the position in `collect_all_monitors()` and is what
/// `pin_full_screen_target` resolves back to a rect.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The number Windows itself shows, parsed from `\\.\DISPLAYn`. NOT `index + 1`:
    /// `index` is EnumDisplayMonitors order and the two disagree -- measured 2026-10-01,
    /// our first screen was the OS's DISPLAY2. Labelling a row with the wrong one sends
    /// anyone who checks Display Settings to the other monitor.
    pub display_number: u32,
    /// The monitor's own name ("S27R65x"), when Windows can tell us. `EnumDisplayDevices`
    /// answers "Generic PnP Monitor" here, so this comes from QueryDisplayConfig.
    pub name: Option<String>,
}

/// Enumerate connected monitors as `MonitorInfo` (index, primary flag, rect). Same
/// ordering as `enumerate_monitor_rects()` so an index from one matches the other.
/// Map each GDI device name (`\\.\DISPLAY1`) to the monitor's own name ("S27R65x").
///
/// `EnumDisplayDevices` is the obvious call and is useless for this: on Windows 10/11 it
/// reports "Generic PnP Monitor" for essentially every panel. The friendly name lives in
/// the display-config target info, which has to be reached through QueryDisplayConfig.
///
/// Best-effort by design -- every failure path yields an empty map, and the picker simply
/// shows the number without a name. A screen list that loses a label is a smaller problem
/// than one that fails to open.
#[cfg(windows)]
fn monitor_friendly_names() -> std::collections::HashMap<String, String> {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
        DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };

    let mut out = std::collections::HashMap::new();
    unsafe {
        let (mut n_paths, mut n_modes) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n_paths, &mut n_modes).is_err() {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut n_paths,
            paths.as_mut_ptr(),
            &mut n_modes,
            modes.as_mut_ptr(),
            None,
        )
        .is_err()
        {
            return out;
        }
        for path in paths.iter().take(n_paths as usize) {
            // Which \\.\DISPLAYn this path drives.
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = path.sourceInfo.adapterId;
            src.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            // ...and what the panel on the other end calls itself.
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = path.targetInfo.adapterId;
            tgt.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                continue;
            }
            let gdi = String::from_utf16_lossy(&src.viewGdiDeviceName)
                .trim_end_matches('\0')
                .to_string();
            let friendly = String::from_utf16_lossy(&tgt.monitorFriendlyDeviceName)
                .trim_end_matches('\0')
                .trim()
                .to_string();
            if !gdi.is_empty() && !friendly.is_empty() {
                out.insert(gdi, friendly);
            }
        }
    }
    out
}

pub fn list_monitors() -> Vec<MonitorInfo> {
    let names = monitor_friendly_names();
    collect_all_monitors()
        .iter()
        .enumerate()
        .map(|(index, info)| {
            let r = info.monitorInfo.rcMonitor;
            let device = String::from_utf16_lossy(&info.szDevice)
                .trim_end_matches('\0')
                .to_string();
            // "\\.\DISPLAY3" -> 3. Falls back to index + 1 only if Windows gives us
            // something unparseable, which would at least be a stable label.
            let display_number = device
                .rsplit("DISPLAY")
                .next()
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(index as u32 + 1);
            MonitorInfo {
                index,
                // MONITORINFOF_PRIMARY (0x1) — not re-exported by windows-rs 0.62, inlined.
                primary: info.monitorInfo.dwFlags & 0x0000_0001 != 0,
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
                display_number,
                name: names.get(&device).cloned(),
            }
        })
        .collect()
}

/// Returns the rect of the entire multi-monitor virtual desktop.
pub fn get_virtual_desktop_rect() -> Rect {
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN) as u32,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN) as u32,
        }
    }
}

/// Find visible top-level panel windows belonging to our own process. Excludes
/// the overlay window (which is click-through via `WS_EX_TRANSPARENT`) so we
/// don't blank the screen guide's full canvas over the captured image.
///
/// The previous size-based filter (`< 2000 px`) silently failed on Windows 10
/// single-monitor setups where the overlay is exactly 1920×1080 — small enough
/// to slip through, large enough to cover the entire capture in light grey.
/// `WS_EX_TRANSPARENT` identifies our overlay (and tao's tiny event-target helper,
/// which is harmless to skip here too) regardless
/// of monitor configuration.
pub fn own_panel_rects() -> Vec<Rect> {
    let our_pid = std::process::id();

    struct State {
        pid: u32,
        rects: Vec<Rect>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != state.pid {
            return TRUE;
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        // Skip the overlay — it's a click-through canvas that covers the whole
        // virtual desktop; blanking it would wipe the entire captured image.
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return TRUE;
        }
        if let Some(r) = frame_rect_of(hwnd) {
            state.rects.push(r);
        }
        TRUE
    }

    let mut state = State {
        pid: our_pid,
        rects: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.rects
}

// ─── Side-by-side docking ───────────────────────────────────────────────────
//
// Windows 11 *does* resize two adjacent snapped windows together ("When I
// resize a snapped window, simultaneously resize any adjacent snapped window",
// on by default), but only for windows it tracks in a **snap group** — and it
// never puts an always-on-top window in one, which is why the panel's edge has
// always moved independently of the target app's. Giving up always-on-top would
// not be enough either: a quarter-width full-height zone is not one of the
// layouts Windows offers, so there would still be no group to join, and snap
// membership is only ever established by real user input (a drag to an edge,
// Win+Arrow, the Win+Z flyout) — not by any API an app can call on itself.
//
// So Navisual tiles the pair itself and mirrors its own resize onto the docked
// app (`dock_sync` in lib.rs). The shared edge then behaves like a divider at
// any ratio, with always-on-top kept.

/// The **work area** — monitor rect minus the taskbar — of the monitor
/// containing `(x, y)`, falling back to the nearest monitor. The sibling of
/// `monitor_rect_containing`, which returns the *full* monitor: right for
/// capture, wrong for docking (it would tile a window under the taskbar).
pub fn work_area_containing(x: i32, y: i32) -> Option<Rect> {
    unsafe {
        let hmon: HMONITOR = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let r = mi.rcWork;
        Some(Rect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(0) as u32,
            height: (r.bottom - r.top).max(0) as u32,
        })
    }
}

/// Our own panel window, as a raw handle. The panel is the only visible
/// top-level window this process owns that is not the click-through overlay —
/// the same `WS_EX_TRANSPARENT` identification `own_panel_rects` relies on, and
/// for the same reason (a size-based guess silently failed on a 1920×1080
/// single-monitor setup where the overlay is exactly the same size as a
/// maximised panel would be).
///
/// Returns a raw `usize` rather than an `HWND` so callers in `lib.rs` can hold
/// it in ordinary `Send` state, matching `pinned_hwnd` and friends.
pub fn own_panel_hwnd() -> Option<usize> {
    let our_pid = std::process::id();

    struct State {
        pid: u32,
        found: Option<usize>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != state.pid || !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return TRUE; // the overlay canvas
        }
        state.found = Some(hwnd.0 as usize);
        FALSE // stop enumerating — z-order order means this is the frontmost one
    }

    let mut state = State {
        pid: our_pid,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.found
}

/// The window's **visible** frame — what `own_panel_rects`/`frame_rect_of`
/// return, i.e. DWM extended bounds rather than `GetWindowRect`.
pub fn window_frame(hwnd_raw: usize) -> Option<Rect> {
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
    }
    frame_rect_of(hwnd)
}

/// Move and resize a window so its **visible frame** lands exactly on `target`.
///
/// `SetWindowPos` works in `GetWindowRect` space, which on most modern windows
/// is several pixels larger per side than what the user sees — Chrome and this
/// app's own panel both carry ~7 px of invisible resize border. Positioning on
/// the raw rect leaves a visible seam between two "adjacent" windows, so the
/// difference between the two rects is measured per-window and added back.
/// A minimised window is restored first, otherwise the call would only rewrite
/// its restored bounds while it stayed in the taskbar.
///
/// The delta is re-measured and re-applied once, because it can be briefly
/// *wrong* on a window that has only just been shown — measured live: the
/// panel's border read 12 px during startup and 14 px a moment later, landing
/// the first dock of a session 2 px narrow. Uncorrected that is not just a
/// seam, it compounds: the docked width is persisted, so every restart would
/// re-request the width the last one fell short by and fall short again.
pub fn set_window_frame(hwnd_raw: usize, target: Rect) -> bool {
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        // Both a MINIMIZED and a MAXIMIZED window must be restored first, and for the
        // same reason: SetWindowPos on either only rewrites its *restored* bounds, so
        // the window itself does not move. Minimized was handled from the start;
        // maximized was not, and it is the more common case by far — docking a
        // maximized browser into the space beside the panel silently did nothing
        // (reported live). SW_RESTORE also settles the GetWindowRect↔DWM delta into its
        // restored-state value before the loop below measures it; a maximized window's
        // delta is different (it carries the ~8px inset on every side), so measuring
        // first and restoring after would compensate by the wrong amount.
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }

        let mut placed = false;
        for _ in 0..2 {
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr).is_err() {
                return placed;
            }
            let Some(fr) = frame_rect_of(hwnd) else {
                return placed;
            };
            if fr == target {
                return true;
            }
            let dx = wr.left - fr.x;
            let dy = wr.top - fr.y;
            let dw = (wr.right - wr.left) - fr.width as i32;
            let dh = (wr.bottom - wr.top) - fr.height as i32;

            if SetWindowPos(
                hwnd,
                None,
                target.x + dx,
                target.y + dy,
                target.width as i32 + dw,
                target.height as i32 + dh,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
            .is_err()
            {
                return placed;
            }
            placed = true;
        }
        placed
    }
}

/// Re-assert the overlay window's TOPMOST z-order so the guidance pointer stays
/// above transient popups (ribbon dropdowns, combo lists, context menus,
/// tooltips) that other apps create as freshly-activated topmost windows.
///
/// Windows places a newly shown menu above existing topmost windows of equal
/// band, so a one-time `alwaysOnTop` at window creation is not enough — the very
/// menu the user just opened can cover the pointer. Calling this on the tracker's
/// 200 ms tick (only while a pointer is active) keeps the overlay on top.
///
/// Identified by `WS_EX_TRANSPARENT` like `own_panel_rects`, MINUS tao's own
/// "Tao Thread Event Target" helper, which carries the same style — see the body.
/// `SWP_NOACTIVATE` ensures we never steal focus from the app the user is working in.
/// Turn a minimize request on the panel into a **collapse/restore toggle** instead.
///
/// Navisual has no minimize button: collapsing to the floating goldfish is how the
/// panel gets out of the way, and it is the better fit for what this app is — a
/// companion to whatever you are working in. A minimized panel goes to the taskbar,
/// which means leaving the app you are being guided through to hunt for it; the
/// collapsed icon stays on top, one click away, draggable anywhere. It is also the
/// honest state for a screen-watching app: the goldfish IS the "Navisual is running"
/// indicator, and a screen reader that can become completely invisible while still
/// watching is not a posture this product should offer.
///
/// But the taskbar button never knew that. Clicking it while the panel was focused
/// did the standard Windows thing and minimized — a second, worse "get out of the
/// way" mechanism reachable by a path the UI itself never offers, leaving the panel
/// in a state nothing in the app puts it in.
///
/// So the request is intercepted rather than the state repaired afterwards: catching
/// `SC_MINIMIZE` means the window never minimizes at all, so there is no flash of a
/// vanishing panel before it comes back as an icon. `SetWindowSubclass` adds to tao's
/// existing wndproc chain rather than replacing it, so everything Tauri does with
/// this window keeps working (unlike the raw style write in `overlay::configure`'s
/// history, which tao simply reverted).
///
/// The frontend decides which way to go, so the taskbar button behaves exactly like
/// the header button and the Icon hotkey: expanded collapses, collapsed restores. A
/// click that did nothing once already collapsed would be its own small papercut.
///
/// Deliberately only `SC_MINIMIZE`: Show Desktop and Win+M minimize by a different
/// path and are left alone, because "hide everything" should mean everything.
/// While true, the panel's window has NO non-client area at all: `WM_NCCALCSIZE`
/// hands the whole window rect back as the client rect, so there is no frame ring
/// and no caption row for DWM to paint.
///
/// Set only while collapsed. The expanded panel keeps the ordinary Windows 11
/// frame, which is what it should look like and what v0.7.15 shipped.
static NO_NONCLIENT: AtomicBool = AtomicBool::new(false);

pub fn intercept_panel_minimize() -> bool {
    unsafe extern "system" fn panel_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _ref_data: usize,
    ) -> LRESULT {
        // The low 4 bits of wParam are reserved by Windows for internal use, hence
        // the 0xFFF0 mask that every SC_ comparison needs.
        // Collapsed: claim the entire window rect as client area.
        //
        // Returning 0 for wParam=TRUE without touching rgrc[0] tells Windows the
        // client occupies the whole proposed window rect -- so there is no frame
        // ring, and therefore no caption row. That row is the whole reason this
        // exists: it can be RECOLOURED but never made transparent (measured in
        // v0.7.17 -- white paints #FFFFFF, black #000000, COLOR_NONE paints
        // #2B2B2B), and it was set to black so it would disappear into the icon's
        // drop shadow. Which it does, on a dark desktop. On a light one it is a
        // hard black rule floating above the fish -- reported live, and confirmed
        // from the screenshot: a 1px row of pure (0,0,0), 50px wide against the
        // icon body's 44px, detached from the artwork by the shadow band.
        //
        // There is no colour that is invisible over an arbitrary desktop, so the
        // row has to go rather than be re-tinted. v0.7.17 named this exact
        // mechanism as the way out after three other attempts each traded the line
        // for something worse (dropping WS_CAPTION leaves a legacy sizing frame;
        // dropping WS_THICKFRAME too desynced the window rect from the client and
        // put a transparent strip over the desktop; NCRENDERING_POLICY reproduces
        // the first). Those failed because the window rect and the client rect
        // disagreed -- which is precisely what this message makes impossible.
        if msg == WM_NCCALCSIZE && wparam.0 != 0 && NO_NONCLIENT.load(Ordering::Relaxed) {
            return LRESULT(0);
        }
        // Collapsed: every point is client, so no edge is a resize grip.
        //
        // A 56px goldfish has no resize affordance and nothing sensible to resize
        // TO, but catching its edge still dragged it into an arbitrary rectangle
        // (reported live). `set_resizable(false)` is called on the way in and is
        // NOT what fixes it: measured on the live collapsed window, WS_THICKFRAME
        // is still set afterwards -- tao keeps it on an undecorated window, where
        // it is also what carries the drop shadow and snap behaviour. So the
        // guarantee is made here instead of inferred from a style bit.
        //
        // Answering HTCLIENT everywhere is safe because nothing about this window
        // wants a frame hit: the fish is dragged by its own pointer handlers in
        // the webview (handleIconPointerdown -> startDragging), never by HTCAPTION.
        if msg == WM_NCHITTEST && NO_NONCLIENT.load(Ordering::Relaxed) {
            return LRESULT(HTCLIENT as isize);
        }
        if msg == WM_SYSCOMMAND && (wparam.0 as u32) & 0xFFF0 == SC_MINIMIZE {
            if let Some(app) = crate::APP_HANDLE.get() {
                use tauri::Emitter;
                let _ = app.emit("panel:collapse_requested", ());
            }
            return LRESULT(0); // swallow it — the panel must not actually minimize
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    let Some(raw) = own_panel_hwnd() else {
        log::warn!("panel minimize hook: panel window not found");
        return false;
    };
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    // Must run on the thread that owns the window, so callers hop to the main thread.
    let ok = unsafe { SetWindowSubclass(hwnd, Some(panel_subclass_proc), 1, 0).as_bool() };
    if ok {
        log::info!("panel minimize hook installed — taskbar minimize now collapses");
    } else {
        log::warn!("panel minimize hook: SetWindowSubclass failed");
    }
    ok
}

/// Turn Windows 11's accent-coloured window border on or off for the panel.
///
/// **State-dependent on purpose.** The border is simply how a Windows 11 window
/// looks, and on the expanded panel it is right — v0.7.15 shipped with it on all
/// four sides and nobody minded. What looks wrong is the border around the
/// COLLAPSED icon: a 56px transparent window holding a floating goldfish, with a
/// coloured box drawn around the whole rectangle (reported live).
///
/// Suppressing it globally was tried first and is worse than either end state:
/// `DWMWA_COLOR_NONE` removes the border on three sides but NOT the top, so the
/// expanded panel lost its frame everywhere except a single line across the top —
/// and that asymmetry reads as a defect in a way the full border never did
/// ("the old ones have this border all around... it was fine. now it is only at
/// top become weird").
///
/// That leftover top row is the CAPTION, not the border, which is why no amount of
/// border work reached it. It gets its own colour here — see the measurements in the
/// body. It cannot be made transparent, only dark enough to disappear.
///
/// So: border off and caption black while collapsed, both back to the system default
/// when expanded.
pub fn set_panel_border(hwnd_raw: usize, enabled: bool) {
    const DWMWA_BORDER_COLOR: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(34);
    const DWMWA_CAPTION_COLOR: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(35);
    const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    // COLORREF 0x00BBGGRR. The collapsed icon is a dark rounded square over a soft
    // shadow, so black is the one value that reads as part of that shadow instead of
    // as a frame.
    const CAPTION_BLACK: u32 = 0x0000_0000;

    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);

    // The window reserves a 1px ring between its DWM frame and its client on all four
    // sides (measured on the live collapsed icon: frame 58x58 around a 56x56 client,
    // client origin at frame+1,+1). DWMWA_BORDER_COLOR owns three of those sides; the
    // TOP row belongs to the caption and goes on painting itself #202020 after the
    // border is set to NONE. That asymmetry -- three sides gone, one left -- is what
    // made the line look deliberate on the collapsed icon.
    //
    // DWMWA_CAPTION_COLOR owns that row, measured directly on the live window: white
    // paints it #FFFFFF, black #000000, and COLOR_NONE is NOT transparent there (it
    // paints #2B2B2B). So the row can be recoloured but never removed, and recolouring
    // is the fix -- black merges it into the icon's own shadow.
    //
    // Removing frame styles to delete the row outright was measured three ways, and
    // each traded the line for something worse:
    //
    //   drop WS_CAPTION            removes the row, and leaves a window that is still a
    //                              SIZING frame -- so Windows draws that frame the
    //                              legacy way instead, a light rectangle round the icon.
    //   drop WS_THICKFRAME too     no frame is drawn at all, but the window rect (72x65)
    //                              then no longer matches the client (56x56) and DWM
    //                              reports the whole 72x65 as visible -- so a 16x9
    //                              transparent strip sits over the desktop and shows
    //                              other windows through it. Reported as a stray close
    //                              button appearing beside the fish.
    //   DWMWA_NCRENDERING_POLICY   same shape as the first: the modern frame goes and
    //                              the legacy one is drawn in its place.
    //
    // Deleting the row needs the client to fill the whole window rect, which is
    // WM_NCCALCSIZE territory and governs the resize border and drag region with it.
    // The real fix for the caption row is to have no non-client area at all while
    // collapsed -- see NO_NONCLIENT and the WM_NCCALCSIZE arm in the subclass. The
    // DWM colours below stay as a belt-and-braces layer: they are what the window
    // looks like in the instants before the frame recalc lands, and they are the
    // whole story on a build where the subclass failed to install.
    NO_NONCLIENT.store(!enabled, Ordering::Relaxed);
    unsafe {
        // Nothing moves, resizes or restacks -- SWP_FRAMECHANGED is the only reason
        // for this call: it makes Windows re-send WM_NCCALCSIZE so the change above
        // takes effect now rather than at the next incidental resize.
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }

    let (border, caption) = if enabled {
        (DWMWA_COLOR_DEFAULT, DWMWA_COLOR_DEFAULT)
    } else {
        (DWMWA_COLOR_NONE, CAPTION_BLACK)
    };

    for (attr, value, what) in [
        (DWMWA_BORDER_COLOR, border, "border"),
        (DWMWA_CAPTION_COLOR, caption, "caption"),
    ] {
        unsafe {
            match DwmSetWindowAttribute(
                hwnd,
                attr,
                &value as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            ) {
                Ok(()) => log::debug!("panel {what} enabled={enabled}"),
                // Pre-22000 Windows draws no such frame to begin with.
                Err(e) => log::debug!("panel {what} attribute unavailable: {e}"),
            }
        }
    }
}

/// Our overlay's top-level window: own process, click-through, visible, and not tao's
/// "Tao Thread Event Target" helper, which carries the same style (see `raise_overlay_topmost`).
fn own_overlay_hwnd() -> Option<HWND> {
    struct State {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != state.pid {
            return TRUE;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TRANSPARENT.0) == 0 || !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf);
        if String::from_utf16_lossy(&buf[..n as usize]) == "Tao Thread Event Target" {
            return TRUE;
        }
        state.found = Some(hwnd);
        FALSE
    }
    let mut state = State { pid: std::process::id(), found: None };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.found
}

/// Run `f` with our own overlay (caption, pointer) left out of screen captures:
/// `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` for the duration, then `WDA_NONE`. The
/// overlay stays on screen exactly as it is. Measured 2026-10-26 on a layered, click-through,
/// topmost test window with this module's capture path: hidden from the very first BitBlt after
/// the call, back on the first after restoring, and the founder watching saw no flicker across
/// 20 s of toggling. `None` when the overlay is not found or the call is refused (Windows older
/// than 10 2004): the caller must not trust a capture that may contain our own caption.
pub fn with_overlay_excluded<T>(f: impl FnOnce() -> T) -> Option<T> {
    struct Restore(HWND);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe {
                let _ = SetWindowDisplayAffinity(self.0, WDA_NONE);
            }
        }
    }
    let hwnd = own_overlay_hwnd()?;
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.ok()?;
    let _restore = Restore(hwnd);
    Some(f())
}

pub fn raise_overlay_topmost() {
    let our_pid = std::process::id();

    struct State {
        pid: u32,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != state.pid {
            return TRUE;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TRANSPARENT.0) != 0 && IsWindowVisible(hwnd).as_bool() {
            // "The overlay is the only own-process window with WS_EX_TRANSPARENT" was
            // the premise here, and it is FALSE: tao creates its own top-level helper,
            // class "Tao Thread Event Target", 16x16 at (0,0), visible, topmost and
            // WS_EX_TRANSPARENT. Measured live 2026-09-07 with all three own windows
            // enumerated front-to-back.
            //
            // EnumWindows walks front-to-back and this callback STOPS at its first
            // match, so the moment that helper sat above the overlay it was the window
            // that got raised — and being re-inserted at the top of the topmost band is
            // self-perpetuating, so every later call found it first too. The real canvas
            // was never touched: the caption stayed behind the panel, and clicking the
            // panel stopped rescuing it, because the tracker's raise had the same
            // problem. Silent because raising a 16x16 click-through window looks like
            // nothing happening.
            //
            // Excluded by class rather than by size: a MINIMIZED overlay is parked at
            // -32000,-32000 at 160x28 and must still be found here so the IsIconic
            // branch below can restore it, which a size floor would have broken.
            let mut buf = [0u16; 128];
            let n = GetClassNameW(hwnd, &mut buf);
            let class = String::from_utf16_lossy(&buf[..n as usize]);
            if class == "Tao Thread Event Target" {
                return TRUE; // keep looking — this is not our canvas
            }
            // Logged once so a future mis-pick is visible from a shipped log instead of
            // presenting as "the pointer is behind things again".
            static LOGGED_OVERLAY: std::sync::Once = std::sync::Once::new();
            LOGGED_OVERLAY.call_once(|| {
                log::info!("[overlay] z-order target: hwnd {:?} class '{class}'", hwnd.0);
            });
            // A window keeps WS_VISIBLE while minimized — IsWindowVisible alone can't
            // tell iconic apart from actually on-screen. Windows can minimize the
            // overlay itself when it's anchored to a monitor that just disconnected
            // (it spans the whole virtual desktop, so it's a prime target for that
            // policy); SetWindowPos below only reasserts z-order, it does not restore
            // an iconic window. Self-healing here — not just in `overlay::reconfigure`
            // — covers the case where the overlay gets re-minimized sometime after the
            // one-shot display-settle reconfigure already ran.
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            // A single SetWindowPos(HWND_TOPMOST) is a NO-OP for reordering when the overlay is
            // ALREADY topmost — so it can't climb above a topmost MODAL DIALOG (Excel's "PivotTable
            // from table or range", a Save/Open dialog, etc.) that Windows placed above it, leaving
            // the pointer drawn BEHIND the dialog (live 2026-07-23, and visible in the demo take).
            // Toggling NOTOPMOST→TOPMOST forces the overlay to be re-inserted at the TOP of the
            // topmost band. Both SWP_NOACTIVATE so focus never leaves the app; the two calls run
            // back-to-back with no message pump between them, so there is no visible flicker. The
            // overlay is click-through (WS_EX_TRANSPARENT), so sitting above the dialog never blocks
            // the user from interacting with it.
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            return FALSE; // overlay found — stop enumerating
        }
        TRUE
    }

    let mut state = State { pid: our_pid };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
}

/// Overwrite pixels in `img` that fall within any of `exclude_rects`.
///
/// `capture_rect` is the screen region that `img` represents (used to convert
/// from screen coordinates to image-local pixel coordinates). Regions that do
/// not overlap `capture_rect` are silently skipped.
pub fn blank_rects(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    capture_rect: &Rect,
    exclude_rects: &[Rect],
) {
    const BLANK: Rgba<u8> = Rgba([220, 220, 220, 255]);
    for ex in exclude_rects {
        let ix = ex.x.max(capture_rect.x);
        let iy = ex.y.max(capture_rect.y);
        let ir = (ex.x + ex.width as i32).min(capture_rect.x + capture_rect.width as i32);
        let ib = (ex.y + ex.height as i32).min(capture_rect.y + capture_rect.height as i32);
        if ir <= ix || ib <= iy {
            continue;
        }
        let px = (ix - capture_rect.x) as u32;
        let py = (iy - capture_rect.y) as u32;
        let pw = ((ir - ix) as u32).min(img.width().saturating_sub(px));
        let ph = ((ib - iy) as u32).min(img.height().saturating_sub(py));
        for y in py..(py + ph) {
            for x in px..(px + pw) {
                img.put_pixel(x, y, BLANK);
            }
        }
    }
}

/// Grey every pixel of `img` that is NOT covered by at least one `keep_rect`.
/// `keep_rects` and `capture_rect` are in virtual-desktop screen coords; `img`
/// is the capture of `capture_rect`.
///
/// The capture region is the union *bounding box* of the target app's windows
/// (`pid_union_rect`). When the app has non-adjacent windows (detached toolbar,
/// floating palette, two-monitor spread) that bbox includes gaps that show
/// whatever is behind — other apps, the desktop. This blanks those gaps so the
/// AI only ever sees the target program.
///
/// No-op in the common single-window case (one keep rect covers the whole
/// capture) and when `keep_rects` is empty (defensive — never produces an
/// all-grey screenshot).
pub fn blank_outside_rects(
    img: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    capture_rect: &Rect,
    keep_rects: &[Rect],
) {
    const BLANK: Rgba<u8> = Rgba([220, 220, 220, 255]);
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    if iw <= 0 || ih <= 0 {
        return;
    }

    // Keep rects → image-local pixel bounds, clipped to the image.
    let locals: Vec<(i32, i32, i32, i32)> = keep_rects
        .iter()
        .filter_map(|k| {
            let x0 = (k.x - capture_rect.x).max(0);
            let y0 = (k.y - capture_rect.y).max(0);
            let x1 = (k.x + k.width as i32 - capture_rect.x).min(iw);
            let y1 = (k.y + k.height as i32 - capture_rect.y).min(ih);
            if x1 <= x0 || y1 <= y0 {
                None
            } else {
                Some((x0, y0, x1, y1))
            }
        })
        .collect();

    // Empty keep-set = the target app is fully occluded in this region (or couldn't
    // be resolved). FAIL SAFE: grey the WHOLE image rather than leak whatever
    // (another app's) pixels the BitBlt happened to grab. Was previously "leave
    // untouched," which leaked an occluding app's content to the AI — see
    // `pid_visible_keep_rects` / the pinned-target refuse guard in `guide()`.
    if locals.is_empty() {
        for px in img.pixels_mut() {
            *px = BLANK;
        }
        return;
    }

    // Common case: one window already spans the whole capture — no gaps.
    for &(x0, y0, x1, y1) in &locals {
        if x0 <= 0 && y0 <= 0 && x1 >= iw && y1 >= ih {
            return;
        }
    }

    // Per-row: blank the x-runs not covered by any keep rect spanning that row.
    for y in 0..ih {
        let mut intervals: Vec<(i32, i32)> = locals
            .iter()
            .filter(|&&(_, y0, _, y1)| y >= y0 && y < y1)
            .map(|&(x0, _, x1, _)| (x0, x1))
            .collect();

        if intervals.is_empty() {
            for x in 0..iw {
                img.put_pixel(x as u32, y as u32, BLANK);
            }
            continue;
        }

        intervals.sort_by_key(|&(a, _)| a);
        let mut cursor = 0;
        for (a, b) in intervals {
            if a > cursor {
                for x in cursor..a {
                    img.put_pixel(x as u32, y as u32, BLANK);
                }
            }
            cursor = cursor.max(b);
        }
        for x in cursor..iw {
            img.put_pixel(x as u32, y as u32, BLANK);
        }
    }
}

/// Returns the DWM extended frame bounds of `hwnd`, or GetWindowRect as a
/// fallback for classic/non-DWM windows. None if both fail.
pub fn frame_rect_of(hwnd: HWND) -> Option<Rect> {
    unsafe {
        let mut rect = RECT::default();
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        if res.is_err() && GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return None;
        }
        Some(Rect {
            x: rect.left,
            y: rect.top,
            width,
            height,
        })
    }
}

/// Return the bounding rect of all monitors that intersect with `rect`. For a
/// window straddling two monitors this returns the bounding box covering both,
/// so the full window can be captured. Falls back to the monitor containing
/// the rect's centre if no monitor intersects (shouldn't happen for visible
/// windows).
fn monitor_union_for(rect: &Rect) -> Rect {
    let r_right = rect.x + rect.width as i32;
    let r_bottom = rect.y + rect.height as i32;
    let mut bounds: Option<Rect> = None;
    for info in collect_all_monitors() {
        let mr = info.monitorInfo.rcMonitor;
        if rect.x < mr.right && r_right > mr.left && rect.y < mr.bottom && r_bottom > mr.top {
            bounds = Some(match bounds {
                None => Rect {
                    x: mr.left,
                    y: mr.top,
                    width: (mr.right - mr.left) as u32,
                    height: (mr.bottom - mr.top) as u32,
                },
                Some(b) => {
                    let left = b.x.min(mr.left);
                    let top = b.y.min(mr.top);
                    let right = (b.x + b.width as i32).max(mr.right);
                    let bottom = (b.y + b.height as i32).max(mr.bottom);
                    Rect {
                        x: left,
                        y: top,
                        width: (right - left).max(0) as u32,
                        height: (bottom - top).max(0) as u32,
                    }
                }
            });
        }
    }
    bounds.unwrap_or_else(|| {
        let cx = rect.x + rect.width as i32 / 2;
        let cy = rect.y + rect.height as i32 / 2;
        monitor_rect_containing(cx, cy).unwrap_or(*rect)
    })
}

/// Return the monitor rect containing the point `(x, y)`. Falls back to the
/// nearest monitor if the point is outside any monitor's bounds.
fn monitor_rect_containing(x: i32, y: i32) -> Option<Rect> {
    unsafe {
        let hmon: HMONITOR = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let r = mi.rcMonitor;
        Some(Rect {
            x: r.left,
            y: r.top,
            width: (r.right - r.left).max(0) as u32,
            height: (r.bottom - r.top).max(0) as u32,
        })
    }
}

/// Physical DPI scale (1.0 = 100 %, 1.25 = 125 %, 1.5 = 150 %, 2.0 = 200 %) of the monitor the
/// given rect's **centre** sits on — the DPI prior for template matching.
///
/// Uses the display **monitor's** effective DPI (`GetDpiForMonitor` / `MDT_EFFECTIVE_DPI`), *not*
/// `GetDpiForWindow`. Capture is composited-screen BitBlt (`CreateDCW("DISPLAY")`), so an
/// on-screen icon's pixel size tracks the physical monitor scale — even for a DPI-*unaware* target
/// app, which DWM bitmap-stretches up to the monitor scale before compositing (`GetDpiForWindow`
/// would report 96 for that app and mislead the prior). Because it keys off the rect location, a
/// mixed-DPI multi-monitor setup (e.g. 4K@200 % beside FHD@100 %) is handled per-locate: the scale
/// follows whichever monitor the captured window currently occupies. Falls back to 1.0 on any
/// failure (no prior → the sweep behaves exactly as before).
pub fn monitor_scale_for_rect(rect: &Rect) -> f32 {
    unsafe {
        let cx = rect.x + rect.width as i32 / 2;
        let cy = rect.y + rect.height as i32 / 2;
        let hmon = MonitorFromPoint(POINT { x: cx, y: cy }, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return 1.0;
        }
        let (mut dpix, mut dpiy) = (0u32, 0u32);
        match GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpix, &mut dpiy) {
            Ok(()) if dpix > 0 => (dpix as f32 / 96.0).clamp(0.5, 4.0),
            _ => 1.0,
        }
    }
}

/// Returns true if `hwnd` is at least partially visible on screen — i.e. the
/// top-level window under at least one of five sample points (centre + four
/// inset corners) of `r` is `hwnd` itself. A same-PID sub-window that's fully
/// covered by another application would otherwise extend the capture bbox into
/// that other application's region; gap-blanking then preserves the rect
/// (same PID), but the actual pixels captured are the covering app's. Filter
/// such fully-occluded windows out of both the union and the keep-set so the
/// AI never sees a different program in place of one of the target's hidden
/// sub-windows.
unsafe fn is_visible_to_user(hwnd: HWND, r: &Rect) -> bool {
    let w = r.width as i32;
    let h = r.height as i32;
    if w <= 0 || h <= 0 {
        return false;
    }
    let inset_x = (w / 5).max(1);
    let inset_y = (h / 5).max(1);
    let points = [
        (r.x + w / 2, r.y + h / 2),
        (r.x + inset_x, r.y + inset_y),
        (r.x + w - inset_x, r.y + inset_y),
        (r.x + inset_x, r.y + h - inset_y),
        (r.x + w - inset_x, r.y + h - inset_y),
    ];
    for (px, py) in points {
        let top = WindowFromPoint(POINT { x: px, y: py });
        if top.0.is_null() {
            continue;
        }
        let root = GetAncestor(top, GA_ROOT);
        let root_top = if !root.0.is_null() { root } else { top };
        if root_top.0 == hwnd.0 {
            return true;
        }
    }
    false
}

/// Compute the bounding rect of all visible top-level windows belonging to the
/// same process as `target`, clamped to the monitor containing the target.
///
/// Catches modal dialogs and popups that are separate top-level HWNDs but part
/// of the same logical "app" — e.g. WeChat's Storage settings dialog floating
/// outside the main window, or Word's Find & Replace dialog. Without this the
/// capture would include only the main window's frame and any UI in the dialog
/// would be silently cropped out (and the AI would hallucinate coordinates for
/// content it couldn't see).
///
/// Same-monitor clamp: windows whose centre is on a different monitor are
/// excluded, so a WeChat instance with chat windows scattered across three
/// displays does not blow up the capture to the full virtual desktop.
///
/// Returns `target`'s own frame rect if no extension is possible.
pub fn pid_union_rect(target: HWND) -> Option<Rect> {
    let target_rect = frame_rect_of(target)?;

    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut pid));
    }
    if pid == 0 {
        return Some(target_rect);
    }

    // Cover all monitors the target overlaps — keeps a window that straddles
    // two screens captured in full instead of clamping to the centre monitor.
    let monitor = monitor_union_for(&target_rect);

    struct State {
        target: HWND,
        app: SameApp,
        our_pid: u32,
        monitor: Rect,
        union: Rect,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == state.our_pid || !(hwnd == state.target || state.app.matches(hwnd, pid)) {
            return TRUE;
        }

        // Skip cloaked windows (UWP hidden, etc.)
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return TRUE;
        }

        // Skip tool windows (taskbar icons / hidden helpers) and click-through
        // overlays (transparent), they are never the user's target.
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return TRUE;
        }

        // Skip shell / IME classes (defence in depth — same PID is unlikely to
        // hit these but the cost is one strcmp).
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf);
        let class = String::from_utf16_lossy(&buf[..n as usize]);
        if SKIP_CLASSES.iter().any(|c| *c == class) {
            return TRUE;
        }

        let Some(r) = frame_rect_of(hwnd) else {
            return TRUE;
        };

        // Reject tiny windows (zombie/glitch hidden popups occasionally have
        // 0–50 px dimensions even when WS_VISIBLE).
        if r.width < 50 || r.height < 50 {
            return TRUE;
        }

        // Cross-monitor inclusion only when the window's owner chain roots at
        // the focused target — that's how the OS marks a dialog/popup as
        // belonging to a specific window (Word "Find"/"Font", a modal dialog
        // dragged to a second screen). Other same-PID top-level windows (a VS
        // Code extension panel torn off as its own window, a second editor
        // window, an unrelated tool window) have a different owner root and
        // must stay subject to the same-monitor filter — otherwise the bbox
        // balloons across monitors and stitches "different apps" together
        // even though they share a PID.
        let owned_by_target = GetAncestor(hwnd, GA_ROOTOWNER).0 == state.target.0;
        if !owned_by_target {
            let cx = r.x + r.width as i32 / 2;
            let cy = r.y + r.height as i32 / 2;
            let m = &state.monitor;
            if cx < m.x || cx >= m.x + m.width as i32 || cy < m.y || cy >= m.y + m.height as i32 {
                return TRUE;
            }
        }

        // Skip same-PID sub-windows that are fully occluded on screen. Without
        // this, a hidden VS Code window covered by Chrome on another monitor
        // would extend the capture bbox into Chrome's territory and the AI
        // would see Chrome instead of an empty VS Code rect. The target itself
        // is always included — it's the foreground window by construction.
        if hwnd.0 != state.target.0 && !is_visible_to_user(hwnd, &r) {
            return TRUE;
        }

        // Extend the running union.
        let u_left = state.union.x.min(r.x);
        let u_top = state.union.y.min(r.y);
        let u_right = (state.union.x + state.union.width as i32).max(r.x + r.width as i32);
        let u_bottom = (state.union.y + state.union.height as i32).max(r.y + r.height as i32);
        state.union = Rect {
            x: u_left,
            y: u_top,
            width: (u_right - u_left).max(0) as u32,
            height: (u_bottom - u_top).max(0) as u32,
        };
        TRUE
    }

    let our_pid = std::process::id();
    let mut state = State {
        target,
        app: SameApp::of(target, pid),
        our_pid,
        monitor,
        union: target_rect,
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }

    // Clamp the final union to the bounds of every monitor it now touches.
    // Using monitor_union_for(union) — not just the target's home monitor —
    // lets an owned dialog on a second screen survive the clamp. For the common
    // single-monitor union this is identical to the home monitor.
    let u = state.union;
    let m = monitor_union_for(&u);
    let left = u.x.max(m.x);
    let top = u.y.max(m.y);
    let right = (u.x + u.width as i32).min(m.x + m.width as i32);
    let bottom = (u.y + u.height as i32).min(m.y + m.height as i32);
    let width = (right - left).max(0) as u32;
    let height = (bottom - top).max(0) as u32;
    if width == 0 || height == 0 {
        return Some(target_rect);
    }
    Some(Rect {
        x: left,
        y: top,
        width,
        height,
    })
}

/// Convenience wrapper for callers that hold a raw HWND value (usize).
pub fn pid_union_rect_raw(hwnd_raw: usize) -> Option<Rect> {
    pid_union_rect(HWND(hwnd_raw as *mut _))
}

/// Geometric intersection of two rects. Returns a zero-sized rect when disjoint.
fn rect_intersect(a: &Rect, b: &Rect) -> Rect {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width as i32).min(b.x + b.width as i32);
    let y2 = (a.y + a.height as i32).min(b.y + b.height as i32);
    if x2 <= x1 || y2 <= y1 {
        return Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    Rect {
        x: x1,
        y: y1,
        width: (x2 - x1) as u32,
        height: (y2 - y1) as u32,
    }
}

/// Return the parts of `a` not covered by `b` (0, 1, 2, 3, or 4 axis-aligned sub-rects).
fn rect_subtract(a: Rect, b: Rect) -> Vec<Rect> {
    let ix = rect_intersect(&a, &b);
    if ix.width == 0 || ix.height == 0 {
        return vec![a];
    }
    let a_right = a.x + a.width as i32;
    let a_bottom = a.y + a.height as i32;
    let i_right = ix.x + ix.width as i32;
    let i_bottom = ix.y + ix.height as i32;
    let mut out = Vec::with_capacity(4);
    // Top strip (full width of a, above the intersection).
    if ix.y > a.y {
        out.push(Rect {
            x: a.x,
            y: a.y,
            width: a.width,
            height: (ix.y - a.y) as u32,
        });
    }
    // Bottom strip (full width of a, below the intersection).
    if i_bottom < a_bottom {
        out.push(Rect {
            x: a.x,
            y: i_bottom,
            width: a.width,
            height: (a_bottom - i_bottom) as u32,
        });
    }
    // Left strip (middle band, left of the intersection).
    if ix.x > a.x {
        out.push(Rect {
            x: a.x,
            y: ix.y,
            width: (ix.x - a.x) as u32,
            height: ix.height,
        });
    }
    // Right strip (middle band, right of the intersection).
    if i_right < a_right {
        out.push(Rect {
            x: i_right,
            y: ix.y,
            width: (a_right - i_right) as u32,
            height: ix.height,
        });
    }
    out
}

/// Subtract a list of covering rects from `a`. Returns the parts of `a` that
/// remain visible. Each subtraction can fragment surviving pieces into smaller
/// rects; this is O(N²) in the worst case but N (windows above) is small.
fn rect_subtract_many(a: Rect, covered: &[Rect]) -> Vec<Rect> {
    let mut current = vec![a];
    for c in covered {
        if current.is_empty() {
            break;
        }
        let mut next = Vec::with_capacity(current.len());
        for r in &current {
            next.extend(rect_subtract(*r, *c));
        }
        current = next;
    }
    current
}

/// Compute the per-pixel-accurate keep-set for gap-blanking: the **visible
/// portions** of every same-PID top-level window, clipped to `bbox`.
///
/// Walks top-level windows in z-order top-to-bottom (EnumWindows order). For
/// each window we compute its visible portion = `rect ∩ bbox − union(higher-z
/// rects)`. Same-PID visible portions go into the keep-set; non-same-PID rects
/// still contribute to `covered` so they correctly hide same-PID stuff below
/// them (e.g. Word covering a hidden VS Code sub-window). Our own pid is
/// skipped entirely — the panel is blanked separately by the caller.
///
/// Result: same-PID pixels actually visible on screen are preserved; covered
/// portions (the other-app slivers that previously leaked into the capture)
/// fall outside the keep-set and `blank_outside_rects` greys them.
///
/// Returns an **empty** vec when the target app is *fully* occluded within `bbox`
/// (every same-PID pixel is covered by another app). This is deliberate and
/// fail-safe: `blank_outside_rects` then greys the whole capture rather than
/// leaking the occluding app's pixels. (A previous "defensive" fallback returned
/// the full frame here to avoid an all-grey image — but that KEPT the occluder's
/// pixels, a data leak. Callers that capture for the AI should refuse before
/// reaching this state — see `window_fully_occluded` + the pinned-target guard in
/// `guide()`/`send_correction()`.)
/// A window at or below this layer alpha is treated as contributing nothing to the
/// screen, so it never counts as covering the target.
///
/// **Not zero, deliberately.** A hard cliff at 0 meant a window at alpha 1 -- 0.4% of
/// each pixel, invisible to anybody -- greyed the entire capture, which is the same
/// failure this filter exists to prevent, arriving by a different door. Low-alpha
/// full-screen windows are a real pattern (dimmers, tinting and presence tools).
///
/// 16/255 is 6%. Measured by compositing a crimson panel carrying white text over a
/// real screenshot at 0/4/8/16/32/64/128/255: nothing of the overlay is readable until
/// about 32, and the content underneath stays fully usable well past that. So at 16
/// both directions still agree -- nothing leaks, and nothing worth keeping is thrown
/// away. One composite over one background, so this is an informed bound rather than a
/// proven one; high-contrast content would surface slightly earlier.
const INVISIBLE_ALPHA_MAX: u8 = 16;

pub fn pid_visible_keep_rects(target: HWND, bbox: &Rect) -> Vec<Rect> {
    keep_rects_inner(target, bbox, std::process::id(), &[]).0
}

/// What the z-order walk concluded: the keep-set, plus each window it counted as
/// covering the target as (title, pid, full rect, extended style).
/// One window the z-order walk considered, for diagnostics only.
#[derive(Debug, Clone)]
pub struct OccluderInfo {
    pub title: String,
    pub pid: u32,
    pub rect: Rect,
    pub ex_style: u32,
    /// The single layer alpha when the window has one. `None` on a LAYERED window
    /// means PER-PIXEL alpha (`UpdateLayeredWindow`), i.e. it may be transparent in
    /// some areas and opaque in others -- which no rectangle test can represent.
    #[allow(dead_code)] // read by the `#[ignore]` keep_rects_live probe
    pub uniform_alpha: Option<u8>,
    /// Raw LWA_* flags, so the diagnostic can show whether the alpha byte was
    /// meaningful (LWA_ALPHA = 2) or whether the window only set a colour key
    /// (LWA_COLORKEY = 1), in which case it is visible and the alpha means nothing.
    #[allow(dead_code)] // read by the `#[ignore]` keep_rects_live probe
    pub layer_flags: u32,
    /// True when the overlay filter excluded it, so it did NOT cover anything.
    pub skipped_by_filter: bool,
}

type KeepAndOccluders = (Vec<Rect>, Vec<OccluderInfo>);

/// Diagnostic twin: the same walk, returning what it counted as covering the
/// target alongside the keep-set. `our_pid` is the process whose windows are
/// skipped as "ours" -- pass the running app's pid from an out-of-process probe,
/// or the mask will count that app's own full-desktop overlay as an occluder and
/// report a failure that only exists in the probe.
#[allow(dead_code)] // used by the `#[ignore]` keep_rects_live probe
pub fn keep_rects_diagnostic(
    hwnd_raw: usize,
    bbox: &Rect,
    our_pid: u32,
    ignore_pids: &[u32],
) -> KeepAndOccluders {
    keep_rects_inner(HWND(hwnd_raw as *mut _), bbox, our_pid, ignore_pids)
}

fn keep_rects_inner(
    target: HWND,
    bbox: &Rect,
    our_pid: u32,
    ignore_pids: &[u32],
) -> KeepAndOccluders {
    let mut target_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut target_pid));
    }
    if target_pid == 0 {
        // A dead or stale HWND lands here, and `frame_rect_of` then yields None --
        // an empty vec, which greys the whole frame exactly like full occlusion
        // does. Distinguishing the two in the log matters: one is "another window
        // is on top", the other is "we are tracking a window that no longer
        // exists", and they have nothing to do with each other.
        let fallback: Vec<Rect> = frame_rect_of(target).into_iter().collect();
        log::warn!(
            "[capture] target HWND has no pid (dead or stale handle) | fallback keep-set: {} rect(s){}",
            fallback.len(),
            if fallback.is_empty() { " -> WHOLE FRAME GREYED" } else { "" }
        );
        return (fallback, Vec::new());
    }

    /// The window Windows puts in place of a hung one: class `Ghost`, owned by the desktop
    /// window manager's process, titled "<title> (Not Responding)", showing the app's last frame.
    /// It is the target's own picture, so it counts as the target -- counting it as another app
    /// greyed the whole capture and told the user OrcaSlicer was "hidden behind another window"
    /// while it was merely busy loading (founder's test, 2026-12-07). A Windows mechanism, not an
    /// app identity (rule 16): checked only while the target itself is hung, and only over it.
    unsafe fn is_ghost_of_hung_target(hwnd: HWND, target: HWND) -> bool {
        if !IsHungAppWindow(target).as_bool() {
            return false;
        }
        let mut buf = [0u16; 16];
        let n = GetClassNameW(hwnd, &mut buf);
        if String::from_utf16_lossy(&buf[..n.max(0) as usize]) != "Ghost" {
            return false;
        }
        match (frame_rect_of(hwnd), frame_rect_of(target)) {
            (Some(g), Some(t)) => {
                let hit = rect_intersect(&g, &t);
                hit.width as i64 * hit.height as i64 * 2 >= t.width as i64 * t.height as i64
            }
            _ => false,
        }
    }

    struct State {
        bbox: Rect,
        our_pid: u32,
        ignore_pids: Vec<u32>,
        target: HWND,
        app: SameApp,
        covered: Vec<Rect>,
        keep: Vec<Rect>,
        /// Topmost few OTHER-app windows overlapping `bbox`, in z-order, recorded
        /// only so an empty keep-set can name what buried the target. Diagnostic:
        /// nothing here feeds the mask.
        occluders: Vec<OccluderInfo>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == state.our_pid || state.ignore_pids.contains(&pid) {
            // Our own panel/overlay is handled by the separate `exclude` pass.
            return TRUE;
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return TRUE;
        }

        // The Generic Overlay Filter, which this walk never inherited.
        //
        // `candidate_window`, `pid_union_rect` and `target_visible_in_rect` have all
        // skipped background overlays since 7c59c95 (2026-05-05) on the principle
        // that a window which cannot receive a mouse click is not a window the user
        // is looking at. This function landed 24 days later (a13312a) and did not
        // carry the rule over, so NVIDIA's full-screen overlay counted as covering
        // every window on the primary monitor, the keep-set came back empty, and the
        // mask greyed the entire frame -- an all-grey screenshot to the AI, which
        // then reasoned about it as if it were the screen.
        //
        // Narrower than the picker's version on purpose. The picker asks "should this
        // be offered as a target?", where over-skipping costs a missing list entry.
        // Here the question is "may these pixels be blanked?", and wrongly skipping a
        // real window LEAKS its content to the AI -- the exact thing the empty-keep-set
        // fail-safe exists to prevent. So a bare WS_EX_TOOLWINDOW is not enough: a
        // floating tool palette (Photoshop, CAD) is a toolwindow and is genuinely
        // visible. Requiring LAYERED with it keeps those counting as occluders, while
        // both NVIDIA surfaces qualify (0x800A8 and 0x8080080 are each TOOLWINDOW +
        // LAYERED). WS_EX_TRANSPARENT alone is decisive on its own: clicks pass
        // straight through, so nothing of it is on screen to leak.
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;

        // The uniform layer alpha, when the window has one. `GetLayeredWindowAttributes`
        // succeeds only for `SetLayeredWindowAttributes` windows; it FAILS for
        // `UpdateLayeredWindow` ones, which carry PER-PIXEL alpha and may be
        // transparent in some areas and opaque in others. That failure is itself
        // information: such a window cannot be judged by a rectangle, so it is
        // treated as covering (grey), never as absent (leak).
        let mut key = windows::Win32::Foundation::COLORREF(0);
        let mut alpha: u8 = 0;
        let mut flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS = Default::default();
        // The flags say WHICH of the two returned values the window actually set.
        // LWA_ALPHA means the alpha byte is real. LWA_COLORKEY means the window instead
        // nominated one COLOUR to render transparent -- every other pixel is fully
        // visible, and the alpha byte means nothing. Reading alpha without checking the
        // flag would see a zero that was never set and skip a plainly visible window,
        // which is the leak this whole filter exists to avoid.
        let uniform_alpha = GetLayeredWindowAttributes(
            hwnd,
            Some(&mut key),
            Some(&mut alpha),
            Some(&mut flags),
        )
        .is_ok()
        .then_some(())
        .filter(|_| (flags.0 & LWA_ALPHA.0) != 0)
        .map(|_| alpha);
        let layer_flags = flags.0;

        // ONE fact and one accepted risk -- they are not the same strength, and
        // conflating them is what made the first version of this filter wrong.
        //
        // A uniform alpha at or below INVISIBLE_ALPHA_MAX is as close to a fact as this
        // gets: with LWA_ALPHA set the value is the whole window's opacity, and at 6% or
        // less nothing it draws is legible in the blend. NVIDIA's second overlay sits at
        // the floor of that range, measured: `uniform alpha 0/255, LWA flags 2`.
        //
        // `WS_EX_TRANSPARENT` is NOT a visibility statement. It means clicks pass
        // through -- nothing more. A click-through window can draw whatever it likes,
        // and OUR OWN OVERLAY is the proof: click-through, per-pixel alpha, spanning
        // the whole desktop, and its entire job is to draw a visible pointer and
        // caption. Steam, Discord and Xbox Game Bar are the same shape, and so is
        // NVIDIA's `DT` window, which reports PER-PIXEL alpha and today happens to
        // draw nothing.
        //
        // Skipping them anyway is a deliberate trade, not a no-leak guarantee. The
        // alternative is counting a full-screen click-through overlay as covering
        // everything, which is exactly the all-grey capture this filter exists to
        // stop. What such an overlay contributes is a HUD drawn on top of the user's
        // own screen, so the AI seeing it matches what the user sees -- materially
        // different from the case the fail-safe is really for, where another app's
        // window fully covers the target and the AI reads that app while believing it
        // is looking at the target.
        //
        // If a HUD's content ever needs excluding, metadata cannot decide it: neither
        // style bits nor WindowFromPoint (which ignores WS_EX_TRANSPARENT entirely)
        // can see what a per-pixel window actually painted.
        //
        // The earlier `WS_EX_TOOLWINDOW && WS_EX_LAYERED` shorthand is GONE because it
        // was demonstrably wrong: a tool window at 50% opacity carries both bits, is
        // plainly visible on screen, and was being skipped -- so its content would
        // have blended into the capture and gone to the AI. Measured with a crimson
        // 700x700 test window at `uniform alpha 127/255`, which the shorthand filtered
        // and this rule correctly counts.
        //
        // The trade is deliberate: a per-pixel-alpha HUD that is not click-through now
        // counts as covering, so a capture behind one greys instead of leaking. That is
        // the safe direction, and the `[capture] keep-set EMPTY` line names the window
        // responsible, so it is one log line to diagnose rather than three months.
        let click_through = (ex_style & WS_EX_TRANSPARENT.0) != 0;
        let invisible = uniform_alpha.is_some_and(|a| a <= INVISIBLE_ALPHA_MAX);
        let filtered = click_through || invisible;

        // Recorded before the decision, and only when it overlaps the area in
        // question, so the diagnostic can show what was EXCLUDED as well as what
        // covered the target. A filter that hides its own reasoning is the same
        // shape as the bug this whole path exists to explain.
        let same_app = hwnd == state.target
            || state.app.matches(hwnd, pid)
            || is_ghost_of_hung_target(hwnd, state.target);
        if !same_app && state.occluders.len() < 8 {
            if let Some(r_probe) = frame_rect_of(hwnd) {
                let hit = rect_intersect(&r_probe, &state.bbox);
                if hit.width > 0 && hit.height > 0 {
                    state.occluders.push(OccluderInfo {
                        title: get_window_title(hwnd.0 as usize),
                        pid,
                        rect: r_probe,
                        ex_style,
                        uniform_alpha,
                        layer_flags,
                        skipped_by_filter: filtered,
                    });
                }
            }
        }

        if filtered {
            return TRUE;
        }

        let Some(r_full) = frame_rect_of(hwnd) else {
            return TRUE;
        };
        let r = rect_intersect(&r_full, &state.bbox);
        if r.width == 0 || r.height == 0 {
            return TRUE;
        }

        // Visible-now = this window's bbox-clipped rect minus everything above it.
        if same_app {
            let visible = rect_subtract_many(r, &state.covered);
            state.keep.extend(visible);
        }
        state.covered.push(r);
        TRUE
    }

    let mut state = State {
        bbox: *bbox,
        our_pid,
        ignore_pids: ignore_pids.to_vec(),
        target,
        app: SameApp::of(target, target_pid),
        covered: Vec::new(),
        keep: Vec::new(),
        occluders: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }

    // One line per capture, because a greyed frame is invisible from outside: the
    // AI just receives a blank picture and reasons about it as if it were the
    // screen. v0.7.24 spent four requests and four increasingly desperate "please
    // move the panel" instructions on exactly that, and the log could not say why
    // -- this whole path emitted nothing. Rule 1: ship the log line with the fix.
    if state.keep.is_empty() {
        let who = if state.occluders.is_empty() {
            "nothing enumerated above it".to_string()
        } else {
            state
                .occluders
                .iter()
                .filter(|o| !o.skipped_by_filter)
                .map(|o| {
                    format!(
                        "'{}'(pid {} {}x{}@{},{} ex=0x{:X})",
                        if o.title.is_empty() {
                            "<untitled>"
                        } else {
                            o.title.as_str()
                        },
                        o.pid,
                        o.rect.width,
                        o.rect.height,
                        o.rect.x,
                        o.rect.y,
                        o.ex_style
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        log::warn!(
            "[capture] keep-set EMPTY -> WHOLE FRAME GREYED | target pid={target_pid} rect={:?} bbox={}x{}@{},{} | topmost over it: {who}",
            frame_rect_of(target),
            bbox.width,
            bbox.height,
            bbox.x,
            bbox.y
        );
    } else {
        let area: i64 = state
            .keep
            .iter()
            .map(|r| r.width as i64 * r.height as i64)
            .sum();
        let bbox_area = (bbox.width as i64 * bbox.height as i64).max(1);
        log::info!(
            "[capture] keep-set {} rect(s), {}% of the frame kept | target pid={target_pid} bbox={}x{}@{},{}",
            state.keep.len(),
            area * 100 / bbox_area,
            bbox.width,
            bbox.height,
            bbox.x,
            bbox.y
        );
    }

    // Empty when fully occluded — returned as-is (fail-safe; see the doc comment).
    (state.keep, state.occluders)
}

/// Convenience wrapper for callers that hold a raw HWND value (usize).
pub fn pid_visible_keep_rects_raw(hwnd_raw: usize, bbox: &Rect) -> Vec<Rect> {
    pid_visible_keep_rects(HWND(hwnd_raw as *mut _), bbox)
}

/// True when `hwnd` is a real, non-minimized window whose **entire** on-screen area
/// is currently covered by *other apps'* windows — so a screen BitBlt of its rect
/// would grab the occluding apps' pixels, not the target's. Used to REFUSE a
/// capture that would otherwise leak another app's content to the AI (the
/// pinned-target-hidden-behind-another-window case). Returns false when the window
/// is even partly visible (the mask greys just the covered parts, which is safe),
/// or gone/minimized (a separate, already-handled case).
pub fn window_fully_occluded(hwnd_raw: usize) -> bool {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
    }
    let Some(rect) = pid_union_rect(hwnd).or_else(|| frame_rect_of(hwnd)) else {
        return false;
    };
    // pid_visible_keep_rects returns empty iff every same-PID pixel in `rect` is
    // covered by another app — i.e. fully occluded.
    pid_visible_keep_rects(hwnd, &rect).is_empty()
}

/// Returns true when `pid` belongs to Tauri's embedded WebView2 renderer
/// (`msedgewebview2.exe`). Used to distinguish that process from a real
/// Chrome/Edge browser window — both use the `Chrome_WidgetWin_1` class.
fn is_webview2_renderer(pid: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
            && String::from_utf16_lossy(&buf[..len as usize])
                .to_ascii_lowercase()
                .ends_with("msedgewebview2.exe");
        let _ = CloseHandle(handle);
        result
    }
}

/// Is `hwnd` a plausible capture target (the actual app the user is interacting with)?
/// We must vigorously filter out "ghost" windows and invisible overlays because
/// Z-order walks (`EnumWindows`) frequently trip over them.
/// This prevents capturing:
/// - Windows 10/11 suspended/cloaked UWP apps (e.g., hidden Search or Settings)
/// - Gaming overlays (NVIDIA GeForce, Steam, Xbox Game Bar, Discord, AMD)
/// - Our own background/renderer processes (Tauri/WebView2 overlay canvas)
fn is_target_candidate(hwnd: HWND, our_pid: u32) -> bool {
    candidate_window(hwnd, our_pid, false)
}

/// The PICKER's test: everything `is_target_candidate` requires, except that a
/// minimized window still qualifies.
///
/// Deliberately a separate entry point rather than a loosened `is_target_candidate`.
/// That function has five other callers and every one of them is choosing a window
/// to CAPTURE -- auto-detect, the foreground walk, the title search. A minimized
/// window has no pixels, so letting one through there would trade "the app is
/// missing from a list" for "the screenshot is blank", which is much harder to
/// diagnose. Strict stays strict by construction; only the list is loose, and
/// `pin_target_window` restores what the user picks before anything captures it.
fn is_listable_window(hwnd: HWND, our_pid: u32) -> bool {
    candidate_window(hwnd, our_pid, true)
}

fn candidate_window(hwnd: HWND, our_pid: u32, allow_minimized: bool) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        // Minimizing does not clear WS_VISIBLE, so this is the only thing that
        // distinguishes a minimized window from a shown one here.
        let minimized = IsIconic(hwnd).as_bool();
        if minimized && !allow_minimized {
            return false;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid as *mut u32));
        if pid == 0 || pid == our_pid {
            return false;
        }

        // Filter out windows owned by our app (e.g. WebView2 popups or overlay windows)
        let root = GetAncestor(hwnd, GA_ROOTOWNER);
        let mut root_pid: u32 = 0;
        let _ = GetWindowThreadProcessId(root, Some(&mut root_pid as *mut u32));
        if root_pid == our_pid {
            return false;
        }

        // Filter out Windows 10/11 "cloaked" windows.
        // UWP apps and hidden system overlays are WS_VISIBLE but cloaked.
        let mut cloaked: u32 = 0;
        let res = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if res.is_ok() && cloaked != 0 {
            return false;
        }

        // Generic Overlay Filter:
        // Automatically skips gaming and system overlays (Steam, Discord, Xbox, NVIDIA, AMD).
        // These overlays run invisibly in the background and sit high in the Z-order.
        // They use WS_EX_TOOLWINDOW (to hide from Taskbar/Alt-Tab) or WS_EX_TRANSPARENT
        // (to allow mouse clicks to pass through them to the game beneath).
        // If a window cannot receive mouse clicks, the user cannot be interacting with it!
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 || (ex_style & WS_EX_TRANSPARENT.0) != 0 {
            return false;
        }

        // Size gate -- real windows are bigger than 100px on both axes; ghosts and
        // overlay slivers are not. SKIPPED for a minimized window, because Windows
        // parks one at -32000,-32000 at 160x28 (measured on this project's own
        // collapsed icon), so the height test would reject every minimized window
        // and quietly undo the whole point of `is_listable_window`.
        if !minimized {
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr).is_err() {
                return false;
            }
            if (wr.right - wr.left) <= 100 || (wr.bottom - wr.top) <= 100 {
                return false;
            }
        }
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf);
        let class = String::from_utf16_lossy(&buf[..n as usize]);
        if SKIP_CLASSES.iter().any(|c| *c == class) {
            return false;
        }
        // Skip Tauri's embedded WebView2 renderer. Chrome and Edge use
        // chrome.exe / msedge.exe, not msedgewebview2.exe, so this only
        // filters the app's own renderer process.
        if class == "Chrome_WidgetWin_1" && is_webview2_renderer(pid) {
            return false;
        }
        true
    }
}

/// Find the first top-level window that passes `is_target_candidate` via
/// `EnumWindows`. More reliable than a manual `GetTopWindow`/`GetWindow` walk
/// because `GetWindow(GW_HWNDNEXT)` can fail at the topmost→non-topmost
/// z-order boundary, cutting the walk short before reaching the target app.
fn first_target_in_z_order(our_pid: u32) -> Option<HWND> {
    struct State {
        our_pid: u32,
        result: Option<HWND>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        if is_target_candidate(hwnd, state.our_pid) {
            state.result = Some(hwnd);
            FALSE // stop enumeration
        } else {
            TRUE // continue enumeration
        }
    }

    let mut state = State {
        our_pid,
        result: None,
    };
    unsafe {
        let _ = EnumWindows(Some(callback), LPARAM(&mut state as *mut State as isize));
    }
    state.result
}

/// Focus give-back (locator-testing.md 2026-07-17): hand OS focus to the target
/// window, but ONLY when a window of OUR process currently holds the foreground.
/// After the user types a task or clicks → Next, the panel has focus, so their
/// first click on the target app is consumed by activation (WM_MOUSEACTIVATE
/// activate-and-eat — user-confirmed daily behavior; the Ctrl+~ hotkey never had
/// this problem because focus never leaves the target). Giving focus straight
/// back makes the next physical click act immediately.
///
/// The own-foreground gate matters twice over: (1) Windows only *allows*
/// SetForegroundWindow from the foreground process, so calling from any other
/// state would fail anyway; (2) it makes the call intrinsically safe on the
/// hotkey/autopilot paths — the target already has focus there, we're not
/// foreground, no-op. Returns whether focus was handed over.
pub fn focus_window_if_own_foreground(target_hwnd: usize) -> bool {
    let our_pid = std::process::id();
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut fg_pid: u32 = 0;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        if fg_pid != our_pid {
            return false; // panel not focused — nothing to give back
        }
        let target = HWND(target_hwnd as *mut _);
        if !IsWindow(Some(target)).as_bool() || IsIconic(target).as_bool() {
            return false;
        }
        SetForegroundWindow(target).as_bool()
    }
}

/// Returns the HWND and frame rect of the best capture target.
///
/// Strategy:
/// 1. GetForegroundWindow() → walk owner chain to root. If it's a valid
///    non-Navigator window, use it directly.
/// 2. Navigator is foreground (user clicked our button) → z-order walk via
///    EnumWindows. The window the user was just working in is #2 in z-order
///    (right behind Navigator), so the walk finds it immediately. PrintWindow
///    then captures it correctly regardless of monitor position.
pub fn get_foreground_target() -> Option<(HWND, Rect)> {
    let our_pid = std::process::id();
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            // Walk the owner chain to reach the root application window.
            // For a top-level main window GA_ROOTOWNER returns itself.
            // For an owned dialog/popup it returns the owning main window.
            let root = GetAncestor(fg, GA_ROOTOWNER);
            let target = if !root.0.is_null() { root } else { fg };
            if is_target_candidate(target, our_pid) {
                if let Some(r) = frame_rect_of(target) {
                    return Some((target, r));
                }
            }
        }
    }
    // Navigator is foreground — z-order walk finds the most recently active app.
    // If it found an owned dialog (e.g. Word's Phonetic Guide dialog is z=2
    // while the main Word window is z=3), walk up to GA_ROOTOWNER so we return
    // the main window HWND. The xcap screen-region crop on the owner rect then
    // includes the dialog naturally (it's drawn on top of the owner on screen).
    let hwnd = first_target_in_z_order(our_pid)?;
    let root = unsafe { GetAncestor(hwnd, GA_ROOTOWNER) };
    let target = if !root.0.is_null() && root.0 != hwnd.0 && is_target_candidate(root, our_pid) {
        root
    } else {
        hwnd
    };
    frame_rect_of(target).map(|r| (target, r))
}

// SHELVED — instant foreground tracking via SetWinEventHook.
// Activate if z-order proves insufficient (e.g. user navigates between apps
// without directly clicking the target before Guide me).
//
// Required: add "Win32_UI_Accessibility" to Cargo.toml windows features,
// add imports: SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK (Accessibility),
// DispatchMessageW, GetMessageW, MSG, EVENT_SYSTEM_FOREGROUND,
// WINEVENT_OUTOFCONTEXT (WindowsAndMessaging),
// and AtomicUsize/Ordering from std::sync::atomic.
//
// static LAST_TARGET_HWND: AtomicUsize = AtomicUsize::new(0);
//
// unsafe extern "system" fn on_foreground_change(
//     _hook: HWINEVENTHOOK, _event: u32, hwnd: HWND,
//     _id_object: i32, _id_child: i32, _id_event_thread: u32, _event_time: u32,
// ) {
//     if hwnd.0.is_null() { return; }
//     let our_pid = std::process::id();
//     let root = GetAncestor(hwnd, GA_ROOTOWNER);
//     let target = if !root.0.is_null() { root } else { hwnd };
//     if is_target_candidate(target, our_pid) {
//         LAST_TARGET_HWND.store(target.0 as usize, Ordering::Relaxed);
//     }
// }
//
// pub fn start_foreground_tracking() {
//     std::thread::Builder::new().name("foreground-tracker".into())
//         .spawn(|| unsafe {
//             let hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND,
//                 None, Some(on_foreground_change), 0, 0, WINEVENT_OUTOFCONTEXT);
//             if hook.is_invalid() { return; }
//             let mut msg = MSG::default();
//             while GetMessageW(&mut msg, None, 0, 0).as_bool() {
//                 let _ = DispatchMessageW(&msg);
//             }
//             let _ = UnhookWinEvent(hook);
//         }).expect("spawn foreground-tracker");
// }
//
// In get_foreground_target(), after the direct-foreground check fails, add
// before the z-order walk:
//   let last = LAST_TARGET_HWND.load(Ordering::Relaxed);
//   if last != 0 {
//       let hwnd = HWND(last as *mut _);
//       unsafe {
//           if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
//               if let Some(r) = frame_rect_of(hwnd) { return Some((hwnd, r)); }
//           }
//       }
//       LAST_TARGET_HWND.store(0, Ordering::Relaxed);
//   }
// Call capture::start_foreground_tracking() from lib.rs setup (#[cfg(windows)]).
// END SHELVED

/// Enumerate all connected monitors and return their `MONITORINFOEXW` descriptors.
/// The `szDevice` field inside each descriptor is the device name used by `CreateDCW`.
fn collect_all_monitors() -> Vec<MONITORINFOEXW> {
    struct State(Vec<HMONITOR>);

    unsafe extern "system" fn enum_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut State);
        state.0.push(hmon);
        TRUE
    }

    let mut state = State(Vec::new());
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_cb),
            LPARAM(&mut state as *mut State as isize),
        );
    }

    state
        .0
        .iter()
        .filter_map(|&hmon| unsafe {
            let mut info: MONITORINFOEXW = mem::zeroed();
            info.monitorInfo.cbSize = mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool()
            {
                Some(info)
            } else {
                None
            }
        })
        .collect()
}

/// `(dst_x, dst_y, image)` — a piece captured from a single monitor and where
/// to place it within the caller's output canvas.
type MonitorPiece = (i64, i64, ImageBuffer<Rgba<u8>, Vec<u8>>);

/// Capture the portion of `rect` that overlaps with monitor `info` using a
/// per-monitor GDI DC created with `CreateDCW`. Source coordinates are
/// monitor-relative (always non-negative), which is why this works for
/// left-secondary monitors at negative virtual-desktop x — unlike `GetDC(NULL)`
/// (primary-only) or xcap/DXGI (silently fails on negative-x monitors).
unsafe fn capture_from_monitor(rect: &Rect, info: &MONITORINFOEXW) -> Result<MonitorPiece> {
    let mr = info.monitorInfo.rcMonitor;
    let clip_left = rect.x.max(mr.left);
    let clip_top = rect.y.max(mr.top);
    let clip_right = (rect.x + rect.width as i32).min(mr.right);
    let clip_bottom = (rect.y + rect.height as i32).min(mr.bottom);
    let cw = clip_right - clip_left;
    let ch = clip_bottom - clip_top;
    if cw <= 0 || ch <= 0 {
        return Err(anyhow!("no overlap with monitor"));
    }

    let hdc_mon = CreateDCW(
        windows::core::w!("DISPLAY"),
        PCWSTR(info.szDevice.as_ptr()),
        PCWSTR(std::ptr::null()),
        None,
    );
    if hdc_mon.is_invalid() {
        return Err(anyhow!("CreateDCW failed"));
    }

    let hdc_mem = CreateCompatibleDC(Some(hdc_mon));
    let h_bmp = CreateCompatibleBitmap(hdc_mon, cw, ch);
    let prev = SelectObject(hdc_mem, h_bmp.into());

    // Convert virtual-desktop coords → monitor-relative (always ≥ 0).
    let src_x = clip_left - mr.left;
    let src_y = clip_top - mr.top;
    let blt_ok = BitBlt(hdc_mem, 0, 0, cw, ch, Some(hdc_mon), src_x, src_y, SRCCOPY).is_ok();

    let buf_len = (cw * ch * 4) as usize;
    let mut buf = vec![0u8; buf_len];
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cw,
            biHeight: -ch, // negative = top-down scan order
            biPlanes: 1,
            biBitCount: 32,
            biSizeImage: buf_len as u32,
            biCompression: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    GetDIBits(
        hdc_mem,
        h_bmp,
        0,
        ch as u32,
        Some(buf.as_mut_ptr() as *mut _),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    for px in buf.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    } // GDI returns BGRA → swap to RGBA

    SelectObject(hdc_mem, prev);
    let _ = DeleteObject(h_bmp.into());
    let _ = DeleteDC(hdc_mem);
    let _ = DeleteDC(hdc_mon); // DeleteDC (not ReleaseDC) for CreateDCW-created DCs

    if !blt_ok {
        return Err(anyhow!("BitBlt failed"));
    }

    let img = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(cw as u32, ch as u32, buf)
        .ok_or_else(|| anyhow!("ImageBuffer::from_raw failed"))?;
    Ok(((clip_left - rect.x) as i64, (clip_top - rect.y) as i64, img))
}

/// Capture a region of the desktop using per-monitor `CreateDCW` GDI DCs.
///
/// Source coordinates are monitor-relative (always non-negative), making this
/// correct for left-secondary monitors at negative virtual-desktop x. For rects
/// that span multiple monitors (virtual-desktop full-screen requests) each
/// overlapping monitor is captured and stitched into a single canvas.
pub fn capture_desktop_region(rect: &Rect) -> Result<ImageBuffer<Rgba<u8>, Vec<u8>>> {
    let w = rect.width as i32;
    let h = rect.height as i32;
    if w <= 0 || h <= 0 {
        return Err(anyhow!("zero dimensions {}×{}", w, h));
    }

    let monitors = collect_all_monitors();
    let overlapping: Vec<_> = monitors
        .iter()
        .filter(|info| {
            let r = info.monitorInfo.rcMonitor;
            rect.x < r.right && rect.x + w > r.left && rect.y < r.bottom && rect.y + h > r.top
        })
        .collect();

    if overlapping.is_empty() {
        return Err(anyhow!("rect does not intersect any monitor"));
    }

    // Single-monitor fast path (the common case for active-window captures).
    if overlapping.len() == 1 {
        let (_, _, img) = unsafe { capture_from_monitor(rect, overlapping[0]) }?;
        return Ok(img);
    }

    // Multi-monitor path: stitch each monitor's contribution onto a canvas.
    let mut canvas =
        ImageBuffer::<Rgba<u8>, Vec<u8>>::from_pixel(rect.width, rect.height, Rgba([0, 0, 0, 255]));
    for info in &overlapping {
        if let Ok((dx, dy, piece)) = unsafe { capture_from_monitor(rect, info) } {
            image::imageops::overlay(&mut canvas, &piece, dx, dy);
        }
    }
    Ok(canvas)
}

/// The Windows version, as a person would name it: `Windows 11 (build 26200)`.
///
/// The release name (24H2 and friends) is deliberately absent: it lives in the registry, not
/// in the version struct, and the build number already separates every release the guidance
/// could care about.
///
/// Read with **`RtlGetVersion`**, not `GetVersionExW`. The documented one lies: since Windows
/// 8.1 it reports 6.2 unless the executable's manifest declares compatibility with each later
/// release, so a shimmed answer would silently tell the AI this is Windows 8 forever.
/// `RtlGetVersion` is the kernel's own accessor and is never shimmed.
///
/// **Major version 10 covers both Windows 10 and 11** — the build number is the only thing
/// that separates them, at 22000. Getting this backwards is exactly the error worth avoiding,
/// since the two have substantially different Settings UIs.
#[cfg(windows)]
pub fn os_version() -> Option<String> {
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform_id: u32,
        csd_version: [u16; 128],
    }

    unsafe {
        let ntdll = GetModuleHandleA(s!("ntdll.dll")).ok()?;
        let proc = GetProcAddress(ntdll, s!("RtlGetVersion"))?;
        let rtl_get_version: extern "system" fn(*mut OsVersionInfoW) -> i32 =
            std::mem::transmute(proc);

        let mut info = OsVersionInfoW {
            size: std::mem::size_of::<OsVersionInfoW>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform_id: 0,
            csd_version: [0; 128],
        };
        // STATUS_SUCCESS is 0; anything else leaves the struct untrustworthy.
        if rtl_get_version(&mut info) != 0 {
            return None;
        }

        let name = match (info.major, info.build) {
            (10, b) if b >= 22000 => "Windows 11",
            (10, _) => "Windows 10",
            (6, _) => "Windows 8 or earlier",
            _ => "Windows",
        };
        Some(format!("{name} (build {})", info.build))
    }
}

#[cfg(not(windows))]
pub fn os_version() -> Option<String> {
    None
}

#[cfg(test)]
mod os_version_tests {
    /// Not a mock: this asserts the real machine's version parses and names the right release.
    /// `GetVersionExW` would report 6.2 here, which is the whole reason RtlGetVersion is used.
    #[test]
    fn os_version_names_this_machine() {
        let v = super::os_version().expect("readable on a Windows test host");
        println!("os_version() = {v}");
        assert!(v.starts_with("Windows "), "{v}");
        assert!(v.contains("build "), "{v}");
        assert!(
            !v.contains("Windows 8 or earlier"),
            "{v} -- that is the shimmed answer GetVersionExW gives; RtlGetVersion must not"
        );
    }
}

#[cfg(test)]
mod union_probe {
    /// Live probe for the capture's window union: captures the front-most window whose title
    /// contains NAVISUAL_LIVE_TITLE exactly as a guided re-capture does (`recapture_window_raw`:
    /// the union, then the keep-rect mask), prints the window's frame against the capture rect and
    /// writes the image to NAVISUAL_LIVE_OUT.
    #[test]
    #[ignore = "captures a live window; run by name"]
    fn live_capture_union_for_a_window() {
        let title = std::env::var("NAVISUAL_LIVE_TITLE").expect("NAVISUAL_LIVE_TITLE");
        let out = std::env::var("NAVISUAL_LIVE_OUT").expect("NAVISUAL_LIVE_OUT");
        let hwnd = super::find_window_by_title(&title, "").expect("no window with that title");
        let frame = super::frame_rect_of(super::HWND(hwnd as *mut _)).expect("frame");
        let (img, rect) = crate::capture::recapture_window_raw(hwnd, &[]).expect("capture");
        img.save(&out).expect("png");
        println!("\n[live] frame {frame:?}\n[live] capture {rect:?}");
        // The occlusion check on the whole frame: false when another app's window covers it all.
        let visible =
            super::target_visible_in_rect(frame.x, frame.y, frame.width as i32, frame.height as i32, hwnd);
        println!("[live] target visible in its own frame: {visible}");
    }
}
