use navisual_prompt_core::{continuation_text, reply_text, turn1_text, wrong_text, Memory};

fn none() -> Memory {
    Memory::default()
}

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
    let t = continuation_text("[User completed: \"Click File.\"]", "DONE: opened File.", "Export as PDF", "", "auto", &none());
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
fn a_wrong_turn_carries_the_apps_correction_text_and_what_was_rejected() {
    let m = Memory::parse(r#"{"rejected":[{"instruction":"Click System.","target":"System"}]}"#);
    let t = wrong_text("Check the PC against a game", "", "auto", &m);
    assert!(t.starts_with("The user pressed the 'wrong' button on the previous instruction."), "{t}");
    assert!(t.contains("[Rejected steps]") && t.contains("\"Click System.\" (target \"System\")"), "{t}");
    assert!(!wrong_text("G", "", "auto", &none()).contains("[Rejected steps]"));
}

#[test]
fn a_typed_reply_is_the_apps_reply_turn() {
    let t = reply_text("the second picture", "Change the wallpaper", "", "auto", &none());
    assert!(t.starts_with("the second picture\n"), "{t}");
    assert!(t.contains("THE USER'S GOAL, restated: \"Change the wallpaper\""));
    assert!(!t.contains("previous state summary"), "the summary rides beside, as [Context]");
}

#[test]
fn every_turn_says_the_trial_tab_must_stay_open() {
    assert!(turn1_text("x", "", "auto").contains("[Web trial]"));
    assert!(continuation_text("[User completed: \"a\"]", "S", "G", "", "auto", &none()).contains("[Web trial]"));
}

#[test]
fn the_memory_comes_back_as_the_apps_blocks() {
    let m = Memory::parse(
        r#"{"kept":[{"turn":2,"text":"Intel Core i7-7700K, 24576MB RAM"}],
            "plan":["Open dxdiag","Read the GPU","Compare"],"done":1,
            "conversation":[{"role":"user","content":"Can my PC run the game?","pinned":true},
                     {"role":"assistant","content":"Press Win+R."},
                     {"role":"correction","content":"The user pressed the 'wrong' button on the previous instruction. Re-examine the current screen carefully and provide a corrected instruction that resolves the problem."}]}"#,
    );
    let t = continuation_text("[User completed: \"a\"]", "S", "G", "", "auto", &m);
    assert!(t.contains("[Kept notes] Facts kept on earlier turns of this session, word for word:\n- (turn 2) Intel Core i7-7700K, 24576MB RAM"), "{t}");
    assert!(t.contains("[Planned route] The plan_outline you set earlier, as the user sees it: 1 of 3 done.\n1. Open dxdiag (done)\n2. Read the GPU (current)\n3. Compare"), "{t}");
    assert!(t.contains("turn 1: \"Can my PC run the game?\"\nturn 2: \"\u{2717} Wrong\""), "{t}");
    assert!(Memory::parse("not json").kept.is_empty(), "unreadable memory is empty, not a failed turn");
}

#[test]
fn the_os_the_browser_reports_rides_as_the_apps_system_line() {
    let t = turn1_text("How do I use Numbers?", "macOS 15.1", "auto");
    assert!(t.contains("[System] macOS 15.1. Authoritative for the OS version only"), "{t}");
    let c = continuation_text("[User completed: \"Click File.\"]", "S", "Use Numbers", "Windows 11", "auto", &none());
    assert!(c.contains("[System] Windows 11."), "{c}");
    assert!(!turn1_text("x", " ", "auto").contains("[System]"), "nothing read, nothing said");
}

#[test]
fn earlier_turns_go_as_the_apps_messages() {
    let turn = |role: &str, content: String, pinned: bool| serde_json::json!({"role": role, "content": content, "pinned": pinned});
    let mut conv = vec![turn("user", "the task".into(), true)];
    for i in 0..9 {
        conv.push(turn("assistant", format!("step {i}"), false));
        conv.push(turn("user", format!("[User completed: \"step {i}\"]"), false));
    }
    conv.push(turn("assistant", "last".into(), false));
    let m = Memory::parse(&serde_json::json!({ "conversation": conv }).to_string());
    let h = m.history();
    let h = h.as_array().unwrap();
    // 20 turns is past 10 + 6: the last ten go, with the pinned task in front.
    assert_eq!(h.len(), 11, "{h:?}");
    assert_eq!(h[0]["content"], "the task");
    assert_eq!(h[0]["role"], "user");
    assert_eq!(h[10]["role"], "assistant");
    let short = Memory::parse(&serde_json::json!({ "conversation": [turn("user", "t".into(), true), turn("assistant", "a".into(), false), turn("correction", "c".into(), false)] }).to_string());
    assert_eq!(short.history().as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "assistant", "user"]);
}
