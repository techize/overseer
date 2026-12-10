//! What a slot's session is doing, derived from its hook events, or from
//! the OSC 7501 states it reports once it has reported one (#181).

use overseer_proto::msg::PromptInfo;
use overseer_proto::{Activity, ActivityKind, HookEvent, HookKind};

use crate::osc7501::Status;

/// The activity after `ev` arrives at `now` (unix seconds), given the
/// activity before it. Pure, so the table is testable without a daemon.
///
/// `since` is when the slot entered its current kind, so a change of
/// detail alone (a new tool, a new notification) does not restart it.
///
/// A `Notification` that only says Claude is waiting for input is `Idle`,
/// not `NeedsYou`: Claude sends one about a minute after every turn, and
/// after an Esc interrupt, which fires no `Stop`.
///
/// An `AskUserQuestion` (seen at `PreToolUse`) is `NeedsYou` with the
/// question as its reason. It stays until the session moves on: Claude's
/// own notice for it ("needs your permission") does not replace it.
///
/// An MCP server's `Elicitation` (a form or a link) is `NeedsYou` with the
/// server and its message as the reason, until its `ElicitationResult` or
/// Claude's `elicitation_complete` notice puts the slot back to Working.
/// Notices that wait on nothing (`auth_success`, `agent_completed`) change
/// nothing (#183).
pub fn apply(prev: Option<&Activity>, ev: &HookEvent, now: i64) -> Option<Activity> {
    if let (HookKind::PreToolUse, Some(PromptInfo::Question { questions })) = (ev.event, &ev.prompt)
    {
        if let Some(first) = questions.first() {
            let mut reason = first
                .question
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if questions.len() > 1 {
                reason.push_str(&format!(" (+{} more)", questions.len() - 1));
            }
            return Some(Activity {
                kind: ActivityKind::NeedsYou,
                since: match prev {
                    Some(p) if p.kind == ActivityKind::NeedsYou => p.since,
                    _ => now,
                },
                now_doing: None,
                reason: Some(reason),
                idle_wait: false,
                question: true,
                failed: false,
                background: None,
            });
        }
    }
    if ev.event == HookKind::Notification && prev.is_some_and(|p| p.question) {
        return prev.cloned();
    }
    // An API error ended the turn (#183): it needs you until the next turn,
    // and Claude's idle notice a minute later does not hide it.
    if ev.event == HookKind::StopFailure {
        return Some(Activity {
            kind: ActivityKind::NeedsYou,
            since: match prev {
                Some(p) if p.failed => p.since,
                _ => now,
            },
            now_doing: None,
            reason: ev.reason.clone().or_else(|| Some("API error".into())),
            idle_wait: false,
            question: false,
            failed: true,
            background: None,
        });
    }
    if ev.event == HookKind::Notification && prev.is_some_and(|p| p.failed) && is_idle_wait(ev) {
        return prev.cloned();
    }
    let notice = (ev.event == HookKind::Notification).then(|| notice_kind(ev));
    // A sign-in that worked, a finished side agent, a plugin's message:
    // news, not a change of state.
    if notice == Some(Notice::News) {
        return prev.cloned();
    }
    // An MCP server's form or link was answered, declined or dismissed
    // (#183): the turn goes on.
    if ev.event == HookKind::ElicitationResult || notice == Some(Notice::WaitOver) {
        return match prev {
            Some(p) if p.kind == ActivityKind::NeedsYou && !p.question && !p.failed => {
                Some(Activity {
                    kind: ActivityKind::Working,
                    since: now,
                    now_doing: None,
                    reason: None,
                    idle_wait: false,
                    question: false,
                    failed: false,
                    background: None,
                })
            }
            _ => prev.cloned(),
        };
    }
    // Claude's own notice for a form its `Elicitation` hook already named
    // says less than the hook did.
    let named = prev
        .filter(|p| notice == Some(Notice::Form) && p.kind == ActivityKind::NeedsYou)
        .and_then(|p| p.reason.clone());
    // These carry a prompt, a tool about to run or one auto mode refused
    // (the session goes on), or a compaction, not a change of state.
    if matches!(
        ev.event,
        HookKind::PreToolUse
            | HookKind::PostToolUseFailure
            | HookKind::PermissionRequest
            | HookKind::PermissionDenied
            | HookKind::SubagentStop
            | HookKind::PostCompact
            | HookKind::Other
    ) {
        return prev.cloned();
    }
    let idle_wait = ev.event == HookKind::Notification && is_idle_wait(ev);
    let (kind, now_doing, reason) = match ev.event {
        HookKind::Notification if idle_wait => (ActivityKind::Idle, None, None),
        HookKind::UserPromptSubmit => (ActivityKind::Working, None, None),
        HookKind::PostToolUse => {
            let doing = ev.tool.as_ref().map(|tool| match &ev.detail {
                Some(detail) => format!("{tool} {detail}"),
                None => tool.clone(),
            });
            (ActivityKind::Working, doing, None)
        }
        HookKind::Notification => (
            ActivityKind::NeedsYou,
            None,
            named.or_else(|| ev.notification.clone()),
        ),
        HookKind::Elicitation => (
            ActivityKind::NeedsYou,
            None,
            ev.notification
                .clone()
                .or_else(|| Some("An MCP server asks for input".into())),
        ),
        HookKind::Stop | HookKind::Interrupt | HookKind::SessionStart => {
            (ActivityKind::Idle, None, None)
        }
        HookKind::PreToolUse
        | HookKind::PostToolUseFailure
        | HookKind::PermissionRequest
        | HookKind::PermissionDenied
        | HookKind::SubagentStop
        | HookKind::StopFailure
        | HookKind::ElicitationResult
        | HookKind::PostCompact
        | HookKind::Other => {
            unreachable!("returned above")
        }
    };
    let since = match prev {
        Some(p) if p.kind == kind => p.since,
        _ => now,
    };
    Some(Activity {
        kind,
        since,
        now_doing,
        reason,
        idle_wait,
        question: false,
        failed: false,
        background: left_running(prev, ev, kind),
    })
}

