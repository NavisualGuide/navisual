//! A tutorial video's narration as text with times (plan 4.4, the general way): one request per
//! ten minutes of sound to a model that hears, through the same forced tool call every provider
//! client already sends (`one_call`). The transcript then goes to the digest beside the frames,
//! so the model that writes the steps need not hear at all.

use anyhow::{bail, Result};
use base64::Engine;
use serde_json::{json, Value};

/// Sound sent in one request at most: a transcript of ten minutes is a few thousand tokens.
pub const PIECE_MS: u64 = 600_000;
/// Room for a long transcript; a model that thinks spends some of it first.
pub const MAX_TOKENS: u32 = 16_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub at_ms: u64,
    pub text: String,
}

pub fn tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "transcript",
            "description": "The narration of a software tutorial video, written down with the time each part starts.",
            "parameters": {
                "type": "object",
                "properties": {
                    "speech": {"type": "boolean", "description": "false when nothing is said: only music, silence or noise."},
                    "language": {"type": "string", "description": "The language spoken, as a code: en, zh, de."},
                    "segments": {
                        "type": "array",
                        "description": "What is said, in order: a sentence or a few short ones each, at most about 20 seconds.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "start": {"type": "string", "description": "When it starts, m:ss from the start of this sound."},
                                "text": {"type": "string", "description": "Word for word, in the language spoken. Not translated."}
                            },
                            "required": ["start", "text"]
                        }
                    }
                },
                "required": ["speech", "segments"]
            }
        }
    })
}

const SYSTEM: &str = "You write down the narration of a software tutorial video, so that another model can turn it into steps. \
Write what is said word for word, in the language spoken; do not translate, summarise or correct it. \
Keep the names of menus, buttons, keys, settings and typed values exactly as said. \
Leave out music and sounds. Give each segment the time it starts, from the start of this sound.";

/// The request for one piece of sound (an MP3) that lasts `ms`.
pub fn messages(mp3: &[u8], ms: u64) -> Vec<Value> {
    let data = base64::engine::general_purpose::STANDARD.encode(mp3);
    vec![
        json!({"role": "system", "content": SYSTEM}),
        json!({"role": "user", "content": [
            {"type": "text", "text": format!("The sound of a tutorial video, {} long:", clock(ms))},
            {"type": "input_audio", "input_audio": {"data": format!("data:audio/mp3;base64,{data}"), "format": "mp3"}}
        ]}),
    ]
}

/// The segments of one piece, their times moved by `offset_ms` (where the piece starts) and kept
/// within the piece; `None` when the model heard no speech.
pub fn parse(args: &Value, offset_ms: u64, piece_ms: u64) -> Result<Option<Vec<Segment>>> {
    let segments = args["segments"].as_array().cloned().unwrap_or_default();
    if args["speech"] == json!(false) && segments.is_empty() {
        return Ok(None);
    }
    let mut out: Vec<Segment> = Vec::new();
    for s in &segments {
        let text = s["text"].as_str().unwrap_or("").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let at = s["start"].as_str().and_then(parse_clock).or_else(|| s["start"].as_f64().map(|v| (v * 1000.0) as u64));
        let Some(at) = at else { continue };
        out.push(Segment { at_ms: offset_ms + at.min(piece_ms), text });
    }
    if out.is_empty() && !segments.is_empty() {
        bail!("no segment had a time");
    }
    out.sort_by_key(|s| s.at_ms);
    Ok(Some(out))
}

