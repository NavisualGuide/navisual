use anyhow::{anyhow, bail, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

use crate::ai::prompts::{add_expected_result, system_prompt};
use crate::ai::types::{GuidanceStep, Message, NavigateStepResponse, Role};
use crate::server::{
    load_session, refresh_session, save_session, sign_in_anonymously, SupabaseSession,
};

/// Every cached per-ACCOUNT value ManagedClient holds, in ONE struct behind ONE
/// mutex. "Reset on account change" is then a single `Default` assignment that can
/// never miss a field — audit F1 (2026-07-12) was exactly the missed-field class:
/// `clear_managed_session` dropped the session token but a separately-stored
/// `coin_balance_micro` survived the sign-out and re-emitted the previous account's
/// balance. Add future per-account fields HERE, not as new atomics/mutexes on
/// ManagedClient, and they are safe-by-default.
#[derive(Default)]
struct AccountState {
    /// Free requests remaining, from the relay's `X-Free-Remaining` header (or the
    /// balance GET). None = unknown (no free request has run this session).
    free_remaining: Option<u32>,
    /// µ$ coin balance after the last paid request (`X-Coin-Balance`). None = unknown.
    coin_balance_micro: Option<i64>,
    /// Which billing tier the relay serves this session. Learned from the balance GET
    /// (`tier`) and from each relay response's headers (X-Free-Remaining ⇒ free,
    /// X-Coin-Balance ⇒ paid). Read since 2026-12-11 by the video check (a video on managed
    /// is read with coins only: lib.rs `attach_tutorial_video`); from 2026-07-11 until then it
    /// had no reader (it drove the removed is_free_tier(); see
    /// router::structured_context_enabled for why that gate was lifted).
    billing_paid: Option<bool>,
    /// The model the relay actually routed to on the last request (the relay picks the
    /// real model server-side; the response `model` names the concrete model used).
    last_model: Option<String>,
    /// Set only when the LAST request billed real coins despite a "Free" quality-tier
    /// preference (X-Tier-Auto-Selected / X-Tier-Auto-Selected-Price headers — see
    /// relay/index.ts's handlePaid, wasFreePreference). (tier name, price in µ$). None
    /// on every other request, including a "Free"-preference request that was still
    /// actually free — this exists specifically to surface the one moment billing
    /// silently kicks in, not to track billing state generally (coin_balance_micro
    /// already does that).
    tier_auto_selected: Option<(String, i64)>,
    /// µ$ one part of a tutorial costs to read, from each paid response's
    /// `X-Digest-Part-Price` (relay `digest.ts`, 2026-12-10). None = not seen yet; the panel
    /// then shows its own constant.
    digest_part_price: Option<i64>,
    /// µ$ a minute of tutorial video costs, from each paid response's `X-Video-Minute-Price`
    /// (relay `video.ts`, 2026-12-11). None = not seen yet; the panel shows its own constant.
    video_minute_price: Option<i64>,
    /// A tutorial digest's prices by size, from `X-Digest-Prices` (relay `digest.ts`, 2026-12-12).
    digest_prices: Option<DigestPrices>,
    /// µ$ the last page digest was charged (`X-Digest-Charged`), taken once by the panel.
    digest_charged: Option<i64>,
}

/// What a tutorial digest costs by its size (relay `digest.ts`): µ$ for small, medium and large,
/// and the estimated input tokens up to which small and medium run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DigestPrices {
    pub micro: [i64; 3],
    pub edges: (usize, usize),
}

impl DigestPrices {
    /// `"60000,90000,120000;12000,24000"`, as the relay sends it.
    pub fn parse(s: &str) -> Option<Self> {
        let (prices, edges) = s.split_once(';')?;
        let p: Vec<i64> = prices.split(',').map(|v| v.trim().parse().ok()).collect::<Option<_>>()?;
        let e: Vec<usize> = edges.split(',').map(|v| v.trim().parse().ok()).collect::<Option<_>>()?;
        match (p.as_slice(), e.as_slice()) {
            (&[a, b, c], &[x, y]) if a >= 0 && a <= b && b <= c && x <= y => Some(Self { micro: [a, b, c], edges: (x, y) }),
            _ => None,
        }
    }
}

pub struct ManagedClient {
    client: Client,
    pub supabase_url: String,
    pub anon_key: String,
    pub model: String,
    pub tier: String, // "speed" | "regular" | "smart" — sent to the relay on paid requests
    pub session: Option<SupabaseSession>,
    session_path: Option<PathBuf>,
    /// All cached per-account values — see AccountState's doc comment for why this is
    /// one mutex and must stay that way. Shared with `fork`s, so a balance a tutorial part's
    /// answer carries reaches the router's client.
    account: std::sync::Arc<parking_lot::Mutex<AccountState>>,
    /// H1 switch, set by the router from `Config::expected_result` (see `prompts::system_prompt`).
    pub(crate) expected_result: bool,
}

impl ManagedClient {
    /// A copy for one forced tool call made without the router's lock (`router::ToolCaller`).
    /// It shares the account state, and carries the session as it is now: call `ensure_token`
    /// on the router's client first, because a refresh in the copy would rotate the refresh
    /// token under the router's copy, which would then hold a spent one.
    pub(crate) fn fork(&self) -> Self {
        Self {
            client: self.client.clone(),
            supabase_url: self.supabase_url.clone(),
            anon_key: self.anon_key.clone(),
            model: self.model.clone(),
            tier: self.tier.clone(),
            session: self.session.clone(),
            session_path: None,
            account: self.account.clone(),
            expected_result: self.expected_result,
        }
    }

