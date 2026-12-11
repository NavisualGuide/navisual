//! A tutorial video Gemini watches itself (plan 4.4, the first way): the file uploaded to Google
//! (or a YouTube address), and one digest request that names it. Picture and sound are
//! understood together, where the general way (`video`, `transcribe`) reads frames here and has
//! the sound written down first.
//!
//! Gemini only, and BYOK only for now: the managed relay would have to open the upload (plan 4.4,
//! "to be verified"; `GeminiClient::upload_file` sends the bytes with no key to test that shape).
//! The steps carry the time each is shown at (`Step::at`, asked as m:ss), so a local file's
//! frames can be cut at those times.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// How sharp the frames Gemini sees are: `low`, `medium` or `high` (Google's media resolution);
/// `None` leaves it to Google.
pub type Resolution = Option<&'static str>;

const VIDEO_NOTE: &str = "\n\nThe tutorial is a video, attached; watch it with its sound. Take \
the steps from what is done on screen and what is said; when they disagree, trust the screen. \
Copy on-screen names as they appear on screen. There are no numbered pictures: leave image \
empty and give each step at, when it is shown being done, as m:ss.";

/// The digest request for a watched video. `uri` is an uploaded file's (with its `mime`) or a
/// YouTube address (no mime).
pub fn messages(name: &str, length_ms: Option<u64>, uri: &str, mime: Option<&str>, resolution: Resolution) -> Vec<Value> {
    let length = length_ms.map(|ms| format!(", {} long", super::transcribe::clock(ms))).unwrap_or_default();
    let mut file = json!({"uri": uri, "end_s": WATCH_BUDGET_S});
    if let Some(m) = mime {
        file["mime"] = json!(m);
    }
    if let Some(r) = resolution {
        file["resolution"] = json!(r);
    }
    vec![
        json!({"role": "system", "content": format!("{}{VIDEO_NOTE}", super::digest::SYSTEM)}),
        json!({"role": "user", "content": [
            {"type": "text", "text": format!("[Tutorial video] {name}{length}")},
            {"type": "file_data", "file_data": file},
        ]}),
    ]
}

/// A watched video's request ([`messages`]) with its stretch ending at `to_s` rather than the
/// budget, when the video's length is known: on managed the relay charges the stretch's minutes.
pub fn with_stretch(mut messages: Vec<Value>, to_s: Option<u64>) -> Vec<Value> {
    if let Some(to) = to_s {
        for m in messages.iter_mut() {
            if let Some(parts) = m.get_mut("content").and_then(Value::as_array_mut) {
                for p in parts.iter_mut().filter(|p| p["type"] == "file_data") {
                    p["file_data"]["end_s"] = json!(to);
                }
            }
        }
    }
    messages
}

const EMBEDDED_NOTE: &str = "

The page also plays videos where it says [Video: ...]. The ones attached below are watched with their sound, in the order the page plays them, each from and to the time its label gives; a video not attached was not watched. Take the steps from the page and the videos together, one step for what both show. Copy on-screen names as they appear on screen. Give at, as m:ss, for a step a video shows being done.";

/// A page's digest request (`digest::messages`) with the parts of the videos it embeds that fit
/// the budget ([`plan`]) attached, for Gemini to watch alongside the text and pictures (plan
/// 4.4: an embedded player counts as its link).
pub fn with_embedded(mut messages: Vec<Value>, parts: &[Part]) -> Vec<Value> {
    if let Some(system) = messages.first_mut().and_then(|m| m.get_mut("content")) {
        if let Some(text) = system.as_str() {
            *system = json!(format!("{text}{EMBEDDED_NOTE}"));
        }
    }
    if let Some(content) = messages.get_mut(1).and_then(|m| m.get_mut("content")).and_then(Value::as_array_mut) {
        for p in parts {
            content.extend(p.attached());
        }
    }
    messages
}

const CONTINUED_NOTE: &str = "\n\nThe tutorial is a video, or videos, watched in parts: the steps \
already taken from the parts before are listed, and the next part is attached, each video from and \
to the time its label gives. Watch it with its sound and give only the steps it adds after those, \
numbered on from them; do not repeat a step already listed. Take the steps from what is done on screen \
and what is said; when they disagree, trust the screen. Copy on-screen names as they appear on screen. \
Leave image empty and give each step at, when it is shown being done, as m:ss of its video.";

