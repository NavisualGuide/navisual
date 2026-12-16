use anyhow::{bail, Result};
use std::path::PathBuf;

use crate::ai::anthropic::{build_messages as build_anthropic, AnthropicClient};
use crate::ai::config::Config;
use crate::ai::cost_tracker::CostTracker;
use crate::ai::deepseek::{
    build_messages as build_deepseek, build_openai_messages as build_openai, DeepSeekClient,
};
use crate::ai::gemini::{build_messages as build_gemini, GeminiClient};
use crate::ai::managed::{build_messages as build_managed, ManagedClient};
use crate::ai::ollama::{build_messages as build_ollama, OllamaClient};
use crate::ai::redact;
use crate::ai::session::SessionManager;
use crate::ai::types::{NavigateStepResponse, Role, UsageDetail};

/// How many user+assistant exchanges of raw history to send. Deliberately expressed in
/// exchanges rather than turns: the old constant was `10` turns, which is five exchanges, and
/// reading it as "ten steps" is what hid the fact that the goal was being evicted around step
/// five (memory-management-plan.md §1).
use crate::ai::prompts::CONVERSATION_EXCHANGES;

pub enum ApiClient {
    Anthropic(AnthropicClient),
    Gemini(GeminiClient),
    Ollama(OllamaClient),
    DeepSeek(DeepSeekClient),
    OpenAI(DeepSeekClient),
    Qwen(DeepSeekClient),
    /// Any OpenAI-compatible endpoint the user configures (local LM Studio /
    /// llama.cpp / vLLM, a DashScope workspace URL, or another cloud). Reuses
    /// the DeepSeek client and the OpenAI-compat message builder.
    Custom(DeepSeekClient),
    Managed(ManagedClient),
}

/// Who watches a tutorial video file sent whole (`AiRouter::video_watcher`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoWatcher {
    /// Uploaded to Google's File API and named in the request.
    Gemini,
    /// Inline as a data URL, to a Qwen omni model.
    Qwen,
    /// On managed: uploaded to Google on an address the relay opens, and watched by Gemini through
    /// the relay (relay `video.ts`, 2026-12-11). Not on the mainland, where the relay offers no
    /// Gemini and a video's frames are read here.
    Relay,
}

/// The Qwen model the panel offers to switch to for a video (`AiRouter::qwen_needs_omni`); the
/// panel's `QWEN_VIDEO_MODEL` names the same one.
pub const QWEN_VIDEO_MODEL: &str = "qwen3.8-omni-flash";

pub struct AiRouter {
    pub config: Config,
    pub cost_tracker: CostTracker,
    pub session_manager: SessionManager,
    client: Option<ApiClient>,
    managed_session_path: Option<PathBuf>,
    /// (input, output) token counts from the most recent guidance/correction call,
    /// surfaced to the debug Response-info drawer. (0, 0) before the first call.
    last_usage: (u64, u64),
    /// The conversation actually handed to the provider on the last request, rendered.
    ///
    /// Recorded rather than re-derived: the payload audit must show what WAS sent, and a
    /// second call to `get_conversation_for_api_exchanges` would be a re-derivation that can
    /// drift from it (and, after a turn is added, demonstrably would).
    last_conversation: String,
    /// How many MESSAGES that was. Counted here rather than by the reader: an assistant turn
    /// is several instructions joined with `\n` (`steps.join("\n")` in `guide`), so counting
    /// lines overstates the window -- which the first version of the [memory] log line did.
    last_conversation_turns: usize,
    /// H2: the native-resolution frame of the capture the next request is made from, for
    /// `inspect` to crop. Set by the caller; used only when `config.inspect` is on and the frame
    /// was reduced enough to need it (`inspect::offered`).
    pub inspect_frame: Option<std::sync::Arc<image::RgbImage>>,
    /// H6: earlier screens of this session that `recall` can return. Set by the caller per
    /// request; nothing in the app sets it yet, so only the replay harness offers the tool.
    pub recall_screens: Option<std::sync::Arc<Vec<crate::ai::inspect::EarlierScreen>>>,
    /// H3: the accessibility snapshot of the current screen for `ui_tree`. Set by the caller per
    /// request; nothing in the app sets it yet, so only the replay harness offers the tool.
    pub ui_snapshot: Option<std::sync::Arc<crate::ai::inspect::UiSource>>,
    /// The window `send_guidance_request` sends, in exchanges: `CONVERSATION_EXCHANGES` in the
    /// app. A field only so the replay harness can run the memory plan's 3 / 5 / 8 comparison
    /// (S3); nothing in the app changes it.
    pub conversation_exchanges: usize,
    /// The relay said this connection takes the mainland's way (the balance answer's `mainland`,
    /// or a video refused with `video_mainland`): a video's frames are read here rather than
    /// uploaded for Gemini. Kept across config reloads, which rebuild the managed client.
    pub managed_mainland: bool,
}