    pub fn new(
        supabase_url: String,
        anon_key: String,
        model: String,
        tier: String,
        session_path: Option<PathBuf>,
        timeout_sec: u64,
    ) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_sec))
            .build()?;

        let session = session_path.as_deref().and_then(load_session);

        Ok(Self {
            client,
            supabase_url,
            anon_key,
            model,
            tier,
            session,
            session_path,
            account: Default::default(),
            expected_result: false,
        })
    }

    /// (tier name, price in µ$) if the request that just completed billed real coins
    /// despite a "Free" quality-tier preference — see the field's doc comment. Cleared
    /// (returns None) on every other request, so lib.rs can check this once per call
    /// without separately tracking "did this change since last time."
    pub fn take_tier_auto_selected(&self) -> Option<(String, i64)> {
        self.account.lock().tier_auto_selected.take()
    }

    /// Wipe every cached per-ACCOUNT value back to "unknown". Must be called whenever
    /// the session stops belonging to the same account (sign-out → fresh anonymous
    /// session). Audit 2026-07-12 (F1): clear_managed_session used to drop only the
    /// session token, so `coin_balance_micro` survived a sign-out — the next request
    /// (running as the fresh anon user, whose relay response carries no X-Coin-Balance
    /// header to overwrite it) re-emitted the PREVIOUS account's coin balance, and the
    /// frontend's coin_balance_update listener dutifully flipped the UI back to "paid"
    /// showing the old account's coins. Token *refresh* for the same account must NOT
    /// call this (nothing about the account changed; wiping would just blank the UI
    /// until the next request re-populates). One Default assignment — a field added to
    /// AccountState is reset here automatically, no per-field line to forget.
    pub fn reset_account_state(&self) {
        *self.account.lock() = AccountState::default();
    }

    pub fn free_remaining(&self) -> Option<u32> {
        self.account.lock().free_remaining
    }

    /// µ$ coin balance reported by the relay on the last paid request (None if
    /// no paid request has run this session).
    pub fn coin_balance_micro(&self) -> Option<i64> {
        self.account.lock().coin_balance_micro
    }

    pub fn digest_part_price_micro(&self) -> Option<i64> {
        self.account.lock().digest_part_price
    }

    pub fn billing_paid(&self) -> Option<bool> {
        self.account.lock().billing_paid
    }

    pub fn video_minute_price_micro(&self) -> Option<i64> {
        self.account.lock().video_minute_price
    }

    pub fn digest_prices(&self) -> Option<DigestPrices> {
        self.account.lock().digest_prices
    }

    /// µ$ the last page digest was charged, once.
    pub fn take_digest_charged(&self) -> Option<i64> {
        self.account.lock().digest_charged.take()
    }

    /// Opens an upload of a tutorial video for Gemini to watch (relay `handleVideoUpload`,
    /// 2026-12-11): the relay asks Google with its key and returns where to send the bytes, with
    /// no key, and the file's uri to name in the digest request. `seconds` is the stretch to be
    /// watched, for the relay to check the coins first. An error is a code (`video_mainland`,
    /// `insufficient_coins`, `video_unavailable`, ...) or a sentence. Neither address is logged.
    pub async fn video_upload(&self, bytes: usize, mime: &str, seconds: u64) -> Result<(String, String)> {
        let body = self
            .post_relay(&json!({"video_upload": {"bytes": bytes, "mime": mime, "seconds": seconds}}), false)
            .await?;
        let url = body["upload_url"].as_str().ok_or_else(|| anyhow!("video_unavailable"))?;
        let uri = body["uri"].as_str().ok_or_else(|| anyhow!("video_unavailable"))?;
        Ok((url.to_string(), uri.to_string()))
    }

    /// Record the billing tier the relay reported ("paid" ⇒ paid, anything else ⇒ free).
    /// Called from the balance GET and inferred from each relay response's headers.
    pub fn set_billing_tier(&self, tier: &str) {
        self.account.lock().billing_paid = Some(tier == "paid");
    }

    /// The concrete model the relay routed to on the most recent request.
    pub fn last_routed_model(&self) -> Option<String> {
        self.account.lock().last_model.clone()
    }

    pub async fn ensure_token(&mut self) -> Result<()> {
        match &self.session {
            Some(s) if !s.is_expired() => return Ok(()),
            Some(s) => {
                let refresh_token = s.refresh_token.clone();
                match refresh_session(&self.supabase_url, &self.anon_key, &refresh_token).await {
                    Ok(new_session) => {
                        if let Some(ref path) = self.session_path {
                            save_session(path, &new_session);
                        }
                        self.session = Some(new_session);
                        return Ok(());
                    }
                    Err(e) => {
                        log::warn!("Session refresh failed ({e}), signing in fresh");
                    }
                }
            }
            None => {}
        }
        let new_session = sign_in_anonymously(&self.supabase_url, &self.anon_key).await?;
        if let Some(ref path) = self.session_path {
            save_session(path, &new_session);
        }
        self.session = Some(new_session);
        Ok(())
    }

    pub async fn send_message(
        &self,
        messages: Vec<Value>,
        // (delta, steps_seen) — see streaming::count_streamed_steps.
        on_chunk: &mut impl FnMut(&str, usize),
    ) -> Result<(NavigateStepResponse, u64, u64)> {
        let mut tool = navigate_step_tool();
        if self.expected_result {
            add_expected_result(&mut tool);
        }
        let payload = json!({
            "model": self.model,
            // Paid-tier hint. The relay ignores it for free users (tier='free' in
            // their profile) and uses it to pick the model + price for paid users.
            "tier": self.tier,
            "max_tokens": 1024,
            "messages": messages,
            "tools": [tool],
            "tool_choice": {"type": "function", "function": {"name": "navigate_step"}},
        });
        let body = self.post_relay(&payload, false).await?;
        let is_responses_shape = body.get("output").is_some();
        let (in_tokens, out_tokens) = log_usage(&body, is_responses_shape);
        let nav_response = navigate_response(&body, is_responses_shape)?;

        // Emit the first instruction as a single chunk (managed tier is non-streaming).
        if let Some(step) = nav_response.steps.first() {
            on_chunk(&step.instruction, nav_response.steps.len().max(1));
        }

        Ok((nav_response, in_tokens, out_tokens))
    }

    /// One forced tool call that is not a guidance step -- the tutorial digest
    /// (navisual-internal docs/tutorial-input-plan.md 3.2). The relay forwards the client's tool
    /// definition as it is and bills any parseable tool call as one request at the tier's
    /// price, so a new kind of request needs no relay change. Returns the tool's arguments.
    /// `tier` overrides the session's paid tier, and the relay bills the tier named: a Smart
    /// session digests on Regular (`tutorial::digest_tier`).
    pub async fn send_tool_call(
        &self,
        messages: Vec<Value>,
        tool: Value,
        max_tokens: u32,
        tier: Option<&str>,
    ) -> Result<(Value, u64, u64)> {
        let name = tool["function"]["name"].as_str().unwrap_or_default().to_string();
        // A digest of a video's frames says how long the video is, for the relay to charge its
        // minutes (`tutorial::video_tool`); it rides on the tool here and goes on the request.
        let mut tool = tool;
        let video_seconds = tool.as_object_mut().and_then(|t| t.remove("video_seconds"));
        // A page digest's estimated size and the page's host, likewise (`tutorial::sized_tool`):
        // the relay charges by size, and our own guides free (relay `digest.ts`).
        let digest_size = tool.as_object_mut().and_then(|t| t.remove("digest_size"));
        let digest_source = tool.as_object_mut().and_then(|t| t.remove("digest_source"));
        // A video watched, a narration written down or a tutorial read can take the relay its
        // whole 140 s (Gemini on 15 minutes; omni-flash on a long part), past the usual timeout.
        let long = name == "tutorial_digest"
            || name == "transcript"
            || messages
                .iter()
                .any(|m| m["content"].as_array().is_some_and(|a| a.iter().any(|p| p["type"] == "file_data")));
        let mut payload = json!({
            "model": self.model,
            "tier": tier.unwrap_or(&self.tier),
            "max_tokens": max_tokens,
            "messages": messages,
            "tools": [tool],
            "tool_choice": {"type": "function", "function": {"name": name}},
        });
        if let Some(v) = video_seconds {
            payload["video_seconds"] = v;
        }
        if let Some(v) = digest_size {
            payload["digest_size"] = v;
        }
        if let Some(v) = digest_source {
            payload["digest_source"] = v;
        }
        let body = self.post_relay(&payload, long).await?;
        let is_responses_shape = body.get("output").is_some();
        let (in_tokens, out_tokens) = log_usage(&body, is_responses_shape);
        let args = tool_arguments(&body, is_responses_shape).ok_or_else(|| {
            log::warn!("[managed] {name}: no readable tool call: {}", body.to_string().chars().take(800).collect::<String>());
            anyhow!("The model returned an unreadable response. Please try again.")
        })?;
        Ok((args, in_tokens, out_tokens))
    }

    /// Send a payload to the relay and return the answer's JSON body: the session token, the
    /// device and version headers, the three kinds of 402, a relay or upstream failure turned
    /// into a sentence a user can act on, and the balance headers read into the account.
    async fn post_relay(&self, payload: &Value, long: bool) -> Result<Value> {
        let access_token = self
            .session
            .as_ref()
            .map(|s| s.access_token.clone())
            .ok_or_else(|| anyhow!("no active Supabase session"))?;

        let relay_url = format!("{}/functions/v1/relay", self.supabase_url);
        let mut req = self
            .client
            .post(&relay_url)
            .header("Authorization", format!("Bearer {}", access_token));
        // Per-device free-quota key (see server::device_hash). The relay enforces
        // the 50-request free cap on this so re-anonymizing can't reset to a fresh
        // 50; absent (old client / unreadable) → relay falls back to per-user.
        if let Some(dh) = crate::server::device_hash() {
            req = req.header("X-Device-Hash", dh);
        }
        // Presence-only signal for the relay's dual-provider OpenAI dispatch
        // (relay/index.ts, callProviderForClient) — this client understands
        // /v1/responses' shape (see the branch below), so route OpenAI calls
        // there instead of the reasoning_effort:'none' Chat Completions path.
        // Never a version *comparison* on either side — any client old enough
        // to lack this line never sends the header at all, which the relay
        // reads as "old" unambiguously. Bump only if this contract changes.
        req = req.header("X-App-Version", env!("CARGO_PKG_VERSION"));
        if long {
            req = req.timeout(Duration::from_secs(160));
        }
        // A send-level failure -- the relay could not be REACHED at all: offline,
        // DNS, TLS, Supabase itself down. It never reaches the 5xx branch below,
        // because there is no response to read a status from, so it used to
        // propagate the raw reqwest error straight into the conversation: a
        // sentence naming supabase.co, a vendor the user has no relationship with
        // and that this product never mentions anywhere else.
        //
        // That is the same mistake the 5xx branch already fixed once, a few lines
        // below, for the same reason (v0.7.20: a 502 dumped its whole HTML error
        // page into the chat). A hard outage was getting WORSE treatment than a
        // 5xx purely because it died earlier in the function.
        //
        // It also lands at the worst possible moment. Managed is the DEFAULT
        // provider, so this is a first-run experience: the user has typed one task
        // and the only thing on screen is a DNS error. Naming the two ways out is
        // the whole point -- both work right now, and neither is discoverable from
        // an error string. The detail stays in the log, where it is diagnosable.
        let resp = match req.json(payload).send().await {
            Ok(r) => r,
            Err(e) => {
                log::warn!("[managed] relay request failed to send: {e}");
                bail!("Navisual server is temporarily unavailable. Retry later or switch to your own API key or Ollama in Settings → Provider.");
            }
        };

        let status = resp.status();

        // The relay returns 402 for three distinct reasons — free requests used up
        // (free_trial_exhausted), a paid tier selected without enough coins
        // (insufficient_coins), or the per-IP new-device velocity gate refusing a
        // brand-new device an allowance (free_velocity_blocked — anti-abuse, NOT
        // real usage). Treating every 402 as free_trial_exhausted (as this used
        // to) showed the wrong message for the other two cases — read the body's
        // `error` field instead of trusting the status code alone. The velocity
        // case passes the relay's own message text through verbatim (it explains
        // the situation better than any fixed client string could, and lib.rs
        // surfaces unrecognized error strings as-is), rather than triggering the
        // "free trial used" modal for a user who never received any free requests.
        if status.as_u16() == 402 {
            let body_text = resp.text().await.unwrap_or_default();
            let body: Option<serde_json::Value> = serde_json::from_str(&body_text).ok();
            let err_code = body
                .as_ref()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()))
                .unwrap_or_default()
                .to_string();
            match err_code.as_str() {
                "insufficient_coins" => bail!("insufficient_coins"),
                "free_velocity_blocked" => {
                    let msg = body
                        .as_ref()
                        .and_then(|v| v.get("message").and_then(|m| m.as_str()))
                        .unwrap_or(
                            "The free tier is temporarily unavailable on this device. \
                             Please try again later, or purchase coins to continue.",
                        )
                        .to_string();
                    bail!("{msg}");
                }
                _ => bail!("free_trial_exhausted"),
            }
        }

        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            // The relay's video refusals are codes the tutorial code acts on (`video_mainland`:
            // read the frames instead) and the panel translates (relay `video.ts`).
            if let Some(code) = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .filter(|c| c.starts_with("video_"))
            {
                log::warn!("[managed] relay {status}: {code}");
                bail!("{code}");
            }
            // Always logged: a relay failure otherwise left NO trace on disk at all —
            // it went straight to the conversation and nowhere else, so a report of one
            // could not be checked against anything afterwards.
            log::warn!(
                "[managed] relay {status} — body: {}",
                text.chars().take(500).collect::<String>()
            );
            if status.is_server_error() {
                // A gateway error is upstream and transient, and its body is an HTML
                // error PAGE. Dumping that page into the conversation (live 2026-09-07:
                // a full 502 document, tags and all) tells the user nothing they can act
                // on and buries the one useful fact, which is "try again".
                bail!(
                    "The Navisual relay is temporarily unavailable ({}). This is on our side and usually clears in a moment — please try again.",
                    status.as_u16()
                );
            }
            // 4xx bodies are our own JSON and carry something actionable, so they are
            // kept — bounded, since an unbounded body is what made 5xx unreadable.
            bail!(
                "relay error ({}): {}",
                status,
                text.chars().take(300).collect::<String>()
            );
        }

        // Capture balance headers before consuming the response body.
        // Free tier → X-Free-Remaining; paid tier → X-Coin-Balance (µ$).
        let remaining = resp
            .headers()
            .get("x-free-remaining")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok());

        let coin_balance = resp
            .headers()
            .get("x-coin-balance")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());

        // Only present when this request billed real coins despite a "Free"
        // preference (see the tier_auto_selected field doc comment). Always
        // overwritten (not just set-if-present) so a request that DIDN'T trigger
        // this correctly clears out a stale value from an earlier one, rather than
        // take_tier_auto_selected() picking up something that already happened.
        let auto_tier = resp
            .headers()
            .get("x-tier-auto-selected")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let auto_tier_price = resp
            .headers()
            .get("x-tier-auto-selected-price")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        let digest_price = resp
            .headers()
            .get("x-digest-part-price")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        let video_price = resp
            .headers()
            .get("x-video-minute-price")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        let digest_prices = resp.headers().get("x-digest-prices").and_then(|v| v.to_str().ok()).and_then(DigestPrices::parse);
        let digest_charged = resp
            .headers()
            .get("x-digest-charged")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok());
        if let Some(c) = digest_charged {
            log::info!("[managed] the tutorial digest was charged {} µ$", c);
        }

        {
            let mut acct = self.account.lock();
            if let Some(r) = remaining {
                acct.free_remaining = Some(r);
            }
            if let Some(c) = coin_balance {
                acct.coin_balance_micro = Some(c);
            }
            if let Some(p) = digest_price {
                acct.digest_part_price = Some(p);
            }
            if let Some(p) = video_price {
                acct.video_minute_price = Some(p);
            }
            if let Some(p) = digest_prices {
                acct.digest_prices = Some(p);
            }
            if digest_charged.is_some() {
                acct.digest_charged = digest_charged;
            }
            // The two balance headers are mutually exclusive per relay branch: handleFree
            // sends X-Free-Remaining, handlePaid sends X-Coin-Balance. Use whichever
            // appeared to keep the billing tier fresh per request. No current reader (see
            // the field's doc comment) — kept written for a future feature.
            if remaining.is_some() {
                acct.billing_paid = Some(false);
            } else if coin_balance.is_some() {
                acct.billing_paid = Some(true);
            }
            acct.tier_auto_selected = match (auto_tier, auto_tier_price) {
                (Some(t), Some(p)) => Some((t, p)),
                _ => None,
            };
        }

        let body: Value = resp.json().await?;

        // The relay always picks the real model server-side (Gemini/Qwen for free,
        // tier-based for paid) and echoes it back in the response body — that's the
        // only meaningful signal here. `self.model` (sent as `payload.model`) is
        // NOT what actually gets requested from any upstream: the relay overwrites
        // it unconditionally on every path, so logging it as "requested=" would
        // just be restating whatever's in `managed_model` config, not what
        // happened. Record only what's real, for the UI/feedback/debug drawer.
        let routed = body["model"].as_str().map(str::to_string);
        log::info!("[managed] routed={routed:?}");
        self.account.lock().last_model = routed;
        Ok(body)
    }
}

