//! The tutorial a session is following, kept after the first turn (plan 3.3).
//!
//! The digested list goes in front of the first request only; the session stores only what the
//! user typed, so from turn 2 on the model would never see the list again. The session keeps it
//! here and every later turn carries a short stretch of it: the step before, the step the guide
//! last worked on, and the three after.
//!
//! Where the user is comes from local code, not from the model: each answer's target, clipboard
//! text and instruction are matched against the names the steps say are on screen. A count the
//! model has to keep moving is the shape that stalls (Luna left `plan_completed_count` at 1/5 for
//! 17 turns); what it names for the step it is giving is in every answer already (design
//! decision 8).
//!
//! The first live run (founder, wikiHow "5 ways to check if your computer is 64-bit", 2026-12-05)
//! is why it scores rather than takes the first name that matches: the model chose Part 4
//! (Windows 11), then said click "System", which the nearest-first rule matched to Part 1's step 2
//! -- and Part 4's "About" was then too far ahead to match, so every later turn carried Windows 7's
//! steps. A tutorial with alternative parts reuses its names across parts.
//!
//! The second run (same page, free tier, Chinese) is why the first step taken must be unambiguous
//! rather than merely score 2: turn 1 said only "press Win+I" (1 point, Part 4's alone), and
//! turn 2's "System" scored 2 in three steps of two other parts, so the earliest won again.

use serde::{Deserialize, Serialize};

use super::digest::Digest;
use crate::ai::types::GuidanceStep;

/// Steps shown after the one last guided.
const AHEAD: usize = 3;
/// The steps just ahead of the last guided one, where the next answer most likely is.
const MATCH_AHEAD: usize = 5;
/// The score a step needs to be taken within reach: the target named exactly, or two of the
/// step's names in the instruction.
const NEAR: u32 = 2;
/// The score a step out of reach needs, and it must also beat the best step within reach: a name
/// such as "OK" or "System" recurs in many steps and alone must not jump the list.
const FAR: u32 = 3;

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

