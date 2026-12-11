//! The tutorial a session is following, kept after the first turn (plan 3.3).
//!
//! The digested list goes in front of the first request; the session stores only what the user
//! typed, so from turn 2 on the model would never see the list again. The session keeps it here,
//! and with `TUTORIAL_LIST_EACH_TURN` on (the default) every later turn carries the whole list
//! again. Which step the user is on is the model's to judge, from the screen and the conversation.
//!
//! What was tried first and taken out (2026-12-05/06): every later turn carried only a stretch of
//! the list around the step local code guessed the user was on, by matching the answer's target
//! names against the steps. On a tutorial with alternative parts the guess went wrong in two live
//! runs of two (wikiHow's "5 ways to check if your computer is 64-bit": the model chose the
//! Windows 11 part, the guess sat in Windows 7's, because "System" is in both) and it needed a
//! new rule after each. The whole list is ~700 tokens for 17 steps, about a tenth of a turn, and
//! the model has the screen to judge by; the founder agreed to drop the guess (2026-12-06).
//! The switch exists to measure whether later turns need the list at all.

use serde::{Deserialize, Serialize};

use super::digest::{Digest, Kind, Risk};

/// What the panel's tutorial card shows (plan 3.6): the tutorial's own words, never a guess at
/// which step the user is on -- that is the model's to judge. Risky steps carry their marks so the
/// card can show them whatever the model remembers to say (plan 3.3: risk is local code's job).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Card {
    /// `tutorial`, `sections` or `reference`.
    pub kind: &'static str,
    pub title: String,
    pub url: String,
    pub host: String,
    pub platform: String,
    pub steps: Vec<CardStep>,
    pub sections: Vec<CardSection>,
    /// The part the user chose to follow on the card; None while the model picks.
    pub chosen: Option<u32>,
    /// How many facts a help page gave (a reference has no steps).
    pub facts: usize,
    /// `system` or `windows_version` when the tutorial may not match this computer
    /// ([`platform_mismatch`]); the card says so with `platform` and `this_os`.
    pub mismatch: Option<&'static str>,
    /// This computer's Windows, as a person names it ("Windows 11").
    pub this_os: String,
    /// Seconds of video taken in so far, when there is more to watch and the card can offer it
    /// ([`More`]); None otherwise.
    pub more_after_s: Option<u64>,
    /// A long page read in parts: [parts read, parts in all], when there is more to read and the
    /// card can offer it; None otherwise.
    pub more_parts: Option<[usize; 2]>,
    /// Seconds of video the next "keep watching" takes in, for its price on managed (relay
    /// `video.ts`: by the minute); None when unknown or not a video.
    pub more_next_s: Option<u64>,
}

/// This computer's Windows as a person names it ("Windows 11"), read once; empty when unreadable.
fn this_os() -> &'static str {
    static OS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    OS.get_or_init(|| {
        crate::capture::os_version()
            .map(|v| v.split(" (").next().unwrap_or_default().to_string())
            .unwrap_or_default()
    })
}