impl AiRouter {
    pub fn new(
        config: Config,
        cost_tracker: CostTracker,
        session_manager: SessionManager,
        managed_session_path: Option<PathBuf>,
    ) -> Self {
        crate::ai::prompts::set_screen_first_rules(config.screen_first_rules);
        // The system prompt is not in the prompt log, so this is the only sign of which rules ran.
        log::info!(
            "[prompt] rules 2-3: {}",
            if config.screen_first_rules {
                "screen-first (v0.7.37)"
            } else {
                "trust confirmations (v0.7.36, SCREEN_FIRST_RULES=false)"
            }
        );
        let mut router = Self {
            config: config.clone(),
            cost_tracker,
            session_manager,
            client: None,
            managed_session_path,
            last_usage: (0, 0),
            last_conversation: String::new(),
            last_conversation_turns: 0,
            inspect_frame: None,
            recall_screens: None,
            ui_snapshot: None,
            conversation_exchanges: CONVERSATION_EXCHANGES,
            managed_mainland: false,
        };
        router.init_client();
        router
    }

    pub fn reload_config(&mut self, config: Config) {
        self.config = config;
        // Preserve the managed client's session across config reloads.
        let existing_session = if let Some(ApiClient::Managed(ref c)) = self.client {
            c.session.clone()
        } else {
            None
        };
        self.client = None;
        self.init_client();
        if let (Some(session), Some(ApiClient::Managed(ref mut c))) =
            (existing_session, &mut self.client)
        {
            c.session = Some(session);
        }
    }

    /// The model string the active provider will use — for the latency/telemetry
    /// log. For `managed` this is the client-sent hint; the relay may override it
    /// server-side, so treat managed rows as "what the app requested".
    pub fn active_model(&self) -> String {
        match self.config.api_provider.as_str() {
            "anthropic" => self.config.anthropic_model.clone(),
            "gemini" => self.config.gemini_model.clone(),
            "ollama" => self.config.ollama_model.clone(),
            "openai" => self.config.openai_model.clone(),
            "deepseek" => self.config.deepseek_model.clone(),
            "qwen" => self.config.qwen_model.clone(),
            "custom" => self.config.custom_model.clone(),
            "managed" => self.config.managed_model.clone(),
            other => other.to_string(),
        }
    }

    /// The Gemini client, when the provider is BYOK Gemini: the one path that can upload a video
    /// for the model to watch (plan 4.4).
    pub fn gemini(&self) -> Option<&crate::ai::gemini::GeminiClient> {
        match &self.client {
            Some(ApiClient::Gemini(c)) => Some(c),
            _ => None,
        }
    }

    /// Who watches a tutorial video file sent whole (plan 4.4), when the model in use can: BYOK
    /// Gemini (the file uploaded to Google), or BYOK Qwen on an omni model (inline). The relay
    /// passes no video on yet, and the others take none; a video is then read here.
    pub fn video_watcher(&self) -> Option<VideoWatcher> {
        match self.config.api_provider.as_str() {
            "gemini" if self.gemini().is_some() => Some(VideoWatcher::Gemini),
            "qwen" if self.config.qwen_model.contains("omni") => Some(VideoWatcher::Qwen),
            "managed" if !self.managed_mainland && matches!(self.client, Some(ApiClient::Managed(_))) => Some(VideoWatcher::Relay),
            _ => None,
        }
    }

    /// A copy of the managed client for a video's upload, made without holding the router
    /// (`tutorial::video_part`); the session is refreshed first, as for a tool call.
    pub async fn managed_for_video(&mut self) -> Result<Option<crate::ai::managed::ManagedClient>> {
        match &mut self.client {
            Some(ApiClient::Managed(c)) => {
                c.ensure_token().await.map_err(redact::request_urls)?;
                Ok(Some(c.fork()))
            }
            _ => Ok(None),
        }
    }

