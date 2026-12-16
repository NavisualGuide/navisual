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

/// What stands where the app puts its window context: the `[System]` line, as the app sends it
/// for a whole-screen capture (lib.rs `window_context_text`: no window header, no element list in
/// a browser), then the trial's own `[Web trial]` line, then the session's memory as
/// `with_session_memory` (lib.rs) adds it. `os` is what the page read from the browser
/// ("Windows 11", "macOS 15.1"); empty sends no `[System]` line, as the app does when it cannot
/// read the version.
fn window_context(os: &str, memory: &Memory) -> String {
    let os = os.trim();
    let system = if os.is_empty() { String::new() } else { prompts::os_context(os) };
    memory.join(format!("{system}{}", prompts::WEB_TRIAL_NOTE))
}

/// The session the page holds (trial.svelte.ts), sent in as JSON: what `Session` holds in the
/// app for the three memory blocks. Missing fields are empty.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Memory {
    /// Facts the model asked to keep (`keep`), each with the user turn it was kept on.
    pub kept: Vec<KeptNote>,
    /// The model's `plan_outline`, and how many of it are done (`plan_completed_count`).
    pub plan: Vec<String>,
    pub done: usize,
    /// The conversation so far, oldest first, as `Session::conversation` holds it: `user` (a
    /// typed task or reply, or the `[User completed: ...]` line of a Next), `correction` (a
    /// Wrong's own text) and `assistant` (the answer's instructions, one per line). `pinned`
    /// marks the user's own words: the task and typed replies.
    pub conversation: Vec<Turn>,
    /// Steps marked ✗ Wrong on the screen the user is still on (lib.rs `rejected_steps`): kept
    /// through a typed reply, dropped on a Next or a new task. The trial's Wrong has no reason.
    pub rejected: Vec<Rejected>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Rejected {
    pub instruction: String,
    pub target: String,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct KeptNote {
    pub turn: usize,
    pub text: String,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Turn {
    pub role: String,
    pub content: String,
    pub pinned: bool,
}

impl Memory {
    /// Read from the page's JSON; anything unreadable is an empty memory, never a failed turn.
    pub fn parse(json: &str) -> Self {
        serde_json::from_str(json).unwrap_or_default()
    }

    /// The context with the memory blocks after it. A browser has no window title and no recall
    /// tool, and follows no tutorial: the list of earlier screens names turns by what was said.
    fn join(&self, context: String) -> String {
        let turns: Vec<prompts::EarlierTurn> = self
            .conversation
            .iter()
            .filter(|t| matches!(t.role.as_str(), "user" | "correction"))
            .map(|t| prompts::EarlierTurn { role: &t.role, window_title: None, content: &t.content })
            .collect();
        prompts::join_memory(
            context,
            prompts::kept_notes_block(self.kept.iter().map(|k| (k.turn, k.text.as_str()))),
            String::new(),
            prompts::planned_route_block(&self.plan, self.done),
            prompts::earlier_screens_block(&turns, false),
        )
    }
}

impl Memory {
    /// The earlier turns sent as messages before this turn's, as the app sends them
    /// (`Session::get_conversation_for_api_exchanges` with `CONVERSATION_EXCHANGES`): a JSON list
    /// of `{role, content}`.
    pub fn history(&self) -> serde_json::Value {
        let pinned: Vec<bool> = self.conversation.iter().map(|t| t.pinned).collect();
        let list: Vec<serde_json::Value> = prompts::conversation_window(&pinned, prompts::CONVERSATION_EXCHANGES)
            .into_iter()
            .filter_map(|i| {
                let t = &self.conversation[i];
                let role = match t.role.as_str() {
                    "user" | "correction" => "user",
                    "assistant" => "assistant",
                    _ => return None,
                };
                Some(serde_json::json!({ "role": role, "content": t.content }))
            })
            .collect();
        serde_json::Value::Array(list)
    }

    /// What a Wrong turn keeps as its own text in the conversation (`correction_text`).
    pub fn correction(&self) -> String {
        prompts::correction_text(&self.rejected_steps(), None)
    }

    fn rejected_steps(&self) -> Vec<prompts::RejectedStep> {
        self.rejected
            .iter()
            .map(|r| prompts::RejectedStep { instruction: r.instruction.clone(), target: r.target.clone(), reason: None })
            .collect()
    }
}

/// The first turn's user text: `prompts::turn1_prompt` with no window context (a browser cannot
/// read a window title) beyond the `[System]` and `[Web trial]` lines. A new task has no memory.
pub fn turn1_text(task: &str, os: &str, voice_language: &str) -> String {
    prompts::turn1_prompt(task, &window_context(os, &Memory::default()), None, voice_language)
}

/// A Next, Wrong or typed-reply turn's user text: `prompts::continuation_prompt`, the same window
/// context with the session's memory. `task_line` is the machine-built `[User completed: "…"]`
/// line, `prompts::CORRECTION_CONTEXT`, or the user's own words.
pub fn continuation_text(
    task_line: &str,
    summary: &str,
    goal: &str,
    os: &str,
    voice_language: &str,
    memory: &Memory,
) -> String {
    prompts::continuation_prompt(task_line, summary, &window_context(os, memory), goal, None, voice_language)
}

/// A typed reply mid-task: `prompts::reply_prompt`, as the app sends one (`guide`, `is_reply`).
/// The state summary is not in this text; the page sends it beside, as `[Context]`.
pub fn reply_text(text: &str, goal: &str, os: &str, voice_language: &str, memory: &Memory) -> String {
    prompts::reply_prompt(text, &window_context(os, memory), goal, None, voice_language)
}

/// A ✗ Wrong turn: `prompts::correction_text` with the steps already rejected, then
/// `prompts::correction_prompt`, as `send_correction` builds it. The summary goes as `[Context]`.
pub fn wrong_text(goal: &str, os: &str, voice_language: &str, memory: &Memory) -> String {
    prompts::correction_prompt(&memory.correction(), &window_context(os, memory), goal, None, voice_language)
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
    memory: *mut u8, memory_len: usize,
) -> usize {
    let line = read_str(line, line_len);
    let summary = read_str(summary, summary_len);
    let goal = read_str(goal, goal_len);
    let os = read_str(os, os_len);
    let lang = read_str(lang, lang_len);
    let memory = Memory::parse(&read_str(memory, memory_len));
    set_out(continuation_text(&line, &summary, &goal, &os, &lang, &memory))
}

/// # Safety
/// Every string must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn reply_out(
    text: *mut u8, text_len: usize,
    goal: *mut u8, goal_len: usize,
    os: *mut u8, os_len: usize,
    lang: *mut u8, lang_len: usize,
    memory: *mut u8, memory_len: usize,
) -> usize {
    let text = read_str(text, text_len);
    let goal = read_str(goal, goal_len);
    let os = read_str(os, os_len);
    let lang = read_str(lang, lang_len);
    let memory = Memory::parse(&read_str(memory, memory_len));
    set_out(reply_text(&text, &goal, &os, &lang, &memory))
}

/// # Safety
/// Every string must come from `alloc` (ownership passes back here and they are freed).
#[no_mangle]
pub unsafe extern "C" fn wrong_out(
    goal: *mut u8, goal_len: usize,
    os: *mut u8, os_len: usize,
    lang: *mut u8, lang_len: usize,
    memory: *mut u8, memory_len: usize,
) -> usize {
    let goal = read_str(goal, goal_len);
    let os = read_str(os, os_len);
    let lang = read_str(lang, lang_len);
    let memory = Memory::parse(&read_str(memory, memory_len));
    set_out(wrong_text(&goal, &os, &lang, &memory))
}

/// # Safety
/// The string must come from `alloc` (ownership passes back here and it is freed).
#[no_mangle]
pub unsafe extern "C" fn history_out(memory: *mut u8, memory_len: usize) -> usize {
    set_out(Memory::parse(&read_str(memory, memory_len)).history().to_string())
}

/// # Safety
/// The string must come from `alloc` (ownership passes back here and it is freed).
#[no_mangle]
pub unsafe extern "C" fn correction_text_out(memory: *mut u8, memory_len: usize) -> usize {
    set_out(Memory::parse(&read_str(memory, memory_len)).correction())
}