/// Whether a tutorial written for `written_for` (the digest's words: "macOS", "Windows 10",
/// "Windows, macOS") may not match this computer (`this_os`, "Windows 11"), judged by local code
/// so the card says it every time (plan 3.6, "这篇是写给 Mac 的"):
/// - `system`: it names another system and not Windows;
/// - `windows_version`: it names exactly one Windows version, and this computer runs another.
///
/// Nothing when it names no system, the web, or Windows among others.
pub fn platform_mismatch(written_for: &str, this_os: &str) -> Option<&'static str> {
    let lower = written_for.to_lowercase();
    let tokens: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).collect();
    let has = |names: &[&str]| tokens.iter().any(|t| names.contains(t));
    if !has(&["windows", "win", "win10", "win11"]) {
        let other = has(&[
            "mac", "macos", "osx", "macbook", "imac", "linux", "ubuntu", "debian", "fedora", "android", "ios", "ipados",
            "iphone", "ipad", "chromeos", "chromebook",
        ]) || lower.contains("os x")
            || lower.contains("chrome os");
        return other.then_some("system");
    }
    let version = |t: &str| match t {
        "win10" => Some("10"),
        "win11" => Some("11"),
        "7" | "8" | "10" | "11" | "xp" | "vista" => Some(match t {
            "7" => "7",
            "8" => "8",
            "10" => "10",
            "11" => "11",
            "xp" => "xp",
            _ => "vista",
        }),
        _ => None,
    };
    let mut named: Vec<&str> = tokens.iter().filter_map(|t| version(t)).collect();
    named.sort_unstable();
    named.dedup();
    let ours = this_os.to_lowercase();
    let ours = ours.split_whitespace().nth(1).and_then(version);
    match (named.as_slice(), ours) {
        ([theirs], Some(ours)) if *theirs != ours => Some("windows_version"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CardSection {
    pub n: u32,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CardStep {
    pub n: u32,
    pub section: Option<u32>,
    pub action: String,
    pub risk: Vec<Risk>,
    /// The tutorial's own picture of this step, when it was kept with the session
    /// (`tutorial_picture` reads it), and where in it the control is.
    pub image: Option<u32>,
    pub where_in_image: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Followed {
    /// Scheme, host and path (`for_log`): the query can hold a one-time token.
    pub url: String,
    pub digest: Digest,
    /// Whether later turns carry the list (`Config::tutorial_list_each_turn`, read when the
    /// tutorial was digested, so a session keeps the setting it started with).
    #[serde(default = "yes")]
    pub each_turn: bool,
    /// The alternative part the user chose on the card (plan 3.6); None while the model picks
    /// from the screen. Later turns carry only that part.
    #[serde(default)]
    pub chosen: Option<u32>,
    /// The tutorial's pictures kept with the session (`tutorial-<n>.jpg` beside its frames), by
    /// their number in the page: the ones a step shows (plan 3.3).
    #[serde(default)]
    pub pictures: Vec<u32>,
    /// What is left of the tutorial past one request -- its videos past the budget
    /// (`watch::WATCH_BUDGET_S`), or a long page's later parts -- for the card's "watch on" or
    /// "keep reading"; None when everything was taken in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<More>,
    /// A long page read in parts: the first step of each part after the first, in reading order.
    /// Turns carry the part the user is on, not every part (the founder, 2026-12-08: the list
    /// goes by part).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_starts: Vec<u32>,
    /// The list step the model last said the user is on (`tutorial_step` in its answer); None
    /// until it says. Which part a turn carries follows it, never the part read last: on
    /// 2026-12-08 the founder pressed "keep reading" twice while on step ~20, the list moved to
    /// steps 105-146, and the model guided on from memory past the steps it could no longer see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_step: Option<u32>,
}

/// Steps of the neighbouring parts a turn carries with the user's part: where it picks up from,
/// and where it goes on to.
const PART_OVERLAP: u32 = 3;

/// The rest of a tutorial, past what one request takes in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct More {
    /// Seconds of video taken in so far, every part counted; 0 for a page's text.
    pub watched_s: u64,
    pub from: MoreFrom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MoreFrom {
    /// Videos Gemini watches by their address: where the next part starts (which video, which
    /// second).
    Watch { videos: Vec<super::watch::Clip>, next: (usize, u64) },
    /// A video file read on this computer, from `next_ms` on. Its path is not saved with the
    /// session, so a reopened session cannot watch on. `next_picture` numbers the next part's
    /// frames after this part's.
    File {
        #[serde(skip)]
        path: Option<std::path::PathBuf>,
        name: String,
        next_ms: u64,
        next_picture: usize,
        /// The video's length, for the price of the next stretch on the card.
        #[serde(default)]
        length_ms: Option<u64>,
    },
    /// A long page's later parts (`TutorialDoc::parts`): part `next` (from 0) of `parts` is read
    /// next. The page and its pictures stay in memory only, so a reopened session cannot read on.
    Text {
        #[serde(skip)]
        page: Option<KeptPage>,
        next: usize,
        parts: usize,
    },
}

/// A page kept for reading its later parts. Two are equal when they are the same page in memory.
#[derive(Clone)]
pub struct KeptPage(pub std::sync::Arc<super::ReadPage>);

impl PartialEq for KeptPage {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for KeptPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeptPage({})", super::for_log(&self.0.doc.source.url))
    }
}

impl More {
    /// Whether the rest can be watched now.
    pub fn available(&self) -> bool {
        match &self.from {
            MoreFrom::Watch { .. } => true,
            MoreFrom::File { path, .. } => path.is_some(),
            MoreFrom::Text { page, .. } => page.is_some(),
        }
    }
}

fn yes() -> bool {
    true
}

impl Followed {
    pub fn new(url: &str, digest: Digest, each_turn: bool) -> Self {
        Self {
            url: super::for_log(url),
            digest,
            each_turn,
            chosen: None,
            pictures: Vec::new(),
            more: None,
            part_starts: Vec::new(),
            at_step: None,
        }
    }

    /// The last step number in the list; 0 when it has none.
    fn last_step(&self) -> u32 {
        self.digest.steps.iter().map(|s| s.n).max().unwrap_or(0)
    }

    /// The steps a turn's list carries, first and last: the part the user is on (`at_step`, the
    /// first part until the model says), with `PART_OVERLAP` steps of the parts either side. The
    /// whole list for a tutorial read in one go.
    pub fn list_range(&self) -> (u32, u32) {
        let last = self.last_step();
        if self.part_starts.is_empty() {
            return (1, last);
        }
        let at = self.at_step.unwrap_or(1);
        let starts: Vec<u32> = std::iter::once(1).chain(self.part_starts.iter().copied()).collect();
        let p = starts.iter().rposition(|&s| s <= at).unwrap_or(0);
        let end = starts.get(p + 1).map_or(last, |&next| next - 1);
        (starts[p].saturating_sub(PART_OVERLAP).max(1), (end + PART_OVERLAP).min(last))
    }

    /// Record the step the model says the user is on; a number outside the list is ignored.
    /// Returns whether the stretch of the list a turn carries moved, for the log.
    pub fn set_at_step(&mut self, n: u32) -> bool {
        if n == 0 || n > self.last_step() || self.at_step == Some(n) {
            return false;
        }
        let before = self.list_range();
        self.at_step = Some(n);
        self.list_range() != before
    }

    /// What a prompt says when the tutorial goes on past what was read (the founder, 2026-12-08):
    /// the model would otherwise call the last step listed the end. Only while the card can offer
    /// the rest; empty otherwise.
    pub fn more_line(&self) -> String {
        let Some(m) = self.more.as_ref().filter(|m| m.available()) else { return String::new() };
        // The list stops short of what was read: the rest comes with a later turn, not a button.
        if self.list_range().1 < self.last_step() {
            return String::new();
        }
        let (what, button, zh) = match &m.from {
            MoreFrom::Text { next, parts, .. } => (
                format!("the page is long and is read in {parts} parts, and {next} of them {} been read so far", if *next == 1 { "has" } else { "have" }),
                "Keep reading",
                "继续整理",
            ),
            _ => (format!("only the first {} minutes of its video have been watched", m.watched_s.div_ceil(60)), "Keep watching", "继续看"),
        };
        format!(
            "This is not the whole tutorial: {what}, so more steps follow the ones listed. When the user \
has done the last step listed, do not say the tutorial is finished: say the rest has not been read yet, \
and that the \"{button}\" button on the tutorial card in the panel (\"{zh}\" in Chinese) adds the next part. \
The panel is not in the screenshot: the user presses the button themselves; do not point at it.\n"
        )
    }

    pub fn card(&self) -> Card {
        let d = &self.digest;
        Card {
            kind: match d.kind {
                Kind::Reference => "reference",
                Kind::Sections => "sections",
                _ => "tutorial",
            },
            title: d.title.clone(),
            url: self.url.clone(),
            host: url::Url::parse(&self.url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()))
                .unwrap_or_default(),
            platform: d.platform.clone(),
            steps: d
                .steps
                .iter()
                .map(|s| CardStep {
                    n: s.n,
                    section: s.section,
                    action: s.action.clone(),
                    risk: s.risk.clone(),
                    image: s.image.filter(|n| self.pictures.contains(n)),
                    where_in_image: s.where_in_image.clone(),
                })
                .collect(),
            sections: d.sections.iter().map(|s| CardSection { n: s.n, title: s.title.clone() }).collect(),
            chosen: self.chosen,
            facts: d.facts.len(),
            mismatch: platform_mismatch(&d.platform, this_os()),
            // Unreadable: the system is still known to be Windows.
            this_os: if this_os().is_empty() { "Windows".into() } else { this_os().to_string() },
            more_after_s: self
                .more
                .as_ref()
                .filter(|m| m.available() && !matches!(m.from, MoreFrom::Text { .. }))
                .map(|m| m.watched_s),
            more_parts: self.more.as_ref().filter(|m| m.available()).and_then(|m| match m.from {
                MoreFrom::Text { next, parts, .. } => Some([next, parts]),
                _ => None,
            }),
            more_next_s: self.more.as_ref().filter(|m| m.available()).and_then(|m| match &m.from {
                MoreFrom::Watch { videos, next } => {
                    let (parts, _) = super::watch::plan(videos, *next, super::watch::WATCH_BUDGET_S);
                    Some(parts.iter().map(|p| p.to_s - p.from_s).sum())
                }
                MoreFrom::File { next_ms, length_ms, .. } => Some(
                    length_ms
                        .map(|l| l.saturating_sub(*next_ms).min(super::watch::WATCH_BUDGET_S * 1000))
                        .unwrap_or(super::watch::WATCH_BUDGET_S * 1000)
                        .div_ceil(1000),
                ),
                MoreFrom::Text { .. } => None,
            }),
        }
    }

    /// The pictures the steps show, by number, each once: the ones worth keeping.
    pub fn step_pictures(&self) -> Vec<u32> {
        let mut n: Vec<u32> = self.digest.steps.iter().filter_map(|s| s.image).collect();
        n.sort_unstable();
        n.dedup();
        n
    }

    /// The file a kept picture is stored under, beside the session's frames.
    pub fn picture_file(n: u32) -> String {
        format!("tutorial-{n}.jpg")
    }

    /// Follow one of the alternative parts (`Some(n)`, one the digest has), or let the model pick
    /// again (`None`). False when there is no such part.
    pub fn choose(&mut self, part: Option<u32>) -> bool {
        match part {
            Some(n) if self.digest.kind != Kind::Sections || !self.digest.sections.iter().any(|s| s.n == n) => false,
            _ => {
                self.chosen = part;
                true
            }
        }
    }

    /// What a prompt says when the tutorial was written for another system: carry it over, say
    /// so once. Judged here against this computer, not left to the model to notice. Empty
    /// otherwise; another Windows version needs nothing, since every turn names this one
    /// (`[System]`) and the screen decides.
    pub fn system_line(&self, first: bool) -> String {
        system_line(&self.digest.platform, this_os(), first)
    }

    /// What a turn after the first carries: the whole list with the rules the first request gave,
    /// or a reference page's facts. Empty when the switch is off or there is nothing to carry.
    pub fn turn_block(&self) -> String {
        let d = &self.digest;
        if !self.each_turn || !d.usable() {
            return String::new();
        }
        if d.kind == Kind::Reference {
            return format!(
                "[Reference] Still at hand: the help page \"{}\" ({}), as in the first request. Use \
these facts where they fit; the screen decides the route.\n{}{}[End of reference]",
                d.title,
                self.url,
                d.list_text(),
                self.more_line()
            );
        }
        format!(
            "[Tutorial] Still following the tutorial \"{}\" ({}), as in the first request. Work out \
from the screen and the conversation which step the user is on, give its number as tutorial_step, and \
guide from there in order, using \
the names exactly as written; when the tutorial and the screen disagree, say so in one short clause and \
guide by the screen. Before a step marked RISK, say what it does and let the user decide.\n{}{}{}[End of tutorial]",
            d.title,
            self.url,
            self.system_line(false),
            {
                let (from, to) = self.list_range();
                d.list_text_range(self.chosen, from, to)
            },
            self.more_line()
        )
    }
}

/// [`Followed::system_line`] for a given computer. The first request asks the model to say it
/// once; later turns only to keep carrying the steps over, so it is not said every turn.
fn system_line(written_for: &str, this_os: &str, first: bool) -> String {
    if platform_mismatch(written_for, this_os) != Some("system") {
        return String::new();
    }
    let os = if this_os.is_empty() { "Windows" } else { this_os };
    let say = if first { "Say so once, then carry" } else { "Keep carrying" };
    format!(
        "This computer runs {os}, and the tutorial is written for {written_for}. {say} each step over to how \
it is done on {os}, its keys and menu names included; where {os} has no counterpart, say so.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tutorial::digest::{Section, Step};

    fn followed(n: usize, each_turn: bool) -> Followed {
        let steps = (1..=n)
            .map(|i| Step { n: i as u32, action: format!("Do {i}"), controls: vec![format!("C{i}")], ..Default::default() })
            .collect();
        Followed::new(
            "https://example.com/how-to?token=secret",
            Digest { title: "Replace text".into(), steps, ..Default::default() },
            each_turn,
        )
    }

    #[test]
    fn a_later_turn_carries_the_whole_list_and_no_query() {
        let mut f = followed(17, true);
        f.digest.kind = Kind::Sections;
        f.digest.sections = vec![Section { n: 1, title: "Windows 7".into() }, Section { n: 2, title: "Windows 11".into() }];
        f.digest.steps[0].section = Some(1);
        f.digest.steps[9].section = Some(2);
        let block = f.turn_block();
        assert!(block.starts_with("[Tutorial] Still following the tutorial \"Replace text\" (https://example.com/how-to)"), "{block}");
        assert!(!block.contains("secret"), "no query in the prompt");
        assert!(block.contains("## Part 1: Windows 7\n1. Do 1 | on screen: \"C1\"\n"), "{block}");
        assert!(block.contains("## Part 2: Windows 11\n10. Do 10"), "{block}");
        assert!(block.contains("17. Do 17") && block.contains("alternative parts"), "{block}");
        assert!(block.ends_with("[End of tutorial]"), "{block}");
    }

    #[test]
    fn a_part_chosen_on_the_card_is_the_only_part_carried() {
        let mut f = followed(4, true);
        f.digest.kind = Kind::Sections;
        f.digest.sections = vec![Section { n: 1, title: "Zip".into() }, Section { n: 2, title: "Unzip".into() }];
        f.digest.steps[0].section = None; // before every part
        f.digest.steps[1].section = Some(1);
        f.digest.steps[2].section = Some(2);
        f.digest.steps[3].section = Some(2);
        assert!(!f.choose(Some(3)), "no such part");
        assert_eq!(f.chosen, None);
        assert!(f.choose(Some(2)));
        let b = f.turn_block();
        assert!(b.contains("1. Do 1") && !b.contains("2. Do 2"), "the other part is left out: {b}");
        assert!(b.contains("## Part 2: Unzip\n3. Do 3") && b.contains("4. Do 4"), "{b}");
        assert!(b.contains("the user chose Part 2: Unzip. Guide by that part."), "{b}");
        assert!(!b.contains("Pick the one"), "{b}");
        let c = f.card();
        assert_eq!(c.chosen, Some(2));
        assert_eq!(c.sections[1].title, "Unzip");
        // Back to the model's pick: every part again.
        assert!(f.choose(None));
        let b = f.turn_block();
        assert!(b.contains("2. Do 2") && b.contains("Pick the one"), "{b}");
        // A tutorial without alternative parts has nothing to choose.
        let mut plain = followed(2, true);
        assert!(!plain.choose(Some(1)));
        // A session saved before the choice existed loads with none.
        let mut v = serde_json::to_value(&f).unwrap();
        v.as_object_mut().unwrap().remove("chosen");
        assert_eq!(serde_json::from_value::<Followed>(v).unwrap().chosen, None);
    }

    #[test]
    fn the_card_offers_a_steps_picture_only_when_it_was_kept() {
        let mut f = followed(3, true);
        f.digest.steps[0].image = Some(4);
        f.digest.steps[0].where_in_image = "top right".into();
        f.digest.steps[1].image = Some(2);
        f.digest.steps[2].image = Some(4);
        assert_eq!(f.step_pictures(), [2, 4], "each picture once, in order");
        assert_eq!(Followed::picture_file(4), "tutorial-4.jpg");
        assert!(crate::ai::session::safe_frame_name(&Followed::picture_file(4)));
        f.pictures = vec![4];
        let c = f.card();
        assert_eq!((c.steps[0].image, c.steps[0].where_in_image.as_str()), (Some(4), "top right"));
        assert_eq!(c.steps[1].image, None, "picture 2 was not kept");
        // A session saved before pictures were kept loads with none.
        let mut v = serde_json::to_value(&f).unwrap();
        v.as_object_mut().unwrap().remove("pictures");
        assert!(serde_json::from_value::<Followed>(v).unwrap().pictures.is_empty());
    }

    #[test]
    fn the_switch_off_carries_nothing() {
        assert_eq!(followed(3, false).turn_block(), "");
        assert_eq!(followed(0, true).turn_block(), "");
    }

    #[test]
    fn a_help_page_carries_its_facts() {
        let mut f = followed(0, true);
        f.digest.kind = Kind::Reference;
        assert_eq!(f.turn_block(), "", "no facts, nothing");
        f.digest.facts = vec!["Tools > Options > Load/Save".into()];
        let b = f.turn_block();
        assert!(b.starts_with("[Reference] Still at hand: the help page \"Replace text\" (https://example.com/how-to)"), "{b}");
        assert!(b.ends_with("- Tools > Options > Load/Save\n[End of reference]"), "{b}");
    }

    #[test]
    fn a_tutorial_kept_before_the_switch_existed_carries_the_list() {
        let v = serde_json::json!({"url": "https://example.com/a", "digest": followed(2, true).digest, "last_guided": 1});
        let f: Followed = serde_json::from_value(v).unwrap();
        assert!(f.each_turn);
    }

    #[test]
    fn the_card_shows_the_tutorials_own_steps_and_their_risks() {
        let mut f = followed(3, true);
        f.url = "https://www.example.com/how-to".into();
        f.digest.steps[1].risk = vec![Risk::Install];
        let c = f.card();
        assert_eq!((c.kind, c.title.as_str(), c.host.as_str()), ("tutorial", "Replace text", "example.com"));
        assert_eq!(c.steps.iter().map(|s| (s.n, s.action.as_str())).collect::<Vec<_>>(), [(1, "Do 1"), (2, "Do 2"), (3, "Do 3")]);
        assert_eq!(c.steps[1].risk, [Risk::Install]);
        assert!(c.steps[0].risk.is_empty());
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["steps"][1]["risk"][0], "install", "the panel reads snake_case risk names");
        assert_eq!(c.mismatch, None, "no platform named, nothing flagged");
    }

    #[test]
    fn a_tutorial_for_another_system_is_flagged_by_local_code() {
        let w11 = "Windows 11";
        for other in ["macOS", "Mac", "Mac OS X", "macOS Sonoma", "Linux (Ubuntu)", "Android", "iOS", "iPhone", "ChromeOS"] {
            assert_eq!(platform_mismatch(other, w11), Some("system"), "{other}");
        }
        // Windows among others, the web, or nothing named: no flag.
        for fine in ["Windows", "Windows, macOS", "Windows and Mac", "web", "", "Windows 11", "Windows 10 and 11"] {
            assert_eq!(platform_mismatch(fine, w11), None, "{fine}");
        }
        // One other Windows version named.
        assert_eq!(platform_mismatch("Windows 10", w11), Some("windows_version"));
        assert_eq!(platform_mismatch("Win10", w11), Some("windows_version"));
        assert_eq!(platform_mismatch("Windows 11 (24H2)", "Windows 10"), Some("windows_version"));
        assert_eq!(platform_mismatch("Windows 7", "Windows 11"), Some("windows_version"));
        // This computer's version unreadable: no version flag, a system flag still.
        assert_eq!(platform_mismatch("Windows 10", ""), None);
        assert_eq!(platform_mismatch("macOS", ""), Some("system"));
        // "ios" is a word, not a substring of "Windows" or "studios".
        assert_eq!(platform_mismatch("Adobe studios", w11), None);
    }

    #[test]
    fn the_prompt_says_to_carry_a_mac_tutorial_over_once() {
        let first = system_line("macOS", "Windows 11", true);
        assert!(first.starts_with("This computer runs Windows 11, and the tutorial is written for macOS. Say so once"), "{first}");
        let later = system_line("macOS", "Windows 11", false);
        assert!(later.contains("Keep carrying") && !later.contains("Say so"), "{later}");
        assert_eq!(system_line("Windows 10", "Windows 11", true), "", "a Windows version needs no line");
        assert_eq!(system_line("", "Windows 11", true), "");
        assert_eq!(system_line("macOS", "", true).matches("Windows").count(), 3, "unreadable: plain Windows");
    }

    #[test]
    fn the_next_stretch_of_video_is_priced_by_what_is_left() {
        let mut f = followed(3, true);
        let file = |next_ms, length_ms| More {
            watched_s: 900,
            from: MoreFrom::File { path: Some("v.mp4".into()), name: "v.mp4".into(), next_ms, next_picture: 1, length_ms },
        };
        f.more = Some(file(900_000, Some(1_665_000)));
        assert_eq!(f.card().more_next_s, Some(765));
        f.more = Some(file(900_000, Some(3_600_000)));
        assert_eq!(f.card().more_next_s, Some(900));
        f.more = Some(file(900_000, None));
        assert_eq!(f.card().more_next_s, Some(900), "unknown length: the whole budget");
        let clip = |length_s| super::super::watch::Clip { url: "https://www.youtube.com/watch?v=aaaaaaaaaaa".into(), length_s };
        f.more = Some(More { watched_s: 900, from: MoreFrom::Watch { videos: vec![clip(Some(1360))], next: (0, 900) } });
        assert_eq!(f.card().more_next_s, Some(460));
    }

    #[test]
    fn a_long_pages_rest_is_offered_while_the_page_is_in_memory() {
        let page = crate::tutorial::ReadPage {
            doc: crate::tutorial::TutorialDoc {
                source: crate::tutorial::Source { url: "https://a.example/long".into(), title: None, lang: None },
                blocks: Vec::new(),
            },
            #[cfg(windows)]
            pictures: Default::default(),
            more: None,
            inline: None,
            video_s: None,
        };
        let mut f = followed(3, true);
        f.more = Some(More { watched_s: 0, from: MoreFrom::Text { page: Some(KeptPage(std::sync::Arc::new(page))), next: 1, parts: 3 } });
        let card = f.card();
        assert_eq!((card.more_parts, card.more_after_s, card.more_next_s), (Some([1, 3]), None, None));
        // The model is told the rest is unread, and where the button is.
        let b = f.turn_block();
        assert!(b.contains("read in 3 parts, and 1 of them has been read so far") && b.contains("\"Keep reading\""), "{b}");
        // Parts 2 and 3 read (steps 11-20, 21-30) while the model has not said where the user is:
        // turns stay on part 1 and three steps past it, the rest said to come later, no button.
        f.digest.steps = (1..=30).map(|i| Step { n: i, action: format!("Do {i}"), ..Default::default() }).collect();
        f.part_starts = vec![11, 21];
        f.more = None;
        assert_eq!(f.list_range(), (1, 13));
        let b = f.turn_block();
        assert!(b.contains("1. Do 1\n") && b.contains("13. Do 13\n") && !b.contains("14. Do 14\n"), "{b}");
        assert!(b.contains("(Steps 14 to 30 are left out here: they come later in the tutorial"), "{b}");
        // The model says the user is at step 12: part 2 with three steps either side.
        assert!(f.set_at_step(12));
        assert_eq!(f.list_range(), (8, 23));
        let b = f.turn_block();
        assert!(b.contains("(Steps 1 to 7 are left out here: they come earlier in the tutorial. To go back"), "{b}");
        assert!(b.contains("8. Do 8\n") && b.contains("23. Do 23\n") && !b.contains("7. Do 7\n"), "{b}");
        // Within the part it does not move; a number past the list is ignored.
        assert!(!f.set_at_step(15));
        assert!(!f.set_at_step(31) && f.at_step == Some(15));
        // In the last part read, with more of the page unread: the button is named again.
        assert!(f.set_at_step(25));
        assert_eq!(f.list_range(), (18, 30));
        f.more = Some(More { watched_s: 0, from: MoreFrom::Text { page: None, next: 3, parts: 4 } });
        assert!(!f.turn_block().contains("Keep reading"), "a saved session cannot read on");
        // Saved and reopened: where the user is and where the parts start stay.
        let back: Followed = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        assert!(matches!(back.more.as_ref().unwrap().from, MoreFrom::Text { page: None, next: 3, parts: 4 }));
        assert_eq!((back.card().more_parts, back.part_starts.as_slice(), back.at_step), (None, &[11, 21][..], Some(25)));
        assert!(!back.turn_block().contains("not the whole tutorial"));
    }

    #[test]
    fn the_more_line_waits_until_the_list_reaches_what_was_read() {
        let page = crate::tutorial::ReadPage {
            doc: crate::tutorial::TutorialDoc {
                source: crate::tutorial::Source { url: "https://a.example/long".into(), title: None, lang: None },
                blocks: Vec::new(),
            },
            #[cfg(windows)]
            pictures: Default::default(),
            more: None,
            inline: None,
            video_s: None,
        };
        let mut f = followed(20, true);
        f.part_starts = vec![11];
        f.more = Some(More { watched_s: 0, from: MoreFrom::Text { page: Some(KeptPage(std::sync::Arc::new(page))), next: 2, parts: 3 } });
        // On part 1: the list stops at 13, and later steps come with a later turn.
        assert!(!f.turn_block().contains("Keep reading"));
        // On part 2, the last read: the unread rest is the button's.
        f.set_at_step(11);
        let b = f.turn_block();
        assert!(b.contains("read in 3 parts, and 2 of them have been read so far") && b.contains("\"Keep reading\""), "{b}");
    }
}