    /// A Qwen model that is not an omni one: a video is not read with it at all, and the panel
    /// asks whether to switch to [`QWEN_VIDEO_MODEL`] (the founder, 2026-12-08: switch, or
    /// nothing). Measured on a 9-minute narrated video the same day: qwen4-max answered in the
    /// wrong shape after 76 s and ~$0.37; qwen3.8-flash took 142 s for 18 coarser steps;
    /// omni-flash 41 s, 27 steps, ~$0.02, and it hears.
    pub fn qwen_needs_omni(&self) -> bool {
        self.config.api_provider == "qwen" && !self.config.qwen_model.contains("omni")
    }

    /// Whether a tutorial video's narration can be written down (`tutorial::transcribe`): Gemini
    /// hears; of Qwen, the omni models; on managed, the relay (Gemini, omni-flash on the mainland;
    /// relay `video.ts`). The others hear nothing; a video is then read from its frames alone.
    pub fn hears(&self) -> bool {
        match self.config.api_provider.as_str() {
            "gemini" | "managed" => true,
            "qwen" => self.config.qwen_model.contains("omni"),
            _ => false,
        }
    }

    /// Returns the number of free requests remaining for the managed provider,
    /// or None if the provider is not managed or no request has been made yet.
    pub fn get_managed_free_remaining(&self) -> Option<u32> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.free_remaining()
        } else {
            None
        }
    }

    /// µ$ coin balance from the relay's last paid request (None for non-managed
    /// or before any paid request this session).
    /// A tutorial digest's prices by size, as the relay last said (`X-Digest-Prices`).
    pub fn get_managed_digest_prices(&self) -> Option<crate::ai::managed::DigestPrices> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.digest_prices()
        } else {
            None
        }
    }

    /// µ$ the last page digest was charged (`X-Digest-Charged`), once.
    pub fn take_managed_digest_charged(&self) -> Option<i64> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.take_digest_charged()
        } else {
            None
        }
    }

    /// µ$ a tutorial part costs to read, as the relay last said (`X-Digest-Part-Price`).
    pub fn get_managed_digest_part_price(&self) -> Option<i64> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.digest_part_price_micro()
        } else {
            None
        }
    }

    /// Whether the managed account pays in coins, as the relay last said (balance or headers);
    /// None before it has.
    pub fn managed_billing_paid(&self) -> Option<bool> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.billing_paid()
        } else {
            None
        }
    }

    /// µ$ a minute of tutorial video costs, as the relay last said (`X-Video-Minute-Price`).
    pub fn get_managed_video_minute_price(&self) -> Option<i64> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.video_minute_price_micro()
        } else {
            None
        }
    }

    pub fn get_managed_coin_balance(&self) -> Option<i64> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.coin_balance_micro()
        } else {
            None
        }
    }

    /// (tier name, price in µ$) if the request that just completed billed real coins
    /// despite a "Free" quality-tier preference — see ManagedClient's field doc
    /// comment. One-shot: calling this consumes the value, so it's None again even
    /// if called twice for the same request.
    pub fn take_managed_tier_auto_selected(&self) -> Option<(String, i64)> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.take_tier_auto_selected()
        } else {
            None
        }
    }

    /// The concrete model OpenRouter routed the last managed request to (the relay
    /// sends the `openrouter/free` router). None for non-managed providers or before
    /// the first request.
    pub fn get_managed_routed_model(&self) -> Option<String> {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.last_routed_model()
        } else {
            None
        }
    }

    /// Record the relay-reported billing tier on the managed client (from a balance GET).
    /// No-op for non-managed providers.
    pub fn set_managed_billing_tier(&self, tier: &str) {
        if let Some(ApiClient::Managed(ref c)) = self.client {
            c.set_billing_tier(tier);
        }
    }

    /// Whether to build the Structured-Context `[Screen Elements]` block for this request.
    /// Re-enabled for the managed FREE tier 2026-07-11 — was false there from 2026-07-10
    /// through the free-tier routing change: the OLD free chain's weak OpenRouter vision
    /// models (Gemma/Nemotron) hung past the client timeout on the big element list AND
    /// were bbox-denylisted so they couldn't use element selection well anyway (confirmed
    /// live 2026-07-10 — a 90-element block turned a 2.4 s free response into a >120 s
    /// hang). That reasoning no longer applies: free now routes direct to Gemini 3.1
    /// Flash-Lite / Qwen3.5-flash (see relay/index.ts's handleFreeDirect,
    /// navisual-internal), not the old weak chain. Confirmed via real BYOK usage before
    /// flipping this back on, not just the model swap alone — 21/21 logged BYOK requests
    /// across 5 provider/model pairs had the block active with zero hangs, worst case
    /// 20.4 s (qwen3.6-plus); critically, gemini-3.1-flash-lite (1.96–2.43 s) and
    /// qwen3.5-flash (7.3–11.2 s) are the *exact* models the free tier now uses, not just
    /// similar ones. If this needs reverting: the gate was `!c.is_free_tier()`, reading
    /// `ManagedClient.billing_paid` (still tracked, just unread now — see
    /// `set_billing_tier`/`send_message`'s header parsing in managed.rs, both left in
    /// place) via a since-removed `is_free_tier()` one-liner
    /// (`self.billing_paid.load(Ordering::Relaxed) != 1`).
    pub fn structured_context_enabled(&self) -> bool {
        true
    }

    /// (input, output) token counts from the most recent guidance/correction call.
    /// The conversation sent on the last request, for the payload audit and the prompt log.
    ///
    /// Empty before the first request of a session, which is correct: turn 1 has no history.
    pub fn get_last_conversation(&self) -> &str {
        &self.last_conversation
    }

    /// How many messages went with the last request. Not derivable from the rendered text.
    pub fn get_last_conversation_turns(&self) -> usize {
        self.last_conversation_turns
    }

    pub fn get_last_usage(&self) -> (u64, u64) {
        self.last_usage
    }

    /// Called by lib.rs after sign_in_anon to seed the session into the client.
    pub fn set_managed_session(&mut self, session: crate::server::SupabaseSession) {
        if let Some(ApiClient::Managed(ref mut c)) = self.client {
            c.session = Some(session);
        }
    }

    /// Drop the in-memory managed session (sign-out). The caller deletes the
    /// on-disk session file and seeds a fresh anonymous session afterwards so
    /// the free tier keeps working. No-op for other providers.
    ///
    /// Also wipes the cached per-account state (balance/tier/routed-model) —
    /// see ManagedClient::reset_account_state for the sign-out bleed this
    /// fixes. Every reachable account-switch flow in the UI passes through
    /// here first (sign-out / delete-account → reset_to_anonymous; there is
    /// no switch-account-while-signed-in path), and the anonymous→signed-in
    /// direction can't bleed (an anon session never populated coin state),
    /// so this single reset point covers all real paths.
    pub fn clear_managed_session(&mut self) {
        if let Some(ApiClient::Managed(ref mut c)) = self.client {
            c.session = None;
            c.reset_account_state();
        }
    }

    // NOTE: `client_access_token`, `ensure_managed_token`, and `has_managed_session`
    // were removed — account management now uses the provider-independent
    // `AppState::supabase_session` (via `acct_session_token` in lib.rs) so it works
    // regardless of which `API_PROVIDER` is active.

    fn init_client(&mut self) {
        let provider = self.config.api_provider.as_str();
        match provider {
            "anthropic" => {
                if let Some(key) = &self.config.anthropic_api_key {
                    match AnthropicClient::new(
                        key.clone(),
                        self.config.anthropic_model.clone(),
                        self.config.api_timeout_sec,
                    ) {
                        Ok(client) => self.client = Some(ApiClient::Anthropic(client)),
                        Err(e) => log::error!("AnthropicClient init failed: {e}"),
                    }
                }
            }
            "gemini" => {
                if let Some(key) = &self.config.gemini_api_key {
                    match GeminiClient::new(
                        key.clone(),
                        self.config.gemini_model.clone(),
                        self.config.api_timeout_sec,
                        self.config.gemini_thinking_budget,
                        self.config.reasoning_effort.clone(),
                    ) {
                        Ok(client) => self.client = Some(ApiClient::Gemini(client)),
                        Err(e) => log::error!("GeminiClient init failed: {e}"),
                    }
                }
            }
            "ollama" => {
                let timeout = self.config.ollama_timeout_sec;
                match OllamaClient::new(
                    self.config.ollama_base_url.clone(),
                    self.config.ollama_model.clone(),
                    timeout,
                ) {
                    Ok(client) => self.client = Some(ApiClient::Ollama(client)),
                    Err(e) => log::error!("OllamaClient init failed: {e}"),
                }
            }
            "deepseek" => {
                if let Some(key) = &self.config.deepseek_api_key {
                    match DeepSeekClient::new(
                        key.clone(),
                        self.config.deepseek_model.clone(),
                        self.config.api_timeout_sec,
                        None,
                        Some("DeepSeek".to_string()),
                        self.config.reasoning_effort.clone(),
                    ) {
                        Ok(client) => self.client = Some(ApiClient::DeepSeek(client)),
                        Err(e) => log::error!("DeepSeekClient init failed: {e}"),
                    }
                }
            }
            "openai" => {
                if let Some(key) = &self.config.openai_api_key {
                    match DeepSeekClient::new(
                        key.clone(),
                        self.config.openai_model.clone(),
                        self.config.api_timeout_sec,
                        Some("https://api.openai.com/v1/chat/completions".to_string()),
                        Some("OpenAI".to_string()),
                        self.config.reasoning_effort.clone(),
                    ) {
                        Ok(client) => self.client = Some(ApiClient::OpenAI(client)),
                        Err(e) => log::error!("OpenAI client init failed: {e}"),
                    }
                }
            }
            "qwen" => {
                if let Some(key) = &self.config.qwen_api_key {
                    let chat_url = format!(
                        "{}/chat/completions",
                        self.config.qwen_base_url.trim_end_matches('/')
                    );
                    match DeepSeekClient::new(
                        key.clone(),
                        self.config.qwen_model.clone(),
                        self.config.api_timeout_sec,
                        Some(chat_url),
                        Some("Qwen".to_string()),
                        self.config.reasoning_effort.clone(),
                    ) {
                        Ok(client) => self.client = Some(ApiClient::Qwen(client)),
                        Err(e) => log::error!("Qwen client init failed: {e}"),
                    }
                }
            }
            // Any OpenAI-compatible endpoint. No API-key gate — local servers
            // (LM Studio / llama.cpp) accept an empty or dummy key; gate on the
            // Base URL being set instead.
            "custom" if !self.config.custom_base_url.trim().is_empty() => {
                let chat_url = format!(
                    "{}/chat/completions",
                    self.config.custom_base_url.trim_end_matches('/')
                );
                let key = self.config.custom_api_key.clone().unwrap_or_default();
                match DeepSeekClient::new(
                    key,
                    self.config.custom_model.clone(),
                    self.config.api_timeout_sec,
                    Some(chat_url),
                    Some("Custom".to_string()),
                    self.config.reasoning_effort.clone(),
                ) {
                    Ok(client) => self.client = Some(ApiClient::Custom(client)),
                    Err(e) => log::error!("Custom client init failed: {e}"),
                }
            }
            "managed" => {
                let url = match &self.config.supabase_url {
                    Some(u) => u.clone(),
                    None => {
                        log::error!("SUPABASE_URL not configured");
                        return;
                    }
                };
                let key = match &self.config.supabase_anon_key {
                    Some(k) => k.clone(),
                    None => {
                        log::error!("SUPABASE_ANON_KEY not configured");
                        return;
                    }
                };
                match ManagedClient::new(
                    url,
                    key,
                    self.config.managed_model.clone(),
                    self.config.managed_tier.clone(),
                    self.managed_session_path.clone(),
                    self.config.api_timeout_sec,
                ) {
                    Ok(client) => self.client = Some(ApiClient::Managed(client)),
                    Err(e) => log::error!("ManagedClient init failed: {e}"),
                }
            }
            _ => {}
        }

        // H1 (harness-plan.md): the one place the switch is read; the clients only carry it.
        let on = self.config.expected_result;
        match &mut self.client {
            Some(ApiClient::Anthropic(c)) => c.expected_result = on,
            Some(ApiClient::Gemini(c)) => c.expected_result = on,
            Some(ApiClient::Ollama(c)) => c.expected_result = on,
            Some(ApiClient::DeepSeek(c))
            | Some(ApiClient::OpenAI(c))
            | Some(ApiClient::Qwen(c))
            | Some(ApiClient::Custom(c)) => c.expected_result = on,
            Some(ApiClient::Managed(c)) => c.expected_result = on,
            None => {}
        }
        if on {
            log::info!("[h1] expected_result on: rule 19 and the step field ride every request");
        }
    }

    /// The model that actually answered the last call, as the provider reports it (Gemini,
    /// OpenAI via Responses), taken. A provider can redirect a model name.
    #[cfg(test)]
    pub fn take_served_model(&self) -> Option<String> {
        match &self.client {
            Some(ApiClient::Gemini(c)) => c.take_served(),
            Some(ApiClient::OpenAI(c)) => c.take_served(),
            _ => None,
        }
    }

    /// H2: the pixel boxes the model zoomed into on the last call, taken. The harness reads it;
    /// the app only logs them (`[inspect]`) until the tool ships.
    #[cfg(test)]
    pub fn take_inspects(&self) -> Vec<crate::ai::inspect::Look> {
        match &self.client {
            Some(ApiClient::Gemini(c)) => c.take_inspects(),
            Some(ApiClient::OpenAI(c)) => c.take_inspects(),
            _ => Vec::new(),
        }
    }

    /// The active client's raw usage split for its last call -- see `UsageDetail`. Taken, so
    /// each call is read at most once. `None` for managed and Ollama, which do not record
    /// one. Read by the replay harness straight after `send_guidance_request` returns.
    pub(crate) fn take_client_usage(&self) -> Option<UsageDetail> {
        match &self.client {
            Some(ApiClient::Anthropic(c)) => c.take_last_usage(),
            Some(ApiClient::Gemini(c)) => c.take_last_usage(),
            Some(ApiClient::DeepSeek(c))
            | Some(ApiClient::OpenAI(c))
            | Some(ApiClient::Qwen(c))
            | Some(ApiClient::Custom(c)) => c.take_last_usage(),
            _ => None,
        }
    }

    pub async fn send_guidance_request(
        &mut self,
        user_text: &str,
        screenshot_b64: Option<&str>,
        state_summary: Option<&str>,
        // (delta, steps_seen): new instruction text + how many steps have started
        // streaming so far (streaming::count_streamed_steps) — drives "Step 1 of ~N".
        mut on_chunk: impl FnMut(&str, usize),
    ) -> Result<NavigateStepResponse> {
        let conversation = if let Some(session) = &self.session_manager.current_session {
            // Exchanges, not turns. The previous `10` meant ten *turns* — and a request appends
            // two — so it delivered five exchanges while reading as ten steps.
            session.get_conversation_for_api_exchanges(self.conversation_exchanges)
        } else {
            Vec::new()
        };

        // Kept so the request can be audited from outside. The conversation is the largest
        // thing that leaves the machine after the screenshot, and until 2026-09-18 neither
        // the debug payload dump nor prompt_log.jsonl carried a single turn of it -- so the
        // window, the pinning and the replayed user actions were all unobservable, and a
        // change to any of them could only be checked by reading the code that made it.
        self.last_conversation_turns = conversation.len();
        self.last_conversation = conversation
            .iter()
            .map(|m| {
                let who = match m.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::System => "system",
                };
                format!("[{who}] {}", m.content)
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Cleared first, so a provider that reports nothing this time cannot leave the
        // previous call's split for `take_client_usage` to return.
        let _ = self.take_client_usage();

        let expect = self.config.expected_result;
        // H2: the clients only zoom when handed a frame, and only these two speak the loop.
        let mode = self.config.inspect;
        let zoom = if mode != crate::ai::inspect::Mode::Off {
            crate::ai::inspect::offered(&self.inspect_frame)
        } else {
            None
        };
        match &mut self.client {
            Some(ApiClient::Gemini(c)) => {
                c.inspect_frame = zoom;
                c.inspect_mode = mode;
                c.inspect_tools = self.config.inspect_tools;
                c.recall_screens = self.recall_screens.clone();
                c.recall_max = self.config.recall_max;
                c.ui_snapshot = self.ui_snapshot.clone();
            }
            Some(ApiClient::OpenAI(c)) => {
                c.inspect_frame = zoom;
                c.inspect_mode = mode;
                c.inspect_tools = self.config.inspect_tools;
                c.recall_screens = self.recall_screens.clone();
                c.recall_max = self.config.recall_max;
                c.ui_snapshot = self.ui_snapshot.clone();
            }
            _ => {}
        }
        // No request URL reaches the screen through an error (redact.rs).
        // A stream that stalls mid-answer (streaming::STREAM_IDLE) or runs away
        // (streaming::MAX_ANSWER_CHARS) is sent once more: the callback is told to drop what it
        // showed, and a second failure reaches the panel as `stream_stalled` or `stream_runaway`.
        // The failed attempt's tokens are not counted; it reported none, though a runaway's were
        // billed.
        let mut stalls = 0u8;
        let result = loop {
            let sent = match &mut self.client {
                Some(ApiClient::Anthropic(c)) => {
                    let msgs = build_anthropic(user_text, screenshot_b64, state_summary, &conversation);
                    c.send_message(msgs, None, &mut on_chunk).await
                }
                Some(ApiClient::Gemini(c)) => {
                    let msgs = build_gemini(user_text, screenshot_b64, state_summary, &conversation);
                    c.send_message(msgs, None, &mut on_chunk).await
                }
                Some(ApiClient::Ollama(c)) => {
                    let msgs =
                        build_ollama(user_text, screenshot_b64, state_summary, &conversation, expect);
                    c.send_message(msgs, None, &mut on_chunk).await
                }
                Some(ApiClient::DeepSeek(c)) => {
                    // The screenshot goes only to a model that reads images, gated on the
                    // model name, not the provider: deepseek-v4-pro still answers an image_url
                    // with HTTP 400, so it stays on the text-only builder. See
                    // `deepseek::takes_images`.
                    let msgs = if crate::ai::deepseek::takes_images(&c.model) {
                        build_openai(user_text, screenshot_b64, state_summary, &conversation, expect)
                    } else {
                        build_deepseek(user_text, screenshot_b64, state_summary, &conversation, expect)
                    };
                    c.send_message(msgs, None, &mut on_chunk).await
                }
                Some(ApiClient::OpenAI(c)) | Some(ApiClient::Qwen(c)) | Some(ApiClient::Custom(c)) => {
                    // OpenAI (api.openai.com) and Qwen (DashScope) are both OpenAI-compat
                    // vision endpoints — they accept image_url and need the screenshot.
                    let msgs =
                        build_openai(user_text, screenshot_b64, state_summary, &conversation, expect);
                    c.send_message(msgs, None, &mut on_chunk).await
                }
                Some(ApiClient::Managed(c)) => {
                    c.ensure_token().await.map_err(redact::request_urls)?;
                    let msgs =
                        build_managed(user_text, screenshot_b64, state_summary, &conversation, expect);
                    c.send_message(msgs, &mut on_chunk).await
                }
                None => {
                    bail!(
                        "No API client configured for provider '{}'",
                        self.config.api_provider
                    );
                }
            };
            match sent {
                Err(e)
                    if stalls == 0
                        && (e.is::<crate::ai::streaming::StreamStalled>()
                            || e.is::<crate::ai::streaming::StreamRunaway>()) =>
                {
                    stalls += 1;
                    log::warn!("[stream] {e} mid-answer; sending the request once more");
                    on_chunk("", crate::ai::streaming::STREAM_RESET);
                }
                // No request URL reaches the screen through an error (redact.rs).
                Err(e) => return Err(redact::request_urls(e)),
                Ok(v) => break v,
            }
        };

        let (response, in_tokens, out_tokens) = result;

        // Record usage, attributed to the model that actually handled it (for managed,
        // the concrete model OpenRouter routed to; else the configured one).
        let provider = self.config.api_provider.clone();
        let model = self
            .get_managed_routed_model()
            .unwrap_or_else(|| self.active_model());
        self.last_usage = (in_tokens, out_tokens);
        self.cost_tracker
            .record_usage(&provider, &model, in_tokens, out_tokens);
        if let Some(session) = &mut self.session_manager.current_session {
            session.record_tokens(in_tokens, out_tokens);
        }

        Ok(response)
    }

    /// One forced tool call outside the guidance loop -- the tutorial digest -- returning the
    /// tool's arguments and the (input, output) tokens. Every provider client sends it, each the
    /// way it already answers a schema (`one_call`; design decision 8). `tier` overrides the paid
    /// tier on the managed relay and means nothing elsewhere.
    pub async fn send_tool_request(
        &mut self,
        messages: Vec<serde_json::Value>,
        tool: serde_json::Value,
        max_tokens: u32,
        tier: Option<&str>,
    ) -> Result<(serde_json::Value, u64, u64)> {
        let caller = self.tool_caller().await?;
        let sent = caller.send(messages, tool, max_tokens, tier).await?;
        self.record_tool_usage(&caller, sent.1, sent.2);
        Ok(sent)
    }

    /// The client as it is now, for a forced tool call made after the lock is let go
    /// ([`send_tool_unlocked`]). A managed session is refreshed here first (`ManagedClient::fork`).
    pub async fn tool_caller(&mut self) -> Result<ToolCaller> {
        let client = match &mut self.client {
            Some(ApiClient::Managed(c)) => {
                c.ensure_token().await.map_err(redact::request_urls)?;
                ApiClient::Managed(c.fork())
            }
            Some(ApiClient::Anthropic(c)) => ApiClient::Anthropic(c.fork()),
            Some(ApiClient::Gemini(c)) => ApiClient::Gemini(c.fork()),
            Some(ApiClient::Ollama(c)) => ApiClient::Ollama(c.fork()),
            Some(ApiClient::DeepSeek(c)) => ApiClient::DeepSeek(c.fork()),
            Some(ApiClient::OpenAI(c)) => ApiClient::OpenAI(c.fork()),
            Some(ApiClient::Qwen(c)) => ApiClient::Qwen(c.fork()),
            Some(ApiClient::Custom(c)) => ApiClient::Custom(c.fork()),
            None => bail!("No API client configured for provider '{}'", self.config.api_provider),
        };
        Ok(ToolCaller { client, provider: self.config.api_provider.clone(), model: self.active_model() })
    }

    /// What a [`ToolCaller`]'s request used, on the books and the session it ended in.
    pub fn record_tool_usage(&mut self, caller: &ToolCaller, in_tokens: u64, out_tokens: u64) {
        let model = caller.routed_model().unwrap_or_else(|| caller.model.clone());
        self.cost_tracker.record_usage(&caller.provider, &model, in_tokens, out_tokens);
        if let Some(session) = &mut self.session_manager.current_session {
            session.record_tokens(in_tokens, out_tokens);
        }
    }
}