/// What an idle slot still has running or scheduled: what its `Stop` said,
/// kept while it stays idle (#183).
fn left_running(prev: Option<&Activity>, ev: &HookEvent, kind: ActivityKind) -> Option<String> {
    match (ev.event, kind) {
        (HookKind::Stop, _) => ev.detail.clone(),
        (_, ActivityKind::Idle) => prev
            .filter(|p| p.kind == ActivityKind::Idle)
            .and_then(|p| p.background.clone()),
        _ => None,
    }
}

/// The activity after the session reports OSC 7501 `status` at `now`,
/// given the activity before it. Once a session has reported a state, these
/// decide its kind and the hooks only add detail (see [`beside_status`]).
///
/// - `working` is Working; its `msg` (what it is doing, or "1 shell still
///   running" after the turn) is the now-doing line, else the one before.
/// - `blocked` is Needs you, with `msg` as the reason. A question keeps the
///   reason its `AskUserQuestion` hook already gave, and a `blocked` with
///   no `msg` keeps the one an `Elicitation` hook gave.
/// - `done`, `idle` and `error` are Idle: the turn finished, was cut short
///   (Esc fires no `Stop`), or failed.
/// - `clear`, and any state this version does not know, change nothing:
///   `clear` comes when a background task ends or the session exits, and
///   either is followed by its own state or the exit.
pub fn from_status(prev: Option<&Activity>, status: &Status, now: i64) -> Option<Activity> {
    let since = |kind| match prev {
        Some(p) if p.kind == kind => p.since,
        _ => now,
    };
    let quiet = |kind| Activity {
        kind,
        since: since(kind),
        now_doing: None,
        reason: None,
        idle_wait: false,
        question: false,
        failed: false,
        background: None,
    };
    match status.state.as_str() {
        "working" => {
            let earlier = prev
                .filter(|p| p.kind == ActivityKind::Working)
                .and_then(|p| p.now_doing.clone());
            Some(Activity {
                now_doing: status.msg.clone().or(earlier),
                ..quiet(ActivityKind::Working)
            })
        }
        "blocked" => {
            let question = status.kind.as_deref() == Some("question");
            // A question keeps the reason its hook gave; so does a wait the
            // state does not describe, such as an MCP server's form.
            let asked = prev
                .filter(|p| p.kind == ActivityKind::NeedsYou && !p.failed)
                .filter(|p| (question && p.question) || (!question && status.msg.is_none()))
                .and_then(|p| p.reason.clone());
            let reason = asked.or_else(|| status.msg.clone()).or_else(|| {
                Some(
                    match status.kind.as_deref() {
                        Some("question") => "asking a question",
                        Some("auth") => "waiting for you to sign in",
                        _ => "waiting for your permission",
                    }
                    .to_string(),
                )
            });
            Some(Activity {
                reason,
                question,
                ..quiet(ActivityKind::NeedsYou)
            })
        }
        // Its StopFailure hook may have come first and says which error.
        "error" if prev.is_some_and(|p| p.failed) => prev.cloned(),
        // What the turn's `Stop` left running stays with the idle state.
        "done" | "idle" | "error" => Some(Activity {
            background: prev.and_then(|p| p.background.clone()),
            ..quiet(ActivityKind::Idle)
        }),
        _ => prev.cloned(),
    }
}

