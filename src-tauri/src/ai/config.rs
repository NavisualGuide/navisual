use serde::{Deserialize, Serialize};
use std::env;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub api_provider: String,

    // Anthropic
    pub anthropic_api_key: Option<String>,
    pub anthropic_model: String,
    pub anthropic_fast_model: String,

    // Gemini
    pub gemini_api_key: Option<String>,
    pub gemini_model: String,
    pub gemini_fast_model: String,

    // Ollama
    pub ollama_base_url: String,
    pub ollama_model: String,
    pub ollama_timeout_sec: u64,

    // OpenAI
    pub openai_api_key: Option<String>,
    pub openai_model: String,

    // DeepSeek
    pub deepseek_api_key: Option<String>,
    pub deepseek_model: String,

    // Qwen (Alibaba DashScope)
    pub qwen_api_key: Option<String>,
    pub qwen_model: String,
    pub qwen_base_url: String,

    // Custom — any OpenAI-compatible endpoint (local LM Studio / llama.cpp / vLLM,
    // a DashScope workspace URL, or another cloud). Reuses the DeepSeek client.
    pub custom_api_key: Option<String>,
    pub custom_model: String,
    pub custom_base_url: String,

    // Supabase managed relay (S.1 free trial + paid tiers)
    pub supabase_url: Option<String>,
    pub supabase_anon_key: Option<String>,
    // Display-only placeholder shown before the first managed response (e.g. the
    // "Navisual ready — using {model}" first message) — the relay always decides
    // the real model server-side (Gemini primary / Qwen fallback for free,
    // tier-based for paid) and that gets surfaced via router::get_managed_routed_model()
    // once a real request has happened. Sent as `payload.model` to the relay too,
    // but every relay path (free and paid) overwrites it unconditionally, so it
    // has no bearing on what actually answers — keep this generic rather than
    // naming a specific model, so it can't go stale the way "openrouter/free"
    // did once the free tier stopped routing through OpenRouter (2026-07-11).
    pub managed_model: String,
    // Paid-tier selection sent to the relay: "speed" | "regular" | "smart".
    // Ignored on the free tier (relay routes free users direct to Gemini, Qwen on
    // fallback — see relay/index.ts's handleFreeDirect in navisual-internal).
    pub managed_tier: String,

    // Shared
    pub api_timeout_sec: u64,

    // v0.7 Workstream P — prefilled task suggestions: surface the AI's suggested_tasks
    // (piggybacked on navigate_step) + the local cold-start prefill. Display-only UI
    // sugar with no wrong-pointer risk, so it defaults ON; the Settings → Screen Guide
    // toggle turns it off.
    pub task_suggestions: bool,

    // Locator — comma-separated, case-insensitive substrings of model names whose AI
    // `target_bbox` is NOT trusted to corroborate (rescue) a borderline OCR match. Trust
    // is default-ON for every model; only models matching this list are muted. Default is
    // the managed free-tier chain (weak / degenerate grounders). Frontier models — current
    // and future — are trusted without a code change; mute a newly-bad one by adding it to
    // BBOX_DISTRUST_MODELS in .env (no rebuild/release). Empty string = trust all.
    pub bbox_distrust_models: String,

    // Interface
    /// UI language: "system" | "en" | "zh-Hans" | "zh-Hant". "system" resolves against the
    /// OS UI locale at startup and falls back to English for anything not in that list.
    ///
    /// Resolution reads the FULL BCP-47 tag, never the primary subtag alone. That is not a
    /// style preference -- `pick_voice` filtered Chinese voices on the bare "zh" and a
    /// Taiwan voice ended up reading Simplified Mandarin (fixed v0.7.30). zh-Hans and
    /// zh-Hant collapse into each other under exactly the same shortcut.
    ///
    /// Deliberately does NOT influence the AI's reply language: prompts.rs rule 13 pins the
    /// reply to what the USER typed, because an English UI with Chinese input (and the
    /// reverse) are both ordinary.
    pub ui_language: String,

    // Overlay appearance
    pub overlay_color: String,
    pub overlay_thickness: u32,

    // Behavior
    pub subtitle_enabled: bool,
    pub auto_advance: bool,
    /// Autopilot sensitivity: how many downsampled cells (of 1024, SIG_LEN) must change for a
    /// screen change to trigger an auto-advance. Lower = more sensitive. Default 16 (~1.6%).
    pub autopilot_min_cells: u32,

    // Audio output (TTS)
    pub tts_enabled: bool,
    pub tts_voice: String, // SAPI token ID; empty = system default

    // Audio input (voice)
    pub voice_input_enabled: bool,
    pub voice_language: String,

    // Hotkeys (Tauri accelerator format, e.g. "Alt+KeyE")
    pub hotkey_next: String,
    pub hotkey_wrong: String,
    pub hotkey_pause: String,
    pub hotkey_icon: String,
    pub hotkey_talk: String,

    // ── Developer / testing ──────────────────────────────────────────────────
    //
    // Consolidated 2026-09-04 from seven independent switches to four. The seven
    // were not seven decisions: nobody wants the locate drawer without the
    // response info, or one JSONL log without the other. They were one decision
    // each time they were used, spread across seven checkboxes.
    //
    // The grouping is by CONSEQUENCE, not by subsystem — what turning it on costs
    // you is what a reader of the Settings page is actually deciding about:
    //   diagnostics  — changes what is on screen. Costs nothing, writes nothing.
    //   log files    — appends text to disk. Small, and readable by the tools/.
    //   screenshots  — writes PICTURES OF YOUR SCREEN to disk. Deliberately its
    //                  own switch; see below.
    //   training     — accumulates a joinable corpus, exempt from cleanup.
    /// On-screen diagnostics: the locate-trace drawer, the per-response info line,
    /// and the AI's `target_bbox` drawn on the overlay. Merged because all three
    /// answer the same question — "what did the locator just do?" — and were
    /// invariably turned on together.
    pub debug_diagnostics_enabled: bool,
    /// Append diagnostics to `locate_log.jsonl` and `prompt_log.jsonl`.
    ///
    /// One switch for both, because a locate trace without the prompt that caused
    /// it answers half a question, and `tools/analyze-*.ps1` want both anyway.
    pub debug_log_files_enabled: bool,
    /// Save AI screenshots, OCR inputs, and per-request prompt text to `debug\`.
    ///
    /// **Deliberately NOT merged into `debug_log_files_enabled`.** The other logs
    /// are text; this one writes pictures of whatever was on screen, at a few
    /// hundred KB each. Coupling them would mean that turning on locate
    /// diagnostics silently starts capturing the user's screen to disk, which is
    /// exactly the kind of surprise a privacy-sensitive write must never be.
    pub debug_screenshot_enabled: bool,
    /// Training-data banking (llm-finetuning-eval.md §5b) — one switch for the whole
    /// bundle a future fine-tune needs as COMPLETE, JOINABLE triples: the exact AI-sent
    /// JPEG saved per request (training/shot_<request_id>.jpg), prompt+response entries
    /// in prompt_log.jsonl (forced on even if that toggle is off — a triple without the
    /// response is worthless), rotated jsonl logs ARCHIVED to training/logs/ instead of
    /// deleted, and feedback rows mirrored (with request_id) to training/feedback.jsonl.
    /// The training/ dir is exempt from the 7-day debug cleanup — it exists only when
    /// this is deliberately on, and its whole point is accumulation.
    pub training_capture_enabled: bool,
    /// Send the task the user typed with each feedback row (the `task_prompt`
    /// column). Defaults ON, so this reads as an opt-OUT.
    ///
    /// Until 2026-09-19 the field existed and was deliberately never filled, and
    /// the privacy policy promised exactly that. The promise was removed rather
    /// than worked around: the founder's call was that logging a *derived* intent
    /// while claiming not to log the request reads as a dodge, and being plain is
    /// better. No screenshot is ever attached to a feedback row.
    ///
    /// It is further gated by WHERE the AI runs -- see `request_text_loggable`.
    /// A request answered on the user's own machine or private network never
    /// leaves it, so the row is not sent at all regardless of this flag.
    pub log_request_text: bool,
    /// Session export — the ✗/💾 "Save this session" flow (`session_export.rs`).
    ///
    /// Developer-gated for now at the founder's request: they are the only user of
    /// it, and it writes screenshots of a real screen to a folder the user picks.
    /// (It stopped being the ONLY thing that puts them on disk when
    /// `session_screenshots` shipped in v0.7.27 -- that one writes into the session
    /// store, on by default since v0.7.40.) Keeping it behind the flag means the ring buffer is the only
    /// part running for everyone else, and that is memory-only.
    ///
    /// **The buffer keeps filling regardless.** Gating the UI, not the capture, is
    /// what preserves the whole point of §3.1 — that "this one was worth keeping"
    /// stays a decision you make afterwards. Turning the toggle on mid-session must
    /// find the session already recorded, not start from empty.
    pub session_export_enabled: bool,

    /// Keep the frame each step was guided from, beside its stored session, so reopening a
    /// session can show what the screen looked like when that step was given (plan §4).
    ///
    /// **On by default since v0.7.40**, off from v0.7.27 ("frames never touch disk unless you
    /// turn this on"). The founder's call (2026-10-27): the frames stay on the user's own
    /// computer, and a saved session that cannot show its screens is most of its use gone --
    /// the same rule as the typed task, default on with a switch. Weighed and accepted: the
    /// session's HTML file embeds the frames, so a session file sent to anyone carries them,
    /// and pruned sessions go to the Recycle Bin with theirs. A `.env` that already holds
    /// `SESSION_SCREENSHOTS=false` (anyone who saved Settings before) keeps it off.
    ///
    /// What gets stored is the **OCR frame**: the same masked region as the AI's own picture,
    /// at native resolution, and it is what the locator read (§4.2). Never the export frame,
    /// which is the whole unmasked monitor.
    pub session_screenshots: bool,

    /// Gemini reasoning budget, in tokens. `None` (default) omits `thinkingConfig` so the
    /// provider applies its own dynamic policy — measured at 447 thinking tokens against
    /// 156 tokens of visible output. `Some(0)` disables thinking (Flash only); `Some(n)`
    /// caps it. Exists to measure the latency/quality trade before deciding whether the
    /// Speed/Regular/Smart tiers should drive it.
    pub gemini_thinking_budget: Option<i32>,

    /// How hard the model should think: `none` | `minimal` | `low` | `medium` | `high` |
    /// `xhigh` | `max`. `None` (default) leaves the provider's own default in place.
    ///
    /// **This is the control for Gemini 3.x; `gemini_thinking_budget` above is the 2.5-era
    /// one.** A 3.x model takes `thinkingConfig.thinkingLevel` and named levels, not a token
    /// count, so the budget key cannot move reasoning on the models this app actually ships
    /// with -- which is why the 45%-faster measurement in SDD 2.41 does not transfer as-is.
    ///
    /// **One key for every provider**, because they finally share a vocabulary: these are
    /// OpenAI's `reasoning_effort` words, and Google's own compatibility layer maps them
    /// one-to-one onto Gemini 3.x's `thinkingLevel`. A per-provider key would have been two
    /// names for one idea, and only one provider is active at a time anyway.
    ///
    /// Providers differ in what they accept and each client clamps to its own range:
    /// OpenAI takes all seven, Gemini 3.x takes `minimal`..`high` and **cannot turn
    /// reasoning off at all** (`minimal` is the floor on Flash-Lite, `low` on the rest).
    ///
    /// BYOK only. The managed tiers do not read this -- wiring Speed/Regular/Smart to it is
    /// the open proposal this key exists to let us measure first.
    pub reasoning_effort: Option<String>,

    /// H1, "predict, then verify" (navisual-internal `docs/harness-plan.md`): every step also
    /// carries `expected_result` -- one sentence saying what the screen shows once the user has
    /// done it, newly appearing text in quotes. **Off by default, and a hand-set `.env` key
    /// only** (`EXPECTED_RESULT=true`): it costs ~100 input tokens on every request and nothing
    /// acts on it yet, so it exists for the replay harness to measure before anything decides
    /// whether it ships. Read once, by the router, which hands it to the active client.
    pub expected_result: bool,
    /// Whether every turn after the first carries a followed tutorial's whole digested list again
    /// (`tutorial::route`). On by default; `TUTORIAL_LIST_EACH_TURN=false` is the arm that
    /// measures whether the list is needed after the first turn. A hand-set `.env` key only.
    pub tutorial_list_each_turn: bool,

    /// H2, `inspect` (harness-plan.md): the model may zoom into the current capture at native
    /// resolution before answering, when the AI image was reduced below `inspect::MIN_SCALE`.
    /// **Off by default, a hand-set `.env` key only** (`INSPECT=choice|note|first`), for the
    /// replay harness -- see `inspect::Mode`.
    pub inspect: crate::ai::inspect::Mode,
    /// Which look tools `inspect` offers: the zoom (H2), `read_text` (H4, OCR), or both.
    pub inspect_tools: crate::ai::inspect::Tools,
    /// The list of earlier screens in every request after the first (`Session::earlier_screens`):
    /// turn, window title, what the user said. On by default on this branch; `EARLIER_SCREENS`.
    pub earlier_screens: bool,
    /// Screens one `recall` may return (H6); 1 as measured, more for the higher tier. `RECALL_MAX`.
    pub recall_max: usize,
    /// States in the [Screen Elements] list (ON / OFF, SELECTED, a box's value). On since the
    /// 2026-10-10 S1-UI measurement: luna 22 -> 26 of 30 on the already-on items, flash and terra
    /// at the ceiling, cost unchanged (harness-plan.md, H3). `LIST_STATES=false` turns it off.
    pub list_states: bool,
    /// Learned notes (H7b), read and written. On; `LEARNED_NOTES=false` switches the whole
    /// mechanism off. For L1, which measures the product without them: they are local code,
    /// the same on every tier, and measured on their own (founder, 2026-10-11).
    pub learned_notes: bool,
    /// Rules 2-3 of the system prompt as v0.7.37 made them ("the screen outranks the Next"). On;
    /// `SCREEN_FIRST_RULES=false` puts back v0.7.36's "trust confirmations", for measuring the
    /// harness on and off (L1 step 3) -- never a user option.
    pub screen_first_rules: bool,
    /// H6 `recall` in the live app: the screenshots of earlier turns, kept in memory, offered as a
    /// tool. Off; `RECALL=true`, BYOK only (the relay cannot carry a multi-call round), for L1
    /// step 3. Shipping it needs privacy.html and SDD §1.1 first (harness-plan.md).
    pub recall: bool,
    /// H3 `ui_tree` in the live app: the target's accessibility tree, read once per request and
    /// offered as a tool. Off; `UI_TREE=true`, for L1 step 3.
    pub ui_tree: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_provider: "managed".to_string(),
            anthropic_api_key: None,
            anthropic_model: "claude-sonnet-5".to_string(),
            anthropic_fast_model: "claude-haiku-4-5-20251001".to_string(),
            gemini_api_key: None,
            gemini_model: "gemini-4-hydrogen".to_string(),
            gemini_fast_model: "gemini-2.5-flash-lite".to_string(),
            ollama_base_url: "http://localhost:11434".to_string(),
            ollama_model: "llama3.2-vision".to_string(),
            ollama_timeout_sec: 120,
            openai_api_key: None,
            openai_model: "gpt-6.1-sol".to_string(),
            deepseek_api_key: None,
            deepseek_model: crate::ai::deepseek::FLASH.to_string(),
            qwen_api_key: None,
            // S1 2026-11-20 (model-comparison.md): 23/24 against qwen3.8-max's 21/24, at a
            // twentieth of the price. qwen4-max boxes better but needed the bare-array parse.
            qwen_model: "qwen3.8-omni-flash".to_string(),
            qwen_base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            custom_api_key: None,
            custom_model: String::new(),
            custom_base_url: String::new(),
            supabase_url: Some("https://gwekzberpfuxsoddwwqj.supabase.co".to_string()),
            // Supabase's publishable key (2026-11-22), public by design. It replaced the legacy
            // JWT anon key, which shares a JWT secret with the leaked legacy service_role key;
            // once installs carry this one the legacy pair is disabled (server-plan.md, API keys).
            supabase_anon_key: Some("sb_publishable_JdJ3ukbsp7aw5w5jPXNEyQ_45lW9VHK".to_string()),
            managed_model: "managed".to_string(),
            managed_tier: "regular".to_string(),
            api_timeout_sec: 90,
            task_suggestions: true,
            bbox_distrust_models: "nemotron,gemma,kimi".to_string(),
            overlay_color: "#FF6B35".to_string(),
            overlay_thickness: 4,
            autopilot_min_cells: 16,
            subtitle_enabled: true,
            auto_advance: false,
            tts_enabled: true,
            tts_voice: String::new(),
            voice_input_enabled: true,
            voice_language: "auto".to_string(),
            ui_language: "system".to_string(),
            hotkey_next:  "Ctrl+Backquote".to_string(),
            // Unset since 2026-10-12, by the founder's decision. Ctrl+E is Word's Center,
            // Excel's Flash Fill and the browser's search box; L1 had the model tell the user
            // to press it in Word and the keypress opened the Wrong picker. Any other key would
            // collide somewhere too: the ✗ button is always on the panel, and a user who wants
            // a key sets one. Like HOTKEY_ICON below, this reaches installs whose .env does not
            // already name the key.
            hotkey_wrong: String::new(),
            hotkey_pause: String::new(),
            // Ctrl+~ advances a step; its Shift sibling collapses and restores the
            // panel. Left unset since v0.5.17, which removed the Ctrl+Q / Ctrl+S
            // defaults for colliding with Quit and Save — the empty value was the
            // fallout of that, not the intent, and it left the collapse toggle
            // mouse-only in an app whose collapsed mode is meant to be driven from
            // the keyboard. NOTE: existing installs already have `HOTKEY_ICON=` in
            // .env and a cleared hotkey deliberately does not resurrect its default
            // (the v0.7.3 F4 fix), so this reaches fresh installs only.
            hotkey_icon:  "Ctrl+Shift+Backquote".to_string(),
            hotkey_talk:  "Ctrl+KeyD".to_string(),
            debug_diagnostics_enabled: false,
            debug_log_files_enabled: false,
            debug_screenshot_enabled: false,
            training_capture_enabled: false,
            log_request_text: true,
            session_export_enabled: false,
            session_screenshots: true,
            gemini_thinking_budget: None,
            reasoning_effort: None,
            expected_result: false,
            tutorial_list_each_turn: true,
            inspect: crate::ai::inspect::Mode::Off,
            inspect_tools: crate::ai::inspect::Tools::Zoom,
            earlier_screens: true,
            recall_max: 1,
            list_states: true,
            learned_notes: true,
            screen_first_rules: true,
            recall: false,
            ui_tree: false,
        }
    }
}

