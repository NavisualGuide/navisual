//! The digest over the tutorial test set (navisual-internal docs/tutorial-input-plan.md 9).
//!
//! Each page is read once, the app's own way (`read_page`: the page, its pictures, their OCR),
//! then digested by every model named, through the managed client's own request
//! (`send_tool_request`) -- pointed at the relay stand-in on this machine
//! (`navisual-internal/eval/relay_standin.py`), which shapes the request as the relay does and
//! forwards it on the BYOK key. Never the production relay: that would spend coins and write
//! feedback rows. Every answer is kept whole in the results file, so scoring can change later
//! without paying again.
//!
//! A `provider:model` entry (`gemini:gemini-3.8-flash`) goes instead through that BYOK client's
//! own request (`ai::one_call`), on the installed app's key, with no stand-in.
//!
//! Test-only and `#[ignore]`d. Env:
//!   NAVISUAL_EVAL_RELAY_URL  the stand-in, http://127.0.0.1:<port> (managed entries only)
//!   NAVISUAL_DIGEST_SET      a JSON file: [{"id": "...", "url": "..."}]
//!   NAVISUAL_DIGEST_MODELS   comma-separated, e.g. gemini-3.8-flash,gpt-6-luna,deepseek:deepseek-flash
//!   NAVISUAL_DIGEST_ROUNDS   default 1
//!   NAVISUAL_DIGEST_OUT      the results file (JSON lines, appended)
//!   NAVISUAL_DIGEST_TEXT_ONLY=1  attach no pictures (their machine-read text still goes)
//!   NAVISUAL_DIGEST_SIDE     pictures made smaller first, to at most this many pixels on the long
//!                            side (the app sends `images::SEND_SIDE`, 1024)
//!   NAVISUAL_DIGEST_EFFORT   the thinking level (`reasoning_effort`); the relay asks `low`
//!   NAVISUAL_DIGEST_ESTIMATE_ONLY=1  send nothing: print each request's estimated input tokens
//!                            (`digest::est_request_tokens`), to set against a run's counted ones
//!   NAVISUAL_DIGEST_MEDIA_RES  low, medium or high: Gemini's media resolution for the pictures
//!                            (BYOK Gemini entries only; read in `one_call::gemini_body`)
//!
//! A long page is digested as the app does it: its first part, with that part's pictures.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use serde_json::json;

use super::{digest, read_page, ReadPage};
use crate::ai::config::Config;
use crate::ai::cost_tracker::CostTracker;
use crate::ai::router::AiRouter;
use crate::ai::session::SessionManager;

#[derive(serde::Deserialize)]
struct Item {
    id: String,
    url: String,
}

/// A picture the model sees, made smaller: at most `side` on the long side, JPEG quality 80 as
/// the app sends (`images::send_jpeg`). Pictures already that small are left alone.
fn shrink(jpeg: &[u8], side: u32) -> Vec<u8> {
    let img = image::load_from_memory(jpeg).expect("decode picture").to_rgb8();
    let (w, h) = img.dimensions();
    if w.max(h) <= side {
        return jpeg.to_vec();
    }
    let (sw, sh) = super::images::fit(w, h, side, 1.0);
    let small = image::imageops::resize(&img, sw, sh, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(small)
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80))
        .expect("encode picture");
    out
}

/// Whether Gemini's OpenAI-compatible endpoint (the one the relay digests through) can be told to
/// look at pictures at low resolution, and how. One picture (`NAVISUAL_PROBE_IMAGE`, a JPEG), the
/// same tiny request each way; prints only the status and the prompt tokens. BYOK key, read-only.
#[tokio::test]
#[ignore]
async fn gemini_compat_media_resolution_probe() {
    use base64::Engine as _;
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let key = Config::load(Some(&env_path)).gemini_api_key.expect("a BYOK Gemini key");
    let model = std::env::var("NAVISUAL_PROBE_MODEL").unwrap_or_else(|_| "gemini-4-hydrogen".into());
    let jpeg = std::fs::read(env("NAVISUAL_PROBE_IMAGE")).expect("image");
    let url = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(&jpeg));
    let body = |detail: Option<&str>| {
        let mut image = json!({"url": url});
        if let Some(d) = detail {
            image["detail"] = json!(d);
        }
        json!({
            "model": model,
            "reasoning_effort": "low",
            "max_tokens": 200,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Say only the window title in this picture."},
                {"type": "image_url", "image_url": image},
            ]}],
        })
    };
    let mut ways: Vec<(&str, serde_json::Value)> = vec![("default", body(None)), ("detail=low", body(Some("low")))];
    let mut b = body(None);
    b["extra_body"] = json!({"google": {"media_resolution": "MEDIA_RESOLUTION_LOW"}});
    ways.push(("extra_body.google.media_resolution", b));
    let mut b = body(None);
    b["extra_body"] = json!({"google": {"generation_config": {"media_resolution": "MEDIA_RESOLUTION_LOW"}}});
    ways.push(("extra_body.google.generation_config", b));
    let mut b = body(None);
    b["media_resolution"] = json!("MEDIA_RESOLUTION_LOW");
    ways.push(("top-level media_resolution", b));
    let mut b = body(None);
    b["extra_body"] = json!({"google": {"mediaResolution": "MEDIA_RESOLUTION_LOW"}});
    ways.push(("extra_body.google.mediaResolution", b));
    let mut b = body(None);
    b["extra_body"] = json!({"google": {"generationConfig": {"mediaResolution": "MEDIA_RESOLUTION_LOW"}}});
    ways.push(("extra_body.google.generationConfig", b));
    let client = reqwest::Client::new();
    for (name, b) in ways {
        let r = client
            .post("https://generativelanguage.googleapis.com/v1beta/openai/chat/completions")
            .bearer_auth(&key)
            .json(&b)
            .send()
            .await
            .expect("send");
        let status = r.status();
        let v: serde_json::Value = r.json().await.unwrap_or_default();
        let err = (!status.is_success()).then(|| v.to_string().chars().take(300).collect::<String>());
        println!("[probe] {name:<40} {status} prompt_tokens={} {}", v["usage"]["prompt_tokens"], err.unwrap_or_default());
    }
}

fn env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("{key} is not set"))
}

