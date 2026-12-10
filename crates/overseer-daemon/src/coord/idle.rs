//! Idle-slot pickup (#244): a worker that ended its turn and stayed idle
//! with nobody to wait on is asked about on its behalf, so S0 can steer it.
//! The decisions here are pure functions of a [`SlotWaits`]; the tick in
//! `coord` gathers the facts and files the ask.

use overseer_proto::msg::{age_text, slot_name, Kickoff, SlotId, StepState};

use super::kickoff::STEP_NAMES;

/// Seconds a worker must stay idle after its `Stop` before it is picked up.
pub const IDLE_AFTER: i64 = 60;
/// Pickups in [`LOOP_WINDOW`] with no progress report between them after
/// which the next goes to the user as off track.
pub const LOOP_PICKUPS: usize = 3;
/// The loop guard's window, in seconds.
pub const LOOP_WINDOW: i64 = 1800;
/// Lines of the slot's last message an idle ask carries.
pub const LAST_WORDS_LINES: usize = 20;

/// Everything that decides whether a slot is waiting on someone, and why
/// it is idle. `(id, since)` pairs name an ask or approval and when it
/// started.
#[derive(Debug, Clone, Default)]
pub struct SlotWaits {
    pub slot: SlotId,
    /// It has a running session.
    pub running: bool,
    /// Its session is in a turn.
    pub working: bool,
    /// An `AskUserQuestion` is showing.
    pub asked: bool,
    /// A permission prompt is showing.
    pub permission: bool,
    /// When it last became idle.
    pub idle_since: Option<i64>,
    /// When its last main-session `Stop` came.
    pub last_stop: Option<i64>,
    /// The `Stop` it was last picked up for.
    pub picked_stop: Option<i64>,
    /// Relays still waiting to be typed into it.
    pub pending_relays: usize,
    /// Its own open blocking ask.
    pub blocking_ask: Option<(i64, i64)>,
    /// An open idle pickup for it.
    pub idle_ask: Option<(i64, i64)>,
    /// An ask of its that is with the user.
    pub escalated_ask: Option<i64>,
    /// An approval of its waiting for the user.
    pub approval: Option<i64>,
    /// It holds an approved pass not used yet.
    pub live_pass: bool,
    /// Its kickoff card waits for the user's go.
    pub kickoff_waiting: bool,
    /// It reports it is done: `PR #44 up`, or the rest of a `done:` report.
    pub done: Option<String>,
    /// The first lines of its last message.
    pub last_words: Option<String>,
}

/// True when the slot should be picked up now: running, idle since its last
/// `Stop` for [`IDLE_AFTER`] seconds, not yet picked up for that `Stop`,
/// with nothing typed in waiting and nobody it waits on. A finished slot
/// is still picked up, so S0 hands out new work or leaves it idle on
/// purpose.
pub fn pickup_due(w: &SlotWaits, now: i64) -> bool {
    let Some(stop) = w.last_stop else {
        return false;
    };
    w.running
        && !w.working
        && !w.asked
        && !w.permission
        && w.idle_since.is_some_and(|i| i >= stop)
        && now - stop >= IDLE_AFTER
        && w.picked_stop != Some(stop)
        && w.pending_relays == 0
        && w.blocking_ask.is_none()
        && w.idle_ask.is_none()
        && w.escalated_ask.is_none()
        && w.approval.is_none()
        && !w.live_pass
        && !w.kickoff_waiting
}

/// The loop guard: true when at least [`LOOP_PICKUPS`] of the earlier
/// `pickups` fall in the last [`LOOP_WINDOW`] seconds and all of those came
/// after the slot's last progress report.
pub fn to_user(pickups: &[i64], last_report: Option<i64>, now: i64) -> bool {
    let recent: Vec<i64> = pickups
        .iter()
        .copied()
        .filter(|&t| t >= now - LOOP_WINDOW && t <= now)
        .collect();
    recent.len() >= LOOP_PICKUPS && recent.iter().all(|&t| last_report.is_none_or(|r| t > r))
}

/// `step 3/10 prep (doing)`.
pub(crate) fn step_line(k: &Kickoff) -> String {
    let name = STEP_NAMES
        .get(usize::from(k.step).saturating_sub(1))
        .copied()
        .unwrap_or("unknown");
    let state = match k.step_state {
        StepState::Doing => "doing",
        StepState::Done => "done",
        StepState::Skipped => "skipped",
        StepState::Blocked => "blocked",
        StepState::Other => "unknown",
    };
    format!("step {}/10 {name} ({state})", k.step)
}