/// The activity after hook `ev` arrives at `now` for a session that reports
/// its state over OSC 7501. The states decide the kind; a hook only adds
/// what they do not carry: the tool a working session last ran, and an
/// `AskUserQuestion`'s question, which comes a moment before its `blocked`.
pub fn beside_status(prev: Option<&Activity>, ev: &HookEvent, now: i64) -> Option<Activity> {
    let asks = matches!(
        (ev.event, &ev.prompt),
        (HookKind::PreToolUse, Some(PromptInfo::Question { .. }))
    );
    let tool_ran =
        ev.event == HookKind::PostToolUse && prev.is_some_and(|p| p.kind == ActivityKind::Working);
    // The state says `error` but not which one.
    let failed = ev.event == HookKind::StopFailure;
    // The state says `blocked` but not which MCP server asks, or what.
    let form = ev.event == HookKind::Elicitation
        || (ev.event == HookKind::ElicitationResult
            && prev.is_some_and(|p| p.kind == ActivityKind::NeedsYou));
    if asks || tool_ran || failed || form {
        apply(prev, ev, now)
    } else if ev.event == HookKind::Stop {
        // Comes just before its `done`, which keeps it (see `from_status`).
        prev.map(|p| Activity {
            background: ev.detail.clone(),
            ..p.clone()
        })
    } else {
        prev.cloned()
    }
}

/// The activity after the slot's transcript records the end of a turn or an
/// interrupt at `now`. A prompt answered No (or dismissed with Esc) fires no
/// hook, so `NeedsYou` would stay until the next prompt; the transcript's
/// interrupt line is the only sign it was answered (#123). Anything else is
/// left to the hooks.
pub fn after_turn(prev: Option<&Activity>, now: i64) -> Option<Activity> {
    match prev {
        Some(p) if p.kind == ActivityKind::NeedsYou => Some(Activity {
            kind: ActivityKind::Idle,
            since: now,
            now_doing: None,
            reason: None,
            idle_wait: false,
            question: false,
            failed: false,
            background: None,
        }),
        _ => prev.cloned(),
    }
}

/// The activity after the user types `keys` into a slot that waits on a
/// permission prompt, or `None` when they change nothing. With no OSC 7501
/// states the next hook after the prompt is the tool's `PostToolUse`, so a
/// long tool would keep Needs you for its whole run (#230). Return or a
/// digit answers the prompt, so the slot is Working from `now`; other keys
/// (arrows, Esc, text) do not. A question or a failed turn is left alone:
/// the caller also leaves out an MCP server's form, which keys fill in
/// without ending it.
pub fn after_input(prev: Option<&Activity>, keys: &[u8], now: i64) -> Option<Activity> {
    let p = prev?;
    if p.kind != ActivityKind::NeedsYou || p.question || p.failed || !answers_prompt(keys) {
        return None;
    }
    Some(Activity {
        kind: ActivityKind::Working,
        since: now,
        now_doing: None,
        reason: None,
        idle_wait: false,
        question: false,
        failed: false,
        background: None,
    })
}