#[tokio::test]
#[ignore]
async fn digest_the_test_set() {
    let relay = std::env::var("NAVISUAL_EVAL_RELAY_URL").ok();
    if let Some(relay) = &relay {
        assert!(
            relay.starts_with("http://127.0.0.1:") || relay.starts_with("http://localhost:"),
            "the digest check runs against the stand-in on this machine only, got {relay:?}"
        );
    }
    let set: Vec<Item> = serde_json::from_str(&std::fs::read_to_string(env("NAVISUAL_DIGEST_SET")).expect("set file"))
        .expect("set json");
    let models: Vec<String> = env("NAVISUAL_DIGEST_MODELS").split(',').map(|s| s.trim().to_string()).collect();
    let rounds: usize = std::env::var("NAVISUAL_DIGEST_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let text_only = std::env::var("NAVISUAL_DIGEST_TEXT_ONLY").is_ok_and(|v| v == "1");
    let side: Option<u32> = std::env::var("NAVISUAL_DIGEST_SIDE").ok().and_then(|s| s.parse().ok());
    let effort = std::env::var("NAVISUAL_DIGEST_EFFORT").ok().filter(|s| !s.is_empty());
    let estimate_only = std::env::var("NAVISUAL_DIGEST_ESTIMATE_ONLY").is_ok_and(|v| v == "1");
    let out_path = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&out_path).expect("results file");

    // Read every page once; a page that cannot be read is a result too. What was read is kept
    // beside the results, to score each digest against the text the model actually had.
    let pages_dir = out_path.with_extension("pages");
    std::fs::create_dir_all(&pages_dir).expect("pages dir");
    let mut pages: Vec<(&Item, ReadPage, u128)> = Vec::new();
    for item in &set {
        let started = Instant::now();
        match read_page(&item.url, None).await {
            Ok(page) => {
                let ms = started.elapsed().as_millis();
                let mut text = page.doc.to_text();
                for p in &page.pictures.read {
                    text.push_str(&format!("\n\n[Image {} machine-read]\n{}", p.n, p.text.join("\n")));
                }
                std::fs::write(pages_dir.join(format!("{}.txt", item.id)), text).expect("page text");
                println!(
                    "[digest] read {:<22} {} chars, {} of {} pictures, {ms} ms",
                    item.id,
                    page.doc.text_len(),
                    page.pictures.read.len(),
                    page.doc.images().count()
                );
                pages.push((item, page, ms));
            }
            Err(e) => {
                println!("[digest] read {:<22} FAILED: {e} [{}]", item.id, e.code());
                let row = json!({"id": item.id, "read_error": e.code()});
                writeln!(out, "{row}").expect("write");
            }
        }
    }

    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let session_dir = std::env::temp_dir().join(format!("navisual-digest-{}", std::process::id()));
    let run_id = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    for model in &models {
        let mut config = Config::load(Some(&env_path));
        match model.split_once(':') {
            // `provider:model`: the BYOK client's own request, on the installed app's key.
            Some((provider, name)) => {
                config.api_provider = provider.to_string();
                let field = match provider {
                    "anthropic" => &mut config.anthropic_model,
                    "gemini" => &mut config.gemini_model,
                    "openai" => &mut config.openai_model,
                    "deepseek" => &mut config.deepseek_model,
                    "qwen" => &mut config.qwen_model,
                    "ollama" => &mut config.ollama_model,
                    "custom" => &mut config.custom_model,
                    other => panic!("unknown provider {other:?} in {model:?}"),
                };
                *field = name.to_string();
            }
            None => {
                let relay = relay.clone().expect("a managed model needs NAVISUAL_EVAL_RELAY_URL");
                config.api_provider = "managed".into();
                config.supabase_url = Some(relay);
                config.managed_model = model.clone();
            }
        }
        if let Some(effort) = &effort {
            config.reasoning_effort = Some(effort.clone());
        }
        let mut router = AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir.clone()), None);
        for round in 1..=rounds {
            for (item, page, read_ms) in &pages {
                // As the app sends it (`first_turn_block`): a long page's first part, with that
                // part's pictures.
                let pieces = page.doc.parts(digest::MAX_PART_TOKENS);
                let long = pieces.len() > 1;
                let mut pictures = if long { page.picture_inputs_in(pieces[0].clone()) } else { page.picture_inputs() };
                if text_only {
                    pictures.iter_mut().for_each(|p| p.jpeg = None);
                }
                let shrunk: Vec<Option<Vec<u8>>> = match side {
                    Some(s) => pictures.iter().map(|p| p.jpeg.map(|j| shrink(j, s))).collect(),
                    None => Vec::new(),
                };
                if side.is_some() {
                    for (p, j) in pictures.iter_mut().zip(&shrunk) {
                        p.jpeg = j.as_deref();
                    }
                }
                let attached = pictures.iter().filter(|p| p.jpeg.is_some()).count();
                let picture_bytes: usize = pictures.iter().filter_map(|p| p.jpeg.map(<[u8]>::len)).sum();
                let messages = if long {
                    digest::part_messages(&page.doc, &pictures, 0, &pieces)
                } else {
                    digest::messages(&page.doc, &pictures)
                };
                if estimate_only {
                    let est = digest::est_request_tokens(&messages, &digest::tool());
                    // Every character sent, by class, to fit the estimate's weights against the
                    // tokens a run counted.
                    let mut all = digest::tool().to_string();
                    for m in &messages {
                        match &m["content"] {
                            serde_json::Value::String(t) => all.push_str(t),
                            serde_json::Value::Array(ps) => ps.iter().filter_map(|p| p["text"].as_str()).for_each(|t| all.push_str(t)),
                            _ => {}
                        }
                    }
                    let (mut letters, mut digits, mut punct, mut space, mut cjk, mut other) = (0, 0, 0, 0, 0, 0);
                    for c in all.chars() {
                        if c.is_ascii_alphabetic() { letters += 1 } else if c.is_ascii_digit() { digits += 1 }
                        else if c.is_ascii_whitespace() { space += 1 } else if c.is_ascii() { punct += 1 }
                        else if digest::char_kinds(&c.to_string()).1 == 1 { cjk += 1 } else { other += 1 }
                    }
                    println!("[estimate] {:<22} {est} tokens, {attached} pictures", item.id);
                    writeln!(out, "{}", json!({"id": item.id, "estimate": est, "attached": attached,
                        "letters": letters, "digits": digits, "punct": punct, "space": space, "cjk": cjk, "other": other})).expect("write");
                    continue;
                }
                let started = Instant::now();
                let sent = router.send_tool_request(messages, digest::tool(), digest::MAX_TOKENS, None).await;
                let ms = started.elapsed().as_millis();
                let row = match sent {
                    Ok((args, input, output)) => {
                        let d = digest::parse(&args);
                        println!(
                            "[digest] {model:<18} r{round} {:<22} {:?} {} steps, {} sections, {ms} ms, {input} in / {output} out",
                            item.id,
                            d.kind,
                            d.steps.len(),
                            d.sections.len()
                        );
                        json!({
                            "run": run_id, "id": item.id, "model": model, "round": round,
                            "side": side, "effort": effort, "media_res": std::env::var("NAVISUAL_DIGEST_MEDIA_RES").ok(), "parts": pieces.len(), "picture_bytes": picture_bytes,
                            "text_only": text_only, "attached": attached, "pictures": pictures.len(),
                            "read_ms": read_ms, "ms": ms, "in": input, "out": output,
                            "digest": d, "args": args,
                        })
                    }
                    Err(e) => {
                        println!("[digest] {model:<18} r{round} {:<22} FAILED after {ms} ms: {e:#}", item.id);
                        json!({
                            "run": run_id, "id": item.id, "model": model, "round": round,
                            "text_only": text_only, "ms": ms, "error": format!("{e:#}"),
                        })
                    }
                };
                writeln!(out, "{row}").expect("write");
            }
        }
    }
    println!("[digest] results appended to {}", out_path.display());
}