/// The question of an idle pickup: how long the slot has been idle, then
/// its work item, kickoff step, last report and up to
/// [`LAST_WORDS_LINES`] lines of its last message. Lines with nothing to
/// say are left out.
pub fn idle_question(
    slot: SlotId,
    w: &SlotWaits,
    report: Option<&str>,
    kickoff: Option<&Kickoff>,
    item: Option<&str>,
    now: i64,
) -> String {
    let since = w.last_stop.or(w.idle_since).unwrap_or(now);
    let mut lines = vec![format!(
        "{} ended its turn and has been idle {}.",
        slot_name(slot),
        age_text(now - since)
    )];
    if let Some(item) = item {
        lines.push(format!("Work item: {item}"));
    }
    if let Some(k) = kickoff {
        lines.push(format!("Kickoff: {}", step_line(k)));
    }
    if let Some(done) = &w.done {
        lines.push(format!("Done: {done}"));
    }
    if let Some(report) = report.map(str::trim).filter(|r| !r.is_empty()) {
        lines.push(format!("Last report: {report}"));
    }
    if let Some(words) = w.last_words.as_deref().filter(|t| !t.trim().is_empty()) {
        lines.push("Last message:".into());
        lines.extend(words.lines().take(LAST_WORDS_LINES).map(String::from));
    }
    lines.join("\n")
}

/// Why a running worker is not working, in one line for its card, or
/// `None` while it works or has no session. The first that applies:
/// someone it waits on, then S0, then what it last said.
pub fn idle_reason(w: &SlotWaits, now: i64) -> Option<String> {
    if !w.running || w.working {
        return None;
    }
    let age = |since: i64| age_text(now - since);
    Some(if w.asked {
        "asked a question".into()
    } else if w.permission {
        "waiting on you: permission prompt".into()
    } else if let Some(id) = w.approval {
        format!("waiting on you: approval #{id}")
    } else if w.kickoff_waiting {
        "waiting on you: kickoff go".into()
    } else if let Some(id) = w.escalated_ask {
        format!("waiting on you: ask #{id}")
    } else if let Some((_, since)) = w.idle_ask {
        format!("waiting on S0 (idle pickup, {})", age(since))
    } else if let Some((id, since)) = w.blocking_ask {
        format!("waiting on S0 (ask #{id}, {})", age(since))
    } else if let Some(done) = &w.done {
        if done.starts_with("PR #") {
            format!("done, {done}")
        } else {
            format!("done: {done}")
        }
    } else if let Some(first) = w
        .last_words
        .as_deref()
        .and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))
    {
        let cut: String = first.chars().take(80).collect();
        format!("ended turn: {cut}")
    } else {
        "idle".into()
    })
}

/// What the daemon remembers of a worker's last main-session `Stop`.
#[derive(Debug, Clone, Default)]
pub(crate) struct StopMemo {
    pub at: i64,
    pub last_words: Option<String>,
    /// It was picked up for this `Stop`.
    pub picked: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::asks::deadline;
    use crate::coord::AskLimits;
    use overseer_proto::msg::{Ask, AskKind, AskState, KickoffState};

    fn idle(stop: i64) -> SlotWaits {
        SlotWaits {
            slot: 3,
            running: true,
            idle_since: Some(stop),
            last_stop: Some(stop),
            ..SlotWaits::default()
        }
    }

    fn ask(blocking: bool, delivered: Option<i64>) -> Ask {
        Ask {
            id: 1,
            slot: 3,
            item: None,
            kind: AskKind::Next,
            question: "q".into(),
            blocking,
            by_daemon: false,
            state: AskState::Open,
            at: 0,
            delivered_at: delivered,
            answer: None,
            source: None,
            answered_at: None,
            answered_by: None,
            need: None,
            checked: vec![],
            default_answer: None,
            escalated_at: None,
            escalated_why: None,
            pointed: false,
            reply: None,
            overruled_at: None,
            overrule: None,
            round_at: 0,
        }
    }

    #[test]
    fn deadline_is_the_earlier_limit() {
        let l = AskLimits {
            answer_secs: 600,
            ask_secs: 1200,
        };
        assert_eq!(deadline(&ask(true, Some(300)), l), 900);
        assert_eq!(deadline(&ask(true, Some(1100)), l), 1200);
        assert_eq!(deadline(&ask(true, None), l), 1200);
        assert_eq!(deadline(&ask(false, Some(300)), l), 1500);
        assert_eq!(deadline(&ask(false, None), l), 2400);
    }

