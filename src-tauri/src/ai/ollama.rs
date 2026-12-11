use anyhow::{bail, Result};
use futures_util::StreamExt;
use reqwest::{header, Client};
use serde_json::{json, Value};
use std::time::Duration;

use crate::ai::prompts::{add_expected_result, system_prompt, with_expected_result_field};
use crate::ai::types::{GuidanceStep, Message, NavigateStepResponse, Role};

/// Appended to the system prompt so the model knows to return JSON.
/// Vision models in Ollama don't support the tools/function-calling API,
/// so we use prompt engineering instead and parse JSON from the text response.
pub(crate) const JSON_FORMAT_INSTRUCTION: &str = r#"

IMPORTANT: Respond ONLY with a single valid JSON object — no markdown, no explanation. The top-level object has exactly three keys: "steps", "state_summary", "needs_input".

Example (copy this structure exactly):
{
  "steps": [
    {
      "instruction": "Click the Layout tab at the top of the ribbon.",
      "target_text": "Layout",
      "target_role": "tab",
      "checkpoint": true
    }
  ],
  "goal": "Add page numbers starting at 1 on page 3, centred, none on the title or contents pages",
  "state_summary": "GOAL: add page numbers starting at 1 on page 3. CONSTRAINTS: title and contents pages must have none. DONE: opened the Layout tab. FAILED: nothing yet.",
  "needs_input": false
}

Step fields (inside "steps" array only):
- instruction: what the user should do (required)
- target_text: the EXACT visible label of the element to point at, 1-5 words (REQUIRED — this is what locates the on-screen element). For a step with no on-screen target (scrolling, pressing a key), use an empty string "".
- target_role: button|tab|link|textbox|menuitem|checkbox|radio|combobox|slider|image|heading|other (optional)
- checkpoint: true = wait for user confirmation, false = auto-advance (required)
- clipboard: text to copy to clipboard (optional)
- target_bbox: [ymin, xmin, ymax, xmax] as NORMALIZED 0-1000 coordinates (0 = top/left edge, 1000 = bottom/right edge of the image, regardless of pixel size; NOT pixels) (optional, omit when no target_text)
- target_element_id: integer id from the [Screen Elements] list in the message when your target appears there — only ids from the list, never invented; still fill target_text (optional, omit when the target is not listed or no list is present)

Top-level fields (outside "steps", required):
- goal: The user's overall objective as a short title in your own words, at most about 60 characters, in the user's language. The user sees it as the name of their task, so never copy their message into it: their own words stay in the conversation for you to read. Set it from their first request. When they add detail or a constraint later, fold it into the existing goal rather than replacing it, keeping it short. Replace the goal outright only when the user genuinely switches to a different task. Omit or leave empty to keep the current goal unchanged.
- state_summary: your ONLY memory between turns (earlier turns are truncated away). Rewrite it in full each turn carrying the user's GOAL in their own words, any CONSTRAINTS they stated, what is DONE, anything TRIED THAT FAILED, and anything you have SEEN on an earlier screen that the user may still need once it is gone, copied exactly
- needs_input: true only if you must ask the user a question before continuing