/// A tutorial video end to end, the app's own way: read on this machine, heard by the model,
/// frames read, digested. Env: `NAVISUAL_VIDEO` (paths, `;`-separated), `NAVISUAL_DIGEST_MODELS`
/// (one `provider:model`, used to hear and to digest), `NAVISUAL_DIGEST_OUT` (a folder: each
/// video's tutorial text and digest are written there).
#[tokio::test]
#[ignore]
async fn video_digest_live() {
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let mut config = Config::load(Some(&env_path));
    config.api_provider = provider.to_string();
    match provider {
        "gemini" => config.gemini_model = name.into(),
        "qwen" => config.qwen_model = name.into(),
        "openai" => config.openai_model = name.into(),
        "deepseek" => config.deepseek_model = name.into(),
        other => panic!("unknown provider {other:?}"),
    }
    let session_dir = std::env::temp_dir().join(format!("navisual-video-{}", std::process::id()));
    let mut router = AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir), None);
    for path in env("NAVISUAL_VIDEO").split(';') {
        let path = PathBuf::from(path);
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let t0 = Instant::now();
        let p = path.clone();
        let read = tokio::task::spawn_blocking(move || super::read_video(&p, 0, 1, &|_| true)).await.expect("join").expect("read video");
        let (secs, sampled, kept, pieces) = read.summary();
        let t_read = t0.elapsed().as_millis();
        let t1 = Instant::now();
        let before = tokens(&mut router);
        let locked = tokio::sync::Mutex::new(router);
        let heard = super::hear_video(&locked, &read).await;
        router = locked.into_inner();
        let t_hear = t1.elapsed().as_millis();
        let (hear_in, hear_out) = tokens(&mut router);
        let (hear_in, hear_out) = (hear_in - before.0, hear_out - before.1);
        let t2 = Instant::now();
        let f = file.clone();
        let h = heard.clone();
        let attached = tokio::task::spawn_blocking(move || super::finish_video(&f, read, &h, &|_| {})).await.expect("join");
        let page = super::read_attached(attached).await;
        let t_frames = t2.elapsed().as_millis();
        let said = match &heard {
            super::transcribe::Heard::Said { lang, segments } => format!("{} segments ({lang:?})", segments.len()),
            other => format!("{other:?}"),
        };
        println!(
            "[video] {file}: {secs} s, {sampled} frames compared, {kept} kept, {pieces} pieces of sound; read {t_read} ms, heard {t_hear} ms ({said}, {hear_in} in / {hear_out} out), frames {t_frames} ms"
        );
        let mut text = page.doc.to_text();
        for p in &page.pictures.read {
            text.push_str(&format!("\n\n[Image {} machine-read]\n{}", p.n, p.text.join("\n")));
        }
        std::fs::write(out.join(format!("{file}.txt")), &text).expect("write text");
        let pictures = page.picture_inputs();
        let t3 = Instant::now();
        match router.send_tool_request(digest::messages(&page.doc, &pictures), digest::tool(), digest::MAX_TOKENS, None).await {
            Ok((args, input, output)) => {
                let d = digest::parse(&args);
                println!("[video] {file}: digest {:?}, {} steps, {} ms, {input} in / {output} out", d.kind, d.steps.len(), t3.elapsed().as_millis());
                std::fs::write(out.join(format!("{file}.digest.json")), serde_json::to_string_pretty(&args).unwrap()).expect("write digest");
            }
            Err(e) => println!("[video] {file}: digest failed: {e:#}"),
        }
    }
}

/// Tokens the router has recorded so far today, in and out, over every model.
fn tokens(router: &mut AiRouter) -> (u64, u64) {
    router.cost_tracker.breakdown().iter().fold((0, 0), |(i, o), (_, u)| (i + u.daily_in, o + u.daily_out))
}

/// Plan 4.4's first way, measured beside the general way (`video_digest_live`): each video in
/// NAVISUAL_VIDEO (`;`-separated) uploaded to Gemini (BYOK, NAVISUAL_DIGEST_MODELS=gemini:<model>),
/// digested by Gemini watching it, and deleted. NAVISUAL_WATCH_RES: low, medium or high (unset:
/// Google's default). Prints the times, the tokens by kind and the step count; writes the digest
/// to NAVISUAL_DIGEST_OUT.
#[tokio::test]
#[ignore]
async fn video_watch_live() {
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    assert_eq!(provider, "gemini", "watching needs Gemini");
    let resolution: super::watch::Resolution = match std::env::var("NAVISUAL_WATCH_RES").ok().as_deref() {
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        _ => None,
    };
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let mut config = Config::load(Some(&env_path));
    config.api_provider = "gemini".into();
    config.gemini_model = name.into();
    let session_dir = std::env::temp_dir().join(format!("navisual-watch-{}", std::process::id()));
    let mut router = AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir), None);
    for path in env("NAVISUAL_VIDEO").split(';') {
        let path = PathBuf::from(path);
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(&path).expect("read video");
        let size = bytes.len();
        let mime = super::watch::mime_of(&path);
        let gemini = router.gemini().expect("gemini client");
        let t0 = Instant::now();
        let up = match gemini.files().upload_file(bytes, mime, &file).await {
            Ok(u) => u,
            Err(e) => {
                println!("[watch] {file}: upload failed: {e:#}");
                continue;
            }
        };
        let t_up = t0.elapsed().as_millis();
        let t1 = Instant::now();
        let ready = gemini.files().wait_file(&up, std::time::Duration::from_secs(600)).await;
        let t_proc = t1.elapsed().as_millis();
        if let Err(e) = ready {
            println!("[watch] {file}: {e:#}");
            let _ = gemini.files().delete_file(&up).await;
            continue;
        }
        let t2 = Instant::now();
        let msgs = super::watch::messages(&file, None, &up.uri, Some(&up.mime), resolution);
        let answer = router.send_tool_request(msgs, digest::tool(), digest::MAX_TOKENS, None).await;
        let t_digest = t2.elapsed().as_millis();
        let gemini = router.gemini().expect("gemini client");
        let by_kind = gemini.take_modalities();
        let deleted = gemini.files().delete_file(&up).await;
        println!(
            "[watch] {file}: {:.1} MB uploaded with no key on the bytes in {t_up} ms, processed in {t_proc} ms, deleted: {}",
            size as f64 / 1e6,
            deleted.is_ok()
        );
        match answer {
            Ok((args, input, output)) => {
                let d = digest::parse(&args);
                println!(
                    "[watch] {file} ({resolution:?}): digest {:?}, {} steps, {t_digest} ms, {input} in / {output} out; by kind {}",
                    d.kind,
                    d.steps.len(),
                    by_kind.map(|v| v.to_string()).unwrap_or_default()
                );
                let tag = resolution.unwrap_or("default");
                std::fs::write(out.join(format!("{file}.watch-{tag}.json")), serde_json::to_string_pretty(&args).unwrap())
                    .expect("write digest");
            }
            Err(e) => println!("[watch] {file}: digest failed: {e:#}"),
        }
    }
}