    #[test]
    fn pickup_waits_sixty_seconds_after_stop() {
        let w = idle(100);
        assert!(!pickup_due(&w, 159));
        assert!(pickup_due(&w, 160));
        let picked = SlotWaits {
            picked_stop: Some(100),
            ..idle(100)
        };
        assert!(!pickup_due(&picked, 500));
        // Idle from before the stop is a turn still being ended.
        let early = SlotWaits {
            idle_since: Some(90),
            ..idle(100)
        };
        assert!(!pickup_due(&early, 500));
        let no_stop = SlotWaits {
            last_stop: None,
            ..idle(100)
        };
        assert!(!pickup_due(&no_stop, 500));
        let stopped = SlotWaits {
            running: false,
            ..idle(100)
        };
        assert!(!pickup_due(&stopped, 500));
        let done = SlotWaits {
            done: Some("PR #44 up".into()),
            ..idle(100)
        };
        assert!(pickup_due(&done, 500), "a finished slot is still picked up");
    }

    #[test]
    fn waiting_on_someone_stops_the_pickup() {
        let cases = [
            SlotWaits {
                asked: true,
                ..idle(100)
            },
            SlotWaits {
                permission: true,
                ..idle(100)
            },
            SlotWaits {
                working: true,
                ..idle(100)
            },
            SlotWaits {
                pending_relays: 1,
                ..idle(100)
            },
            SlotWaits {
                blocking_ask: Some((4, 90)),
                ..idle(100)
            },
            SlotWaits {
                idle_ask: Some((4, 90)),
                ..idle(100)
            },
            SlotWaits {
                approval: Some(7),
                ..idle(100)
            },
            SlotWaits {
                live_pass: true,
                ..idle(100)
            },
            SlotWaits {
                kickoff_waiting: true,
                ..idle(100)
            },
            SlotWaits {
                escalated_ask: Some(4),
                ..idle(100)
            },
        ];
        for w in cases {
            assert!(!pickup_due(&w, 500), "{w:?}");
        }
    }

    #[test]
    fn the_loop_guard_counts_pickups_since_the_last_report() {
        let pickups = [0, 600, 1200];
        assert!(to_user(&pickups, Some(-10), 1300));
        assert!(to_user(&pickups, None, 1300));
        assert!(!to_user(&pickups, Some(700), 1300));
        assert!(!to_user(&pickups[..2], Some(-10), 1300));
        // Pickups older than 1800 s do not count.
        assert!(!to_user(&pickups, Some(-10), 1801));
    }

    use crate::coord::tests::{rig, Rig};
    use overseer_proto::msg::{
        Activity, ActivityKind, AnsweredBy, EscalatedWhy, HookEvent, HookKind, RelayState,
        SlotInfo, SlotState, WorkView,
    };

    fn slot(id: SlotId, idle_since: i64) -> SlotInfo {
        SlotInfo {
            id,
            label: String::new(),
            cwd: None,
            command: None,
            state: SlotState::Running { pid: 1, since: 0 },
            cols: 80,
            rows: 24,
            activity: Some(Activity {
                kind: ActivityKind::Idle,
                since: idle_since,
                now_doing: None,
                reason: None,
                idle_wait: false,
                question: false,
                failed: false,
                background: None,
            }),
            session_note: None,
            held: false,
            usage: None,
        }
    }

    fn stop(r: &Rig, slot: SlotId, words: &str, at: i64) {
        let ev = HookEvent {
            slot,
            event: HookKind::Stop,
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
            last_words: Some(words.into()),
        };
        r.coord.note_hook(&ev, at);
    }

    fn work() -> WorkView {
        WorkView {
            items: vec![],
            sources: vec![],
            notices: vec![],
            sprint: None,
            prs: vec![],
            sprint_day: None,
            notes_off: None,
            usage: vec![],
        }
    }

    fn to(r: &Rig, slot: SlotId) -> Vec<String> {
        r.ledger
            .lock_view(10, 3600)
            .unwrap()
            .relays
            .into_iter()
            .filter(|x| x.to == slot && x.state == RelayState::Pending)
            .map(|x| x.text)
            .collect()
    }