/// The digest request for the next part of watched videos (the card's "watch on"): the steps so
/// far as text, and the videos to watch now, each after its label ([`Part::attached`],
/// [`inline_parts`]).
pub fn continued(title: &str, so_far: &str, last_step: u32, videos: Vec<Value>) -> Vec<Value> {
    let mut content = vec![json!({"type": "text", "text": format!(
        "[Tutorial video, continued] {title}\nSteps already taken, 1 to {last_step}:\n{so_far}"
    )})];
    content.extend(videos);
    vec![
        json!({"role": "system", "content": format!("{}{CONTINUED_NOTE}", super::digest::SYSTEM)}),
        json!({"role": "user", "content": content}),
    ]
}

/// A video file sent whole (plan 4.4): its label and `video`, the part that carries it (a data
/// URL for Qwen, the uploaded file for Gemini: `tutorial::video_part`). A later stretch made
/// smaller is a clip of its own, whose clock starts at 0:00; the label says where it stands in
/// the video, and the steps' times are moved by its start after (`watch_on`). A file sent as it
/// is keeps the video's own clock.
pub fn inline_parts(v: &super::InlineVideo, video: Value) -> [Value; 2] {
    let clock = super::transcribe::clock;
    let label = if v.from_ms > 0 && v.compressed {
        format!(
            "[Video: {}, the part from {} to {}, as a clip whose own clock starts at 0:00; give at by the clip's clock]",
            v.name,
            clock(v.from_ms),
            clock(v.to_ms)
        )
    } else {
        format!("[Video: {}, from {} to {}]", v.name, clock(v.from_ms), clock(v.to_ms))
    };
    [json!({"type": "text", "text": label}), video]
}

/// The digest request for a video file sent whole: as [`messages`], with the video (`video`).
pub fn inline_messages(v: &super::InlineVideo, video: Value) -> Vec<Value> {
    let length = super::transcribe::clock(v.length_ms.unwrap_or(v.to_ms));
    let mut content = vec![json!({"type": "text", "text": format!("[Tutorial video] {}, {length} long", v.name)})];
    content.extend(inline_parts(v, video));
    vec![
        json!({"role": "system", "content": format!("{}{VIDEO_NOTE}", super::digest::SYSTEM)}),
        json!({"role": "user", "content": content}),
    ]
}

/// How much video one request watches, every video counted together: 15 minutes for now (the
/// founder, 2026-12-08; to be tuned on cost and use before release). Beyond it the card offers
/// to watch on. A local video file is read in the same stretches (`video`).
pub const WATCH_BUDGET_S: u64 = 900;

/// A video Gemini watches by its address, and its length when YouTube said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub url: String,
    pub length_s: Option<u64>,
}

/// A stretch of one video to watch, in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub url: String,
    pub from_s: u64,
    pub to_s: u64,
}

impl Part {
    /// The label and the video, as the request carries them.
    pub fn attached(&self) -> [Value; 2] {
        let (from, to) = (super::transcribe::clock(self.from_s * 1000), super::transcribe::clock(self.to_s * 1000));
        let mut file = json!({"uri": self.url, "end_s": self.to_s});
        if self.from_s > 0 {
            file["start_s"] = json!(self.from_s);
        }
        [
            json!({"type": "text", "text": format!("[Video: {}, watched from {from} to {to}]", self.url)}),
            json!({"type": "file_data", "file_data": file}),
        ]
    }
}

/// The parts of `videos` to watch next, from video `from.0` at second `from.1`, in order until
/// `budget` seconds are taken, and where the part after them starts (None: nothing is left).
/// A video whose length is unknown takes what is left of the budget and is taken to go on.
pub fn plan(videos: &[Clip], from: (usize, u64), budget: u64) -> (Vec<Part>, Option<(usize, u64)>) {
    let (mut i, mut at, mut left) = (from.0, from.1, budget);
    let mut parts = Vec::new();
    while i < videos.len() && left > 0 {
        let v = &videos[i];
        let take = match v.length_s {
            Some(len) if at >= len => {
                (i, at) = (i + 1, 0);
                continue;
            }
            Some(len) => (len - at).min(left),
            None => left,
        };
        parts.push(Part { url: v.url.clone(), from_s: at, to_s: at + take });
        left -= take;
        at += take;
        if v.length_s.is_some_and(|len| at >= len) {
            (i, at) = (i + 1, 0);
        }
    }
    let next = (i < videos.len()).then_some((i, at));
    (parts, next)
}

