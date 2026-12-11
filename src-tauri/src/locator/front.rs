//! Which of the target app's own windows is in front, and whether a candidate may be pointed at.
//!
//! A dialog is a separate top-level window. The locator searched it first, but when it found
//! nothing there it went on into the main window behind it, and a same-named element back there
//! got the pointer: live 2026-12-07, OrcaSlicer's filament list (a web dialog still loading)
//! had no "PLA" yet, the main window's "PLA" under it did, and the pointer drew on a control the
//! user could not reach. Three rules, by window structure only (rule 16 -- no class or exe name):
//!
//! 1. The main window is disabled (a modal dialog is up): nothing outside the front window can
//!    be clicked, so nothing outside it is pointed at.
//! 2. A dialog of the same app is in front and the model's box lies inside it: the model is
//!    guiding inside the dialog, so a match outside it is another element of that name. A step
//!    the model gave no box for (a later step of one answer, on a screen it has not seen) takes
//!    the pointer the previous step of that answer got instead: live 2026-12-11, LibreOffice's
//!    Options tree, step 1 "LibreOffice Calc" pointed inside the dialog, step 2 "Formula" had no
//!    box, and the main window's Formula button got the pointer.
//! 3. A candidate under a window of the same app that is in front of its own window is covered:
//!    a person sees the dialog there, not the control. Never drawn.
//!
//! A candidate covered by Navisual's own panel is not judged here: the panel can be dragged
//! aside, and the step says so (`panel_covers`).
//!
//! The model's box being in the main window while a modeless dialog is up (Excel's Find) changes
//! nothing but rule 3.

use crate::capture::Rect;

/// One of the target app's top-level windows.
#[derive(Debug, Clone, PartialEq)]
pub struct AppWindow {
    pub hwnd: usize,
    pub rect: Rect,
    /// Has a title bar (`WS_CAPTION`).
    pub caption: bool,
    /// Has an owner (`GW_OWNER`): a dialog or popup of some window.
    pub owned: bool,
    pub enabled: bool,
}

/// The target app's windows at locate time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppWindows {
    /// Top of the z-order first. Holds the main window and the windows `is_targets_popup`
    /// accepts (its dialogs, menus, dropdowns) -- the same set the A11y pass searches.
    pub stack: Vec<AppWindow>,
    /// The main (target) window's handle.
    pub main: usize,
    /// The main window refuses input: a modal dialog is up.
    pub main_disabled: bool,
}

/// Which window a candidate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Own {
    /// The main window's content (an adapter, a main-window UIA root).
    Main,
    /// A known top-level window (an A11y popup root).
    Window(usize),
    /// Read from pixels or from the point (OCR, template, the bbox probe, a popup element of the
    /// capture-time list): it is whatever is on top there.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    /// Under a window of the same app that is in front of its own (rule 3).
    Covered,
    /// Outside the front window while that window is the one being worked in (rules 1, 2).
    OutsideFront,
}

impl Verdict {
    pub fn reason(self) -> &'static str {
        match self {
            Verdict::Keep => "kept",
            Verdict::Covered => "covered by a window of the same app in front of it",
            Verdict::OutsideFront => "outside the dialog in front",
        }
    }
}

/// A dialog this small is a dropdown or a tooltip, not a window to work in.
const MIN_UNCAPTIONED_W: u32 = 200;
const MIN_UNCAPTIONED_H: u32 = 150;

fn contains(r: &Rect, (x, y): (i32, i32)) -> bool {
    x >= r.x && x < r.x + r.width as i32 && y >= r.y && y < r.y + r.height as i32
}

pub fn centre(r: &Rect) -> (i32, i32) {
    (r.x + r.width as i32 / 2, r.y + r.height as i32 / 2)
}

impl AppWindows {
    fn main_idx(&self) -> Option<usize> {
        self.stack.iter().position(|w| w.hwnd == self.main)
    }