    #[test]
    fn tick_files_an_idle_ask_for_s0() {
        let r = rig();
        stop(&r, 3, "Tests pass.\nWaiting for review.", 100);
        stop(&r, 0, "Planned.", 100);
        let slots = [slot(0, 100), slot(3, 100)];
        r.coord.tick(&slots, &r.locks, &work(), 159);
        assert!(r.ledger.live_asks().unwrap().is_empty());
        r.coord.tick(&slots, &r.locks, &work(), 160);
        let asks = r.ledger.live_asks().unwrap();
        assert_eq!(asks.len(), 1, "S0 itself is never picked up");
        let a = &asks[0];
        assert_eq!((a.slot, a.kind), (3, AskKind::Idle));
        assert!(a.by_daemon && !a.blocking);
        let to_s0 = to(&r, 0);
        assert_eq!(to_s0.len(), 1);
        assert!(to_s0[0].starts_with("Overseer asks for S3 (ask #1, idle, not blocking): S3 ended its turn and has been idle 1m."), "{}", to_s0[0]);
        assert!(to_s0[0].contains("Last message:\nTests pass.\nWaiting for review."));
        r.coord.tick(&slots, &r.locks, &work(), 400);
        assert_eq!(
            r.ledger.live_asks().unwrap().len(),
            1,
            "one pickup per stop"
        );
    }

    #[test]
    fn an_open_context_ask_is_waiting_on_s0() {
        let r = rig();
        let new = crate::ledger::NewAsk {
            slot: 3,
            item: Some("DEMO-12"),
            kind: AskKind::Context,
            question: "Gather outside context for DEMO-12.",
            blocking: false,
            by_daemon: true,
        };
        let id = r.coord.file_ask(&new, true, &r.locks, 90).unwrap();
        stop(&r, 3, "Waiting for context.", 100);
        let slots = [slot(0, 100), slot(3, 100)];
        r.coord.tick(&slots, &r.locks, &work(), 200);
        let asks = r.ledger.live_asks().unwrap();
        assert_eq!(asks.len(), 1, "no idle pickup: {asks:?}");
        assert_eq!(asks[0].id, id);
        let reason = r
            .coord
            .view()
            .slots
            .into_iter()
            .find(|s| s.slot == 3)
            .unwrap()
            .idle_reason;
        assert_eq!(reason.as_deref(), Some("waiting on S0 (ask #1, 1m)"));
    }

    #[test]
    fn view_carries_the_idle_reason() {
        let r = rig();
        stop(&r, 3, "Tests pass.", 100);
        let slots = [slot(0, 100), slot(3, 100)];
        r.coord.tick(&slots, &r.locks, &work(), 130);
        let reason = |r: &crate::coord::tests::Rig| {
            r.coord
                .view()
                .slots
                .into_iter()
                .find(|s| s.slot == 3)
                .unwrap()
                .idle_reason
        };
        assert_eq!(reason(&r).as_deref(), Some("ended turn: Tests pass."));
        r.coord.tick(&slots, &r.locks, &work(), 160);
        assert_eq!(
            reason(&r).as_deref(),
            Some("waiting on S0 (idle pickup, 0m)")
        );
        r.coord.tick(&slots, &r.locks, &work(), 290);
        assert_eq!(
            reason(&r).as_deref(),
            Some("waiting on S0 (idle pickup, 2m)")
        );
    }