/// The narration written down two ways, on the same pieces of sound the app makes (16 kHz mono
/// MP3, ten minutes each): the app's way (`transcribe::run`, the model in NAVISUAL_DIGEST_MODELS,
/// gemini:<model>) and Google's speech-to-text model (NAVISUAL_TRANSCRIBE_MODEL, default
/// gemini-transcribe-1) through the Interactions API with word timestamps, each piece uploaded
/// and deleted after. BYOK key, read-only. Writes `<video>.now.txt`, `<video>.t1.txt` (words
/// grouped into lines at a pause or a sentence end) and `<video>.t1.json` to NAVISUAL_DIGEST_OUT;
/// prints times, tokens and usage.
#[tokio::test]
#[ignore]
async fn transcribe_compare_live() {
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    assert_eq!(provider, "gemini", "the comparison is on a BYOK Gemini key");
    let t1_model = std::env::var("NAVISUAL_TRANSCRIBE_MODEL").unwrap_or_else(|_| "gemini-transcribe-1".into());
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let mut config = Config::load(Some(&env_path));
    config.api_provider = "gemini".into();
    config.gemini_model = name.into();
    let key = config.gemini_api_key.clone().expect("a BYOK Gemini key");
    let session_dir = std::env::temp_dir().join(format!("navisual-hear-{}", std::process::id()));
    let mut router = AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir), None);
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(900)).build().unwrap();
    for path in env("NAVISUAL_VIDEO").split(';') {
        let path = PathBuf::from(path);
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let p = path.clone();
        let read = tokio::task::spawn_blocking(move || super::read_video(&p, 0, 1, &|_| true)).await.expect("join").expect("read video");
        let (secs, _, _, n_pieces) = read.summary();
        let sound_ms: u64 = read.pieces.iter().map(|(_, ms, _)| ms).sum();

        // The app's way.
        let t0 = Instant::now();
        let before = tokens(&mut router);
        let locked = tokio::sync::Mutex::new(router);
        let heard = super::hear_video(&locked, &read).await;
        router = locked.into_inner();
        let t_now = t0.elapsed().as_millis();
        let after = tokens(&mut router);
        let now_text = match &heard {
            super::transcribe::Heard::Said { segments, .. } => {
                segments.iter().map(|s| format!("{} {}", super::transcribe::clock(s.at_ms), s.text)).collect::<Vec<_>>().join("\n")
            }
            other => format!("{other:?}"),
        };
        std::fs::write(out.join(format!("{file}.now.txt")), &now_text).expect("write");

        // Google's speech-to-text model, piece by piece.
        let gemini = router.gemini().expect("gemini client");
        let files = gemini.files();
        let t1 = Instant::now();
        let mut lines = Vec::new();
        let mut raw = Vec::new();
        let mut words_n = 0;
        let mut failed = None;
        for (offset, _ms, mp3) in &read.pieces {
            let up = match files.upload_file(mp3.clone(), "audio/mpeg", &format!("{file}-{offset}.mp3")).await {
                Ok(u) => u,
                Err(e) => {
                    failed = Some(format!("upload: {e:#}"));
                    break;
                }
            };
            let _ = files.wait_file(&up, std::time::Duration::from_secs(300)).await;
            let body = json!({
                "model": t1_model,
                "input": [{"type": "audio", "uri": up.uri, "mime_type": "audio/mpeg"}],
                "generation_config": {"transcription_config": {"mode": {"type": "verbatim", "timestamp_granularities": ["word"]}}}
            });
            let sent = http
                .post("https://generativelanguage.googleapis.com/v1beta/interactions")
                .header("x-goog-api-key", &key)
                .json(&body)
                .send()
                .await;
            let mut resp: serde_json::Value = match sent {
                Ok(r) => {
                    let status = r.status();
                    let v: serde_json::Value = r.json().await.unwrap_or_default();
                    if !status.is_success() {
                        failed = Some(format!("{status}: {}", v.to_string().chars().take(600).collect::<String>()));
                    }
                    v
                }
                Err(e) => {
                    failed = Some(format!("send: {}", e.without_url()));
                    serde_json::Value::Null
                }
            };
            // A long piece may come back running; ask again until it is done.
            let started = Instant::now();
            while failed.is_none()
                && resp["status"].as_str().is_some_and(|s| s != "completed" && s != "failed")
                && started.elapsed() < std::time::Duration::from_secs(600)
            {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                let id = resp["id"].as_str().unwrap_or_default().to_string();
                resp = http
                    .get(format!("https://generativelanguage.googleapis.com/v1beta/{id}"))
                    .header("x-goog-api-key", &key)
                    .send()
                    .await
                    .expect("poll")
                    .json()
                    .await
                    .unwrap_or_default();
            }
            let _ = files.delete_file(&up).await;
            if failed.is_some() {
                break;
            }
            let secs_of = |v: &serde_json::Value| v.as_str().and_then(|s| s.trim_end_matches('s').parse::<f64>().ok());
            let mut cur: Option<(f64, f64, String)> = None;
            for step in resp["steps"].as_array().cloned().unwrap_or_default() {
                for content in step["content"].as_array().cloned().unwrap_or_default() {
                    for w in content["annotations"].as_array().cloned().unwrap_or_default() {
                        if w["type"] != "word_info" {
                            continue;
                        }
                        let text = w["text"].as_str().unwrap_or("").to_string();
                        let (Some(start), Some(end)) = (secs_of(&w["start_offset"]), secs_of(&w["end_offset"])) else { continue };
                        words_n += 1;
                        let at = *offset as f64 / 1000.0 + start;
                        let to = *offset as f64 / 1000.0 + end;
                        let new_line = match &cur {
                            None => true,
                            Some((s0, e0, t)) => at - e0 > 0.7 || to - s0 > 20.0 || t.ends_with(['.', '?', '!', '。', '？', '！']),
                        };
                        if new_line {
                            if let Some((s0, _, t)) = cur.take() {
                                lines.push(format!("{} {}", super::transcribe::clock((s0 * 1000.0) as u64), t));
                            }
                            cur = Some((at, to, text));
                        } else if let Some((_, e0, t)) = cur.as_mut() {
                            let cjk = text.chars().next().is_some_and(|c| crate::locator::contains_cjk(&c.to_string()));
                            if !cjk {
                                t.push(' ');
                            }
                            t.push_str(&text);
                            *e0 = to;
                        }
                    }
                }
            }
            if let Some((s0, _, t)) = cur.take() {
                lines.push(format!("{} {}", super::transcribe::clock((s0 * 1000.0) as u64), t));
            }
            raw.push(resp);
        }
        let t_t1 = t1.elapsed().as_millis();
        std::fs::write(out.join(format!("{file}.t1.txt")), lines.join("\n")).expect("write");
        std::fs::write(out.join(format!("{file}.t1.json")), serde_json::to_string_pretty(&raw).unwrap()).expect("write");
        let usage: Vec<String> = raw.iter().map(|r| r["usage"].to_string()).collect();
        println!(
            "[hear] {file}: {secs} s video, {} s of sound in {n_pieces} pieces\n  now ({name}): {t_now} ms, {} in / {} out, {} lines\n  {t1_model}: {t_t1} ms, {words_n} words, {} lines, usage {}{}",
            sound_ms / 1000,
            after.0 - before.0,
            after.1 - before.1,
            now_text.lines().count(),
            lines.len(),
            usage.join(" | "),
            failed.map(|f| format!("\n  FAILED: {f}")).unwrap_or_default()
        );
    }
}

