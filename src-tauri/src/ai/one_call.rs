//! One forced tool call outside the guidance loop -- the tutorial digest -- on every provider.
//!
//! The caller writes the request once, as OpenAI chat messages and an OpenAI function tool (the
//! form the relay takes, `tutorial::digest`). Each BYOK client sends it the way that provider
//! already answers a schema in this app:
//!
//! - Anthropic, Gemini and OpenAI (Responses API): a real forced tool call, as their guidance
//!   requests are.
//! - DeepSeek, Qwen, Custom and Ollama: JSON mode, with the tool's schema written into the system
//!   prompt. It is the relay's mainland path (`relay/mainland.ts`), chosen there because DeepSeek
//!   and Qwen answer a schema better as JSON than through a forced tool call and refuse a forced
//!   tool call with thinking on; and an arbitrary OpenAI-compatible server may have no tool
//!   calling at all.
//!
//! Not streamed: nothing is shown while it runs. Design decision 8: a capability in one provider
//! client is unfinished until every client that can carry it has it (tutorial-input-plan.md 8).
//! This module only shapes requests and reads answers; each client sends with its own key and
//! headers.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

/// The tool's name, from the OpenAI function form.
pub fn tool_name(tool: &Value) -> &str {
    tool["function"]["name"].as_str().unwrap_or("tool")
}

/// What JSON mode adds to the system prompt: the tool's own schema, so the instruction cannot
/// drift from the tool (the relay's `jsonInstruction`, without its navigate_step lines).
pub fn json_instruction(tool: &Value) -> String {
    format!(
        "\n\nIMPORTANT: Respond ONLY with a single valid JSON object -- no markdown, no explanation. \
It is the arguments of the `{}` function and must match this JSON Schema (each field's \"description\" \
says what it means):\n{}",
        tool_name(tool),
        serde_json::to_string(&tool["function"]["parameters"]).unwrap_or_default()
    )
}

/// The messages for JSON mode: the instruction appended to the system message (one is made when
/// there is none), and, for a model that reads no images, the pictures and their "Image N:"
/// labels left out. Their machine-read text stays.
pub fn json_mode_messages(messages: &[Value], tool: &Value, images: bool) -> Vec<Value> {
    let instruction = json_instruction(tool);
    let mut out = Vec::with_capacity(messages.len() + 1);
    let mut had_system = false;
    for m in messages {
        let mut m = m.clone();
        if m["role"] == "system" && !had_system {
            if let Some(s) = m["content"].as_str() {
                m["content"] = json!(format!("{s}{instruction}"));
                had_system = true;
            }
        }
        if !images {
            if let Some(parts) = m["content"].as_array() {
                let kept: Vec<Value> = parts
                    .iter()
                    .filter(|p| p["type"] != "image_url" && !is_image_label(p))
                    .cloned()
                    .collect();
                m["content"] = Value::Array(kept);
            }
        }
        out.push(m);
    }
    if !had_system {
        out.insert(0, json!({"role": "system", "content": instruction.trim_start()}));
    }
    out
}

/// A text part that only labels the picture after it ("Image 3:").
fn is_image_label(part: &Value) -> bool {
    part["type"] == "text"
        && part["text"]
            .as_str()
            .and_then(|t| t.strip_prefix("Image "))
            .and_then(|t| t.strip_suffix(':'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `data:image/jpeg;base64,AAAA` as (mime type, data).
fn data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (mime, data) = rest.split_once(";base64,")?;
    Some((mime, data))
}

/// Every system message's text, joined.
fn system_text(messages: &[Value]) -> String {
    messages
        .iter()
        .filter(|m| m["role"] == "system")
        .filter_map(|m| m["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A message's content as parts, whether it was a string or an array.
fn parts(m: &Value) -> Vec<Value> {
    match &m["content"] {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        _ => Vec::new(),
    }
}

// ── Anthropic ────────────────────────────────────────────────────────────────

pub fn anthropic_body(model: &str, messages: &[Value], tool: &Value, max_tokens: u32) -> Value {
    let turns: Vec<Value> = messages
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| {
            let content: Vec<Value> = parts(m)
                .iter()
                .filter_map(|p| match p["type"].as_str() {
                    Some("text") => Some(json!({"type": "text", "text": p["text"]})),
                    Some("image_url") => {
                        let (mime, data) = data_url(p["image_url"]["url"].as_str()?)?;
                        Some(json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}))
                    }
                    _ => None,
                })
                .collect();
            json!({"role": m["role"], "content": content})
        })
        .collect();
    let f = &tool["function"];
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "system": system_text(messages),
        "tools": [{"name": f["name"], "description": f["description"], "input_schema": f["parameters"]}],
        "tool_choice": {"type": "tool", "name": f["name"]},
        "messages": turns,
    })
}