/// The videos as clips, each with its length from YouTube's page, asked all at once (a page's
/// videos are few: Gemini takes ten a request, and more are not watched).
pub async fn clips(urls: &[String]) -> Vec<Clip> {
    let asked = urls.iter().take(MAX_VIDEOS).map(|u| async move { Clip { url: u.clone(), length_s: youtube_length(u).await } });
    futures_util::future::join_all(asked).await
}

/// Videos a page may have watched, in page order; the rest are not.
pub const MAX_VIDEOS: usize = 10;

/// A YouTube video's length in seconds, read from its public watch page (no key); None when the
/// page does not say (a consent page, a changed layout), and the video is then watched as if it
/// went on. The address is YouTube's own, as for the title.
async fn youtube_length(address: &str) -> Option<u64> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().ok()?;
    let r = client.get(address).header("Accept-Language", "en").send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    let len = length_in(&r.text().await.ok()?);
    log::info!("[tutorial] {address}: {len:?} s long");
    len
}

/// The length a YouTube watch page states: its player data's `"lengthSeconds":"634"`, else its
/// `<meta itemprop="duration" content="PT10M34S">`.
fn length_in(html: &str) -> Option<u64> {
    let digits = |s: &str| s.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u64>().ok();
    const SECONDS: &str = "\"lengthSeconds\":\"";
    const ISO: &str = "itemprop=\"duration\" content=\"PT";
    if let Some(i) = html.find(SECONDS) {
        if let Some(s) = digits(&html[i + SECONDS.len()..]).filter(|&s| s > 0) {
            return Some(s);
        }
    }
    let i = html.find(ISO)?;
    let rest = &html[i + ISO.len()..];
    let iso = &rest[..rest.find('"')?];
    let (mut total, mut n) = (0u64, String::new());
    for c in iso.chars() {
        match c {
            '0'..='9' => n.push(c),
            'H' | 'M' | 'S' => {
                let v: u64 = n.parse().ok()?;
                total += v * match c {
                    'H' => 3600,
                    'M' => 60,
                    _ => 1,
                };
                n.clear();
            }
            _ => return None,
        }
    }
    (total > 0).then_some(total)
}

/// A YouTube video's address in the one form Gemini takes (`https://www.youtube.com/watch?v=ID`),
/// from any of the forms people paste: `watch?v=`, `youtu.be/`, `/shorts/`, `/embed/`, `/live/`,
/// on www, m or music, or youtube-nocookie. None for anything else, a channel or a playlist
/// included.
pub fn youtube_address(address: &str) -> Option<String> {
    let u = url::Url::parse(address).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).or_else(|| host.strip_prefix("music.")).unwrap_or(&host);
    let mut path = u.path_segments()?.filter(|s| !s.is_empty());
    let id = match host {
        "youtu.be" => path.next()?.to_string(),
        "youtube.com" | "youtube-nocookie.com" => match path.next()? {
            "watch" => u.query_pairs().find(|(k, _)| k == "v")?.1.into_owned(),
            "shorts" | "embed" | "live" | "v" => path.next()?.to_string(),
            _ => return None,
        },
        _ => return None,
    };
    let ok = id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then(|| format!("https://www.youtube.com/watch?v={id}"))
}

/// A YouTube video's title, from YouTube's public oEmbed (no key); None when it does not answer.
/// The address is YouTube's own, so asking YouTube about it tells YouTube nothing new.
pub async fn youtube_title(address: &str) -> Option<String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().ok()?;
    let r = client
        .get("https://www.youtube.com/oembed")
        .query(&[("url", address), ("format", "json")])
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    let v: Value = r.json().await.ok()?;
    v["title"].as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string)
}

