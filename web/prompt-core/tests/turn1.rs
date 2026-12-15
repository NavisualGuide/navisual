use navisual_prompt_core::{continuation_text, turn1_text};

#[test]
fn turn1_carries_the_task_and_an_english_lock() {
    let t = turn1_text("How do I turn on dark mode in Windows?", "", "auto");
    assert!(t.starts_with("The user wants help with the following task: How do I turn on dark mode in Windows?"));
    assert!(t.contains("LANGUAGE LOCK: the user's language is English"));
}

#[test]
fn a_chinese_task_locks_chinese() {
    assert!(turn1_text("打开设置", "", "auto").contains("the user's language is Chinese"));
}

#[test]
fn a_next_turn_restates_the_goal() {
    let t = continuation_text("[User completed: \"Click File.\"]", "DONE: opened File.", "Export as PDF", "", "auto");
    assert!(t.starts_with("[User completed: \"Click File.\"] The previous state summary: DONE: opened File.."));
    assert!(t.contains("THE USER'S GOAL, restated: \"Export as PDF\""));
}

#[test]
fn the_tool_is_the_apps_navigate_step_with_a_box() {
    let t = navisual_prompt_core::prompts::navigate_step_tool();
    assert_eq!(t["function"]["name"], "navigate_step");
    assert!(t["function"]["parameters"]["properties"]["steps"]["items"]["properties"]["target_bbox"].is_object());
}

#[test]
fn a_wrong_turn_carries_the_apps_correction_text() {
    let line = navisual_prompt_core::prompts::CORRECTION_CONTEXT;
    let t = continuation_text(line, "S", "Export as PDF", "", "auto");
    assert!(t.starts_with("The user pressed the 'wrong' button on the previous instruction."));
}

#[test]
fn the_os_the_browser_reports_rides_as_the_apps_system_line() {
    let t = turn1_text("How do I use Numbers?", "macOS 15.1", "auto");
    assert!(t.contains("[System] macOS 15.1. Authoritative for the OS version only"), "{t}");
    let c = continuation_text("[User completed: \"Click File.\"]", "S", "Use Numbers", "Windows 11", "auto");
    assert!(c.contains("[System] Windows 11."), "{c}");
    assert!(!turn1_text("x", " ", "auto").contains("[System]"), "nothing read, nothing said");
}