/// A YouTube video through the app's own path: `read_page` (its title only) and
/// `first_turn_block` (Gemini watching it; a page that plays one is read and watched together), on BYOK Gemini (NAVISUAL_DIGEST_MODELS=gemini:<model>)
/// or any other provider to see the note. NAVISUAL_YOUTUBE: addresses, `;`-separated. Prints the
/// outcome, times, tokens by kind and the steps with their times; writes the digest to
/// NAVISUAL_DIGEST_OUT.
#[tokio::test]
#[ignore]
async fn youtube_watch_live() {
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let mut config = Config::load(Some(&env_path));
    config.api_provider = provider.to_string();
    match provider {
        "gemini" => config.gemini_model = name.into(),
        "qwen" => config.qwen_model = name.into(),
        "openai" => config.openai_model = name.into(),
        other => panic!("unknown provider {other:?}"),
    }
    let session_dir = std::env::temp_dir().join(format!("navisual-youtube-{}", std::process::id()));
    let mut router = AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir), None);
    for address in env("NAVISUAL_YOUTUBE").split(';') {
        let t0 = Instant::now();
        let page = match read_page(address, None).await {
            Ok(p) => p,
            // The eval has no hidden browser view to fall back on (`read_page`).
            Err(e) => {
                println!("[youtube] {address}: not read ({e})");
                continue;
            }
        };
        let t_read = t0.elapsed().as_millis();
        let videos: Vec<&str> = page.doc.videos().collect();
        if !videos.is_empty() {
            println!("[youtube] {address}: a page of {} chars that plays {videos:?}", page.doc.text_len());
        }
        let t1 = Instant::now();
        let before = tokens(&mut router);
        let page = std::sync::Arc::new(page);
        let (_, followed, outcome) = super::first_turn_block(&mut router, &page).await;
        let after = tokens(&mut router);
        let by_kind = router.gemini().and_then(|g| g.take_modalities()).map(|v| v.to_string()).unwrap_or_default();
        println!(
            "[youtube] {address}: title {:?} in {t_read} ms; {outcome:?} in {} ms, {} in / {} out; by kind {by_kind}",
            page.doc.source.title,
            t1.elapsed().as_millis(),
            after.0 - before.0,
            after.1 - before.1
        );
        if let Some(f) = followed {
            for s in &f.digest.steps {
                let at = s.at.map(|a| format!("{}:{:02}", a / 60, a % 60)).unwrap_or_default();
                println!("  {:>2} {at:>6} {}", s.n, s.action);
            }
            let id = address.rsplit(['=', '/']).next().unwrap_or("video");
            std::fs::write(out.join(format!("youtube-{id}.json")), serde_json::to_string_pretty(&f.digest).unwrap())
                .expect("write digest");
        }
    }
}

/// The card's "keep watching" through the app's own path: each item of NAVISUAL_WATCH_ON
/// (`;`-separated; a YouTube or page address, or a video file) read and digested as a first turn
/// is (`first_turn_block`), then watched on (`watch_on`) up to NAVISUAL_WATCH_ON_TIMES times
/// (default 1) while there is more. NAVISUAL_DIGEST_MODELS=provider:model. Prints each stretch's
/// steps with their times and tokens; writes the final digest to NAVISUAL_DIGEST_OUT.
/// Red marks on real pages' pictures (`marks`): each page of NAVISUAL_PAGES (`;`-separated) read
/// as the app reads it; prints every picture's mark lines, and with NAVISUAL_MARKS_DUMP saves the
/// pictures sent (`<page>-<n>.jpg`) to check them by eye.
#[tokio::test]
#[ignore]
async fn marks_live() {
    let dump = std::env::var("NAVISUAL_MARKS_DUMP").ok().map(PathBuf::from);
    for (k, url) in env("NAVISUAL_PAGES").split(';').enumerate() {
        let t0 = Instant::now();
        let page = match read_page(url, None).await {
            Ok(p) => p,
            Err(e) => {
                println!("[marks] {url}: not read ({e})");
                continue;
            }
        };
        let marked = page.pictures.read.iter().filter(|p| p.text.iter().any(|l| l.starts_with("Marked by"))).count();
        println!("[marks] page {k} {url}: {} pictures, {marked} with marks, {} ms", page.pictures.read.len(), t0.elapsed().as_millis());
        for p in &page.pictures.read {
            let lines: Vec<&String> = p.text.iter().filter(|l| l.starts_with("Marked by")).collect();
            println!("  picture {} ({}x{}): {} mark(s)", p.n, p.width, p.height, lines.len());
            for l in lines {
                println!("    {l}");
            }
            if let Some(d) = &dump {
                std::fs::create_dir_all(d).ok();
                std::fs::write(d.join(format!("{k}-{}.jpg", p.n)), &p.jpeg).ok();
            }
        }
    }
}

/// The app's own log lines, printed, so a live eval shows what the app would log.
struct PrintLog;

impl log::Log for PrintLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            println!("    log: {}", r.args());
        }
    }
    fn flush(&self) {}
}