    /// The dialog in front of the main window, as an index into `stack`: the topmost enabled,
    /// owned window with a title bar. While the main window is disabled, an untitled one counts
    /// when it is window-sized (some web dialogs draw their own title). A dropdown or menu above
    /// the dialog is not the dialog; it stays "in front of" it for `judge`.
    pub fn front(&self) -> Option<usize> {
        let m = self.main_idx()?;
        let above = &self.stack[..m];
        above
            .iter()
            .position(|w| w.enabled && w.owned && w.caption)
            .or_else(|| {
                if !self.main_disabled {
                    return None;
                }
                above.iter().position(|w| {
                    w.enabled
                        && w.owned
                        && w.rect.width >= MIN_UNCAPTIONED_W
                        && w.rect.height >= MIN_UNCAPTIONED_H
                })
            })
    }

    /// Whether the model's box says the work is inside the front window.
    pub fn ai_in_front(&self, ai: Option<Rect>) -> bool {
        match (self.front(), ai) {
            (Some(f), Some(a)) => contains(&self.stack[f].rect, centre(&a)),
            _ => false,
        }
    }

    /// Rules 1-3 for one candidate centred at `c`.
    pub fn judge(&self, c: (i32, i32), own: Own, ai: Option<Rect>) -> Verdict {
        let Some(f) = self.front() else {
            return Verdict::Keep;
        };
        let own_idx = match own {
            Own::Main => self.main_idx(),
            Own::Window(h) => self.stack.iter().position(|w| w.hwnd == h),
            Own::Unknown => self.stack.iter().position(|w| contains(&w.rect, c)),
        };
        // The front window itself, or something in front of it (its open dropdown).
        if own_idx.is_some_and(|i| i <= f) {
            return Verdict::Keep;
        }
        if self.stack[..=f].iter().any(|w| contains(&w.rect, c)) {
            return Verdict::Covered;
        }
        if self.main_disabled || self.ai_in_front(ai) {
            return Verdict::OutsideFront;
        }
        Verdict::Keep
    }

    /// One line for the log: the front window, where it is, and why it rules. `prev` says the box
    /// is the previous step's pointer, standing in for a model box this step did not have.
    pub fn describe(&self, ai: Option<Rect>, prev: bool) -> String {
        match self.front() {
            None => "no dialog in front".to_string(),
            Some(f) => format!(
                "dialog {:#x} in front at {:?}; main window {}; {}",
                self.stack[f].hwnd,
                self.stack[f].rect,
                if self.main_disabled { "disabled" } else { "enabled" },
                match (ai.is_some(), prev, self.ai_in_front(ai)) {
                    (false, _, _) => "no model box",
                    (true, false, true) => "model's box inside it",
                    (true, false, false) => "model's box outside it",
                    (true, true, true) => "no model box; previous step's pointer inside it",
                    (true, true, false) => "no model box; previous step's pointer outside it",
                },
            ),
        }
    }
}