/// The tool call's arguments, from either answer shape: `/v1/responses` (an `output` item of
/// type `function_call`) or Chat Completions (`tool_calls`). A model that wrote the JSON as plain
/// text instead (Gemini's OpenAI-compat shim, see `navigate_response`) is read from `content`,
/// a markdown fence stripped.
fn tool_arguments(body: &Value, is_responses_shape: bool) -> Option<Value> {
    let text = if is_responses_shape {
        body["output"]
            .as_array()?
            .iter()
            .find(|item| item["type"] == "function_call")?["arguments"]
            .as_str()?
            .to_string()
    } else {
        let message = &body["choices"][0]["message"];
        match message["tool_calls"][0]["function"]["arguments"].as_str() {
            Some(a) => a.to_string(),
            None => {
                let c = message["content"].as_str()?.trim();
                let c = c.strip_prefix("```json").or_else(|| c.strip_prefix("```")).unwrap_or(c);
                c.strip_suffix("```").unwrap_or(c).trim().to_string()
            }
        }
    };
    serde_json::from_str::<Value>(&text).ok().filter(Value::is_object)
}

/// Token counts from either answer shape, logged with what the provider says it cached.
fn log_usage(body: &Value, is_responses_shape: bool) -> (u64, u64) {
    // Token usage. The relay forwards the upstream body verbatim; field names
    // differ by shape (Chat Completions: prompt_tokens/completion_tokens;
    // Responses: input_tokens/output_tokens) — read the debug meta shows real
    // counts instead of a misleading "0 in · 0 out". (Managed rows are still
    // filtered out of the BYOK token table by provider name, so this never
    // affects billing.)
    let (in_tokens, out_tokens, cached) = if is_responses_shape {
        let u = &body["usage"];
        (
            u["input_tokens"].as_u64().unwrap_or(0),
            u["output_tokens"].as_u64().unwrap_or(0),
            u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        )
    } else {
        let u = &body["usage"];
        (
            u["prompt_tokens"].as_u64().unwrap_or(0),
            u["completion_tokens"].as_u64().unwrap_or(0),
            u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        )
    };
    // Automatic prompt caching (OpenAI-compat providers discount an identical prefix —
    // ours is the constant SYSTEM_PROMPT, which sits first). Nothing here *requests*
    // caching; this only reveals whether we are already getting it for free, which is
    // the question that decides whether explicit caching is worth wiring. Input
    // dominates this workload (measured 6203 in / 167 out), so the answer matters.
    //
    // ABSENT AND ZERO ARE DIFFERENT ANSWERS, and this used to print both as `cached=0`.
    // The raw dumps below (2026-09-08 through 09-11) show this upstream returning only
    // {completion_tokens, prompt_tokens, total_tokens} -- no `prompt_tokens_details` at
    // all -- so every `cached=0` was really "not reported". Reading 111 of those as "the
    // cache is dead" is what sent a 2026-09-19 investigation after the conversation
    // window, which turned out to be innocent.
    let reported = body["usage"].get("prompt_tokens_details").is_some();
    if let Some(pct) = (cached * 100).checked_div(in_tokens) {
        log::info!(
            "[tokens] in={in_tokens} out={out_tokens} cached={} ({pct}% of input)",
            if reported {
                cached.to_string()
            } else {
                "not reported".to_string()
            },
        );
    }
    // `cached == 0` is ambiguous: the upstream may not be caching, OR it may be caching and
    // simply not reporting it under the field name this shape uses. Dump the raw usage
    // object once per process so the real field names are on record; the answer decides
    // whether a real chunk of request cost is already being discounted invisibly.
    if !reported {
        static DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            log::info!("[tokens] raw usage object (once): {}", body["usage"]);
        }
    }

    (in_tokens, out_tokens)
}