/// `m:ss`, `h:mm:ss` or seconds, with or without a fraction, as ms.
pub(super) fn parse_clock(s: &str) -> Option<u64> {
    let s = s.trim().trim_start_matches('[').trim_end_matches(']');
    let mut total = 0.0f64;
    for part in s.split(':') {
        total = total * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    (total >= 0.0).then_some((total * 1000.0) as u64)
}

/// `m:ss` (or `h:mm:ss`).
pub fn clock(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// Loud enough to hold speech: the average level of 16-bit sound above about -55 dB. The
/// Wikipedia screencast measured -66 dB (nothing said), narrated ones -24 to -30.
pub fn has_sound(pcm: &[i16]) -> bool {
    if pcm.is_empty() {
        return false;
    }
    let mean_sq = pcm.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / pcm.len() as f64;
    let db = 10.0 * (mean_sq / (32768.0f64 * 32768.0)).max(1e-12).log10();
    db > -55.0
}

/// What came of a video's sound.
#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    Said { lang: Option<String>, segments: Vec<Segment> },
    /// Silent, or only music: nothing to write down.
    NothingSaid,
    /// The model in use is not sent sound (`AiRouter::hears`).
    CannotHear,
    /// A request failed; the reason is in the log.
    Failed,
}

/// Every piece of sound (`video::sound_pieces`) written down by the model in use, one request
/// each, in order. One failed piece fails the whole: half a narration with no word that the
/// rest is missing would read as the whole tutorial.
/// The router is locked only around each request (`send_tool_unlocked`), so guidance goes on
/// while a long video is heard.
pub async fn run(router: &tokio::sync::Mutex<crate::ai::router::AiRouter>, pieces: &[(u64, u64, Vec<u8>)]) -> Heard {
    if pieces.is_empty() {
        return Heard::NothingSaid;
    }
    if !router.lock().await.hears() {
        return Heard::CannotHear;
    }
    let (mut all, mut lang) = (Vec::new(), None);
    for (offset, ms, mp3) in pieces {
        let started = std::time::Instant::now();
        let sent = crate::ai::router::send_tool_unlocked(router, messages(mp3, *ms), tool(), MAX_TOKENS, None).await;
        let parsed = sent.and_then(|(args, input, output)| {
            log::info!(
                "[tutorial] transcript of {}-{}: {input} in / {output} out, {} ms",
                clock(*offset),
                clock(offset + ms),
                started.elapsed().as_millis()
            );
            lang = lang.take().or_else(|| args["language"].as_str().filter(|l| !l.is_empty()).map(str::to_string));
            parse(&args, *offset, *ms)
        });
        match parsed {
            Ok(Some(s)) => all.extend(s),
            Ok(None) => {}
            Err(e) => {
                log::warn!("[tutorial] transcript of {}-{} failed: {e:#}", clock(*offset), clock(offset + ms));
                return Heard::Failed;
            }
        }
    }
    if all.is_empty() {
        Heard::NothingSaid
    } else {
        Heard::Said { lang, segments: all }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_in_every_form_and_moved_by_the_piece() {
        assert_eq!(parse_clock("1:05"), Some(65_000));
        assert_eq!(parse_clock("[0:07.5]"), Some(7_500));
        assert_eq!(parse_clock("1:02:03"), Some(3_723_000));
        assert_eq!(parse_clock("12"), Some(12_000));
        assert_eq!(parse_clock("soon"), None);
        let args = json!({"speech": true, "segments": [
            {"start": "0:40", "text": "Then open Path."},
            {"start": "0:05", "text": "Draw a circle."},
            {"start": "12:00", "text": "Past the end."},
            {"start": "0:50", "text": "  "}
        ]});
        let s = parse(&args, 600_000, 600_000).unwrap().unwrap();
        assert_eq!(s.iter().map(|s| s.at_ms).collect::<Vec<_>>(), vec![605_000, 640_000, 1_200_000]);
        assert_eq!(s[0].text, "Draw a circle.");
        assert_eq!(parse(&json!({"speech": false, "segments": []}), 0, 1).unwrap(), None);
        assert!(parse(&json!({"speech": true, "segments": [{"start": "x", "text": "a"}]}), 0, 1).is_err());
    }

    #[test]
    fn silence_and_speech_levels() {
        assert!(!has_sound(&[]));
        assert!(!has_sound(&vec![10i16; 16_000]));
        assert!(has_sound(&(0..16_000).map(|i| if i % 2 == 0 { 3000 } else { -3000 }).collect::<Vec<i16>>()));
        assert_eq!(clock(65_000), "1:05");
        assert_eq!(clock(3_723_000), "1:02:03");
    }
}