/// An instruction as names are looked for in it: folded as [`fold`] folds a name.
fn fold_text(s: &str) -> String {
    s.replace('&', "").split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Does `text` mention `name` as a whole word? A name that starts or ends with a Latin letter or
/// digit must not run into one ("open" is not in "reopened"); Chinese has no spaces, so a name
/// ending in a Chinese character is matched anywhere. One-character names are never looked for.
fn mentions(text: &str, name: &str) -> bool {
    if name.chars().count() < 2 {
        return false;
    }
    let first = name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    let last = name.chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
    text.match_indices(name).any(|(i, _)| {
        let before = text[..i].chars().last().is_some_and(|c| c.is_ascii_alphanumeric());
        let after = text[i + name.len()..].chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
        (!first || !before) && (!last || !after)
    })
}

/// How strongly one guidance step points at a tutorial step: 2 when its target or clipboard text
/// is one of the step's names or values, plus 1 for each other name the instruction mentions.
fn score(step: &super::digest::Step, said: &[String], text: &str) -> u32 {
    let mut names: Vec<String> = Vec::new();
    for n in step.controls.iter().chain(&step.values).map(|n| fold(n)) {
        if !n.is_empty() && !names.contains(&n) {
            names.push(n);
        }
    }
    let exact = names.iter().position(|n| said.contains(n));
    let mut score = if exact.is_some() { 2 } else { 0 };
    for (i, n) in names.iter().enumerate() {
        if Some(i) != exact && mentions(text, n) {
            score += 1;
        }
    }
    score
}

/// The best-scoring step among `range`, the earliest of equals; `None` when none scores.
fn best(scores: &[u32], range: impl Iterator<Item = usize>) -> Option<usize> {
    range.filter(|&i| scores[i] > 0).max_by_key(|&i| (scores[i], std::cmp::Reverse(i)))
}

impl Followed {
    pub fn new(url: &str, digest: Digest) -> Self {
        Self { url: super::for_log(url), digest, last_guided: None }
    }

    /// Move `last_guided` to the step an answer works on, taking its guidance steps in turn. Each
    /// is scored against every tutorial step ([`score`]). Before any step was guided, the best
    /// step anywhere is taken at any score, but only when no step elsewhere scores as well (equals
    /// within `MATCH_AHEAD` of it are the same place) -- that is where a tutorial with
    /// alternative parts gets its part, and a name every part uses must not choose it. After, the best from the last guided step to `MATCH_AHEAD` past it is taken at
    /// `NEAR`, the earliest of equals (so staying put wins a tie); a step out of that reach, ahead
    /// or behind, only at `FAR` and above the best within reach. Returns the new index when it
    /// moved.
    pub fn advance(&mut self, steps: &[GuidanceStep]) -> Option<usize> {
        let n = self.digest.steps.len();
        let mut at = self.last_guided;
        for g in steps {
            let said: Vec<String> =
                [g.target_text.as_deref(), g.clipboard.as_deref()].into_iter().flatten().map(fold).filter(|s| !s.is_empty()).collect();
            // The target's own words are taken out of the text, so a shorter name inside it
            // ("System" in "System type") is not counted as a second mention.
            let mut text = fold_text(&g.instruction);
            for s in &said {
                text = text.replace(s.as_str(), " | ");
            }
            let scores: Vec<u32> = self.digest.steps.iter().map(|s| score(s, &said, &text)).collect();
            let hit = match at {
                None => best(&scores, 0..n).filter(|&i| {
                    (0..n).all(|j| scores[j] < scores[i] || j.abs_diff(i) <= MATCH_AHEAD)
                }),
                Some(cur) => {
                    let reach = cur..(cur + MATCH_AHEAD + 1).min(n);
                    let near = best(&scores, reach.clone()).filter(|&i| scores[i] >= NEAR);
                    let near_score = near.map_or(0, |i| scores[i]);
                    let far = best(&scores, (0..n).filter(|i| !reach.contains(i)))
                        .filter(|&i| scores[i] >= FAR && scores[i] > near_score);
                    far.or(near)
                }
            };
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
        if d.kind == super::digest::Kind::Sections && d.sections.len() > 1 {
            let parts: Vec<String> = d.sections.iter().map(|s| format!("{} {}", s.n, s.title)).collect();
            out.push_str(&format!("\nIts alternative parts: {}.", parts.join("; ")));
        }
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
        assert_eq!(f.advance(&[guide("Edit")]), None, "one name alone never goes back");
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
        f.last_guided = Some(0);
        assert_eq!(f.advance(&[guide("OK")]), None, "OK is 8 steps ahead");
    }

    fn said(instruction: &str, target: Option<&str>) -> GuidanceStep {
        serde_json::from_value(serde_json::json!({"instruction": instruction, "target_text": target})).unwrap()
    }

    #[test]
    fn the_part_the_model_chose_holds_though_its_names_recur_in_other_parts() {
        // The founder's wikiHow run (2026-12-05), its steps as digested, its answers as given.
        let mut f = followed(vec![
            step("Click on the Start Button.", &["Start Button"], &[]),
            step("Type 'System' in the Start Search box", &["Start Search"], &["System"]),
            step("Click \"System\" in the Programs list.", &["Programs", "System"], &[]),
            step("Read the results.", &["System", "System type"], &[]),
            step("Press the WIN+R keys.", &["WIN+R"], &["WIN+R"]),
            step("Type sysdm.cpl and click OK.", &["Open", "OK"], &["sysdm.cpl"]),
            step("Click \"System Summary\".", &["System Summary", "System Type"], &[]),
            step("Type in the Control Panel search box.", &["Control Panel"], &["Control Panel"]),
            step("Click \"Control Panel\".", &["Control Panel"], &[]),
            step("Press \"System & Security\".", &["System & Security"], &[]),
            step("Press \"System\" and read the results.", &["System", "System type:"], &[]),
            step("Open Windows Settings by pressing Win+I.", &["Win+I", "System"], &["Win+I"]),
            step("Scroll down to About at the bottom of System.", &["System", "About"], &[]),
            step("Click on it to view System type.", &["About", "System type"], &[]),
        ]);
        f.digest.kind = super::super::digest::Kind::Sections;
        let turn1 = "Since you are on Windows 11, we'll follow Part 4: press Win+I on your keyboard to open \
Windows Settings to the System page.";
        assert_eq!(f.advance(&[said(turn1, None)]), Some(11), "Part 4's first step, not Part 1's");
        let turn2 = "Settings opened to the Home page instead of System, so click \"System\" near the top of the left sidebar.";
        assert_eq!(f.advance(&[said(turn2, Some("System"))]), None, "System alone stays in Part 4");
        let turn3 = "Scroll down on the right side of the System settings page to see the \"About\" option at the bottom.";
        assert_eq!(f.advance(&[said(turn3, None)]), Some(12));
        let turn5 = "Look at the \"System type\" line under Device info.";
        assert_eq!(f.advance(&[said(turn5, Some("System type"))]), Some(13));
    }

    #[test]
    fn a_name_every_part_uses_does_not_choose_the_part() {
        // The second run (2026-12-05): same page, free tier, answers in Chinese, a leaner digest.
        let mut f = followed(vec![
            step("Click on the Start Button.", &["Start Button"], &[]),
            step("Type 'System' in the Start Search box", &["Start Search box"], &["SYSTEM"]),
            step("Click \"System\" in the Programs list.", &["System"], &[]),
            step("Press the WIN+R keys.", &["WIN+R keys"], &["WIN+R"]),
            step("Type the following: sysdm.cpl", &["Open:"], &["SYSDM.CPL"]),
            step("click OK.", &["OK"], &[]),
            step("Click on \"System Summary\"", &["System Summary"], &[]),
            step("Type in the \"Control Panel\" search box.", &["Control Panel search box"], &[]),
            step("Click \"Control Panel\".", &["Control Panel"], &[]),
            step("press \"System & Security\".", &["System & Security"], &[]),
            step("Press \"System\" and read the results.", &["System"], &[]),
            step("Open Windows Settings by pressing Win+I on the keyboard", &["Win+I"], &["Win+I"]),
            step("Scroll down to About at the bottom of System.", &["About"], &[]),
            step("Click on it so you can view the information in System type.", &["About"], &[]),
        ]);
        f.digest.kind = super::super::digest::Kind::Sections;
        assert_eq!(f.advance(&[said("请按键盘上的 Win+I 键打开设置。", None)]), Some(11), "Win+I is Part 4's alone");
        let mut g = f.clone();
        assert_eq!(f.advance(&[said("请点击左侧菜单栏中的“System”。", Some("System"))]), None);
        assert_eq!(f.advance(&[said("请向下滚动页面，找到并点击底部的“About”。", Some("About"))]), Some(12));
        // Had turn 1 named nothing, "System" alone (three steps, two parts) chooses nothing.
        g.last_guided = None;
        assert_eq!(g.advance(&[said("请点击左侧菜单栏中的“System”。", Some("System"))]), None);
    }

    #[test]
    fn a_name_is_mentioned_only_as_a_whole_word() {
        assert!(mentions("click open to start", "open"));
        assert!(!mentions("it reopened the file", "open"));
        assert!(mentions("点击全选按钮", "全选"));
        assert!(!mentions("press a", "a"), "one character is never looked for");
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