/// Whether Navisual's own panel covers the point the pointer marks. The panel can be dragged
/// aside (never moved for the user, rule 15); the caption says so.
pub fn panel_covers(bbox: &Rect, panels: &[Rect]) -> bool {
    let c = centre(bbox);
    panels.iter().any(|p| p.width > 0 && p.height > 0 && contains(p, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, width: w, height: h }
    }
    fn win(hwnd: usize, rect: Rect, caption: bool, owned: bool) -> AppWindow {
        AppWindow { hwnd, rect, caption, owned, enabled: true }
    }
    const MAIN: usize = 1;
    const DLG: usize = 2;
    const DROP: usize = 3;

    /// OrcaSlicer: a main window and a modal dialog over its middle.
    fn modal() -> AppWindows {
        AppWindows {
            stack: vec![
                win(DLG, r(550, 210, 820, 660), true, true),
                win(MAIN, r(0, 0, 1920, 1040), true, false),
            ],
            main: MAIN,
            main_disabled: true,
        }
    }

    #[test]
    fn nothing_in_front_keeps_everything() {
        let w = AppWindows {
            stack: vec![win(MAIN, r(0, 0, 1920, 1040), true, false)],
            main: MAIN,
            main_disabled: false,
        };
        assert_eq!(w.front(), None);
        assert_eq!(w.judge((100, 100), Own::Main, None), Verdict::Keep);
    }

    #[test]
    fn a_modal_dialog_rules_out_the_main_window() {
        let w = modal();
        // Rule 1: the main window's match beside the dialog.
        assert_eq!(w.judge((100, 100), Own::Main, None), Verdict::OutsideFront);
        // Rule 3: the main window's match under the dialog ("PLA" behind the filament list).
        assert_eq!(w.judge((700, 400), Own::Main, Some(r(680, 380, 40, 20))), Verdict::Covered);
        // The dialog's own match stands, by root or by pixels.
        assert_eq!(w.judge((700, 400), Own::Window(DLG), None), Verdict::Keep);
        assert_eq!(w.judge((700, 400), Own::Unknown, None), Verdict::Keep);
        // An OCR read beside the dialog is the main window's pixels.
        assert_eq!(w.judge((100, 100), Own::Unknown, None), Verdict::OutsideFront);
    }

    #[test]
    fn a_modeless_dialog_rules_only_when_the_model_points_into_it() {
        let mut w = modal();
        w.main_disabled = false;
        // Excel's Find open, the model asking for a cell: the main window is still the place.
        assert_eq!(w.judge((100, 100), Own::Main, Some(r(90, 90, 20, 20))), Verdict::Keep);
        // ... but never under the dialog (rule 3).
        assert_eq!(w.judge((700, 400), Own::Main, Some(r(90, 90, 20, 20))), Verdict::Covered);
        // The model's box inside the dialog: the main window's same-named match is not it (rule 2).
        assert_eq!(w.judge((100, 100), Own::Main, Some(r(700, 400, 40, 20))), Verdict::OutsideFront);
        assert_eq!(w.judge((100, 100), Own::Main, None), Verdict::Keep);
        assert!(w.describe(None, false).ends_with("no model box"), "{}", w.describe(None, false));
        assert!(w.describe(Some(r(700, 400, 40, 20)), true).ends_with("previous step's pointer inside it"));
    }

    #[test]
    fn a_dropdown_of_the_dialog_is_in_front_of_it() {
        let mut w = modal();
        // An open list hanging below the dialog's bottom edge, unowned, untitled.
        w.stack.insert(0, win(DROP, r(600, 800, 300, 200), false, false));
        assert_eq!(w.front(), Some(1), "the dropdown is not the dialog");
        assert_eq!(w.judge((700, 950), Own::Window(DROP), None), Verdict::Keep);
        assert_eq!(w.judge((700, 950), Own::Unknown, None), Verdict::Keep);
        // The main window under the dropdown is covered.
        assert_eq!(w.judge((700, 950), Own::Main, None), Verdict::Covered);
    }

    #[test]
    fn an_untitled_dialog_counts_only_while_the_main_window_is_disabled() {
        let mut w = modal();
        w.stack[0].caption = false;
        assert_eq!(w.front(), Some(0));
        w.main_disabled = false;
        assert_eq!(w.front(), None, "an owned untitled window over an enabled main is a popup");
        // And a small untitled one is a dropdown even under a modal.
        let mut w = modal();
        w.stack[0].caption = false;
        w.stack[0].rect = r(600, 300, 180, 120);
        assert_eq!(w.front(), None);
    }

    #[test]
    fn a_dialog_behind_the_main_window_is_not_in_front() {
        let mut w = modal();
        w.stack.swap(0, 1);
        w.main_disabled = false;
        assert_eq!(w.front(), None);
    }

    #[test]
    fn nested_modals_keep_to_the_topmost() {
        let mut w = modal();
        // Format Cells (now disabled) behind a sub-dialog.
        w.stack[0].enabled = false;
        w.stack.insert(0, win(4, r(800, 300, 300, 200), true, true));
        assert_eq!(w.front(), Some(0));
        assert_eq!(w.judge((600, 700), Own::Window(DLG), None), Verdict::OutsideFront);
        assert_eq!(w.judge((900, 400), Own::Window(DLG), None), Verdict::Covered);
    }

    #[test]
    fn the_panel_covers_by_the_pointer_centre() {
        let panels = [r(1500, 0, 420, 1040)];
        assert!(panel_covers(&r(1600, 500, 60, 24), &panels));
        assert!(!panel_covers(&r(1400, 500, 60, 24), &panels));
        assert!(!panel_covers(&r(1600, 500, 60, 24), &[r(0, 0, 0, 0)]));
    }
}
