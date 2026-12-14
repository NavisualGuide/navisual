use navisual_prompt_core::{continuation_text, turn1_text};

#[test]
fn turn1_carries_the_task_and_an_english_lock() {
    let t = turn1_text("How do I turn on dark mode in Windows?", "auto");
    assert!(t.starts_with("The user wants help with the following task: How do I turn on dark mode in Windows?"));
    assert!(t.contains("LANGUAGE LOCK: the user's language is English"));
}

#[test]
fn a_chinese_task_locks_chinese() {
    assert!(turn1_text("打开设置", "auto").contains("the user's language is Chinese"));
}

#[test]
fn a_next_turn_restates_the_goal() {
    let t = continuation_text("[User completed: \"Click File.\"]", "DONE: opened File.", "Export as PDF", "auto");
    assert!(t.starts_with("[User completed: \"Click File.\"] The previous state summary: DONE: opened File.."));
    assert!(t.contains("THE USER'S GOAL, restated: \"Export as PDF\""));
}