/// Resolve a developer switch that replaced several older ones (2026-09-04).
///
/// The new key wins whenever it is set. Only when it is absent do the retired
/// keys fill it in, and then generously: any of them being on means the merged
/// group was in use. Reading a retired key once beats silently resetting an
/// existing developer setup to off, because that failure is invisible -- it looks
/// like diagnostics simply stopped working, with nothing tying it to an upgrade.
fn merged_switch(new_key: Option<bool>, legacy: &[Option<bool>]) -> bool {
    match new_key {
        Some(v) => v,
        None => legacy.iter().any(|l| l.unwrap_or(false)),
    }
}

impl Config {
    /// Loads configuration from a specific .env file path, or falls back to
    /// the working-directory .env (dev mode). Missing file is silently ignored.
    ///
    /// For the explicit-path case we use a hand-rolled parser instead of
    /// `dotenvy::from_path` because our values can contain backslashes (Windows
    /// registry paths in `TTS_VOICE`, e.g. `HKEY_LOCAL_MACHINE\SOFTWARE\...`).
    /// dotenvy treats unquoted backslashes as escape-sequence starts, which
    /// fails the parse on that line and silently drops every later line in the
    /// file — so a SAPI token ID near the bottom of .env would also break
    /// `DEBUG_SHOW_AI_BBOX`, `MANAGED_PROVIDER`, etc.
    pub fn load(env_file: Option<&std::path::Path>) -> Self {
        match env_file {
            Some(path) => load_env_file_simple(path),
            None => {
                let _ = dotenvy::dotenv();
            }
        }

        let mut config = Config::default();

        if let Ok(v) = env::var("API_PROVIDER") {
            config.api_provider = v;
        }
        if let Ok(v) = env::var("ANTHROPIC_API_KEY") {
            if !v.is_empty() {
                config.anthropic_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("ANTHROPIC_MODEL") {
            config.anthropic_model = v;
        }
        if let Ok(v) = env::var("ANTHROPIC_FAST_MODEL") {
            config.anthropic_fast_model = v;
        }

        if let Ok(v) = env::var("GEMINI_API_KEY") {
            if !v.is_empty() {
                config.gemini_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("GEMINI_MODEL") {
            config.gemini_model = v;
        }
        if let Ok(v) = env::var("GEMINI_FAST_MODEL") {
            config.gemini_fast_model = v;
        }

        if let Ok(v) = env::var("OLLAMA_BASE_URL") {
            config.ollama_base_url = v;
        }
        if let Ok(v) = env::var("OLLAMA_MODEL") {
            config.ollama_model = v;
        }

        if let Ok(v) = env::var("OPENAI_API_KEY") {
            if !v.is_empty() {
                config.openai_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("OPENAI_MODEL") {
            config.openai_model = v;
        }

        if let Ok(v) = env::var("DEEPSEEK_API_KEY") {
            if !v.is_empty() {
                config.deepseek_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("DEEPSEEK_MODEL") {
            if !v.is_empty() {
                let current = crate::ai::deepseek::current_model_name(&v);
                if current != v {
                    log::info!("[config] DEEPSEEK_MODEL={v} is a retired DeepSeek name; using {current}");
                }
                config.deepseek_model = current.to_string();
            }
        }

        if let Ok(v) = env::var("QWEN_API_KEY") {
            if !v.is_empty() {
                config.qwen_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("QWEN_MODEL") {
            if !v.is_empty() {
                config.qwen_model = v;
            }
        }
        if let Ok(v) = env::var("QWEN_BASE_URL") {
            if !v.is_empty() {
                config.qwen_base_url = v;
            }
        }
        if let Ok(v) = env::var("CUSTOM_API_KEY") {
            if !v.is_empty() {
                config.custom_api_key = Some(v);
            }
        }
        if let Ok(v) = env::var("CUSTOM_MODEL") {
            if !v.is_empty() {
                config.custom_model = v;
            }
        }
        if let Ok(v) = env::var("CUSTOM_BASE_URL") {
            if !v.is_empty() {
                config.custom_base_url = v;
            }
        }

        if let Ok(v) = env::var("SUPABASE_URL") {
            if !v.is_empty() {
                config.supabase_url = Some(v);
            }
        }
        if let Ok(v) = env::var("SUPABASE_ANON_KEY") {
            if !v.is_empty() {
                config.supabase_anon_key = Some(v);
            }
        }
        if let Ok(v) = env::var("MANAGED_MODEL") {
            if !v.is_empty() {
                config.managed_model = v;
            }
        }
        if let Ok(v) = env::var("MANAGED_TIER") {
            let v = v.trim().to_lowercase();
            // "free" added 2026-07-11 alongside the Quality Tier dropdown's Free
            // option — missed here originally, so a saved "free" preference was
            // silently rejected on the next read and reverted to whatever this
            // struct's in-memory default was ("regular"), even though it had
            // written correctly to .env. Not a validated paid-tier key on the
            // relay either way (see relay/index.ts's PAID_TIERS) — it degrades
            // safely there regardless of whether it round-trips here.
            if v == "free" || v == "speed" || v == "regular" || v == "smart" {
                config.managed_tier = v;
            }
        }
        if let Ok(v) = env::var("TASK_SUGGESTIONS") {
            config.task_suggestions = v == "true" || v == "1";
        }
        // No is_empty guard: an explicit empty value means "trust every model".
        if let Ok(v) = env::var("BBOX_DISTRUST_MODELS") {
            config.bbox_distrust_models = v;
        }

        if let Ok(v) = env::var("OVERLAY_COLOR") {
            config.overlay_color = v;
        }
        if let Ok(v) = env::var("OVERLAY_THICKNESS") {
            if let Ok(n) = v.parse::<u32>() {
                config.overlay_thickness = n;
            }
        }
        if let Ok(v) = env::var("SUBTITLE_ENABLED") {
            config.subtitle_enabled = v == "true" || v == "1";
        }
        if let Ok(v) = env::var("AUTO_ADVANCE") {
            config.auto_advance = v == "true" || v == "1";
        }
        if let Ok(v) = env::var("AUTOPILOT_MIN_CELLS") {
            if let Ok(n) = v.parse::<u32>() {
                // Clamp to a sane band: below ~4 fires on caret-scale noise; above ~200 (of 1024)
                // needs most of the window to change. Guards a hand-edited .env, too.
                config.autopilot_min_cells = n.clamp(4, 200);
            }
        }
        if let Ok(v) = env::var("TTS_ENABLED") {
            config.tts_enabled = v == "true" || v == "1";
        }
        if let Ok(v) = env::var("TTS_VOICE") {
            if !v.is_empty() {
                config.tts_voice = v;
            }
        }
        if let Ok(v) = env::var("VOICE_INPUT_ENABLED") {
            config.voice_input_enabled = v == "true" || v == "1";
        }
        if let Ok(v) = env::var("VOICE_LANGUAGE") {
            if !v.is_empty() {
                config.voice_language = v;
            }
        }
        if let Ok(v) = env::var("UI_LANGUAGE") {
            if !v.is_empty() {
                config.ui_language = v;
            }
        }
        // Hotkeys: NO is_empty guard, unlike most string settings above. An empty
        // value here is a real user decision — the Settings clear (×) button writes
        // `HOTKEY_NEXT=` to unset a binding — and the guard used to resurrect the
        // struct default on the next load, silently re-registering the "cleared"
        // hotkey after a restart (audit 2026-07-12 F4; only visible on the three
        // keys with non-empty defaults — Next/Wrong/Talk). A missing key (fresh
        // install, hand-edited .env) still gets the default via Config::default().
        // Platform note: this relies on an empty-valued env var reading back as
        // Ok("") rather than Err(NotPresent) — pinned by env_empty_value_roundtrip
        // in the tests below; if that assumption ever breaks, absent and cleared
        // become indistinguishable and this needs a sentinel value instead.
        if let Ok(v) = env::var("HOTKEY_NEXT") {
            config.hotkey_next = v;
        }
        if let Ok(v) = env::var("HOTKEY_WRONG") {
            config.hotkey_wrong = v;
        }
        if let Ok(v) = env::var("HOTKEY_PAUSE") {
            config.hotkey_pause = v;
        }
        if let Ok(v) = env::var("HOTKEY_ICON") {
            config.hotkey_icon = v;
        }
        if let Ok(v) = env::var("HOTKEY_TALK") {
            config.hotkey_talk = v;
        }
        let truthy = |v: &str| v == "true" || v == "1";

        if let Ok(v) = env::var("DEBUG_SCREENSHOT_ENABLED") {
            config.debug_screenshot_enabled = truthy(&v);
        }
        if let Ok(v) = env::var("SESSION_EXPORT_ENABLED") {
            config.session_export_enabled = truthy(&v);
        }
        if let Ok(v) = env::var("SESSION_SCREENSHOTS") {
            config.session_screenshots = truthy(&v);
        }

        // Merged-switch migration (see `merged_switch`).
        let flag = |k: &str| env::var(k).ok().map(|v| truthy(&v));
        config.debug_diagnostics_enabled = merged_switch(
            flag("DEBUG_DIAGNOSTICS_ENABLED"),
            &[
                flag("DEBUG_SHOW_RESPONSE_INFO"),
                flag("DEBUG_LOCATE_TRACE_ENABLED"),
                flag("DEBUG_SHOW_AI_BBOX"),
            ],
        );
        config.debug_log_files_enabled = merged_switch(
            flag("DEBUG_LOG_FILES_ENABLED"),
            &[
                flag("DEBUG_LOCATE_LOG_FILE_ENABLED"),
                flag("DEBUG_PROMPT_LOG_FILE_ENABLED"),
            ],
        );

        if let Ok(v) = env::var("TRAINING_CAPTURE_ENABLED") {
            config.training_capture_enabled = v == "true" || v == "1";
        }
        // Defaults ON, so this one reads as an opt-OUT.
        if let Ok(v) = env::var("LOG_REQUEST_TEXT") {
            config.log_request_text = v == "true" || v == "1";
        }
        // Defaults ON, so this one reads as an opt-OUT (unlike the toggles above).
        if let Ok(v) = env::var("GEMINI_THINKING_BUDGET") {
            config.gemini_thinking_budget = v.trim().parse::<i32>().ok();
        }
        if let Ok(v) = env::var("REASONING_EFFORT") {
            let v = v.trim().to_ascii_lowercase();
            // Validated here rather than passed through. An unknown value is a 400 from the
            // provider at request time -- the worst place to find a typo, because it fails
            // every request until someone reads a log. Per-MODEL support is deliberately not
            // checked: that would be a model table, and model tables go stale (rule 16).
            const LEVELS: [&str; 7] =
                ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
            if LEVELS.contains(&v.as_str()) {
                config.reasoning_effort = Some(v);
            } else if !v.is_empty() {
                log::warn!("[config] REASONING_EFFORT={v:?} is not one of {LEVELS:?}; ignored");
            }
        }
        if let Ok(v) = env::var("EXPECTED_RESULT") {
            config.expected_result = truthy(&v);
        }
        if let Ok(v) = env::var("TUTORIAL_LIST_EACH_TURN") {
            config.tutorial_list_each_turn = truthy(&v);
        }
        if let Ok(v) = env::var("INSPECT") {
            config.inspect = crate::ai::inspect::Mode::parse(&v);
        }
        if let Ok(v) = env::var("EARLIER_SCREENS") {
            config.earlier_screens = truthy(&v);
        }
        if let Ok(v) = env::var("LIST_STATES") {
            config.list_states = truthy(&v);
        }
        if let Ok(v) = env::var("LEARNED_NOTES") {
            config.learned_notes = truthy(&v);
        }
        if let Ok(v) = env::var("SCREEN_FIRST_RULES") {
            config.screen_first_rules = truthy(&v);
        }
        if let Ok(v) = env::var("RECALL") {
            config.recall = truthy(&v);
        }
        if let Ok(v) = env::var("UI_TREE") {
            config.ui_tree = truthy(&v);
        }
        if let Ok(v) = env::var("RECALL_MAX") {
            config.recall_max = v.trim().parse().unwrap_or(1).clamp(1, 4);
        }
        if let Ok(v) = env::var("INSPECT_TOOLS") {
            config.inspect_tools = crate::ai::inspect::Tools::parse(&v);
        }

        // BYOK keys stored in the Windows Credential Manager are referenced from
        // .env by a sentinel value (see credvault.rs) — resolve them to the real
        // secrets here, so every caller downstream sees a normal key. A vault miss
        // (credential deleted by hand) degrades to "no key configured", the same
        // as an empty .env line.
        for (field, env_name) in [
            (&mut config.anthropic_api_key, "ANTHROPIC_API_KEY"),
            (&mut config.gemini_api_key, "GEMINI_API_KEY"),
            (&mut config.openai_api_key, "OPENAI_API_KEY"),
            (&mut config.deepseek_api_key, "DEEPSEEK_API_KEY"),
            (&mut config.qwen_api_key, "QWEN_API_KEY"),
            (&mut config.custom_api_key, "CUSTOM_API_KEY"),
        ] {
            if field.as_deref() == Some(crate::credvault::SENTINEL) {
                *field = crate::credvault::read(env_name);
            }
        }

        config
    }
}

/// Minimal `.env` reader: one `KEY=VALUE` per line, `#` comments, blank lines
/// ignored. Values are taken literally up to end of line — no quoting, no
/// escape processing, no continuation. Sets process env vars so the existing
/// `env::var(...)` reads in `Config::load` pick them up. Existing env vars are
/// preserved (matches `dotenvy::from_path` semantics).
fn load_env_file_simple(path: &std::path::Path) {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return,
    };
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(eq) = trimmed.find('=') else {
            continue;
        };
        let key = trimmed[..eq].trim();
        let value = &trimmed[eq + 1..];
        if key.is_empty() {
            continue;
        }
        if env::var_os(key).is_none() {
            env::set_var(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::merged_switch;
    use std::env;

    /// Pins the platform assumption the hotkey-clear round-trip relies on (see the
    /// hotkey block in Config::load): an env var set to the EMPTY string must read
    /// back as Ok("") — i.e. present-but-empty is distinguishable from absent. If
    /// this ever fails (a platform where setting an empty value deletes the var),
    /// a cleared hotkey would silently resurrect its default on the next load, and
    /// the clear feature needs a sentinel value ("none") instead of "".
    /// The 2026-09-04 seven-to-four merge. Tested through the pure helper rather
    /// than by setting process env vars: the suite runs in parallel, so mutating
    /// shared env is how a test becomes intermittently wrong for reasons that have
    /// nothing to do with what it is checking.
    #[test]
    fn a_legacy_switch_carries_its_group_forward() {
        // Any old key in the group being on means the group was in use.
        assert!(merged_switch(None, &[Some(true), None, None]));
        assert!(merged_switch(None, &[None, Some(true), Some(false)]));
        assert!(merged_switch(None, &[None, None, Some(true)]));
    }

    #[test]
    fn absent_everywhere_stays_off() {
        assert!(!merged_switch(None, &[None, None, None]));
        assert!(!merged_switch(None, &[Some(false), Some(false)]));
        assert!(!merged_switch(None, &[]));
    }

    #[test]
    fn an_explicit_new_key_beats_every_legacy_one() {
        // Silently resetting a developer's setup would surface only as diagnostics
        // quietly not appearing, so the legacy fill is generous -- but it must
        // never override a decision the user actually made on the new key.
        assert!(!merged_switch(Some(false), &[Some(true), Some(true)]));
        assert!(merged_switch(Some(true), &[Some(false), None]));
    }

    #[test]
    fn env_empty_value_roundtrip() {
        const KEY: &str = "NAVISUAL_TEST_EMPTY_ENV_VALUE";
        env::set_var(KEY, "");
        assert_eq!(
            env::var(KEY).as_deref(),
            Ok(""),
            "empty-valued env var must read back as Ok(\"\") — hotkey clearing depends on it"
        );
        env::remove_var(KEY);
        assert!(env::var(KEY).is_err(), "removed var must read as absent");
    }
}

/// Is this endpoint on the user's own machine or private network?
///
/// The distinction that matters for logging the typed request is **not** BYOK vs
/// local -- it is whether the text already left the machine. A BYOK request to
/// Anthropic crosses the internet to a third party, so a copy reaching our own
/// database is not a new category. A request answered by Ollama on localhost, or
/// by LM Studio on a LAN box, never left at all, and "I run it locally" carries a
/// promise that shipping the prompt to Supabase would break.
///
/// Keyed on the configured URL rather than the provider NAME, per CLAUDE.md rule
/// 16: hardcoding "ollama means local" is an identity assumption, and both
/// `OLLAMA_BASE_URL` and `CUSTOM_BASE_URL` are user-settable. Point Custom at
/// LM Studio and it is local; point Ollama at a rented GPU box and it is not.
/// The mechanism adapts by measurement and needs no edit if a vendor changes.
///
/// **Fails closed.** Empty, unparseable or hostless returns `true` (treated as
/// local, so nothing is logged). Losing a row is cheaper than breaking a promise.
pub fn endpoint_is_local(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty() {
        return true;
    }
    let parsed = match url::Url::parse(raw) {
        Ok(u) => u,
        Err(_) => return true,
    };
    match parsed.host() {
        None => true,
        Some(url::Host::Ipv4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        Some(url::Host::Ipv6(ip)) => {
            let seg = ip.segments();
            // fc00::/7 unique-local, fe80::/10 link-local.
            let ula = (seg[0] & 0xfe00) == 0xfc00;
            let link_local = (seg[0] & 0xffc0) == 0xfe80;
            ip.is_loopback() || ip.is_unspecified() || ula || link_local
        }
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost"
                || d.ends_with(".localhost")
                || d.ends_with(".local")
                || d.ends_with(".internal")
                || d.ends_with(".lan")
                || d.ends_with(".intranet")
                || d.ends_with(".home.arpa")
        }
    }
}

impl Config {
    /// Does the ACTIVE provider's AI run on the user's own machine or private network?
    /// Then no feedback row leaves the machine at all (founder, 2026-10-27): nothing of
    /// the user's ever left their network, and the app keeps it that way.
    pub fn ai_runs_locally(&self) -> bool {
        match self.api_provider.as_str() {
            // The three endpoints a user can repoint. Checked by URL, not by name.
            "ollama" => endpoint_is_local(&self.ollama_base_url),
            "custom" => endpoint_is_local(&self.custom_base_url),
            "qwen" => endpoint_is_local(&self.qwen_base_url),
            // managed, anthropic, gemini, openai, deepseek: fixed public vendor
            // endpoints. The request has already crossed the internet.
            _ => false,
        }
    }

    /// May what the user typed -- the task, and a ✗ Wrong report's note -- be stored on a
    /// feedback row for the ACTIVE provider?
    ///
    /// Two gates, both of which must pass: the user has not opted out, and the AI
    /// answering them is not running on their own machine or private network.
    pub fn request_text_loggable(&self) -> bool {
        self.log_request_text && !self.ai_runs_locally()
    }
}

#[cfg(test)]
mod endpoint_locality_tests {
    use super::*;

    fn cfg(provider: &str) -> Config {
        let mut c = Config {
            api_provider: provider.to_string(),
            ..Config::default()
        };
        c.log_request_text = true;
        c
    }

    #[test]
    fn loopback_and_localhost_are_local() {
        for u in [
            "http://localhost:11434",
            "http://LOCALHOST:1234/v1",
            "http://127.0.0.1:11434",
            "http://127.1.2.3:8080",
            "http://[::1]:11434/v1",
            "http://0.0.0.0:8080",
        ] {
            assert!(endpoint_is_local(u), "{u} should be local");
        }
    }

    #[test]
    fn private_and_link_local_ranges_are_local() {
        for u in [
            "http://192.168.0.88:4408",
            "http://10.0.0.5:11434",
            "http://172.16.4.4:1234",
            "http://172.31.255.1:1234",
            "http://169.254.1.1:8080",
            "http://[fd00::1]:11434",
            "http://[fe80::1]:11434",
        ] {
            assert!(endpoint_is_local(u), "{u} should be local");
        }
    }

    /// 172.32 is OUTSIDE the 172.16/12 private block -- the classic off-by-one
    /// in hand-written range checks, which is why this uses a real parser.
    #[test]
    fn near_misses_on_the_private_ranges_are_remote() {
        for u in [
            "http://172.32.0.1:1234",
            "http://11.0.0.1:1234",
            "http://193.168.0.1:1234",
        ] {
            assert!(!endpoint_is_local(u), "{u} should be remote");
        }
    }

    #[test]
    fn private_suffixes_are_local() {
        for u in [
            "http://ollama.local:11434",
            "http://box.lan:1234",
            "http://llm.internal/v1",
            "http://host.home.arpa:8080",
            "http://SERVER.LOCAL:11434/",
        ] {
            assert!(endpoint_is_local(u), "{u} should be local");
        }
    }

    #[test]
    fn public_endpoints_are_remote() {
        for u in [
            "https://openrouter.ai/api/v1",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "https://api.openai.com/v1",
            "https://my-company-llm.example.com/v1",
        ] {
            assert!(!endpoint_is_local(u), "{u} should be remote");
        }
    }

    /// Fail closed: if we cannot tell, assume local and log nothing. Losing a
    /// row is cheaper than breaking the promise.
    #[test]
    fn unparseable_or_empty_fails_closed_to_local() {
        for u in ["", "   ", "not a url", "localhost:11434", "/v1/chat"] {
            assert!(endpoint_is_local(u), "{u:?} should fail closed to local");
        }
    }

    #[test]
    fn a_hostname_that_merely_contains_local_is_not_local() {
        assert!(!endpoint_is_local("https://localhost.evil.com/v1"));
        assert!(!endpoint_is_local("https://mylocal.ai/v1"));
    }

    #[test]
    fn remote_providers_may_log_and_default_ollama_may_not() {
        for p in ["managed", "anthropic", "gemini", "openai", "deepseek"] {
            assert!(cfg(p).request_text_loggable(), "{p} should log");
        }
        // Default OLLAMA_BASE_URL is http://localhost:11434.
        assert!(!cfg("ollama").request_text_loggable());
        // Default qwen base URL is a public vendor endpoint.
        assert!(cfg("qwen").request_text_loggable());
        // Custom ships empty -> unparseable -> fails closed.
        assert!(!cfg("custom").request_text_loggable());
    }

    /// The point of keying on the URL rather than the provider name: both of
    /// these flip, and neither needs a code change to do it.
    #[test]
    fn repointing_an_endpoint_flips_the_decision() {
        let mut remote_ollama = cfg("ollama");
        remote_ollama.ollama_base_url = "https://ollama.example.com".into();
        assert!(remote_ollama.request_text_loggable());

        let mut local_custom = cfg("custom");
        local_custom.custom_base_url = "http://localhost:1234/v1".into();
        assert!(!local_custom.request_text_loggable());
    }

    #[test]
    fn opting_out_beats_a_remote_endpoint() {
        let mut c = cfg("anthropic");
        c.log_request_text = false;
        assert!(!c.request_text_loggable());
    }

    /// `ai_runs_locally` stops the whole feedback row, so it must not depend on the
    /// typed-text switch: opting out of the text never makes a remote AI "local".
    #[test]
    fn a_local_ai_is_local_whatever_the_text_switch_says() {
        for on in [true, false] {
            let mut c = cfg("ollama");
            c.log_request_text = on;
            assert!(c.ai_runs_locally());
            let mut r = cfg("anthropic");
            r.log_request_text = on;
            assert!(!r.ai_runs_locally());
        }
        assert!(cfg("custom").ai_runs_locally(), "empty Custom fails closed");
        assert!(!cfg("managed").ai_runs_locally());
    }
}