fn print_log() {
    if log::set_logger(&PrintLog).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

#[tokio::test]
#[ignore]
async fn watch_on_live() {
    print_log();
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let mut config = Config::load(Some(&env_path));
    config.api_provider = provider.to_string();
    match provider {
        "gemini" => config.gemini_model = name.into(),
        "qwen" => config.qwen_model = name.into(),
        "openai" => config.openai_model = name.into(),
        other => panic!("unknown provider {other:?}"),
    }
    let times: usize = std::env::var("NAVISUAL_WATCH_ON_TIMES").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let session_dir = std::env::temp_dir().join(format!("navisual-watch-on-{}", std::process::id()));
    let router = tokio::sync::Mutex::new(AiRouter::new(config, CostTracker::new(None), SessionManager::new(session_dir), None));
    let show = |f: &super::route::Followed, from: usize| {
        for s in f.digest.steps.iter().skip(from) {
            let at = s.at.map(|a| format!("{}:{:02}", a / 60, a % 60)).unwrap_or_default();
            let pic = s.image.map(|n| format!(" [picture {n}]")).unwrap_or_default();
            println!("  {:>3} {at:>6} {}{pic}", s.n, s.action);
        }
    };
    for item in env("NAVISUAL_WATCH_ON").split(';') {
        let t0 = Instant::now();
        let path = PathBuf::from(item);
        let page = if path.is_file() {
            // As the panel's 📎 does: whole to a model that watches video, else frames and sound.
            let (attached, note) = super::read_video_file(&router, path.clone(), super::no_progress()).await.expect("read video");
            println!(
                "[watch-on] {item}: read in {} ms; sent whole: {}; note {note:?}",
                t0.elapsed().as_millis(),
                attached.inline.as_ref().map(|v| format!("{} KB, {}-{} ms", v.bytes / 1024, v.from_ms, v.to_ms)).unwrap_or("no".into())
            );
            super::read_attached(attached).await
        } else {
            match read_page(item, None).await {
                Ok(p) => p,
                Err(e) => {
                    println!("[watch-on] {item}: not read ({e})");
                    continue;
                }
            }
        };
        let before = tokens(&mut *router.lock().await);
        let (_, followed, outcome) = super::first_turn_block(&mut *router.lock().await, &std::sync::Arc::new(page)).await;
        let after = tokens(&mut *router.lock().await);
        println!(
            "[watch-on] {item}: {outcome:?} in {} ms, {} in / {} out",
            t0.elapsed().as_millis(),
            after.0 - before.0,
            after.1 - before.1
        );
        let Some(mut f) = followed else { continue };
        println!("  first stretch: {} steps; more: {:?}", f.digest.steps.len(), f.more);
        show(&f, 0);
        for _ in 0..times {
            if f.more.is_none() {
                break;
            }
            let (t1, before, had) = (Instant::now(), tokens(&mut *router.lock().await), f.digest.steps.len());
            match super::watch_on(&router, &mut f, super::no_progress()).await {
                Ok(w) => {
                    let after = tokens(&mut *router.lock().await);
                    println!(
                        "  watched on {}-{} s (part {:?}): {} steps added in {} ms, {} in / {} out; more: {:?}",
                        w.from_s,
                        w.to_s,
                        w.part,
                        w.added,
                        t1.elapsed().as_millis(),
                        after.0 - before.0,
                        after.1 - before.1,
                        f.more
                    );
                    show(&f, had);
                }
                Err(code) => {
                    println!("  watching on failed: {code}");
                    break;
                }
            }
        }
        let id: String = item.rsplit(['=', '/', '\\']).next().unwrap_or("video").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        std::fs::write(out.join(format!("watch-on-{id}.json")), serde_json::to_string_pretty(&f.digest).unwrap()).expect("write digest");
    }
    // An uploaded video is deleted in the background (`FileGuard`): let the last one finish.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
}

/// Plan 4.4: can Qwen watch a video itself, as Gemini does? Each file in NAVISUAL_VIDEO
/// (`;`-separated, small enough to go inline: DashScope takes base64 under 10 MB) is sent to
/// BYOK Qwen (NAVISUAL_DIGEST_MODELS=qwen:<omni model>) as a `video_url` data URL in the digest
/// request Gemini gets (`watch::messages`), its JSON mode and thinking off as the app sends it.
/// NAVISUAL_QWEN_PREFIX: the data URL's start (default `data:video/mp4;base64,`). Prints the
/// time, the usage by kind and the steps with their times; writes the digest to
/// NAVISUAL_DIGEST_OUT.
#[tokio::test]
#[ignore]
async fn qwen_watch_live() {
    use base64::Engine as _;
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let model = env("NAVISUAL_DIGEST_MODELS");
    let (provider, name) = model.split_once(':').expect("provider:model");
    assert_eq!(provider, "qwen", "this measures Qwen");
    let prefix = std::env::var("NAVISUAL_QWEN_PREFIX").unwrap_or_else(|_| "data:video/mp4;base64,".into());
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let config = Config::load(Some(&env_path));
    let key = config.qwen_api_key.clone().expect("a Qwen key");
    let url = format!("{}/chat/completions", config.qwen_base_url.trim_end_matches('/'));
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(300)).build().unwrap();
    for path in env("NAVISUAL_VIDEO").split(';') {
        let path = PathBuf::from(path);
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(&path).expect("read video");
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let mut msgs = super::watch::messages(&file, None, "x", None, None);
        let parts = msgs[1]["content"].as_array_mut().unwrap();
        parts[1] = json!({"type": "video_url", "video_url": {"url": format!("{prefix}{b64}")}});
        let mut body = crate::ai::one_call::chat_json_body(name, &msgs, &digest::tool(), true, true, Some(digest::MAX_TOKENS));
        body["enable_thinking"] = json!(false);
        let t0 = Instant::now();
        let resp = match http.post(&url).bearer_auth(&key).json(&body).send().await {
            Ok(r) => r,
            Err(e) => {
                println!("[qwen-watch] {file}: request failed after {} ms: {e}", t0.elapsed().as_millis());
                continue;
            }
        };
        let status = resp.status();
        let answer: serde_json::Value = resp.json().await.unwrap_or_default();
        let ms = t0.elapsed().as_millis();
        if !status.is_success() {
            println!("[qwen-watch] {file}: HTTP {status} after {ms} ms: {}", answer["error"]);
            continue;
        }
        println!("[qwen-watch] {file}: {:.1} MB inline ({:.1} MB base64), {ms} ms, usage {}", bytes.len() as f64 / 1e6, b64.len() as f64 / 1e6, answer["usage"]);
        match crate::ai::one_call::chat_answer(&answer, "Qwen", &digest::tool()) {
            Ok((args, _, _)) => {
                let d = digest::parse(&args);
                println!("[qwen-watch] {file}: digest {:?}, {} steps", d.kind, d.steps.len());
                for s in args["steps"].as_array().into_iter().flatten() {
                    println!("    {} | {}", s["at"].as_str().unwrap_or("-"), s["action"].as_str().unwrap_or(""));
                }
                std::fs::write(out.join(format!("{file}.qwen-watch.json")), serde_json::to_string_pretty(&args).unwrap())
                    .expect("write digest");
            }
            Err(e) => println!("[qwen-watch] {file}: unreadable answer: {e:#}; content {}", answer["choices"][0]["message"]["content"]),
        }
    }
}

