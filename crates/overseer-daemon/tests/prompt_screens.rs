//! Prompt screens recorded from Claude Code 2.1.335 in an Overseer slot
//! (120x40, home path and vault name replaced), checked against the keys the
//! board types to answer them. A digit picks the row with that number, so
//! each test finds the numbered rows on the real screen and checks the
//! digit `answer_keys` gives lands on the row the board means.

use overseer_daemon::conversation::keys::answer_keys;
use overseer_daemon::relay::screen::{describe, screen_of};
use overseer_proto::msg::{Answer, PromptInfo, Question, QuestionAnswer};

const COLS: u16 = 120;
const ROWS: u16 = 40;
const ESC: &[u8] = b"\x1b";
const RIGHT: &[u8] = b"\x1b[C";
const RETURN: &[u8] = b"\r";

const PERMISSION: &[u8] = include_bytes!("fixtures/screens/cc-2.1.335-permission.raw");
const QUESTION: &[u8] = include_bytes!("fixtures/screens/cc-2.1.335-question.raw");
const MULTI: &[u8] = include_bytes!("fixtures/screens/cc-2.1.335-question-multi.raw");
const PLAN: &[u8] = include_bytes!("fixtures/screens/cc-2.1.335-plan.raw");

/// The screen's text, one string per row.
fn lines(bytes: &[u8]) -> Vec<String> {
    describe(&screen_of(bytes, COLS, ROWS).0)
        .lines()
        .map(str::to_string)
        .collect()
}

/// The label of the row numbered `n` (`❯ 1. Yes`, `  2. Green`), from the
/// last place on the screen that numbers rows: the open dialog.
fn row(screen: &[String], n: usize) -> String {
    let mark = format!("{n}. ");
    screen
        .iter()
        .rev()
        .find_map(|l| {
            let t = l.trim_start().trim_start_matches('❯').trim_start();
            t.strip_prefix(&mark).map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| panic!("no row {n} on the screen:\n{}", screen.join("\n")))
}

/// The row a one-digit key picks.
fn picked_row(screen: &[String], key: &[u8]) -> String {
    let digit = std::str::from_utf8(key).unwrap().parse().unwrap();
    row(screen, digit)
}

fn has(screen: &[String], text: &str) -> bool {
    screen.iter().any(|l| l.contains(text))
}

fn permission() -> PromptInfo {
    PromptInfo::Permission {
        tool: "Bash".into(),
        summary: "mkdir demo-fixture-dir".into(),
        plan: None,
    }
}

fn question(header: &str, options: &[&str], multi: bool) -> Question {
    Question {
        header: header.into(),
        question: format!("Which {}?", header.to_lowercase()),
        options: options.iter().map(|o| o.to_string()).collect(),
        multi,
    }
}

fn picked(p: &[usize]) -> QuestionAnswer {
    QuestionAnswer::Options { picked: p.to_vec() }
}

#[test]
fn permission_keys_pick_yes_always_allow_and_no() {
    let screen = lines(PERMISSION);
    assert!(has(&screen, "Do you want to proceed?"));
    let keys = |choice| answer_keys(&permission(), &Answer::Permission { choice }).unwrap();

    assert_eq!(picked_row(&screen, &keys(0)[0]), "Yes");
    assert!(
        picked_row(&screen, &keys(1)[0]).starts_with("Yes, and always allow access to"),
        "{screen:#?}"
    );
    // No is Esc, which cancels whatever rows the dialog has. Row 3 is now
    // "switch to auto mode" and row 4 is No, so a digit for No would be
    // wrong on this layout.
    assert_eq!(keys(2), vec![ESC.to_vec()]);
    assert!(has(&screen, "Esc to cancel"));
    assert!(row(&screen, 3).contains("switch to auto mode"));
    assert_eq!(row(&screen, 4), "No");
}

#[test]
fn question_keys_pick_the_option_and_the_type_something_row() {
    let screen = lines(QUESTION);
    assert!(has(&screen, "Which colour?"));
    let info = PromptInfo::Question {
        questions: vec![
            question("Colour", &["Red", "Green", "Blue"], false),
            question("Sizes", &["Small", "Medium", "Large"], true),
        ],
    };
    let answer = |first| Answer::Questions {
        answers: vec![first, picked(&[0, 2])],
    };

    let keys = answer_keys(&info, &answer(picked(&[1]))).unwrap();
    assert_eq!(picked_row(&screen, &keys[0]), "Green");

    // Free text takes the row after the options, "Type something.", not
    // the "Chat about this" row below it.
    let other = QuestionAnswer::Other {
        text: "Teal".into(),
    };
    let keys = answer_keys(&info, &answer(other)).unwrap();
    assert_eq!(picked_row(&screen, &keys[0]), "Type something.");
    assert_eq!(keys[1], b"Teal".to_vec());
    assert_eq!(keys[2], RETURN.to_vec());
    assert_eq!(row(&screen, 5), "Chat about this");
}

#[test]
fn multi_select_keys_tick_the_boxes_then_move_on() {
    let screen = lines(MULTI);
    assert!(has(&screen, "Which sizes?"));
    let info = PromptInfo::Question {
        questions: vec![question("Sizes", &["Small", "Medium", "Large"], true)],
    };
    let answer = Answer::Questions {
        answers: vec![picked(&[0, 2])],
    };
    let keys = answer_keys(&info, &answer).unwrap();
    assert_eq!(picked_row(&screen, &keys[0]), "[ ] Small");
    assert_eq!(picked_row(&screen, &keys[1]), "[ ] Large");
    // Right to the Submit tab, then Return submits it.
    assert_eq!(&keys[2..], &[RIGHT.to_vec(), RETURN.to_vec()]);
    assert_eq!(row(&screen, 4), "[ ] Type something");
}

#[test]
fn a_plan_approval_is_left_to_the_session() {
    let screen = lines(PLAN);
    assert!(has(&screen, "Would you like to proceed?"));
    // Its rows choose a mode, so the board never picks one.
    assert_eq!(row(&screen, 1), "Yes, and use auto mode");
    let plan = PromptInfo::Permission {
        tool: "ExitPlanMode".into(),
        summary: String::new(),
        plan: Some("1. Add one line to the README of demo-api.".into()),
    };
    assert!(answer_keys(&plan, &Answer::Permission { choice: 0 }).is_err());
}