/// The mime type of a video file, by its extension, for a video sent as it is: an upload to
/// Google, a data URL to Qwen.
pub fn mime_of(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "mkv" => "video/x-matroska",
        "m4v" => "video/x-m4v",
        _ => "video/mp4",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watched_video_goes_as_a_file_part_with_its_resolution() {
        let m = messages("demo.mp4", Some(66_000), "https://files/abc", Some("video/mp4"), Some("high"));
        let body = crate::ai::one_call::gemini_body(&m, &super::super::digest::tool(), None);
        let parts = &body["contents"][0]["parts"];
        assert_eq!(parts[0]["text"], "[Tutorial video] demo.mp4, 1:06 long");
        assert_eq!(parts[1]["fileData"], json!({"fileUri": "https://files/abc", "mimeType": "video/mp4"}));
        assert_eq!(parts[1]["videoMetadata"], json!({"endOffset": "900s"}));
        assert_eq!(body["generationConfig"]["mediaResolution"], "MEDIA_RESOLUTION_HIGH");
        assert!(body["systemInstruction"]["parts"][0]["text"].as_str().unwrap().contains("give each step at, when it is shown being done, as m:ss"));
    }

    #[test]
    fn a_youtube_address_goes_with_no_mime_and_no_resolution_by_default() {
        let m = messages("Video", None, "https://www.youtube.com/watch?v=x", None, None);
        let body = crate::ai::one_call::gemini_body(&m, &super::super::digest::tool(), None);
        assert_eq!(body["contents"][0]["parts"][1]["fileData"], json!({"fileUri": "https://www.youtube.com/watch?v=x"}));
        assert_eq!(body["contents"][0]["parts"][1]["videoMetadata"], json!({"endOffset": "900s"}));
        assert!(body.get("generationConfig").is_none());
    }

    #[test]
    fn youtube_addresses_in_every_pasted_form_become_one() {
        let want = Some("https://www.youtube.com/watch?v=rZKBgV9a41A".to_string());
        for a in [
            "https://www.youtube.com/watch?v=rZKBgV9a41A",
            "https://youtube.com/watch?v=rZKBgV9a41A&t=42s",
            "https://m.youtube.com/watch?feature=share&v=rZKBgV9a41A",
            "https://youtu.be/rZKBgV9a41A?si=abc",
            "https://www.youtube.com/shorts/rZKBgV9a41A",
            "https://www.youtube.com/embed/rZKBgV9a41A?start=3",
            "https://www.youtube-nocookie.com/embed/rZKBgV9a41A",
            "https://www.youtube.com/live/rZKBgV9a41A",
        ] {
            assert_eq!(youtube_address(a), want, "{a}");
        }
        for a in [
            "https://www.youtube.com/@MicrosoftSupport",
            "https://www.youtube.com/playlist?list=PL123",
            "https://www.youtube.com/watch?v=short",
            "https://notyoutube.com/watch?v=rZKBgV9a41A",
            "https://www.bilibili.com/video/BV1xx411c7mD",
        ] {
            assert_eq!(youtube_address(a), None, "{a}");
        }
    }

    #[test]
    fn a_step_keeps_the_second_it_is_shown_at() {
        let d = super::super::digest::parse(&json!({"kind": "tutorial", "title": "t", "steps": [
            {"n": 1, "action": "Click Insert", "at": "0:08"},
            {"n": 2, "action": "Path > Difference", "at": "5:48"},
            // A bare number is not read: Gemini wrote 5:48 as 548.
            {"n": 3, "action": "Union", "at": 548},
        ]}));
        let at: Vec<Option<u32>> = d.steps.iter().map(|s| s.at).collect();
        assert_eq!(at, [Some(8), Some(348), None]);
    }

    #[test]
    fn an_embedded_video_rides_with_the_page() {
        let page = vec![json!({"role": "system", "content": "SYSTEM"}), json!({"role": "user", "content": [{"type": "text", "text": "page"}]})];
        let a = "https://www.youtube.com/watch?v=rZKBgV9a41A";
        let b = "https://www.youtube.com/watch?v=bbbbbbbbbbb";
        let parts = [Part { url: a.into(), from_s: 0, to_s: 300 }, Part { url: b.into(), from_s: 0, to_s: 600 }];
        let m = with_embedded(page, &parts);
        assert!(m[0]["content"].as_str().unwrap().starts_with("SYSTEM

The page also plays videos"));
        let c = m[1]["content"].as_array().unwrap();
        assert_eq!(c.len(), 5);
        assert_eq!(c[0]["text"], "page");
        assert_eq!(c[1]["text"], format!("[Video: {a}, watched from 0:00 to 5:00]"));
        assert_eq!(c[2]["file_data"], json!({"uri": a, "end_s": 300}));
        assert_eq!(c[4]["file_data"], json!({"uri": b, "end_s": 600}));
    }

    #[test]
    fn videos_are_watched_in_page_order_until_the_budget_is_taken() {
        let clip = |u: &str, l: Option<u64>| Clip { url: u.into(), length_s: l };
        let part = |u: &str, f: u64, t: u64| Part { url: u.into(), from_s: f, to_s: t };
        let v = [clip("a", Some(300)), clip("b", Some(1000)), clip("c", Some(60))];
        // a whole, then b up to the budget; b goes on.
        assert_eq!(plan(&v, (0, 0), 900), (vec![part("a", 0, 300), part("b", 0, 600)], Some((1, 600))));
        // Watching on: the rest of b, then c; nothing is left.
        assert_eq!(plan(&v, (1, 600), 900), (vec![part("b", 600, 1000), part("c", 0, 60)], None));
        // A video that ends where the budget does leaves the next one whole.
        assert_eq!(plan(&v[..2], (0, 0), 300), (vec![part("a", 0, 300)], Some((1, 0))));
        assert_eq!(plan(&v[..1], (0, 0), 300), (vec![part("a", 0, 300)], None));
        // An unknown length takes the rest of the budget and is taken to go on.
        let u = [clip("a", Some(300)), clip("x", None), clip("c", Some(60))];
        assert_eq!(plan(&u, (0, 0), 900), (vec![part("a", 0, 300), part("x", 0, 600)], Some((1, 600))));
        assert_eq!(plan(&u, (1, 600), 900), (vec![part("x", 600, 1500)], Some((1, 1500))));
        assert_eq!(plan(&[], (0, 0), 900), (vec![], None));
    }

    #[test]
    fn a_later_part_starts_where_the_last_one_stopped() {
        let p = [Part { url: "https://www.youtube.com/watch?v=x".into(), from_s: 900, to_s: 1800 }];
        let m = continued("Pants", "1. Click Add\n", 12, p.iter().flat_map(Part::attached).collect());
        let body = crate::ai::one_call::gemini_body(&m, &super::super::digest::tool(), None);
        let parts = &body["contents"][0]["parts"];
        assert!(parts[0]["text"].as_str().unwrap().starts_with("[Tutorial video, continued] Pants\nSteps already taken, 1 to 12:"));
        assert_eq!(parts[1]["text"], "[Video: https://www.youtube.com/watch?v=x, watched from 15:00 to 30:00]");
        assert_eq!(parts[2]["videoMetadata"], json!({"startOffset": "900s", "endOffset": "1800s"}));
        assert!(body["systemInstruction"]["parts"][0]["text"].as_str().unwrap().contains("give only the steps it adds after those"));
    }

    #[test]
    fn a_video_sent_whole_goes_as_a_video_url_with_its_stretch() {
        let v = |from_ms, to_ms| super::super::InlineVideo {
            name: "pants.webm".into(),
            data: std::sync::Arc::new(vec![0, 0, 0]),
            mime: "video/mp4".into(),
            from_ms,
            to_ms,
            length_ms: Some(1_665_000),
            bytes: 3,
            compressed: true,
            watcher: crate::ai::router::VideoWatcher::Qwen,
        };
        let url = json!({"type": "video_url", "video_url": {"url": "data:video/mp4;base64,AAAA"}});
        let m = inline_messages(&v(0, 900_000), url.clone());
        let c = m[1]["content"].as_array().unwrap();
        assert_eq!(c[0]["text"], "[Tutorial video] pants.webm, 27:45 long");
        assert_eq!(c[1]["text"], "[Video: pants.webm, from 0:00 to 15:00]");
        assert_eq!(c[2], json!({"type": "video_url", "video_url": {"url": "data:video/mp4;base64,AAAA"}}));
        // Qwen's body keeps it as it is (JSON mode, pictures on).
        let body = crate::ai::one_call::chat_json_body("qwen3.8-omni-flash", &m, &super::super::digest::tool(), true, true, Some(100));
        assert_eq!(body["messages"][1]["content"][2]["type"], "video_url");
        let later = inline_parts(&v(900_000, 1_665_000), url.clone());
        assert!(later[0]["text"].as_str().unwrap().contains("the part from 15:00 to 27:45, as a clip whose own clock starts at 0:00"));
        // A file sent as it is (Gemini, from its offsets) keeps the video's clock.
        let mut whole = v(900_000, 1_665_000);
        whole.compressed = false;
        assert_eq!(inline_parts(&whole, url)[0]["text"], "[Video: pants.webm, from 15:00 to 27:45]");
    }

    #[test]
    fn the_length_is_read_from_the_watch_page() {
        assert_eq!(length_in(r#"..."videoDetails":{"videoId":"x","lengthSeconds":"634","#), Some(634));
        assert_eq!(length_in(r#"<meta itemprop="duration" content="PT10M34S">"#), Some(634));
        assert_eq!(length_in(r#"<meta itemprop="duration" content="PT1H2M3S">"#), Some(3723));
        assert_eq!(length_in(r#""lengthSeconds":"0" <meta itemprop="duration" content="PT0M7S">"#), Some(7));
        assert_eq!(length_in("<html>consent</html>"), None);
    }
}