/// The Windows-only compressor (`compress`) on each video in NAVISUAL_VIDEO: NAVISUAL_COMPRESS is
/// `max_width,interval_ms,video_bps,aac|mp3|none[,hw|sw[,quality[,gop[,from_ms[,window_ms]]]]]` (default `1280,500,150000,mp3`); the MP4s go to
/// NAVISUAL_DIGEST_OUT. Prints the size, frames and time.
#[test]
#[ignore]
fn compress_live() {
    let out = PathBuf::from(env("NAVISUAL_DIGEST_OUT"));
    std::fs::create_dir_all(&out).expect("out dir");
    let spec = std::env::var("NAVISUAL_COMPRESS").unwrap_or_else(|_| "1280,500,150000,mp3".into());
    let f: Vec<&str> = spec.split(',').collect();
    let settings = super::compress::Settings {
        max_width: f[0].parse().unwrap(),
        interval_ms: f[1].parse().unwrap(),
        video_bps: f[2].parse().unwrap(),
        sound: match f[3] {
            "aac" => super::compress::Sound::Aac,
            "mp3" => super::compress::Sound::Mp3,
            _ => super::compress::Sound::None,
        },
        hardware: f.get(4).is_some_and(|v| *v == "hw"),
        quality: f.get(5).and_then(|v| v.parse().ok()),
        gop: f.get(6).and_then(|v| v.parse().ok()),
        from_ms: f.get(7).and_then(|v| v.parse().ok()).unwrap_or(0),
        window_ms: f.get(8).and_then(|v| v.parse().ok()),
    };
    for path in env("NAVISUAL_VIDEO").split(';') {
        let path = PathBuf::from(path);
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        let target = out.join(format!("{stem}.mp4"));
        let t0 = Instant::now();
        match super::compress::compress(&path, &target, settings, &|_| true) {
            Ok(m) => {
                let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                println!(
                    "[compress] {stem}: {:.1} MB -> {:.2} MB ({:.2} MB/min), {}x{}, {} frames to {} s of {:?} (cut {}), {} ms ({spec})",
                    std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) as f64 / 1e6,
                    size as f64 / 1e6,
                    size as f64 / 1e6 / (m.duration_ms as f64 / 60_000.0),
                    m.width,
                    m.height,
                    m.frames,
                    m.duration_ms / 1000,
                    m.length_ms.map(|l| l / 1000),
                    m.cut,
                    t0.elapsed().as_millis()
                );
            }
            Err(e) => println!("[compress] {stem}: failed: {e:#}"),
        }
    }
}

/// The guide at the end of a long page's first part (the founder, 2026-12-08: when there is more,
/// the model must be told). NAVISUAL_PAGES: one long page, digested once by the first of
/// NAVISUAL_DIGEST_MODELS (`provider:model`, comma-separated); then each model is asked, as a
/// typed reply after the part's last step, what comes next, NAVISUAL_ROUNDS times (default 3),
/// with the line about the unread rest (`Followed::more_line`) and without it. The screen is the
/// part's last picture. Prints each answer's instructions.
#[tokio::test]
#[ignore]
async fn more_line_live() {
    use base64::Engine as _;
    let models: Vec<String> = env("NAVISUAL_DIGEST_MODELS").split(',').map(|s| s.trim().to_string()).collect();
    let rounds: usize = std::env::var("NAVISUAL_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let router_for = |model: &str| {
        let (provider, name) = model.split_once(':').expect("provider:model");
        let mut config = Config::load(Some(&env_path));
        config.api_provider = provider.to_string();
        match provider {
            "gemini" => config.gemini_model = name.into(),
            "qwen" => config.qwen_model = name.into(),
            "openai" => config.openai_model = name.into(),
            other => panic!("unknown provider {other:?}"),
        }
        let dir = std::env::temp_dir().join(format!("navisual-more-line-{}", std::process::id()));
        AiRouter::new(config, CostTracker::new(None), SessionManager::new(dir), None)
    };
    let page = std::sync::Arc::new(read_page(&env("NAVISUAL_PAGES"), None).await.expect("read page"));
    let (_, followed, outcome) = super::first_turn_block(&mut router_for(&models[0]), &page).await;
    let followed = followed.unwrap_or_else(|| panic!("not digested: {outcome:?}"));
    let last = followed.digest.steps.last().expect("steps").clone();
    let pieces = page.doc.parts(digest::MAX_PART_TOKENS);
    // The last step's own picture when it has one: the screen as it should look there.
    let shot = page.picture_jpeg(last.image.unwrap_or(0)).map(<[u8]>::to_vec).unwrap_or_else(|| {
        page.picture_inputs_in(pieces[0].clone()).into_iter().rev().find_map(|p| p.jpeg).expect("a picture").to_vec()
    });
    println!("[more-line] the screen: picture {:?}", last.image);
    let task = std::env::var("NAVISUAL_TASK").unwrap_or_else(|_| "Follow this LibreOffice Calc guide".into());
    let shot = base64::engine::general_purpose::STANDARD.encode(shot);
    println!("[more-line] {} steps in part 1 of {}; the last: {}", followed.digest.steps.len(), pieces.len(), last.action);
    let without = super::route::Followed { more: None, ..followed.clone() };
    // NAVISUAL_REPLY: the user's words, `{n}` for the last step's number (default English).
    let reply = match std::env::var("NAVISUAL_REPLY") {
        Ok(r) => r.replace("{n}", &last.n.to_string()),
        Err(_) => format!("I've done step {} ({}). What's next?", last.n, last.action),
    };
    for model in &models {
        let mut router = router_for(model);
        for (arm, f) in [("with", &followed), ("without", &without)] {
            for round in 1..=rounds {
                let context = format!("[Current Window Info] Window title: \"Untitled 1 - LibreOffice Calc\"\n\n{}", f.turn_block());
                let prompt = crate::compose_continuation_prompt(&reply, "", &context, &task, None, "auto");
                match router.send_guidance_request(&prompt, Some(&shot), None, |_, _| {}).await {
                    Ok(r) => {
                        let said: Vec<&str> = r.steps.iter().map(|s| s.instruction.as_str()).collect();
                        println!("[more-line] {model} {arm} r{round}: {}", said.join(" / "));
                    }
                    Err(e) => println!("[more-line] {model} {arm} r{round}: FAILED {e:#}"),
                }
            }
        }
    }
}