/// Whether `keys` hold a Return or a digit outside an escape sequence (an
/// arrow with a modifier, `ESC [1;5A`, carries digits but answers nothing).
pub fn answers_prompt(keys: &[u8]) -> bool {
    let mut i = 0;
    while i < keys.len() {
        match keys[i] {
            0x1b => {
                i += 1;
                match keys.get(i) {
                    // CSI: parameters, then a final byte from `@` to `~`.
                    Some(b'[') => {
                        i += 1;
                        while i < keys.len() && !(0x40..=0x7e).contains(&keys[i]) {
                            i += 1;
                        }
                    }
                    // SS3 (`ESC O A`): one more byte.
                    Some(b'O') => i += 1,
                    _ => {}
                }
            }
            b'\r' | b'0'..=b'9' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Whether hook `ev` opens a permission prompt: a `Notification` that waits
/// on you and is neither an idle wait nor an MCP server's form.
pub fn asks_permission(ev: &HookEvent) -> bool {
    ev.event == HookKind::Notification && notice_kind(ev) == Notice::Waits && !is_idle_wait(ev)
}

/// What a `Notification` means for the slot, by its type (#183).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    /// It waits on you: a permission prompt, a background task's question,
    /// or a type this build does not know.
    Waits,
    /// An MCP server's form or link waits on you.
    Form,
    /// An MCP server's form or link was answered or went away.
    WaitOver,
    /// It tells you something and waits on nothing.
    News,
}

fn notice_kind(ev: &HookEvent) -> Notice {
    match ev.notification_type.as_deref().unwrap_or("") {
        "elicitation_dialog" | "elicitation_url_dialog" => Notice::Form,
        "elicitation_complete" | "elicitation_response" => Notice::WaitOver,
        "auth_success" | "agent_completed" | "plugin_notification" => Notice::News,
        t if t.starts_with("quota_auto_resume") => Notice::News,
        _ => Notice::Waits,
    }
}

/// A `Notification` that only says the session is waiting for input, not a
/// permission or question prompt: its type is `idle_prompt`, or, with no
/// type, its message says it is waiting for your input.
fn is_idle_wait(ev: &HookEvent) -> bool {
    match ev.notification_type.as_deref() {
        Some(kind) => kind == "idle_prompt",
        None => ev
            .notification
            .as_deref()
            .is_some_and(|m| m.contains("waiting for your input")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::msg::{PromptInfo, Question};

    fn ev(kind: HookKind) -> HookEvent {
        HookEvent {
            slot: 1,
            event: kind,
            session_id: None,
            tool: None,
            detail: None,
            notification: None,
            tool_use_id: None,
            notification_type: None,
            run: None,
            agent_id: None,
            transcript_path: None,
            agent_type: None,
            remark: None,
            agent_transcript: None,
            interrupt_source: None,
            start_source: None,
            reason: None,
            prompt: None,
            last_words: None,
        }
    }

    fn act(kind: ActivityKind, since: i64) -> Activity {
        Activity {
            kind,
            since,
            now_doing: None,
            reason: None,
            idle_wait: false,
            question: false,
            failed: false,
            background: None,
        }
    }

    #[test]
    fn a_key_that_answers_a_permission_prompt_means_working() {
        let mut waits = act(ActivityKind::NeedsYou, 5);
        waits.reason = Some("Claude needs your permission to use Bash".into());
        for keys in [&b"\r"[..], b"1", b"2", b"\x1b[B\r"] {
            let next = after_input(Some(&waits), keys, 9).unwrap();
            assert_eq!(next, act(ActivityKind::Working, 9), "{keys:?}");
        }
        // Moving the choice answers nothing, nor does a modified arrow.
        for keys in [
            &b"\x1b[A"[..],
            b"\x1b[B",
            b"\x1bOB",
            b"\x1b[1;5A",
            b"x",
            b"\x1b",
        ] {
            assert_eq!(after_input(Some(&waits), keys, 9), None, "{keys:?}");
        }
        // A question, a failed turn, or a slot not waiting is left alone.
        let mut asked = waits.clone();
        asked.question = true;
        let mut failed = waits.clone();
        failed.failed = true;
        for prev in [
            asked,
            failed,
            act(ActivityKind::Idle, 5),
            act(ActivityKind::Working, 5),
        ] {
            assert_eq!(after_input(Some(&prev), b"\r", 9), None, "{prev:?}");
        }
        assert_eq!(after_input(None, b"\r", 9), None);
    }

    #[test]
    fn only_a_waiting_notice_asks_permission() {
        let mut e = ev(HookKind::Notification);
        e.notification = Some("Claude needs your permission to use Bash".into());
        e.notification_type = Some("permission_prompt".into());
        assert!(asks_permission(&e));
        for t in ["idle_prompt", "elicitation_dialog", "auth_success"] {
            e.notification_type = Some(t.into());
            assert!(!asks_permission(&e), "{t}");
        }
        assert!(!asks_permission(&ev(HookKind::Elicitation)));
        assert!(!asks_permission(&ev(HookKind::PostToolUse)));
    }

    #[test]
    fn new_hook_kinds_leave_activity_alone() {
        let prev = act(ActivityKind::Working, 5);
        for kind in [
            HookKind::PreToolUse,
            HookKind::PermissionRequest,
            HookKind::Other,
        ] {
            assert_eq!(apply(Some(&prev), &ev(kind), 9), Some(prev.clone()));
            assert_eq!(apply(None, &ev(kind), 9), None);
        }
    }

    fn asking(questions: &[&str]) -> HookEvent {
        let mut e = ev(HookKind::PreToolUse);
        e.tool = Some("AskUserQuestion".into());
        e.prompt = Some(PromptInfo::Question {
            questions: questions
                .iter()
                .map(|q| Question {
                    header: "Notes".into(),
                    question: (*q).into(),
                    options: vec!["Keep".into(), "Delete".into()],
                    multi: false,
                })
                .collect(),
        });
        e
    }

    #[test]
    fn a_question_shows_its_text_until_answered() {
        let prev = act(ActivityKind::Working, 5);
        let a = apply(Some(&prev), &asking(&["Keep or delete\nnotes2.md?"]), 9).unwrap();
        assert_eq!(a.kind, ActivityKind::NeedsYou);
        assert_eq!(a.reason.as_deref(), Some("Keep or delete notes2.md?"));
        assert!(a.question);
        assert_eq!(a.since, 9);
        // Claude's own notice for the question does not hide it.
        let mut notice = ev(HookKind::Notification);
        notice.notification = Some("Claude needs your permission".into());
        notice.notification_type = Some("permission_prompt".into());
        let b = apply(Some(&a), &notice, 12).unwrap();
        assert_eq!(b, a);
        // Answered: the tool runs and the question is gone.
        let mut done = ev(HookKind::PostToolUse);
        done.tool = Some("AskUserQuestion".into());
        let c = apply(Some(&b), &done, 20).unwrap();
        assert_eq!(
            (c.kind, c.question, c.reason.clone()),
            (ActivityKind::Working, false, None)
        );
        // A real permission prompt after that says what it said before.
        let d = apply(Some(&c), &notice, 25).unwrap();
        assert_eq!(d.reason.as_deref(), Some("Claude needs your permission"));
        assert!(!d.question);
    }

    #[test]
    fn several_questions_name_the_first_and_count_the_rest() {
        let a = apply(
            None,
            &asking(&["Keep notes2.md?", "Push now?", "Tag it?"]),
            9,
        )
        .unwrap();
        assert_eq!(a.reason.as_deref(), Some("Keep notes2.md? (+2 more)"));
    }

    #[test]
    fn user_prompt_submit_starts_working_and_clears_now_doing() {
        let mut prev = act(ActivityKind::Working, 5);
        prev.now_doing = Some("Bash ls".into());
        let a = apply(Some(&prev), &ev(HookKind::UserPromptSubmit), 9).unwrap();
        assert_eq!(a.kind, ActivityKind::Working);
        assert_eq!(a.now_doing, None);
        assert_eq!(a.since, 5);
        let a = apply(None, &ev(HookKind::UserPromptSubmit), 9).unwrap();
        assert_eq!((a.kind, a.since), (ActivityKind::Working, 9));
    }

    #[test]
    fn post_tool_use_sets_now_doing_with_detail() {
        let mut e = ev(HookKind::PostToolUse);
        e.tool = Some("Edit".into());
        e.detail = Some("src/main.rs".into());
        let a = apply(None, &e, 7).unwrap();
        assert_eq!(a.kind, ActivityKind::Working);
        assert_eq!(a.now_doing.as_deref(), Some("Edit src/main.rs"));
        assert_eq!(a.since, 7);
    }

    #[test]
    fn post_tool_use_without_detail_is_just_the_tool() {
        let mut e = ev(HookKind::PostToolUse);
        e.tool = Some("Read".into());
        let a = apply(None, &e, 7).unwrap();
        assert_eq!(a.now_doing.as_deref(), Some("Read"));
    }

    #[test]
    fn post_tool_use_keeps_working_since() {
        let prev = act(ActivityKind::Working, 5);
        let mut e = ev(HookKind::PostToolUse);
        e.tool = Some("Bash".into());
        let a = apply(Some(&prev), &e, 50).unwrap();
        assert_eq!(a.since, 5);
        // From any other kind it is a fresh start.
        let prev = act(ActivityKind::NeedsYou, 5);
        let a = apply(Some(&prev), &e, 50).unwrap();
        assert_eq!((a.kind, a.since), (ActivityKind::Working, 50));
        assert_eq!(a.reason, None);
    }

    #[test]
    fn notification_needs_you_with_the_message() {
        let mut e = ev(HookKind::Notification);
        e.notification = Some("Claude needs your permission".into());
        let a = apply(Some(&act(ActivityKind::Working, 5)), &e, 8).unwrap();
        assert_eq!(a.kind, ActivityKind::NeedsYou);
        assert_eq!(a.since, 8);
        assert_eq!(a.reason.as_deref(), Some("Claude needs your permission"));
        assert_eq!(a.now_doing, None);
        let a = apply(None, &ev(HookKind::Notification), 8).unwrap();
        assert_eq!(a.reason, None);
    }

    #[test]
    fn idle_prompt_notification_is_an_idle_wait() {
        let mut e = ev(HookKind::Notification);
        e.notification_type = Some("idle_prompt".into());
        assert!(apply(None, &e, 1).unwrap().idle_wait);
        e.notification_type = Some("permission_prompt".into());
        e.notification = Some("Claude is waiting for your input".into());
        assert!(!apply(None, &e, 1).unwrap().idle_wait, "the type wins");
    }

    #[test]
    fn untyped_notification_is_an_idle_wait_by_its_message() {
        let mut e = ev(HookKind::Notification);
        e.notification = Some("Claude is waiting for your input".into());
        assert!(apply(None, &e, 1).unwrap().idle_wait);
        e.notification = Some("Claude needs your permission to use Bash".into());
        assert!(!apply(None, &e, 1).unwrap().idle_wait);
        e.notification = None;
        assert!(!apply(None, &e, 1).unwrap().idle_wait);
    }

    #[test]
    fn an_idle_wait_is_idle_not_needs_you() {
        let mut e = ev(HookKind::Notification);
        e.notification_type = Some("idle_prompt".into());
        e.notification = Some("Claude is waiting for your input".into());
        // After a turn that ended with Stop: still idle since the Stop.
        let a = apply(Some(&act(ActivityKind::Idle, 5)), &e, 65).unwrap();
        assert_eq!((a.kind, a.since, a.reason), (ActivityKind::Idle, 5, None));
        assert!(a.idle_wait);
        // After an Esc interrupt, which sends no Stop: Working ends here.
        let a = apply(Some(&act(ActivityKind::Working, 5)), &e, 65).unwrap();
        assert_eq!((a.kind, a.since), (ActivityKind::Idle, 65));
    }

    #[test]
    fn any_other_event_clears_the_idle_wait() {
        let mut prev = act(ActivityKind::NeedsYou, 5);
        prev.idle_wait = true;
        for kind in [
            HookKind::Stop,
            HookKind::Interrupt,
            HookKind::SessionStart,
            HookKind::UserPromptSubmit,
            HookKind::PostToolUse,
        ] {
            let mut e = ev(kind);
            // Even carrying an idle type, only a Notification counts.
            e.notification_type = Some("idle_prompt".into());
            assert!(!apply(Some(&prev), &e, 9).unwrap().idle_wait, "{kind:?}");
        }
    }

    #[test]
    fn stop_interrupt_and_session_start_go_idle() {
        let mut prev = act(ActivityKind::Working, 5);
        prev.now_doing = Some("Bash ls".into());
        // An interrupt (Esc) sends no Stop; Working ends at the interrupt.
        for kind in [HookKind::Stop, HookKind::Interrupt, HookKind::SessionStart] {
            let a = apply(Some(&prev), &ev(kind), 12).unwrap();
            assert_eq!(a, act(ActivityKind::Idle, 12), "{kind:?}");
        }
    }

    #[test]
    fn a_turn_end_answers_a_prompt_and_leaves_the_rest() {
        let mut asked = act(ActivityKind::NeedsYou, 5);
        asked.reason = Some("Claude needs your permission".into());
        assert_eq!(
            after_turn(Some(&asked), 30),
            Some(act(ActivityKind::Idle, 30))
        );
        for kind in [ActivityKind::Working, ActivityKind::Idle] {
            let prev = act(kind, 5);
            assert_eq!(after_turn(Some(&prev), 30), Some(prev), "{kind:?}");
        }
        assert_eq!(after_turn(None, 30), None);
    }

    #[test]
    fn repeating_an_event_changes_nothing() {
        let prev = act(ActivityKind::Idle, 5);
        assert_eq!(apply(Some(&prev), &ev(HookKind::Stop), 99), Some(prev));
    }

    fn status(state: &str, kind: Option<&str>, msg: Option<&str>) -> Status {
        Status {
            state: state.into(),
            kind: kind.map(Into::into),
            msg: msg.map(Into::into),
            ..Status::default()
        }
    }

    #[test]
    fn reported_states_set_the_kind() {
        let working = from_status(None, &status("working", None, None), 5).unwrap();
        assert_eq!(working.kind, ActivityKind::Working);
        assert_eq!(working.since, 5);
        for end in ["done", "idle", "error"] {
            let a = from_status(Some(&working), &status(end, None, None), 9).unwrap();
            assert_eq!(a, act(ActivityKind::Idle, 9), "{end}");
        }
        let trust = status("blocked", Some("permission"), Some("trust this folder"));
        let a = from_status(None, &trust, 2).unwrap();
        assert_eq!(a.kind, ActivityKind::NeedsYou);
        assert_eq!(a.reason.as_deref(), Some("trust this folder"));
        assert!(!a.question && !a.idle_wait);
    }

    #[test]
    fn working_keeps_its_since_and_shows_its_message() {
        let mut prev = act(ActivityKind::Working, 3);
        prev.now_doing = Some("Bash ls".into());
        let a = from_status(Some(&prev), &status("working", None, None), 9).unwrap();
        assert_eq!((a.since, a.now_doing.as_deref()), (3, Some("Bash ls")));
        let shell = status("working", None, Some("1 shell still running"));
        let a = from_status(Some(&prev), &shell, 9).unwrap();
        assert_eq!(a.now_doing.as_deref(), Some("1 shell still running"));
    }

    #[test]
    fn a_blocked_question_keeps_the_hooks_question_text() {
        let asked = apply(None, &asking(&["Keep notes?"]), 4).unwrap();
        let blocked = status(
            "blocked",
            Some("question"),
            Some("answer: Keep notes? (Keep, Delete)"),
        );
        let a = from_status(Some(&asked), &blocked, 5).unwrap();
        assert_eq!(a, asked);
        let alone = from_status(None, &blocked, 5).unwrap();
        assert!(alone.question);
        assert_eq!(
            alone.reason.as_deref(),
            Some("answer: Keep notes? (Keep, Delete)")
        );
        let auth = from_status(None, &status("blocked", Some("auth"), None), 5).unwrap();
        assert_eq!(auth.reason.as_deref(), Some("waiting for you to sign in"));
    }

    #[test]
    fn clear_and_unknown_states_change_nothing() {
        let prev = act(ActivityKind::Working, 3);
        for state in ["clear", "dreaming"] {
            let s = status(state, None, None);
            assert_eq!(from_status(Some(&prev), &s, 9), Some(prev.clone()));
            assert_eq!(from_status(None, &s, 9), None);
        }
    }

    fn notice(kind: &str, message: &str) -> HookEvent {
        let mut e = ev(HookKind::Notification);
        e.notification_type = Some(kind.into());
        e.notification = Some(message.into());
        e
    }

    fn form(text: &str) -> HookEvent {
        let mut e = ev(HookKind::Elicitation);
        e.notification = Some(text.into());
        e
    }

    #[test]
    fn an_mcp_form_needs_you_until_it_is_answered() {
        let working = act(ActivityKind::Working, 10);
        let asked = apply(Some(&working), &form("demo-api asks: Pick a project"), 20).unwrap();
        assert_eq!(asked.kind, ActivityKind::NeedsYou);
        assert_eq!(asked.since, 20);
        assert_eq!(
            asked.reason.as_deref(),
            Some("demo-api asks: Pick a project")
        );
        // Claude's own notice for the same form says less: the hook's reason stays.
        let shown = notice("elicitation_dialog", "MCP server requests input");
        let still = apply(Some(&asked), &shown, 21).unwrap();
        assert_eq!(
            still.reason.as_deref(),
            Some("demo-api asks: Pick a project")
        );
        assert_eq!(still.since, 20);
        let answered = apply(Some(&still), &ev(HookKind::ElicitationResult), 30).unwrap();
        assert_eq!(answered.kind, ActivityKind::Working);
        assert_eq!(answered.reason, None);
        assert_eq!(answered.since, 30);
    }

    #[test]
    fn an_mcp_form_notice_alone_needs_you_and_its_completion_ends_the_wait() {
        let working = act(ActivityKind::Working, 10);
        let link = notice(
            "elicitation_url_dialog",
            "Open a link to sign in to demo-api",
        );
        let waits = apply(Some(&working), &link, 20).unwrap();
        assert_eq!(waits.kind, ActivityKind::NeedsYou);
        assert_eq!(
            waits.reason.as_deref(),
            Some("Open a link to sign in to demo-api")
        );
        for done in ["elicitation_complete", "elicitation_response"] {
            let back = apply(Some(&waits), &notice(done, "done"), 30).unwrap();
            assert_eq!(back.kind, ActivityKind::Working, "{done}");
        }
    }

    #[test]
    fn a_background_task_asking_needs_you() {
        let idle = act(ActivityKind::Idle, 10);
        let asks = notice("agent_needs_input", "A background agent needs your input");
        let a = apply(Some(&idle), &asks, 20).unwrap();
        assert_eq!(a.kind, ActivityKind::NeedsYou);
        assert_eq!(
            a.reason.as_deref(),
            Some("A background agent needs your input")
        );
        assert!(!a.idle_wait);
    }

    #[test]
    fn news_notices_change_nothing() {
        let working = act(ActivityKind::Working, 10);
        for kind in [
            "auth_success",
            "agent_completed",
            "plugin_notification",
            "quota_auto_resume_scheduled",
        ] {
            let a = apply(Some(&working), &notice(kind, "news"), 20).unwrap();
            assert_eq!(a, working, "{kind}");
        }
        assert_eq!(apply(None, &notice("auth_success", "news"), 20), None);
    }

    #[test]
    fn an_answer_with_no_wait_changes_nothing() {
        let working = act(ActivityKind::Working, 10);
        let a = apply(Some(&working), &ev(HookKind::ElicitationResult), 20).unwrap();
        assert_eq!(a, working);
        // A question or an API error is not an MCP form: its answer is elsewhere.
        let mut failed = act(ActivityKind::NeedsYou, 10);
        failed.failed = true;
        let done = notice("elicitation_complete", "done");
        assert_eq!(apply(Some(&failed), &done, 20).unwrap(), failed);
    }

    #[test]
    fn an_mcp_form_beside_status_keeps_its_reason_through_blocked() {
        let working = act(ActivityKind::Working, 10);
        let asked = beside_status(Some(&working), &form("demo-api asks: Pick a project"), 20);
        let asked = asked.unwrap();
        assert_eq!(asked.kind, ActivityKind::NeedsYou);
        let blocked = from_status(Some(&asked), &status("blocked", None, None), 21).unwrap();
        assert_eq!(
            blocked.reason.as_deref(),
            Some("demo-api asks: Pick a project")
        );
        assert_eq!(blocked.since, 20);
        // A blocked state with its own words says what it waits for.
        let said = status("blocked", None, Some("Allow Bash?"));
        let b = from_status(Some(&asked), &said, 22).unwrap();
        assert_eq!(b.reason.as_deref(), Some("Allow Bash?"));
        let answered = beside_status(Some(&blocked), &ev(HookKind::ElicitationResult), 30);
        assert_eq!(answered.unwrap().kind, ActivityKind::Working);
        // With no wait, the answer leaves the state to OSC 7501.
        let idle = act(ActivityKind::Idle, 5);
        let a = beside_status(Some(&idle), &ev(HookKind::ElicitationResult), 30).unwrap();
        assert_eq!(a, idle);
    }

    #[test]
    fn beside_status_hooks_only_add_detail() {
        let idle = act(ActivityKind::Idle, 3);
        for kind in [
            HookKind::UserPromptSubmit,
            HookKind::Stop,
            HookKind::Interrupt,
            HookKind::Notification,
            HookKind::SessionStart,
            HookKind::PostToolUse,
        ] {
            assert_eq!(beside_status(Some(&idle), &ev(kind), 9), Some(idle.clone()));
        }
        let working = act(ActivityKind::Working, 3);
        let mut ran = ev(HookKind::PostToolUse);
        ran.tool = Some("Read".into());
        let a = beside_status(Some(&working), &ran, 9).unwrap();
        assert_eq!(
            (a.kind, a.since, a.now_doing.as_deref()),
            (ActivityKind::Working, 3, Some("Read"))
        );
        let a = beside_status(Some(&working), &asking(&["Which?"]), 9).unwrap();
        assert!(a.question);
        assert_eq!(a.kind, ActivityKind::NeedsYou);
    }

    #[test]
    fn an_api_error_needs_you_until_the_next_turn() {
        let working = act(ActivityKind::Working, 3);
        let mut fail = ev(HookKind::StopFailure);
        fail.reason = Some("API error: usage limit reached".into());
        let a = apply(Some(&working), &fail, 9).unwrap();
        assert_eq!(a.kind, ActivityKind::NeedsYou);
        assert!(a.failed);
        assert_eq!(a.reason.as_deref(), Some("API error: usage limit reached"));
        let mut idle = ev(HookKind::Notification);
        idle.notification_type = Some("idle_prompt".into());
        assert_eq!(apply(Some(&a), &idle, 70), Some(a.clone()));
        let next = apply(Some(&a), &ev(HookKind::UserPromptSubmit), 80).unwrap();
        assert_eq!(next, act(ActivityKind::Working, 80));
        // Over OSC 7501 the hook still says which error, in either order.
        assert_eq!(beside_status(Some(&working), &fail, 9), Some(a.clone()));
        assert_eq!(
            from_status(Some(&a), &status("error", None, None), 9),
            Some(a.clone())
        );
        let after = from_status(Some(&working), &status("error", None, None), 9).unwrap();
        assert_eq!(
            beside_status(Some(&after), &fail, 9).unwrap().reason,
            a.reason
        );
        assert!(
            !from_status(Some(&a), &status("working", None, None), 9)
                .unwrap()
                .failed
        );
    }

    #[test]
    fn an_idle_slot_shows_what_its_turn_left_running() {
        let working = act(ActivityKind::Working, 3);
        let mut stop = ev(HookKind::Stop);
        stop.detail = Some("2 background tasks".into());
        let idle = apply(Some(&working), &stop, 9).unwrap();
        assert_eq!(idle.kind, ActivityKind::Idle);
        assert_eq!(idle.background.as_deref(), Some("2 background tasks"));
        let mut wait = ev(HookKind::Notification);
        wait.notification_type = Some("idle_prompt".into());
        let later = apply(Some(&idle), &wait, 70).unwrap();
        assert_eq!(later.background.as_deref(), Some("2 background tasks"));
        let next = apply(Some(&later), &ev(HookKind::UserPromptSubmit), 80).unwrap();
        assert_eq!(next.background, None);
        assert_eq!(
            apply(Some(&working), &ev(HookKind::Stop), 9)
                .unwrap()
                .background,
            None
        );
        // Over OSC 7501 the Stop comes just before `done`, or after it.
        let noted = beside_status(Some(&working), &stop, 9).unwrap();
        assert_eq!(noted.kind, ActivityKind::Working);
        let done = from_status(Some(&noted), &status("done", None, None), 9).unwrap();
        assert_eq!(
            (done.kind, done.background.as_deref()),
            (ActivityKind::Idle, Some("2 background tasks"))
        );
        let first = from_status(Some(&working), &status("done", None, None), 9).unwrap();
        let then = beside_status(Some(&first), &stop, 9).unwrap();
        assert_eq!(then.background.as_deref(), Some("2 background tasks"));
        assert_eq!(
            from_status(Some(&done), &status("working", None, None), 9)
                .unwrap()
                .background,
            None
        );
    }
}
