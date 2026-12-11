//! Per-model list pricing for the Settings → Usage **cost estimate**.
//!
//! USD per 1M tokens (input, output), from each provider's published list pricing
//! (see `navisual-internal/docs/model-comparison.csv`, May–Jun 2026). These are
//! ESTIMATES ONLY — they go stale when providers change pricing, so the UI shows a
//! "provider-set, subject to change" disclosure. Update this table as prices move.
//!
//! **Two things the flat (input, output) pair cannot express, handled upstream:**
//!
//! * **Cache tiers.** Anthropic bills input at three rates (uncached 1×, cache write
//!   1.25×, cache read 0.1×). `anthropic.rs` folds that into a *billing-equivalent*
//!   input count before it reaches here, so the flat rate lands correctly. No other
//!   provider currently exposes a cache split — and on the default path (Gemini via the
//!   relay) caching was measured as **not happening at all** (2026-08-13: no
//!   `cachedContentTokenCount` in the response), so input is paid at full rate.
//! * **Reasoning tokens.** Providers bill hidden reasoning as OUTPUT. `gemini.rs` adds
//!   `thoughtsTokenCount` to the output count — it was ~447 against 156 visible tokens on
//!   a measured request, so ignoring it under-reported output roughly 4×.

/// (input_per_1m, output_per_1m) USD for a known model, else None.
fn price_for(model: &str) -> Option<(f64, f64)> {
    let p = match model {
        // Anthropic
        m if m.starts_with("claude-haiku") => (1.0, 5.0),
        // Sonnet 5 (2026-08-16 refresh) is a real price CUT from Sonnet 4.6's 3.0/15.0 —
        // $2/$10 became Anthropic's PERMANENT rate 2026-08-10 (was introductory pricing
        // through 2026-08-31, a scheduled increase to 3.0/15.0 was cancelled). Kept as an
        // exact match, not a `starts_with`, because the OLD 4.6 rate must not silently apply
        // to a differently-priced new generation — see model-comparison.md's 2026-08-16
        // changelog for the source.
        "claude-sonnet-5" => (2.0, 10.0),
        "claude-sonnet-4-6" => (3.0, 15.0), // superseded; kept for historical logs
        m if m.starts_with("claude-opus") => (5.0, 25.0), // opus-5 same rate as opus-4-7
        // Gemini
        "gemini-2.5-flash-lite" => (0.10, 0.40),
        "gemini-2.5-flash" => (0.30, 2.50),
        // 1.50/9.00 per model-comparison.csv. Was (0.50, 3.00) — a third of list, which
        // under-reported the most likely BYOK Gemini model by 3x (caught 2026-08-13 when a
        // recomputed per-request cost came out LOWER despite measurably more tokens).
        // Cached input would be 0.15, but the default path is measurably not caching.
        "gemini-3.5-flash" | "gemini-3-flash-preview" => (1.50, 9.00),
        // Source: ai.google.dev/gemini-api/docs/pricing (screenshot-verified 2026-08-16,
        // the standard/non-batch tier — "our most cost-efficient GA model"). Output price
        // already includes thinking tokens per the page, unlike 3.5-flash above which needed
        // a separate reasoning-token add-on (see gemini.rs) — no such adjustment needed here.
        "gemini-3.5-flash-lite" => (0.30, 2.50),
        // ⚠️ PROMOTIONAL PRICING, ends 2026-12-31 — reverts to (1.50, 7.50) on 2027-01-01.
        // Half 3.5-flash's input and ~42% of its output while it lasts. Cached input 0.075
        // (0.15 after), though our ~2,924-token prefix is under Gemini's 4,096 cache minimum
        // so no discount applies today. Revisit this row before January 2027.
        // 3.8-flash is priced IDENTICALLY to 3.7 across every tier, same promo end date
        // (ai.google.dev/gemini-api/docs/pricing, checked 2026-09-06) — so on rates alone
        // there is no reason to prefer either. What differs is what they SPEND: 3.8 cannot
        // disable thinking ("minimal is not supported and returns an error"), and output
        // price includes thinking tokens, so its 3-4x larger completions are billed in
        // full. Measured over 25 real locates, that is ~33% more per median request and
        // ~51% more per mean request than 3.7 for the same work — a difference that lives
        // entirely in token COUNT, which is exactly why it needs a row here to be visible
        // at all. Without one this fell through to `None` and the Usage tab estimated
        // nothing. See model-comparison.md.
        "gemini-3.7-flash" | "gemini-3.8-flash" => (0.75, 3.75),
        m if m.starts_with("gemini-3.1-pro") || m.starts_with("gemini-3-pro") => (2.0, 12.0),
        // Gemini 4 Argon, Google's frontier model (GA on the API 2026-10-13): $2 / $10 through
        // 2026-11-30, then $4 / $20 from 2026-12-01 (ai.google.dev/gemini-api/docs/pricing,
        // checked 2026-10-16). Cached input $0.10 -> $0.20, implicit caching only; no free tier.
        // Thinking bills as output. $4 / $20 since 2026-12-01 (aistudio.google.com/docs/pricing,
        // read 2026-12-11). Deprecated: from 2026-12-15 its requests route to gemini-4-carbon at
        // Carbon's rates, which are the same (aistudio.google.com/docs/deprecations).
        "gemini-4-argon" => (4.0, 20.0),
        // Gemini 4 Neon and Carbon (aistudio.google.com/docs/pricing, read 2026-12-11): Neon GA
        // 2026-11-18, $3 / $15, cached $0.15; Carbon $4 / $20 (introductory $2 / $10 through
        // 2026-11-30), cached $0.20. Both paid-only, no free tier; thinking bills as output.
        "gemini-4-neon" => (3.0, 15.0),
        "gemini-4-carbon" => (4.0, 20.0),
        // Gemini 4 Hydrogen, the fast Gemini 4 model and Google's recommended upgrade from 3.8
        // Flash (released 2026-11-12): $1.50 / $7.50 flat across the 1M context
        // (blog.google "Introducing Gemini 4 Hydrogen", read 2026-11-23; the Developer API
        // pricing page could not be fetched). Thinking bills as output, as on every Gemini row.
        // Same list price as 3.8 Flash's standard rate from 2027-01-01.
        "gemini-4-hydrogen" => (1.50, 7.50),
        // OpenAI — GPT-6 (2026-10-11): Luna 6 for Speed and Sol 6.1 for Smart are the
        // founder's picks for L1; Astra is the top of the line. List prices from
        // developers.openai.com/api/docs/models/compare. Cached input is a tenth of these and
        // a cache write 1.25x; like every OpenAI row, input is counted here at the full rate.
        "gpt-6-luna" => (0.10, 0.50),
        "gpt-6.1-sol" => (2.0, 10.0),
        "gpt-6-sol" => (2.0, 10.0), // superseded by gpt-6.1-sol, same price
        "gpt-6-astra" => (10.0, 50.0),
        // OpenAI — 5.6 family (2026-08-16 refresh) replaces 5.4/5.5, ~86% cheaper at the
        // fast tier (Luna vs old 5.4-mini's 0.75/4.50). Old rows kept for historical logs.
        "gpt-5.6-luna" => (0.10, 0.60),  // superseded by gpt-6-luna
        "gpt-5.6-terra" => (2.50, 15.0), // superseded by gpt-6.1-sol
        "gpt-5.6-sol" => (5.0, 30.0),    // superseded by the GPT-6 rows above
        "gpt-5.4-mini" => (0.75, 4.50), // superseded by gpt-5.6-luna
        "gpt-5.4" => (2.50, 15.0),      // superseded by gpt-5.6-terra
        "gpt-5.5" => (5.0, 30.0),       // superseded by gpt-5.6-sol
        // DeepSeek (api-docs.deepseek.com/quick_start/pricing, read 2026-11-03). These are
        // the PEAK rates, 01:00-04:00 and 06:00-10:00 UTC on Chinese working days; every
        // other hour is half price, so for most users outside China these rows over-state by
        // about 2x. Flash (V4.1) reads images; the retired Flash names are served by it at its
        // price. Pro is text-only. Until 2026-11 the rows read (0.14, 0.28) and (0.435, 0.87).
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp" => (0.30, 1.20),
        "deepseek-v4-pro" => (1.32, 3.96),
        // Qwen — 3.8/3.7 (2026-08-16 refresh) supersede 3.6; 3.8-max is the first -max
        // generation that's natively vision-capable, 3.7-flash is the cheapest vision pick
        // in the whole table.
        "qwen3.8-max" => (2.00, 6.00),
        "qwen3.7-flash" => (0.03, 0.13),
        // 2026-11-20 China-roster pass (model-comparison.md). qwen4-max at QwenCloud's USD
        // rate; DashScope Beijing bills CNY 10 / 30, about the same. qwen3.7-plus and
        // qwen3.8-omni-flash from Beijing's CNY list (2 / 8 and 0.8 / 2.7) at ~7.1 CNY to the
        // dollar. Kimi K3 is served through DashScope Beijing, CNY 20 / 100, thinking only.
        "qwen4-max" => (1.50, 4.50),
        "qwen3.7-plus" => (0.28, 1.13),
        "qwen3.8-omni-flash" => (0.11, 0.38),
        "kimi-k3" | "kimi/kimi-k3" => (2.82, 14.10),
        "qwen3.6-plus" => (0.16, 2.87),  // superseded by qwen3.8-max
        "qwen3.6-flash" => (0.10, 1.00), // superseded by qwen3.7-flash
        _ => return None,
    };
    Some(p)
}

/// Estimated USD cost for the given token counts. Semantics:
/// - `ollama` (local) → `Some(0.0)` (free)
/// - `managed` → `None` (not token-priced for the user — the requests/coins balance
///   covers it; shown separately in the UI)
/// - a BYOK model in the table → `Some(cost)`
/// - an unknown model → `None` (UI shows tokens only, cost "—")
pub fn estimate_cost(provider: &str, model: &str, in_tokens: u64, out_tokens: u64) -> Option<f64> {
    match provider {
        "ollama" => Some(0.0),
        "managed" => None,
        _ => {
            let (pin, pout) = price_for(model)?;
            Some(in_tokens as f64 / 1_000_000.0 * pin + out_tokens as f64 / 1_000_000.0 * pout)
        }
    }
}