pub fn anthropic_answer(body: &Value) -> Result<(Value, u64, u64)> {
    let args = body["content"]
        .as_array()
        .and_then(|c| c.iter().find(|b| b["type"] == "tool_use"))
        .map(|b| b["input"].clone())
        .filter(Value::is_object);
    let u = &body["usage"];
    let input = u["input_tokens"].as_u64().unwrap_or(0)
        + u["cache_read_input_tokens"].as_u64().unwrap_or(0)
        + u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    answered(args, input, u["output_tokens"].as_u64().unwrap_or(0), "Anthropic")
}

// ── Gemini ───────────────────────────────────────────────────────────────────

/// No `maxOutputTokens`: Gemini counts thinking against it, and a cap reached mid-thought returns
/// an empty or cut-off call (the relay deletes it for the same reason). `thinking` is the
/// client's own `thinkingConfig`, when it sets one.
pub fn gemini_body(messages: &[Value], tool: &Value, thinking: Option<Value>) -> Value {
    let contents: Vec<Value> = messages
        .iter()
        .filter(|m| m["role"] != "system")
        .map(|m| {
            let role = if m["role"] == "assistant" { "model" } else { "user" };
            let ps: Vec<Value> = parts(m)
                .iter()
                .filter_map(|p| match p["type"].as_str() {
                    Some("text") => Some(json!({"text": p["text"]})),
                    Some("image_url") => {
                        let (mime, data) = data_url(p["image_url"]["url"].as_str()?)?;
                        Some(json!({"inlineData": {"mimeType": mime, "data": data}}))
                    }
                    // A tutorial video's sound, for its transcript (`tutorial::transcribe`).
                    Some("input_audio") => {
                        let (mime, data) = data_url(p["input_audio"]["data"].as_str()?)?;
                        Some(json!({"inlineData": {"mimeType": mime, "data": data}}))
                    }
                    // A tutorial video Gemini watches itself: an uploaded file, or a YouTube address
                    // (no mime type then). Gemini only; other bodies drop it.
                    Some("file_data") => {
                        let f = &p["file_data"];
                        let mut d = json!({"fileUri": f["uri"].as_str()?});
                        if let Some(m) = f["mime"].as_str() {
                            d["mimeType"] = json!(m);
                        }
                        let mut part = json!({"fileData": d});
                        // Only so much video is watched a request (`watch::WATCH_BUDGET_S`), and a
                        // later part starts where the last one stopped.
                        if let Some(end) = f["end_s"].as_u64() {
                            let mut meta = json!({"endOffset": format!("{end}s")});
                            if let Some(start) = f["start_s"].as_u64() {
                                meta["startOffset"] = json!(format!("{start}s"));
                            }
                            part["videoMetadata"] = meta;
                        }
                        Some(part)
                    }
                    _ => None,
                })
                .collect();
            json!({"role": role, "parts": ps})
        })
        .collect();
    let f = &tool["function"];
    let mut body = json!({
        "systemInstruction": {"parts": [{"text": system_text(messages)}]},
        "contents": contents,
        "tools": [{"function_declarations": [{"name": f["name"], "description": f["description"], "parameters": f["parameters"]}]}],
        "toolConfig": {"functionCallingConfig": {"mode": "ANY", "allowedFunctionNames": [f["name"]]}},
    });
    if let Some(t) = thinking {
        body["generationConfig"] = json!({"thinkingConfig": t});
    }
    // A watched video can ask for its frames at a set resolution (`tutorial::watch`).
    let resolution = messages
        .iter()
        .flat_map(parts)
        .find_map(|p| p["file_data"]["resolution"].as_str().map(str::to_string));
    // The digest cost test (`tutorial::eval`, NAVISUAL_DIGEST_MEDIA_RES) asks the same of a page's
    // pictures: Gemini 4 bills a picture by this setting, not by its pixels (2026-12-12).
    #[cfg(test)]
    let resolution = resolution.or_else(|| std::env::var("NAVISUAL_DIGEST_MEDIA_RES").ok().filter(|r| !r.is_empty()));
    if let Some(r) = resolution {
        body["generationConfig"]["mediaResolution"] = json!(format!("MEDIA_RESOLUTION_{}", r.to_ascii_uppercase()));
    }
    body
}

