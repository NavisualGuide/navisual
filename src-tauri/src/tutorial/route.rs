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
    pub sections: Vec<String>,
    /// How many facts a help page gave (a reference has no steps).
    pub facts: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CardStep {
    pub n: u32,
    pub section: Option<u32>,
    pub action: String,
    pub risk: Vec<Risk>,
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
}

fn yes() -> bool {
    true
}

impl Followed {
    pub fn new(url: &str, digest: Digest, each_turn: bool) -> Self {
        Self { url: super::for_log(url), digest, each_turn }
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
                .map(|s| CardStep { n: s.n, section: s.section, action: s.action.clone(), risk: s.risk.clone() })
                .collect(),
            sections: d.sections.iter().map(|s| s.title.clone()).collect(),
            facts: d.facts.len(),
        }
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
these facts where they fit; the screen decides the route.\n{}[End of reference]",
                d.title,
                self.url,
                d.list_text()
            );
        }
        format!(
            "[Tutorial] Still following the tutorial \"{}\" ({}), as in the first request. Work out \
from the screen and the conversation which step the user is on, and guide from there in order, using \
the names exactly as written; when the tutorial and the screen disagree, say so in one short clause and \
guide by the screen. Before a step marked RISK, say what it does and let the user decide.\n{}[End of tutorial]",
            d.title,
            self.url,
            d.list_text()
        )
    }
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
    }
}
