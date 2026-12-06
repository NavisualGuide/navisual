//! The tutorial a session is following, kept after the first turn (plan 3.3).
//!
//! The digested list goes in front of the first request only; the session stores only what the
//! user typed, so from turn 2 on the model would never see the list again. The session keeps it
//! here and every later turn carries a short stretch of it: the step before, the step the guide
//! last worked on, and the three after.
//!
//! Where the user is comes from local code, not from the model: each answer's targets are matched
//! against the names the steps say are on screen. A count the model has to keep moving is the
//! shape that stalls (Luna left `plan_completed_count` at 1/5 for 17 turns); the target it names
//! for the step it is giving is a field every answer already carries (design decision 8).

use serde::{Deserialize, Serialize};

use super::digest::Digest;
use crate::ai::types::GuidanceStep;

/// Steps shown after the one last guided.
const AHEAD: usize = 3;
/// How far ahead of the last guided step a target may match. A name such as "OK" recurs in many
/// steps; looking only a little way ahead, nearest first, keeps it from jumping the list.
const MATCH_AHEAD: usize = 5;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Followed {
    /// Scheme, host and path (`for_log`): the query can hold a one-time token.
    pub url: String,
    pub digest: Digest,
    /// Index into `digest.steps` of the step the guide last worked on; `None` before any answer
    /// matched one.
    #[serde(default)]
    pub last_guided: Option<usize>,
}