pub fn gemini_answer(body: &Value) -> Result<(Value, u64, u64)> {
    let parts = body["candidates"][0]["content"]["parts"].as_array();
    let call = parts.and_then(|ps| ps.iter().find_map(|p| p.get("functionCall"))).map(|c| c["args"].clone());
    // A model that wrote the arguments as text instead of calling.
    let text = || {
        parts.and_then(|ps| {
            ps.iter()
                .filter(|p| p["thought"] != true)
                .find_map(|p| p["text"].as_str().and_then(first_json_object))
        })
    };
    let args = call.filter(Value::is_object).or_else(text);
    let u = &body["usageMetadata"];
    // Thinking is billed as output: `candidatesTokenCount` alone under-reports it.
    let output = u["candidatesTokenCount"].as_u64().unwrap_or(0) + u["thoughtsTokenCount"].as_u64().unwrap_or(0);
    let finish = body["candidates"][0]["finishReason"].as_str().unwrap_or("");
    answered(args, u["promptTokenCount"].as_u64().unwrap_or(0), output, &format!("Gemini (finish {finish})"))
}

// ── OpenAI Responses API ─────────────────────────────────────────────────────

/// `instructions` and `input` as `deepseek::messages_to_responses_input` makes them. No output
/// cap: reasoning counts against it.
pub fn responses_body(model: &str, instructions: String, input: Vec<Value>, tool: &Value, effort: Option<&str>) -> Value {
    let f = &tool["function"];
    let mut body = json!({
        "model": model,
        "instructions": instructions,
        "input": input,
        "tools": [{"type": "function", "name": f["name"], "description": f["description"], "parameters": f["parameters"]}],
        "tool_choice": {"type": "function", "name": f["name"]},
    });
    if let Some(e) = effort {
        body["reasoning"] = json!({"effort": e});
    }
    body
}

pub fn responses_answer(body: &Value) -> Result<(Value, u64, u64)> {
    let args = body["output"]
        .as_array()
        .and_then(|o| o.iter().find(|i| i["type"] == "function_call"))
        .and_then(|i| i["arguments"].as_str())
        .and_then(first_json_object);
    let u = &body["usage"];
    answered(args, u["input_tokens"].as_u64().unwrap_or(0), u["output_tokens"].as_u64().unwrap_or(0), "OpenAI")
}

// ── OpenAI-compatible chat (DeepSeek, Qwen, Custom) ──────────────────────────