/// Tokens per character, by kind of character, as the vendors count them (2026-12-09: the founder
/// asked that every language's page be cut into parts by tokens, not characters). NAVISUAL_PAGES:
/// comma-separated pages, read the app's way; each page's text (`to_text`, what a part is cut
/// from) is counted by Gemini's countTokens and OpenAI's input_tokens, both free, and printed
/// beside its ASCII, CJK and other characters.
#[tokio::test]
#[ignore]
async fn token_rate_live() {
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let config = Config::load(Some(&env_path));
    let client = reqwest::Client::new();
    for url in env("NAVISUAL_PAGES").split(',').map(str::trim) {
        let page = read_page(url, None).await.expect("read page");
        let text = page.doc.to_text();
        let (ascii, cjk, other) = digest::char_kinds(&text);
        println!("[tokens] {url}: {} chars = {ascii} ascii + {cjk} cjk + {other} other; estimate {}", text.chars().count(), digest::est_tokens(&text));
        if let Some(key) = config.gemini_api_key.as_deref() {
            let r: serde_json::Value = client
                .post("https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash:countTokens")
                .header("x-goog-api-key", key)
                .json(&json!({"contents": [{"parts": [{"text": text}]}]}))
                .send()
                .await
                .expect("gemini")
                .json()
                .await
                .expect("gemini json");
            println!("[tokens]   gemini: {}", r["totalTokens"]);
        }
        if let Some(key) = config.openai_api_key.as_deref() {
            let r: serde_json::Value = client
                .post("https://api.openai.com/v1/responses/input_tokens")
                .bearer_auth(key)
                .json(&json!({"model": "gpt-6-luna", "input": text}))
                .send()
                .await
                .expect("openai")
                .json()
                .await
                .expect("openai json");
            println!("[tokens]   openai: {}", r.get("input_tokens").unwrap_or(&r));
        }
    }
}

/// Whether the models say which tutorial step they are on (`tutorial_step`, 2026-12-09), and
/// whether asking changes turn 1 (rule 21). NAVISUAL_PAGES: one long page, digested and read on to
/// part 2 by the first of NAVISUAL_DIGEST_MODELS, so the list a turn carries is the founder's case
/// of 2026-12-08: part 2 read, the user still in part 1. Then each model is asked:
/// - turn 1, with the request's clause naming tutorial_step and without it (`arm`);
/// - "I've done step K", for each K in NAVISUAL_STEPS (default 5,20,40,64), with the list as a
///   turn carries it when the model has not said where the user is.
///
/// NAVISUAL_ROUNDS times each (default 3). Prints the step reported and the first instruction.
#[tokio::test]
#[ignore]
async fn tutorial_step_live() {
    use base64::Engine as _;
    let models: Vec<String> = env("NAVISUAL_DIGEST_MODELS").split(',').map(|s| s.trim().to_string()).collect();
    let rounds: usize = std::env::var("NAVISUAL_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let ks: Vec<u32> = std::env::var("NAVISUAL_STEPS")
        .unwrap_or_else(|_| "5,20,40,64".into())
        .split(',')
        .filter_map(|k| k.trim().parse().ok())
        .collect();
    let env_path = PathBuf::from(env("LOCALAPPDATA")).join("com.navisual.app").join(".env");
    let router_for = |model: &str| {
        let (provider, name) = model.split_once(':').expect("provider:model");
        let mut config = Config::load(Some(&env_path));
        config.api_provider = provider.to_string();
        match provider {
            "gemini" => config.gemini_model = name.into(),
            "qwen" => config.qwen_model = name.into(),
            "openai" => config.openai_model = name.into(),
            other => panic!("unknown provider {other:?}"),
        }
        let dir = std::env::temp_dir().join(format!("navisual-step-{}", std::process::id()));
        AiRouter::new(config, CostTracker::new(None), SessionManager::new(dir), None)
    };
    let url = env("NAVISUAL_PAGES");
    let page = std::sync::Arc::new(read_page(&url, None).await.expect("read page"));
    let (block, followed, outcome) = super::first_turn_block(&mut router_for(&models[0]), &page).await;
    let mut followed = followed.unwrap_or_else(|| panic!("not digested: {outcome:?}"));
    let part1 = followed.digest.steps.len();
    let reader = tokio::sync::Mutex::new(router_for(&models[0]));
    let done = super::watch_on(&reader, &mut followed, super::no_progress()).await.expect("read on");
    println!("[step] part 1: {part1} steps; part 2 added {}; turns carry {:?}", done.added, followed.list_range());
    let shot_for = |n: u32| {
        let pic = followed.digest.steps.iter().filter(|s| s.n >= n).find_map(|s| s.image).unwrap_or(1);
        let jpeg = page.picture_jpeg(pic).map(<[u8]>::to_vec).expect("a picture");
        (pic, base64::engine::general_purpose::STANDARD.encode(jpeg))
    };
    let task = std::env::var("NAVISUAL_TASK").unwrap_or_else(|_| format!("Follow this guide to learn Calc: {url}"));
    let window = "[Current Window Info] Window title: \"Untitled 1 - LibreOffice Calc\"";
    let clause = ", and give the number of the step you are on as tutorial_step";
    assert!(block.contains(clause), "the request names the field");
    for model in &models {
        let mut router = router_for(model);
        let (pic, shot) = shot_for(1);
        for (arm, b) in [("asked", block.clone()), ("not-asked", block.replace(clause, ""))] {
            for round in 1..=rounds {
                let context = format!("{window}\n\n{b}");
                let prompt = crate::compose_turn1_prompt(&task, &context, None, "auto");
                match router.send_guidance_request(&prompt, Some(&shot), None, |_, _| {}).await {
                    Ok(r) => println!(
                        "[step] {model} turn1 {arm} r{round} (picture {pic}): step {:?} | {}",
                        r.tutorial_step,
                        r.steps.first().map(|s| s.instruction.as_str()).unwrap_or("")
                    ),
                    Err(e) => println!("[step] {model} turn1 {arm} r{round}: FAILED {e:#}"),
                }
            }
        }
        // NAVISUAL_AT=1: the turn before said the user was at step K, as a real session's turns
        // do; K is then part 1's last step less 2, its last, and 10 into part 2.
        let at = std::env::var("NAVISUAL_AT").is_ok();
        let p1 = part1 as u32;
        let ks = if at { vec![p1 - 2, p1, p1 + 10] } else { ks.clone() };
        for &k in &ks {
            let Some(step) = followed.digest.steps.iter().find(|s| s.n == k).cloned() else { continue };
            let (pic, shot) = shot_for(k + 1);
            let reply = format!("I've done step {k} ({}). What's next?", step.action);
            let mut f = followed.clone();
            if at {
                f.set_at_step(k);
            }
            println!("[step] {model} done {k}: the list carries {:?}", f.list_range());
            for round in 1..=rounds {
                let context = format!("{window}\n\n{}", f.turn_block());
                let prompt = crate::compose_continuation_prompt(&reply, "", &context, &task, None, "auto");
                match router.send_guidance_request(&prompt, Some(&shot), None, |_, _| {}).await {
                    Ok(r) => println!(
                        "[step] {model} done {k} r{round} (picture {pic}): step {:?} | {}",
                        r.tutorial_step,
                        r.steps.first().map(|s| s.instruction.as_str()).unwrap_or("")
                    ),
                    Err(e) => println!("[step] {model} done {k} r{round}: FAILED {e:#}"),
                }
            }
        }
    }
}
