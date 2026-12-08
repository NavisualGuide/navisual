//! A tutorial video Gemini watches itself (plan 4.4, the first way): the file uploaded to Google
//! (or a YouTube address), and one digest request that names it. Picture and sound are
//! understood together, where the general way (`video`, `transcribe`) reads frames here and has
//! the sound written down first.
//!
//! Gemini only, and BYOK only for now: the managed relay would have to open the upload (plan 4.4,
//! "to be verified"; `GeminiClient::upload_file` sends the bytes with no key to test that shape).
//! The steps carry the time each is shown at (`Step::at`, asked as m:ss), so a local file's
//! frames can be cut at those times.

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
    let mut file = json!({"uri": uri, "end_s": MAX_WATCH_S});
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

/// How much of a YouTube video Gemini watches: the first hour, as a local video is read (`video`).
pub const MAX_WATCH_S: u64 = 3600;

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

/// The mime type Google takes for a video file, by its extension. For the upload, which only
/// the eval does so far (`GeminiClient::upload_file`).
#[allow(dead_code)]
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
        assert_eq!(parts[1]["videoMetadata"], json!({"endOffset": "3600s"}));
        assert_eq!(body["generationConfig"]["mediaResolution"], "MEDIA_RESOLUTION_HIGH");
        assert!(body["systemInstruction"]["parts"][0]["text"].as_str().unwrap().contains("give each step at, when it is shown being done, as m:ss"));
    }

    #[test]
    fn a_youtube_address_goes_with_no_mime_and_no_resolution_by_default() {
        let m = messages("Video", None, "https://www.youtube.com/watch?v=x", None, None);
        let body = crate::ai::one_call::gemini_body(&m, &super::super::digest::tool(), None);
        assert_eq!(body["contents"][0]["parts"][1]["fileData"], json!({"fileUri": "https://www.youtube.com/watch?v=x"}));
        assert_eq!(body["contents"][0]["parts"][1]["videoMetadata"], json!({"endOffset": "3600s"}));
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
}