/// The `navigate_step` answer. Dual-provider (2026-08-19): the relay routes OpenAI calls to
/// either /v1/chat/completions (old, unchanged) or /v1/responses (new -- real reasoning +
/// tool-calling) depending on whether THIS request carried X-App-Version -- but Gemini/Qwen
/// cross-provider fallback means either shape can legitimately answer any given call regardless
/// of which path was requested, so the callers detect the shape from the body itself rather than
/// assuming. See relay/index.ts's callProviderForClient (model-comparison.md, 2026-08-19).
fn navigate_response(body: &Value, is_responses_shape: bool) -> Result<NavigateStepResponse> {
    let nav_response: NavigateStepResponse = if is_responses_shape {
        // /v1/responses shape — output[] of typed items, one of which is
        // the function_call (forced via tool_choice, so exactly one).
        // No leaked-plain-text recovery path here: that failure mode
        // (a model answering outside the tool-call channel) was specific
        // to Gemini's OpenAI-compat tool_choice handling, not something
        // observed on this native OpenAI endpoint.
        let output = body["output"].as_array().cloned().unwrap_or_default();
        let call = output.iter().find(|item| item["type"] == "function_call");
        let arguments = call
            .and_then(|c| c["arguments"].as_str())
            .ok_or_else(|| anyhow!("Responses API returned no function_call in output"))?;
        serde_json::from_str(arguments).map_err(|e| {
            log::warn!("[managed] responses-api navigate_step parse error: {e}\njson: {arguments}");
            anyhow!("The model returned an unreadable response. Please try again.")
        })?
    } else {
        let message = &body["choices"][0]["message"];
        match message["tool_calls"][0]["function"]["arguments"].as_str() {
            // Free models occasionally emit malformed tool args (leaked </think>,
            // whitespace runaway → truncated JSON). Surface a friendly retry, keep
            // the detail in the log.
            Some(json_str) => serde_json::from_str(json_str).map_err(|e| {
                log::warn!("[managed] navigate_step parse error: {e}\njson: {json_str}");
                anyhow!("The free model returned an unreadable response. Please try again.")
            })?,
            // No tool call at all. Two distinct causes share this branch: (a) weak free
            // models answering a greeting/general question ("hi", "what can you do?") as
            // plain text, and (b) a capable model (observed 2026-07-04: gemini-3.5-flash on
            // the paid relay path) answering with a fully-formed navigate_step JSON blob —
            // just never through the tool-call channel, because the relay forwards the
            // client's OpenAI-style forced tool_choice unchanged to Gemini's OpenAI-compat
            // endpoint, which doesn't reliably honour that specific "force this named
            // function" shape (`navisual-internal/supabase/functions/relay/index.ts`
            // `callProvider` — only `max_tokens` is translated per-provider, `tool_choice`
            // is not). Try to recover (b) before falling back to (a)'s raw-text treatment.
            None => {
                let content = message["content"].as_str().unwrap_or("").trim();
                if content.is_empty() {
                    log::warn!(
                        "[managed] no tool_calls and no content: {}",
                        serde_json::to_string(&body).unwrap_or_default()
                    );
                    return Err(anyhow!(
                        "The free model returned an unreadable response. Please try again."
                    ));
                }
                if let Some(recovered) = try_recover_leaked_json(content) {
                    log::info!(
                        "[managed] no tool_call, but content parsed as valid navigate_step JSON ({} step(s)) — recovered",
                        recovered.steps.len()
                    );
                    recovered
                } else if looks_like_leaked_pseudocall(content) {
                    // It's a leaked tool call we couldn't parse — never dump the raw
                    // `default_api:navigate_step{…}` blob at the user as an instruction.
                    log::warn!(
                        "[managed] leaked tool-call blob could not be recovered; asking for retry: {content}"
                    );
                    return Err(anyhow!(
                        "The model returned a malformed response. Please try again."
                    ));
                } else {
                    log::info!("[managed] no tool_call; surfacing plain message as a reply");
                    NavigateStepResponse {
                        goal: String::new(),
                        plan_outline: Vec::new(),
        keep: Vec::new(),
        app_note: String::new(),
                        plan_completed_count: None,
                        tutorial_step: None,
                        steps: vec![GuidanceStep {
                            instruction: content.to_string(),
                            target_text: None,
                            target_role: None,
                            target_region: None,
                            target_nearby_text: None,
                            clipboard: None,
                            checkpoint: true,
                            target_bbox: None,
                            target_element_id: None,
                            expected_result: None,
                        }],
                        state_summary: String::new(),
                        needs_input: true,
                        suggested_tasks: Vec::new(),
                    }
                }
            }
        }
    };

    Ok(nav_response)
}