/// A name as compared: case and spacing folded, quotes, a trailing ellipsis and an access key
/// ("全选(A)", "Save &As", "Options...") left out, since a tutorial and the screen often differ
/// in exactly those.
fn fold(s: &str) -> String {
    let mut s = s.trim().trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '「' | '」')).to_string();
    for tail in ["...", "…"] {
        if let Some(t) = s.strip_suffix(tail) {
            s = t.to_string();
        }
    }
    // "(A)" / "（A）" / "(&A)" at the end.
    let t = s.trim_end();
    if let Some(open) = t.rfind(['(', '（']) {
        let inner: String = t[open..].chars().skip(1).collect();
        let inner = inner.trim_end_matches([')', '）']);
        if t.ends_with([')', '）']) && inner.trim_start_matches('&').chars().count() == 1 {
            s = t[..open].to_string();
        }
    }
    s.replace('&', "").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl Followed {
    pub fn new(url: &str, digest: Digest) -> Self {
        Self { url: super::for_log(url), digest, last_guided: None }
    }

    /// Move `last_guided` to the step an answer works on: the furthest step, from the last guided
    /// one to `MATCH_AHEAD` past it, whose on-screen names or exact values one of the answer's
    /// targets or clipboard texts equals, taking the nearest match for each guidance step in
    /// turn. Returns the new index when it moved. Never moves back: a recurring name would
    /// otherwise pull it to an earlier step.
    pub fn advance(&mut self, steps: &[GuidanceStep]) -> Option<usize> {
        let from = self.last_guided.unwrap_or(0);
        let mut at = self.last_guided;
        for g in steps {
            let said: Vec<String> =
                [g.target_text.as_deref(), g.clipboard.as_deref()].into_iter().flatten().map(fold).filter(|s| !s.is_empty()).collect();
            if said.is_empty() {
                continue;
            }
            let start = at.unwrap_or(from);
            let end = (from + MATCH_AHEAD + 1).min(self.digest.steps.len());
            let hit = (start..end).find(|&i| {
                let s = &self.digest.steps[i];
                s.controls.iter().chain(&s.values).any(|n| said.contains(&fold(n)))
            });
            if hit.is_some() {
                at = hit;
            }
        }
        if at != self.last_guided {
            self.last_guided = at;
            return at;
        }
        None
    }

    /// What a turn after the first carries: the stretch of the list around the step last guided,
    /// with the rules the first request gave in full. Empty when the digest has no steps.
    pub fn turn_block(&self) -> String {
        let d = &self.digest;
        if d.steps.is_empty() {
            return String::new();
        }
        let (first, mark) = match self.last_guided {
            Some(i) => (i.saturating_sub(1), Some(i)),
            None => (0, None),
        };
        let last = (mark.unwrap_or(0) + AHEAD + 1).min(d.steps.len());
        let mut out = format!(
            "[Tutorial] Still following the tutorial \"{}\" ({}), {} steps; the full list was in the first \
request. Keep its order and its names exactly as written; when it and the screen disagree, say so in one \
short clause and guide by the screen. Before a step marked RISK, say what it does and let the user decide.",
            d.title,
            self.url,
            d.steps.len()
        );
        out.push_str(match mark {
            Some(_) => "\nSteps around where the user is (\"last guided\" is the step your last answer worked on; it may be done by now):",
            None => "\nThe first steps:",
        });
        let mut section = None;
        for (i, s) in d.steps.iter().enumerate().take(last).skip(first) {
            if s.section != section {
                if let Some(t) = s.section.and_then(|n| d.sections.iter().find(|x| x.n == n)) {
                    out.push_str(&format!("\n## Part {}: {}", t.n, t.title));
                }
                section = s.section;
            }
            out.push('\n');
            out.push_str(&d.step_line(s));
            if Some(i) == mark {
                out.push_str("  <- last guided");
            }
        }
        if last < d.steps.len() {
            out.push_str(&format!("\n({} more steps after these)", d.steps.len() - last));
        } else {
            out.push_str("\n(That is the last step of the tutorial.)");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tutorial::digest::{Section, Step};

    fn step(action: &str, controls: &[&str], values: &[&str]) -> Step {
        Step {
            action: action.into(),
            controls: controls.iter().map(|s| s.to_string()).collect(),
            values: values.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn guide(target: &str) -> GuidanceStep {
        serde_json::from_value(serde_json::json!({"instruction": "x", "target_text": target})).unwrap()
    }

    fn followed(steps: Vec<Step>) -> Followed {
        let steps = steps.into_iter().enumerate().map(|(i, s)| Step { n: i as u32 + 1, ..s }).collect();
        Followed::new(
            "https://example.com/how-to?token=secret",
            Digest { title: "Replace text".into(), steps, ..Default::default() },
        )
    }

    #[test]
    fn names_match_without_access_keys_ellipses_or_case() {
        assert_eq!(fold("全选(A)"), "全选");
        assert_eq!(fold("替换(&R)"), "替换");
        assert_eq!(fold("Replace…"), "replace");
        assert_eq!(fold("Save &As..."), "save as");
        assert_eq!(fold(" \"Find  what:\" "), "find what:");
        assert_eq!(fold("SUM(A1)"), "sum(a1)", "only a single access-key letter is dropped");
    }

    #[test]
    fn the_answer_s_target_moves_it_forward_to_the_nearest_match() {
        let mut f = followed(vec![
            step("Open Edit", &["Edit"], &[]),
            step("Click Replace", &["Replace..."], &[]),
            step("Type the old word", &["Find what:"], &["cat"]),
            step("Click OK", &["OK"], &[]),
            step("Click OK again", &["OK"], &[]),
        ]);
        assert_eq!(f.advance(&[guide("Notepad")]), None, "no step names it");
        assert_eq!(f.advance(&[guide("Replace")]), Some(1));
        assert_eq!(f.advance(&[guide("Edit")]), None, "never back");
        // A clipboard value counts, and a sequence moves it to its furthest step.
        let typed: GuidanceStep =
            serde_json::from_value(serde_json::json!({"instruction": "x", "clipboard": "cat"})).unwrap();
        assert_eq!(f.advance(&[typed, guide("OK")]), Some(3), "the nearest OK after step 3");
    }

    #[test]
    fn a_recurring_name_far_ahead_does_not_jump_the_list() {
        let mut steps: Vec<Step> = (0..8).map(|i| step(&format!("step {i}"), &[&format!("C{i}")], &[])).collect();
        steps.push(step("Click OK", &["OK"], &[]));
        let mut f = followed(steps);
        assert_eq!(f.advance(&[guide("OK")]), None, "OK is 8 steps ahead");
    }

    #[test]
    fn a_later_turn_carries_the_stretch_around_the_last_guided_step() {
        let mut f = followed((1..=8).map(|i| step(&format!("Do {i}"), &[&format!("C{i}")], &[])).collect());
        f.digest.sections = vec![Section { n: 1, title: "Setup".into() }];
        f.digest.steps[0].section = Some(1);
        let block = f.turn_block();
        assert!(block.contains("\"Replace text\" (https://example.com/how-to), 8 steps"), "{block}");
        assert!(!block.contains("secret"), "no query in the prompt");
        assert!(block.contains("The first steps:\n## Part 1: Setup\n1. Do 1"), "{block}");
        assert!(block.contains("4. Do 4") && !block.contains("5. Do 5"), "{block}");
        assert!(block.ends_with("(4 more steps after these)"), "{block}");

        f.advance(&[guide("C5")]);
        let block = f.turn_block();
        assert!(!block.contains("3. Do 3") && block.contains("4. Do 4"), "one step before: {block}");
        assert!(block.contains("5. Do 5 | on screen: \"C5\"  <- last guided"), "{block}");
        assert!(block.contains("8. Do 8") && block.ends_with("(That is the last step of the tutorial.)"), "{block}");
    }
}