    #[test]
    fn s0_not_running_sends_the_pickup_to_the_user() {
        let r = rig();
        stop(&r, 3, "Done for now.", 100);
        r.coord.tick(&[slot(3, 100)], &r.locks, &work(), 200);
        let a = &r.ledger.live_asks().unwrap()[0];
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.escalated_why, Some(EscalatedWhy::NoS0));
    }

    #[test]
    fn the_fourth_pickup_goes_to_the_user() {
        let r = rig();
        let s0 = slot(0, 0);
        for (n, at) in [100, 400, 700].into_iter().enumerate() {
            stop(&r, 3, "Idle.", at);
            r.coord
                .tick(&[s0.clone(), slot(3, at)], &r.locks, &work(), at + 60);
            let id = n as i64 + 1;
            assert_eq!(
                r.coord.answer_slot(Some(0), id, "", "", &r.locks, at + 70),
                overseer_proto::Response::Ok
            );
            let a = r.ledger.ask(id).unwrap().unwrap();
            assert_eq!(a.answered_by, Some(AnsweredBy::S0));
        }
        stop(&r, 3, "Idle.", 1000);
        r.coord.tick(&[s0, slot(3, 1000)], &r.locks, &work(), 1060);
        let a = r.ledger.ask(4).unwrap().unwrap();
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.escalated_why, Some(EscalatedWhy::OffTrack));
        assert_eq!(
            a.checked,
            vec!["S3 was picked up idle 3 times in 30 minutes with no progress report".to_string()]
        );
    }

    #[test]
    fn a_report_resets_the_loop_guard() {
        let r = rig();
        let s0 = slot(0, 0);
        for (n, at) in [100, 400, 700].into_iter().enumerate() {
            stop(&r, 3, "Idle.", at);
            r.coord
                .tick(&[s0.clone(), slot(3, at)], &r.locks, &work(), at + 60);
            r.coord
                .answer_slot(Some(0), n as i64 + 1, "", "", &r.locks, at + 70);
        }
        r.ledger
            .add_report(3, overseer_proto::ReportKind::Report, "doing: tests", 800)
            .unwrap();
        stop(&r, 3, "Idle.", 1000);
        r.coord.tick(&[s0, slot(3, 1000)], &r.locks, &work(), 1060);
        assert_eq!(r.ledger.ask(4).unwrap().unwrap().state, AskState::Open);
    }

    #[test]
    fn the_idle_question_leaves_out_empty_lines() {
        let w = SlotWaits {
            last_words: Some("Tests pass.\nWaiting for review.".into()),
            ..idle(100)
        };
        let k = Kickoff {
            slot: 3,
            item: "DEMO-12".into(),
            items: vec![],
            bead: false,
            step: 3,
            step_state: StepState::Doing,
            step_since: 0,
            state: KickoffState::Running,
            plan: None,
            checks: vec![],
            approvals: vec![],
            targets: vec![],
            split: None,
            move_approval: None,
            context_ask: None,
            branch: "demo-12".into(),
            repo: None,
            path: None,
            started_at: 0,
            decided_at: None,
        };
        assert_eq!(
            idle_question(3, &w, Some("doing: tests"), Some(&k), Some("DEMO-12"), 160),
            "S3 ended its turn and has been idle 1m.\nWork item: DEMO-12\n\
             Kickoff: step 3/10 prep (doing)\nLast report: doing: tests\n\
             Last message:\nTests pass.\nWaiting for review."
        );
        assert_eq!(
            idle_question(3, &idle(100), None, None, None, 130),
            "S3 ended its turn and has been idle 0m."
        );
    }

    #[test]
    fn idle_reason_examples() {
        let base = idle(100);
        let at = 220;
        let with = |f: &dyn Fn(&mut SlotWaits)| {
            let mut w = base.clone();
            f(&mut w);
            idle_reason(&w, at)
        };
        assert_eq!(with(&|w| w.running = false), None);
        assert_eq!(with(&|w| w.working = true), None);
        assert_eq!(
            with(&|w| w.asked = true).as_deref(),
            Some("asked a question")
        );
        assert_eq!(
            with(&|w| w.permission = true).as_deref(),
            Some("waiting on you: permission prompt")
        );
        assert_eq!(
            with(&|w| w.approval = Some(7)).as_deref(),
            Some("waiting on you: approval #7")
        );
        assert_eq!(
            with(&|w| w.kickoff_waiting = true).as_deref(),
            Some("waiting on you: kickoff go")
        );
        assert_eq!(
            with(&|w| w.escalated_ask = Some(7)).as_deref(),
            Some("waiting on you: ask #7")
        );
        assert_eq!(
            with(&|w| w.idle_ask = Some((8, 100))).as_deref(),
            Some("waiting on S0 (idle pickup, 2m)")
        );
        assert_eq!(
            with(&|w| w.blocking_ask = Some((7, 100))).as_deref(),
            Some("waiting on S0 (ask #7, 2m)")
        );
        assert_eq!(
            with(&|w| w.done = Some("PR #44 up".into())).as_deref(),
            Some("done, PR #44 up")
        );
        assert_eq!(
            with(&|w| w.done = Some("merged and deployed".into())).as_deref(),
            Some("done: merged and deployed")
        );
        assert_eq!(
            with(&|w| w.last_words = Some("\nShall I go on with the docs?\nMore.".into()))
                .as_deref(),
            Some("ended turn: Shall I go on with the docs?")
        );
        let long = "x".repeat(100);
        let cut = with(&|w| w.last_words = Some(long.clone())).unwrap();
        assert_eq!(cut.chars().count(), "ended turn: ".len() + 80);
        assert_eq!(idle_reason(&base, at).as_deref(), Some("idle"));
        // Someone waiting on you comes before S0.
        assert_eq!(
            with(&|w| {
                w.approval = Some(7);
                w.blocking_ask = Some((8, 100));
            })
            .as_deref(),
            Some("waiting on you: approval #7")
        );
    }
}