/// Recover a `navigate_step` response when the model answered with well-formed JSON as plain
/// assistant text instead of using the tool-call channel (see the `None =>` arm above for why
/// this happens). Strips a markdown code fence if the model wrapped it (observed: ` ```json …
/// ``` `), then attempts a strict parse. Rejects a degenerate parse (empty steps / blank
/// instruction) as not a real recovery. `None` on any failure — the caller falls through to
/// treating `content` as a plain conversational reply; this is a strict improvement, never a
/// new failure mode.
fn try_recover_leaked_json(content: &str) -> Option<NavigateStepResponse> {
    let trimmed = content.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let unfenced = unfenced
        .strip_suffix("```")
        .map(str::trim_end)
        .unwrap_or(unfenced);
    if let Ok(parsed) = serde_json::from_str::<NavigateStepResponse>(unfenced) {
        let has_real_instruction = parsed
            .steps
            .first()
            .is_some_and(|s| !s.instruction.trim().is_empty());
        if has_real_instruction {
            return Some(parsed);
        }
    }
    // Second chance: Gemini/Google models sometimes render the tool call as UNQUOTED pseudo-JSON
    // text (`default_api:navigate_step{needs_input:false,steps:[{instruction:…,target_text:Rotate}]}`)
    // — not valid JSON (unquoted keys AND unquoted free-text values with embedded commas/colons)
    // so the strict parse above can't touch it. Live 2026-07-24: gemini-3.5-flash on the managed
    // Regular tier leaked exactly this on a Blender task, dumping the raw blob as the instruction.
    recover_leaked_pseudocall(content)
}