/// JSON mode on an OpenAI-compatible chat endpoint. `json_format`: send `response_format`
/// (LM Studio rejects it, so Custom leaves it out, as its guidance does). `max_tokens`: None for
/// DeepSeek, which counts its reasoning against it (the relay deletes it too).
pub fn chat_json_body(
    model: &str,
    messages: &[Value],
    tool: &Value,
    images: bool,
    json_format: bool,
    max_tokens: Option<u32>,
) -> Value {
    let mut body = json!({
        "model": model,
        "messages": json_mode_messages(messages, tool, images),
        "stream": false,
    });
    if json_format {
        body["response_format"] = json!({"type": "json_object"});
    }
    if let Some(n) = max_tokens {
        body["max_tokens"] = json!(n);
    }
    body
}

pub fn chat_answer(body: &Value, provider: &str, tool: &Value) -> Result<(Value, u64, u64)> {
    let message = &body["choices"][0]["message"];
    let args = message["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .and_then(first_json_object)
        .or_else(|| message["content"].as_str().and_then(first_json_object))
        // DeepSeek's reasoning models have put the whole answer in their reasoning before.
        .or_else(|| message["reasoning_content"].as_str().and_then(first_json_object))
        .or_else(|| message["content"].as_str().and_then(|c| array_as_object(c, tool)));
    // Live evals only: what an unreadable answer said (NAVISUAL_DUMP_UNREADABLE, a folder).
    #[cfg(test)]
    if let (None, Ok(dir)) = (&args, std::env::var("NAVISUAL_DUMP_UNREADABLE")) {
        let path = std::path::Path::new(&dir).join(format!("unreadable-{}.json", body.to_string().len()));
        let _ = std::fs::write(path, serde_json::to_string_pretty(body).unwrap_or_default());
    }
    let u = &body["usage"];
    answered(args, u["prompt_tokens"].as_u64().unwrap_or(0), u["completion_tokens"].as_u64().unwrap_or(0), provider)
}

// ── Ollama ───────────────────────────────────────────────────────────────────

/// Ollama's chat: string content with the pictures in `images`, and `format` the tool's schema
/// (structured output), or `"json"` for an Ollama too old to take a schema.
pub fn ollama_body(model: &str, messages: &[Value], tool: &Value, images: bool, format: Value, max_tokens: u32) -> Value {
    let turns: Vec<Value> = json_mode_messages(messages, tool, images)
        .iter()
        .map(|m| {
            let ps = parts(m);
            let text: Vec<&str> = ps.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect();
            let pics: Vec<&str> = ps
                .iter()
                .filter(|p| p["type"] == "image_url")
                .filter_map(|p| data_url(p["image_url"]["url"].as_str()?).map(|(_, d)| d))
                .collect();
            let mut t = json!({"role": m["role"], "content": text.join("\n\n")});
            if !pics.is_empty() {
                t["images"] = json!(pics);
            }
            t
        })
        .collect();
    json!({
        "model": model,
        "messages": turns,
        "stream": false,
        "format": format,
        "options": {"num_predict": max_tokens},
    })
}

pub fn ollama_answer(body: &Value, tool: &Value) -> Result<(Value, u64, u64)> {
    let content = body["message"]["content"].as_str();
    let args = content.and_then(first_json_object).or_else(|| content.and_then(|c| array_as_object(c, tool)));
    answered(args, body["prompt_eval_count"].as_u64().unwrap_or(0), body["eval_count"].as_u64().unwrap_or(0), "Ollama")
}

// ── Shared ───────────────────────────────────────────────────────────────────

/// A bare JSON array where the tool asked for an object, read as the one array the tool requires
/// (the digest's `steps`, a transcript's `segments`): Qwen 3.8 Flash answered a long page's digest
/// with its step list alone, and qwen4-max a video's (2026-12-08). None when the tool requires no
/// array or more than one, or the answer is not an array.
fn array_as_object(s: &str, tool: &Value) -> Option<Value> {
    let t = s.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    let list: Value = serde_json::from_str(t).ok().filter(Value::is_array)?;
    let params = &tool["function"]["parameters"];
    let arrays: Vec<&str> = params["required"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|r| params["properties"][*r]["type"] == "array")
        .collect();
    let [only] = arrays[..] else { return None };
    log::info!("[one_call] a bare array answered; read as {only:?}");
    #[cfg(test)]
    if let Ok(dir) = std::env::var("NAVISUAL_DUMP_UNREADABLE") {
        let _ = std::fs::write(std::path::Path::new(&dir).join(format!("array-{}.json", t.len())), t);
    }
    Some(json!({ only: list }))
}

fn answered(args: Option<Value>, input: u64, output: u64, who: &str) -> Result<(Value, u64, u64)> {
    match args {
        Some(a) => Ok((a, input, output)),
        None => {
            // Only the size: the answer can describe what the user is reading.
            log::warn!("[one_call] {who}: no readable arguments ({input} in / {output} out)");
            Err(anyhow!("The model returned an unreadable response. Please try again."))
        }
    }
}

/// The first complete JSON object in `s`, tolerating a code fence or text around it.
pub fn first_json_object(s: &str) -> Option<Value> {
    let t = s.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return v.is_object().then_some(v);
    }
    let start = t.find('{')?;
    let (mut depth, mut in_string, mut escaped) = (0i32, false, false);
    for (i, c) in t[start..].char_indices() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str::<Value>(&t[start..start + i + 1]).ok().filter(Value::is_object);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool() -> Value {
        json!({"type": "function", "function": {
            "name": "tutorial_steps",
            "description": "Return the steps.",
            "parameters": {"type": "object", "required": ["kind"], "properties": {"kind": {"type": "string"}}}
        }})
    }

    fn messages() -> Vec<Value> {
        vec![
            json!({"role": "system", "content": "Copy the tutorial."}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "[Tutorial page] https://example.com/a"},
                {"type": "text", "text": "Image 2:"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUJD"}},
            ]}),
        ]
    }

    #[test]
    fn json_mode_writes_the_tools_own_schema_into_the_system_prompt() {
        let m = json_mode_messages(&messages(), &tool(), true);
        let sys = m[0]["content"].as_str().unwrap();
        assert!(sys.starts_with("Copy the tutorial."));
        assert!(sys.contains("`tutorial_steps`"));
        assert!(sys.contains(r#""required":["kind"]"#));
        assert_eq!(m[1]["content"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_model_that_reads_no_images_gets_no_picture_and_no_label() {
        let m = json_mode_messages(&messages(), &tool(), false);
        let parts = m[1]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "[Tutorial page] https://example.com/a");
    }

    #[test]
    fn anthropic_gets_a_forced_tool_and_base64_images() {
        let b = anthropic_body("claude-x", &messages(), &tool(), 8000);
        assert_eq!(b["system"], "Copy the tutorial.");
        assert_eq!(b["tool_choice"]["name"], "tutorial_steps");
        assert_eq!(b["tools"][0]["input_schema"]["required"][0], "kind");
        let c = b["messages"][0]["content"].as_array().unwrap();
        assert_eq!(c[2]["source"]["media_type"], "image/jpeg");
        assert_eq!(c[2]["source"]["data"], "QUJD");
        let answer = json!({"content": [{"type": "text", "text": "ok"}, {"type": "tool_use", "input": {"kind": "tutorial"}}],
                            "usage": {"input_tokens": 10, "output_tokens": 5}});
        assert_eq!(anthropic_answer(&answer).unwrap(), (json!({"kind": "tutorial"}), 10, 5));
    }

    #[test]
    fn gemini_gets_inline_images_no_output_cap_and_counts_thinking() {
        let b = gemini_body(&messages(), &tool(), Some(json!({"thinkingLevel": "low"})));
        assert_eq!(b["contents"][0]["parts"][2]["inlineData"]["data"], "QUJD");
        assert_eq!(b["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"][0], "tutorial_steps");
        assert!(b["generationConfig"].get("maxOutputTokens").is_none());
        let answer = json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "tutorial_steps", "args": {"kind": "sections"}}}]}}],
                            "usageMetadata": {"promptTokenCount": 100, "candidatesTokenCount": 20, "thoughtsTokenCount": 30}});
        assert_eq!(gemini_answer(&answer).unwrap(), (json!({"kind": "sections"}), 100, 50));
    }

    #[test]
    fn the_answer_is_read_from_text_when_a_model_writes_instead_of_calling() {
        let g = json!({"candidates": [{"content": {"parts": [{"text": "thinking", "thought": true}, {"text": "```json\n{\"kind\": \"tutorial\"}\n```"}]}}]});
        assert_eq!(gemini_answer(&g).unwrap().0, json!({"kind": "tutorial"}));
        let c = json!({"choices": [{"message": {"content": "Here: {\"kind\": \"reference\", \"t\": \"a } b\"} done"}}]});
        assert_eq!(chat_answer(&c, "Qwen", &tool()).unwrap().0, json!({"kind": "reference", "t": "a } b"}));
        let r = json!({"choices": [{"message": {"content": "", "reasoning_content": "{\"kind\": \"tutorial\"}"}}]});
        assert_eq!(chat_answer(&r, "DeepSeek", &tool()).unwrap().0["kind"], "tutorial");
        assert!(chat_answer(&json!({"choices": [{"message": {"content": "no json"}}]}), "Qwen", &tool()).is_err());
        // A bare array is the one array the tool requires; with none required it stays unreadable.
        let steps = json!({"type": "function", "function": {"name": "t", "parameters": {
            "type": "object", "required": ["kind", "steps"],
            "properties": {"kind": {"type": "string"}, "steps": {"type": "array"}}}}});
        let bare = json!({"choices": [{"message": {"content": "```json\n[{\"action\": \"Open\"}]\n```"}}]});
        assert_eq!(chat_answer(&bare, "Qwen", &steps).unwrap().0, json!({"steps": [{"action": "Open"}]}));
        assert_eq!(chat_answer(&json!({"choices": [{"message": {"content": "[]"}}]}), "Qwen", &steps).unwrap().0, json!({"steps": []}));
        assert!(chat_answer(&bare, "Qwen", &tool()).is_err());
    }

    #[test]
    fn deepseek_json_mode_has_no_cap_and_custom_no_response_format() {
        let d = chat_json_body("deepseek-pro", &messages(), &tool(), false, true, None);
        assert_eq!(d["response_format"]["type"], "json_object");
        assert!(d.get("max_tokens").is_none());
        let c = chat_json_body("local", &messages(), &tool(), true, false, Some(8000));
        assert!(c.get("response_format").is_none());
        assert_eq!(c["max_tokens"], 8000);
    }

    #[test]
    fn responses_and_ollama_shapes() {
        let r = responses_body("gpt-x", "sys".into(), vec![], &tool(), Some("low"));
        assert_eq!(r["tools"][0]["name"], "tutorial_steps");
        assert_eq!(r["tool_choice"]["name"], "tutorial_steps");
        assert_eq!(r["reasoning"]["effort"], "low");
        let answer = json!({"output": [{"type": "reasoning"}, {"type": "function_call", "arguments": "{\"kind\":\"tutorial\"}"}],
                            "usage": {"input_tokens": 7, "output_tokens": 3}});
        assert_eq!(responses_answer(&answer).unwrap(), (json!({"kind": "tutorial"}), 7, 3));

        let o = ollama_body("llava", &messages(), &tool(), true, tool()["function"]["parameters"].clone(), 8000);
        assert_eq!(o["messages"][1]["images"][0], "QUJD");
        assert!(o["messages"][1]["content"].as_str().unwrap().contains("[Tutorial page]"));
        assert_eq!(o["format"]["required"][0], "kind");
        let answer = json!({"message": {"content": "{\"kind\":\"tutorial\"}"}, "prompt_eval_count": 9, "eval_count": 4});
        assert_eq!(ollama_answer(&answer, &tool()).unwrap(), (json!({"kind": "tutorial"}), 9, 4));
    }
}