/// One forced tool call's copy of the router's client (`AiRouter::tool_caller`), so a request
/// that runs for a minute (a tutorial's next part, read by omni-flash in 22-107 s) does not hold
/// the router: while Keep reading held it, a Next waited for the part to come back (founder's
/// test, 2026-12-11).
pub struct ToolCaller {
    client: ApiClient,
    provider: String,
    model: String,
}

impl ToolCaller {
    /// The model the relay routed the last request to, on the managed path.
    fn routed_model(&self) -> Option<String> {
        match &self.client {
            ApiClient::Managed(c) => c.last_routed_model(),
            _ => None,
        }
    }

    pub async fn send(
        &self,
        messages: Vec<serde_json::Value>,
        tool: serde_json::Value,
        max_tokens: u32,
        tier: Option<&str>,
    ) -> Result<(serde_json::Value, u64, u64)> {
        match &self.client {
            ApiClient::Managed(c) => {
                c.send_tool_call(messages, tool, max_tokens, tier).await.map_err(redact::request_urls)
            }
            ApiClient::Anthropic(c) => c.send_tool_call(&messages, &tool, max_tokens).await.map_err(redact::request_urls),
            ApiClient::Gemini(c) => c.send_tool_call(&messages, &tool).await.map_err(redact::request_urls),
            ApiClient::Ollama(c) => c.send_tool_call(&messages, &tool, max_tokens).await.map_err(redact::request_urls),
            ApiClient::DeepSeek(c) | ApiClient::OpenAI(c) | ApiClient::Qwen(c) | ApiClient::Custom(c) => {
                c.send_tool_call(&messages, &tool, max_tokens).await.map_err(redact::request_urls)
            }
        }
    }
}

/// A forced tool call that holds the router's lock only to copy the client and, after, to book
/// what it used: the guidance loop goes on meanwhile.
pub async fn send_tool_unlocked(
    router: &tokio::sync::Mutex<AiRouter>,
    messages: Vec<serde_json::Value>,
    tool: serde_json::Value,
    max_tokens: u32,
    tier: Option<&str>,
) -> Result<(serde_json::Value, u64, u64)> {
    let caller = router.lock().await.tool_caller().await?;
    let sent = caller.send(messages, tool, max_tokens, tier).await?;
    router.lock().await.record_tool_usage(&caller, sent.1, sent.2);
    Ok(sent)
}