/// Does `content` look like a leaked `navigate_step` tool call rendered as plain text (rather than
/// a genuine conversational reply)? Covers Gemini's `default_api:navigate_step{…}` /
/// `default_api.navigate_step(…)` and a bare `navigate_step{…}`/`navigate_step(…)`.
fn looks_like_leaked_pseudocall(content: &str) -> bool {
    content.contains("navigate_step{")
        || content.contains("navigate_step(")
        || content.contains("default_api:navigate_step")
        || content.contains("default_api.navigate_step")
}

/// Grab the value after `key` up to the earliest of `boundaries` (or end of string), trimming
/// surrounding whitespace and quotes. Lets us pull fields out of the unquoted pseudo-JSON leak
/// where a value (the instruction) can itself contain commas, colons and brackets — so we rely on
/// the schema's fixed field ORDER (the next key marks the end) rather than JSON structure.
fn field_after<'a>(content: &'a str, key: &str, boundaries: &[&str]) -> Option<&'a str> {
    let start = content.find(key)? + key.len();
    let rest = &content[start..];
    let end = boundaries
        .iter()
        .filter_map(|b| rest.find(b))
        .min()
        .unwrap_or(rest.len());
    let v = rest[..end]
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    (!v.is_empty()).then_some(v)
}

/// Best-effort recovery of the fields we actually need (instruction, target_text, target_bbox,
/// state_summary) from the unquoted pseudo-JSON leak. Strict-or-fall-through: returns `None` on
/// any failure, so it never manufactures a worse outcome than the plain-text fallback. The caller
/// treats a `None` here (when the content still *looks* like a leaked call) as a retry rather than
/// dumping the raw blob at the user.
fn recover_leaked_pseudocall(content: &str) -> Option<NavigateStepResponse> {
    if !looks_like_leaked_pseudocall(content) {
        return None;
    }
    let instruction = field_after(
        content,
        "instruction:",
        &[
            // Deliberately kept after `overlay_type` was retired from the schema
            // (2026-09-11). This list is not a schema -- it is the set of strings that
            // can terminate a leaked `instruction:` value. Models still emit the field
            // from cached prompts and from older turns in the conversation window, and
            // dropping the marker would swallow the rest of the blob into the
            // instruction text.
            ",overlay_type:",
            ",target_bbox:",
            ",target_role:",
            ",target_text:",
            ",target_region:",
            ",target_nearby_text:",
            ",clipboard:",
            ",checkpoint:",
            "}",
            "]",
        ],
    )?
    .to_string();
    let target_text = field_after(content, "target_text:", &["}", "]", ","]).map(str::to_string);
    let target_bbox = regex::Regex::new(
        r"target_bbox\s*[:=]\s*\[\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\]",
    )
    .ok()
    .and_then(|re| {
        let caps = re.captures(content)?;
        let f = |i: usize| caps.get(i).and_then(|m| m.as_str().parse::<f64>().ok());
        Some([f(1)?, f(2)?, f(3)?, f(4)?])
    });
    let state_summary = field_after(content, "state_summary:", &[",steps:", ",needs_input:", "}"])
        .map(str::to_string)
        .unwrap_or_default();
    log::info!("[managed] recovered leaked default_api pseudo-call (target_text={target_text:?})");
    Some(NavigateStepResponse {
        goal: String::new(),
        plan_outline: Vec::new(),
            keep: Vec::new(),
            app_note: String::new(),
        plan_completed_count: None,
        tutorial_step: None,
        steps: vec![GuidanceStep {
            instruction,
            target_text,
            target_role: None,
            target_region: None,
            target_nearby_text: None,
            clipboard: None,
            checkpoint: true,
            target_bbox,
            target_element_id: None,
            expected_result: None,
        }],
        state_summary,
        needs_input: false,
        suggested_tasks: Vec::new(),
    })
}

