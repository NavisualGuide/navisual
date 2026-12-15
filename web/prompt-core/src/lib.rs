//! The app's prompt code, built for the browser (the web trial, web-trial-plan.md).
//!
//! `prompts.rs` is included by path from the app, unchanged. It names two app types,
//! `crate::locator::ContextElement` and `crate::capture::Rect`, for the [Screen Elements]
//! block, which the web trial never sends (it has no accessibility tree). The two modules
//! below stand in for them with the fields that block reads.
//!
//! Nothing here is a copy: the turn texts and the `navigate_step` tool are `prompts.rs`'s own
//! functions, the ones lib.rs and managed.rs call.

// The app uses every item; the browser does not need a few (the reply-sample helpers).
#[allow(dead_code)]
#[path = "../../../src-tauri/src/ai/prompts.rs"]
pub mod prompts;

pub mod capture {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct Rect {
        pub x: i32,
        pub y: i32,
        pub width: u32,
        pub height: u32,
    }
}

pub mod locator {
    #[derive(Debug, Clone)]
    pub struct ContextElement {
        pub id: u32,
        pub name: String,
        pub role: String,
        pub rect: crate::capture::Rect,
        pub enabled: bool,
        pub state: Option<String>,
        pub in_popup: bool,
    }
}

/// What stands where the app puts its window context: only the `[System]` line, as the app sends
/// it for a whole-screen capture (lib.rs `window_context_text`: no window header, no element list
/// in a browser). `os` is what the page read from the browser ("Windows 11", "macOS 15.1"); empty
/// sends nothing, as the app does when it cannot read the version.
fn system_line(os: &str) -> String {
    let os = os.trim();
    if os.is_empty() { String::new() } else { prompts::os_context(os) }
}

/// The first turn's user text: `prompts::turn1_prompt` with no window context (a browser cannot
/// read a window title) beyond the `[System]` line.
pub fn turn1_text(task: &str, os: &str, voice_language: &str) -> String {
    prompts::turn1_prompt(task, &system_line(os), None, voice_language)
}

/// A Next or Wrong turn's user text: `prompts::continuation_prompt`, the same window context.
/// `task_line` is the machine-built `[User completed: "…"]` line, or `prompts::CORRECTION_CONTEXT`.
pub fn continuation_text(task_line: &str, summary: &str, original_task: &str, os: &str, voice_language: &str) -> String {
    prompts::continuation_prompt(task_line, summary, &system_line(os), original_task, None, voice_language)
}

// ---- The browser's door: plain C-ABI exports, no wasm-bindgen (spike only). ----
// JS writes UTF-8 into memory from `alloc`, calls a builder, then reads `out_len` bytes at
// `out_ptr`. One result at a time; single-threaded in the browser.

static mut OUT: Vec<u8> = Vec::new();

fn set_out(s: String) -> usize {
    // SAFETY: wasm32 in a browser runs this module on one thread.
    unsafe {
        let out = &mut *std::ptr::addr_of_mut!(OUT);
        *out = s.into_bytes();
        out.len()
    }
}

/// # Safety
/// `ptr..ptr+len` must be memory this module handed out from `alloc` and filled with UTF-8.
unsafe fn read_str(ptr: *mut u8, len: usize) -> String {
    if len == 0 {
        return String::new();
    }
    let v = Vec::from_raw_parts(ptr, len, len);
    String::from_utf8_lossy(&v).into_owned()
}

#[no_mangle]
pub extern "C" fn alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

#[no_mangle]
pub extern "C" fn out_ptr() -> *const u8 {
    unsafe { (*std::ptr::addr_of!(OUT)).as_ptr() }
}

#[no_mangle]
pub extern "C" fn system_prompt_out() -> usize {
    set_out(prompts::system_prompt(false).into_owned())
}

#[no_mangle]
pub extern "C" fn correction_out() -> usize {
    set_out(prompts::CORRECTION_CONTEXT.to_string())
}

#[no_mangle]
pub extern "C" fn tool_out() -> usize {
    set_out(prompts::navigate_step_tool().to_string())
}

/// # Safety
/// Both strings must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn turn1_out(
    task: *mut u8, task_len: usize,
    os: *mut u8, os_len: usize,
    lang: *mut u8, lang_len: usize,
) -> usize {
    let task = read_str(task, task_len);
    let os = read_str(os, os_len);
    let lang = read_str(lang, lang_len);
    set_out(turn1_text(&task, &os, &lang))
}

/// # Safety
/// Every string must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn continuation_out(
    line: *mut u8, line_len: usize,
    summary: *mut u8, summary_len: usize,
    goal: *mut u8, goal_len: usize,
    os: *mut u8, os_len: usize,
    lang: *mut u8, lang_len: usize,
) -> usize {
    let line = read_str(line, line_len);
    let summary = read_str(summary, summary_len);
    let goal = read_str(goal, goal_len);
    let os = read_str(os, os_len);
    let lang = read_str(lang, lang_len);
    set_out(continuation_text(&line, &summary, &goal, &os, &lang))
}