Optional top-level field:
- keep: Facts the user may still need after they leave the screen, each copied exactly as it was shown, and only what was shown in full: never a value you completed yourself. Kept notes are never rewritten and come back on every later turn: add a fact once, and never repeat one already kept. Omit when there is nothing new.
- app_note: only when the prompt asks for a learned note, that one line; otherwise omit
- tutorial_step: Only when the message has a [Tutorial] list: the number of the tutorial step your first instruction carries out, as numbered in that list. Omit it otherwise.
- suggested_tasks: up to 3 short next-task suggestions the user might ask for (each under 80 characters, in the user's language) — ONLY when the current task looks complete or no task is in progress; omit mid-sequence"#;

pub struct OllamaClient {
    client: Client,
    pub model: String,
    pub base_url: String,
    /// H1 switch, set by the router from `Config::expected_result` (see `prompts::system_prompt`).
    pub(crate) expected_result: bool,
}

impl OllamaClient {
    /// A copy for one forced tool call made without the router's lock (`router::ToolCaller`):
    /// the same connection pool, key and model, side channels of its own.
    pub(crate) fn fork(&self) -> Self {
        Self {
            client: self.client.clone(),
            model: self.model.clone(),
            base_url: self.base_url.clone(),
            expected_result: self.expected_result,
        }
    }

    /// One forced tool call, not streamed (the tutorial digest; `one_call`): structured output
    /// against the tool's schema, falling back to plain JSON for an Ollama too old to take one,
    /// as the guidance request does.
    pub async fn send_tool_call(&self, messages: &[Value], tool: &Value, max_tokens: u32) -> Result<(Value, u64, u64)> {
        use crate::ai::one_call;
        let url = format!("{}/api/chat", self.base_url.trim_end_matches('/'));
        let schema = tool["function"]["parameters"].clone();
        let body = |format: Value| one_call::ollama_body(&self.model, messages, tool, true, format, max_tokens);
        let mut response = self.client.post(&url).json(&body(schema)).send().await?;
        if !response.status().is_success() {
            log::warn!("Ollama rejected the JSON-schema format (status {}); retrying with format=json", response.status());
            response = self.client.post(&url).json(&body(json!("json"))).send().await?;
        }
        let status = response.status();
        if !status.is_success() {
            bail!("Ollama API error ({}): {}", status, response.text().await?);
        }
        one_call::ollama_answer(&response.json::<Value>().await?, tool)
    }
}

impl OllamaClient {
    pub fn new(base_url: String, model: String, timeout_sec: u64) -> Result<Self> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let client = Client::builder()
            .timeout(Duration::from_secs(timeout_sec))
            .default_headers(headers)
            .build()?;
        Ok(Self {
            client,
            model,
            base_url,
            expected_result: false,
        })
    }

    pub async fn send_message(
        &self,
        messages: Vec<Value>,
        model_override: Option<&str>,
        // (delta, steps_seen) — see streaming::count_streamed_steps.
        on_chunk: &mut impl FnMut(&str, usize),
    ) -> Result<(NavigateStepResponse, u64, u64)> {
        let effective_model = model_override.unwrap_or(&self.model);

        // Constrain output to the navigate_step JSON *schema* (Ollama structured
        // outputs), not just "any JSON". `format:"json"` only forces *valid* JSON,
        // so weak vision models emit valid-but-wrong shapes — re-encoding the
        // window-context block, adding an extra wrapper key, or `target_bbox` as a
        // string — which fail to parse and fall through to the raw-text fallback.
        // A schema grammar-constrains sampling to the exact shape the parser expects.
        // Falls back to "json" if the Ollama build is too old to accept a schema.
        let url = format!("{}/api/chat", self.base_url.trim_end_matches('/'));
        let build_payload = |fmt: Value| {
            json!({
                "model": effective_model,
                "messages": messages.clone(),
                "stream": true,
                "format": fmt,
                // Bound generation with a hard token cap. Weak vision models can run
                // away inside a string field — repeating a phrase and never closing
                // the quote — which otherwise hangs until the request times out
                // (surfacing as "error decoding response body"). A navigate_step
                // response is well under 768 tokens, so this never truncates valid
                // output; it only stops a runaway. (No repeat_penalty — under a
                // grammar constraint it skewed some models toward an empty reply.)
                "options": {
                    "num_predict": 768
                }
            })
        };

        let mut schema = navigate_step_schema();
        if self.expected_result {
            add_expected_result(&mut schema);
        }
        let mut response = self
            .client
            .post(&url)
            .json(&build_payload(schema))
            .send()
            .await?;
        if !response.status().is_success() {
            log::warn!(
                "Ollama rejected the JSON-schema format (status {}); retrying with format=json. Update Ollama for structured-output support.",
                response.status()
            );
            response = self
                .client
                .post(&url)
                .json(&build_payload(json!("json")))
                .send()
                .await?;
        }

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await?;
            bail!("Ollama API error ({}): {}", status, body);
        }

        let mut accumulated_text = String::new();
        let mut input_tokens = 0u64;
        let mut output_tokens = 0u64;
        let mut in_instruction = false;
        let mut emitted_instruction_len = 0usize;
        let mut line_buf = String::new();

        let mut stream = response.bytes_stream();
        while let Some(chunk_result) = stream.next().await {
            let chunk = chunk_result?;
            line_buf.push_str(&String::from_utf8_lossy(&chunk));

            // Ollama streams NDJSON — one JSON object per line.
            while let Some(nl) = line_buf.find('\n') {
                let line = line_buf[..nl].trim().to_string();
                line_buf = line_buf[nl + 1..].to_string();
                if line.is_empty() {
                    continue;
                }

                let data: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                // Surface server/grammar errors Ollama streams as {"error": ...}
                // (an unsupported `format` schema, a bad option, OOM, a model still
                // loading). Without this the stream just ends with no content and the
                // user only sees the generic "empty response" message.
                if let Some(err) = data.get("error").and_then(|e| e.as_str()) {
                    bail!("Ollama error: {}", err);
                }

                // Token counts appear on the final done=true line.
                if let Some(n) = data.get("prompt_eval_count").and_then(|v| v.as_u64()) {
                    input_tokens = n;
                }
                if let Some(n) = data.get("eval_count").and_then(|v| v.as_u64()) {
                    output_tokens = n;
                }

                if let Some(content) = data
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                {
                    if !content.is_empty() {
                        accumulated_text.push_str(content);

                        // Stream the instruction field as it arrives.
                        let prefix = r#""instruction":""#;
                        let prefix_sp = r#""instruction": ""#;
                        if !in_instruction
                            && (accumulated_text.contains(prefix)
                                || accumulated_text.contains(prefix_sp))
                        {
                            in_instruction = true;
                        }
                        if in_instruction {
                            let (delta, new_len) = crate::ai::streaming::instruction_delta(
                                &accumulated_text,
                                emitted_instruction_len,
                            );
                            if !delta.is_empty() {
                                on_chunk(
                                    &delta,
                                    crate::ai::streaming::count_streamed_steps(&accumulated_text),
                                );
                            }
                            emitted_instruction_len = new_len;
                        }
                    }
                }
            }
        }

        let text = accumulated_text.trim().to_string();
        if text.is_empty() {
            bail!(
                "Ollama returned no output (the server replied but the model generated nothing). \
                 This usually means the model stalled under the JSON-schema constraint or is \
                 still loading — retry, or try a different vision model."
            );
        }

        // Strip optional markdown code fences the model may add despite instructions.
        let stripped = text
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();

        // Extract the outermost JSON object from the response.
        let json_text = match (stripped.find('{'), stripped.rfind('}')) {
            (Some(s), Some(e)) if e > s => &stripped[s..=e],
            _ => stripped,
        };

        if let Ok(step_response) = serde_json::from_str::<NavigateStepResponse>(json_text) {
            if !step_response.steps.is_empty() {
                if emitted_instruction_len == 0 {
                    on_chunk(&step_response.steps[0].instruction, step_response.steps.len());
                }
                return Ok((step_response, input_tokens, output_tokens));
            }
        }

        // Last resort: wrap raw text as a single checkpoint step.
        let fallback = NavigateStepResponse {
            goal: String::new(),
            plan_outline: Vec::new(),
            keep: Vec::new(),
            app_note: String::new(),
            plan_completed_count: None,
            tutorial_step: None,
            steps: vec![GuidanceStep {
                instruction: text.clone(),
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
            state_summary: "Continuing task...".to_string(),
            needs_input: false,
            suggested_tasks: Vec::new(),
        };
        if emitted_instruction_len == 0 {
            on_chunk(&fallback.steps[0].instruction, 1);
        }
        Ok((fallback, input_tokens, output_tokens))
    }
}

/// JSON Schema for the navigate_step response, passed to Ollama as `format` so
/// the model's output is grammar-constrained to exactly the shape the parser
/// (`NavigateStepResponse`) expects — a non-empty `steps` array plus the three
/// top-level flags. This stops weak vision models from emitting valid-but-wrong
/// JSON (extra wrapper keys, `target_bbox` as a string, the window-context block
/// re-encoded). Optional step fields are omitted from `required` so scroll-only
/// steps can leave them out; `target_bbox` is constrained to a numeric array so
/// it can never come back as a string.
fn navigate_step_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        // maxLength + enum stop weak models from running away inside a
                        // string field (e.g. target_role looping "-like-textbox-like-…"
                        // until the token cap, which leaves the JSON unparseable). The
                        // grammar forces the closing quote at the limit, so output stays
                        // valid. Limits are generous — they never truncate legit content.
                        "instruction": { "type": "string", "maxLength": 400 },
                        "target_text": { "type": "string", "maxLength": 80 },
                        "target_role": {
                            "type": "string",
                            "enum": [
                                "button", "tab", "link", "textbox", "menuitem", "checkbox",
                                "radio", "combobox", "slider", "image", "heading", "other"
                            ]
                        },
                                "clipboard": { "type": "string", "maxLength": 2000 },
                        "target_bbox": { "type": "array", "items": { "type": "number" } },
                        "target_element_id": { "type": "integer" },
                        "checkpoint": { "type": "boolean" }
                    },
                    "required": ["instruction", "target_text", "checkpoint"]
                }
            },
            "state_summary": { "type": "string", "maxLength": 300 },
            "needs_input": { "type": "boolean" },
            "suggested_tasks": {
                "type": "array",
                "maxItems": 3,
                "items": { "type": "string", "maxLength": 80 }
            }
        },
        "required": ["steps", "state_summary", "needs_input"]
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

    // Append the JSON format instruction so the model knows what to return.
    let system_with_format = format!(
        "{}{}",
        system_prompt(expected_result),
        with_expected_result_field(JSON_FORMAT_INSTRUCTION, expected_result)
    );
    messages.push(json!({ "role": "system", "content": system_with_format }));

    for turn in conversation_history {
        let role = match turn.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
        };
        messages.push(json!({ "role": role, "content": turn.content }));
    }

    let mut content = String::new();
    if let Some(summary) = state_summary {
        content.push_str(&format!("[Context] {}\n", summary));
    }
    content.push_str(user_text);

    let mut user_msg = json!({ "role": "user", "content": content });

    // Ollama native vision: base64 images in the top-level "images" array.
    if let Some(b64) = screenshot_b64 {
        user_msg["images"] = json!([b64]);
    }

    messages.push(user_msg);
    messages
}