pub fn build_messages(
    user_text: &str,
    screenshot_b64: Option<&str>,
    state_summary: Option<&str>,
    conversation_history: &[Message],
    expected_result: bool,
) -> Vec<Value> {
    let mut messages = Vec::new();

    // System prompt as a system role message (OpenAI format).
    messages.push(json!({"role": "system", "content": system_prompt(expected_result)}));

    for turn in conversation_history {
        let role = match turn.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "user",
        };
        messages.push(json!({"role": role, "content": turn.content}));
    }

    let mut content: Vec<Value> = Vec::new();

    if let Some(summary) = state_summary {
        content.push(json!({"type": "text", "text": format!("[Context] {}", summary)}));
    }

    if let Some(b64) = screenshot_b64 {
        content.push(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/jpeg;base64,{}", b64)}
        }));
    }

    content.push(json!({"type": "text", "text": user_text}));

    messages.push(json!({"role": "user", "content": content}));

    messages
}

pub(crate) fn navigate_step_tool() -> Value {
    json!({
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
                                },
                                "target_element_id": {
                                    "type": "integer",
                                    "description": "Id of the target element from the [Screen Elements] list in the message, when the target appears there. Only ids from the list — never invent one. Omit when the target is not listed or no list is present. Still fill target_text."
                                }
                            }
                        }
                    },
                    "goal": {"type": "string", "description": crate::ai::prompts::GOAL_FIELD},
                    "plan_outline": {
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": 8,
                        "description": crate::ai::prompts::PLAN_OUTLINE_FIELD
                    },
                    "plan_completed_count": {"type": "integer", "description": crate::ai::prompts::PLAN_COUNT_FIELD},
                    "tutorial_step": {"type": "integer", "description": crate::ai::prompts::TUTORIAL_STEP_FIELD},
                    "keep": {"type": "array", "items": {"type": "string"}, "description": crate::ai::prompts::KEEP_FIELD},
                    "app_note": {"type": "string", "description": crate::ai::prompts::APP_NOTE_FIELD},
                    "state_summary": {"type": "string", "description": crate::ai::prompts::STATE_SUMMARY_FIELD},
                    "needs_input": {"type": "boolean"},
                    "suggested_tasks": {
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": 3,
                        "description": "Up to 3 short next-task suggestions the user might ask for, ONLY when the current task looks complete or no task is in progress. Each under 80 characters, in the user's language. Omit mid-sequence."
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::try_recover_leaked_json;

    #[test]
    fn digest_prices_are_read_as_the_relay_sends_them() {
        use super::DigestPrices;
        assert_eq!(
            DigestPrices::parse("60000,90000,120000;12000,24000"),
            Some(DigestPrices { micro: [60_000, 90_000, 120_000], edges: (12_000, 24_000) })
        );
        assert_eq!(DigestPrices::parse("60000,90000;12000,24000"), None);
        assert_eq!(DigestPrices::parse("90000,60000,120000;12000,24000"), None, "out of order");
        assert_eq!(DigestPrices::parse("junk"), None);
    }

    #[test]
    fn recovers_fenced_json() {
        // The live 2026-07-04 case: gemini-3.5-flash answered with a fenced JSON blob
        // instead of a tool call.
        let content = "```json\n{ \"needs_input\": false, \"state_summary\": \"tour\", \"steps\": [ { \"checkpoint\": true, \"instruction\": \"Press Ctrl+B to open the sidebar.\", \"overlay_type\": \"none\" } ] }\n```";
        let recovered = try_recover_leaked_json(content).expect("should recover");
        assert_eq!(recovered.steps.len(), 1);
        assert_eq!(recovered.steps[0].instruction, "Press Ctrl+B to open the sidebar.");
        assert!(!recovered.needs_input);
    }

    #[test]
    fn recovers_unfenced_json() {
        let content = r#"{ "needs_input": false, "state_summary": "x", "steps": [ { "checkpoint": true, "instruction": "Click Save." } ] }"#;
        let recovered = try_recover_leaked_json(content).expect("should recover");
        assert_eq!(recovered.steps[0].instruction, "Click Save.");
    }

    #[test]
    fn rejects_plain_conversational_text() {
        // The original (a)-case this branch was written for: a genuine chit-chat reply
        // must NOT be treated as recoverable JSON — it isn't JSON at all.
        assert!(try_recover_leaked_json("Hi! I can help you navigate this app.").is_none());
    }

    #[test]
    fn rejects_degenerate_parse() {
        // Valid JSON, valid shape, but no real instruction — not a genuine recovery.
        let content = r#"{ "needs_input": true, "state_summary": "", "steps": [] }"#;
        assert!(try_recover_leaked_json(content).is_none());
        let blank_instruction =
            r#"{ "needs_input": false, "state_summary": "", "steps": [ { "checkpoint": true, "instruction": "   " } ] }"#;
        assert!(try_recover_leaked_json(blank_instruction).is_none());
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(try_recover_leaked_json("```json\n{ not valid json\n```").is_none());
    }

    #[test]
    fn recovers_gemini_default_api_pseudocall() {
        // The live 2026-07-24 case: gemini-3.5-flash (managed Regular) leaked the tool call as
        // UNQUOTED pseudo-JSON text on a Blender "rotate" task. Not valid JSON (unquoted keys AND
        // an unquoted free-text instruction with commas/periods) so only the pseudo-call path can
        // recover it. The answer was correct inside the blob.
        let content = "default_api:navigate_step{needs_input:false,state_summary:user wants to rotate the cube in Blender.,steps:[{checkpoint:true,instruction:Click the Rotate tool button on the left toolbar (the icon with a circular arrow) to activate the rotation gizmo. Alternatively, you can press the 'R' key on your keyboard.,overlay_type:circle,target_bbox:[214,5,245,26],target_role:button,target_text:Rotate}]}";
        let recovered = try_recover_leaked_json(content).expect("should recover pseudo-call");
        assert_eq!(recovered.steps.len(), 1);
        assert!(recovered.steps[0].instruction.starts_with("Click the Rotate tool button"));
        assert!(recovered.steps[0].instruction.contains("press the 'R' key"));
        assert_eq!(recovered.steps[0].target_text.as_deref(), Some("Rotate"));
        assert_eq!(recovered.steps[0].target_bbox, Some([214.0, 5.0, 245.0, 26.0]));
        assert!(!recovered.needs_input);
    }

    #[test]
    fn leaked_pseudocall_without_instruction_is_not_recovered() {
        // A leak-shaped blob with no usable instruction falls through (the caller then asks for a
        // retry rather than dumping it) — never a manufactured empty step.
        assert!(try_recover_leaked_json("default_api:navigate_step{needs_input:true,steps:[]}").is_none());
    }
}
