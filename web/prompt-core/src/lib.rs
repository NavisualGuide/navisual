//! The app's prompt code, built for the browser (web-trial spike, item 7).
//!
//! `prompts.rs` is included by path from the app, unchanged. It names two app types,
//! `crate::locator::ContextElement` and `crate::capture::Rect`, for the [Screen Elements]
//! block, which the web trial never sends (it has no accessibility tree). The two modules
//! below stand in for them with the fields that block reads. Moving both types into a
//! shared crate is phase-1 work, not the spike's.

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

/// The first turn's user text, assembled the way `lib.rs::compose_turn1_prompt` does with no
/// window context (the browser cannot read a window title).
pub fn turn1_text(task: &str, voice_language: &str) -> String {
    format!(
        "{}{}",
        prompts::initial_context_template(task),
        prompts::reply_language_directive(None, task, voice_language)
    )
}

/// A Next turn's user text, as `lib.rs::compose_continuation_prompt` builds it with no window
/// context. COPIED from lib.rs for the spike (that function lives beside Tauri code); phase 1
/// moves the original into this crate so there is one copy.
pub fn continuation_text(task_line: &str, summary: &str, original_task: &str, voice_language: &str) -> String {
    let base = if task_line.is_empty() {
        prompts::session_resume_template(summary)
    } else {
        format!(
            "{task_line} The previous state summary: {summary}. \
            Here is the current screen. Please provide the next instruction.",
        )
    };
    format!(
        "{}{}{}",
        base,
        prompts::goal_anchor(original_task),
        prompts::reply_language_directive(None, original_task, voice_language)
    )
}

/// The navigate_step tool. COPIED from `ai/managed.rs::navigate_step_tool` for the spike, with
/// the [Screen Elements] id field left out (the browser has no list); phase 1 moves the
/// original here.
pub fn navigate_step_tool() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "navigate_step",
            "description": "Provide navigation instructions for the user. Return one or more steps.",
            "parameters": {
                "type": "object",
                "required": ["steps", "state_summary", "needs_input"],
                "properties": {
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["instruction", "checkpoint"],
                            "properties": {
                                "instruction": {"type": "string"},
                                "target_text": {"type": "string"},
                                "target_role": {
                                    "type": "string",
                                    "enum": ["button","tab","link","textbox","menuitem",
                                             "checkbox","radio","combobox","slider",
                                             "image","heading","other"]
                                },
                                "target_region": {
                                    "type": "string",
                                    "enum": ["top-left","top-center","top-right",
                                             "center-left","center","center-right",
                                             "bottom-left","bottom-center","bottom-right"]
                                },
                                "target_nearby_text": {"type": "string"},
                                "clipboard": {"type": "string"},
                                "checkpoint": {"type": "boolean"},
                                "target_bbox": {
                                    "type": "array",
                                    "items": {"type": "number"},
                                    "minItems": 4,
                                    "maxItems": 4,
                                    "description": "Bounding box of the target element as [ymin, xmin, ymax, xmax] in NORMALIZED 0-1000 coordinates (0 = top/left edge, 1000 = bottom/right edge of the image, regardless of pixel size). Omit when no target_text."
                                }
                            }
                        }
                    },
                    "goal": {"type": "string", "description": prompts::GOAL_FIELD},
                    "plan_outline": {"type": "array", "items": {"type": "string"}, "maxItems": 8, "description": prompts::PLAN_OUTLINE_FIELD},
                    "plan_completed_count": {"type": "integer", "description": prompts::PLAN_COUNT_FIELD},
                    "keep": {"type": "array", "items": {"type": "string"}, "description": prompts::KEEP_FIELD},
                    "state_summary": {"type": "string", "description": prompts::STATE_SUMMARY_FIELD},
                    "needs_input": {"type": "boolean"}
                }
            }
        }
    })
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
pub extern "C" fn tool_out() -> usize {
    set_out(navigate_step_tool().to_string())
}

/// # Safety
/// Both strings must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn turn1_out(task: *mut u8, task_len: usize, lang: *mut u8, lang_len: usize) -> usize {
    let task = read_str(task, task_len);
    let lang = read_str(lang, lang_len);
    set_out(turn1_text(&task, &lang))
}

/// # Safety
/// Every string must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn continuation_out(
    line: *mut u8, line_len: usize,
    summary: *mut u8, summary_len: usize,
    goal: *mut u8, goal_len: usize,
    lang: *mut u8, lang_len: usize,
) -> usize {
    let line = read_str(line, line_len);
    let summary = read_str(summary, summary_len);
    let goal = read_str(goal, goal_len);
    let lang = read_str(lang, lang_len);
    set_out(continuation_text(&line, &summary, &goal, &lang))
}
