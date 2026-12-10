//! The ticket kickoff (#244): every plan entry with work items runs the
//! ten steps of `roles/kickoff_steps.md` before work on the fix starts.
//! The daemon keeps one row per slot with the step it is on, files a
//! context ask for S0 when the kickoff starts, and on the user's go makes
//! the ticket's branch in the slot's worktree.

use std::path::Path;

use overseer_proto::msg::{AskKind, ItemKind, PlanSlot, SlotId, WorkItem};

use super::CoordService;
use crate::ledger::{start_kickoff_on, withdraw_asks_on, NewAsk, NewKickoff};
use crate::locks::table::drop_ask_relays_on;
use crate::locks::LockService;

/// The kickoff steps by number (index 0 is step 1).
pub const STEP_NAMES: [&str; 10] = [
    "ownership",
    "context",
    "prep",
    "done checks",
    "outward actions",
    "targets",
    "scope",
    "go",
    "in progress",
    "worktree",
];

/// The name of kickoff step `step` (1 to 10), or `step N` outside that.
pub fn step_name(step: u8) -> String {
    match step {
        1..=10 => STEP_NAMES[usize::from(step) - 1].to_string(),
        n => format!("step {n}"),
    }
}

/// The question a kickoff's context ask puts to S0.
pub fn context_question(key: &str) -> String {
    format!(
        "Gather outside context for {key}: Slack threads and meeting notes that mention it, \
         Krisp transcripts, the journal, and the ticket's comments."
    )
}

/// The brief's line about the context ask: `ask` is its id once filed;
/// with none, whether S0 is running says what the slot does at step 2.
pub fn context_line(ask: Option<i64>, s0_live: bool) -> String {
    match (ask, s0_live) {
        (Some(id), _) => format!(
            "Overseer asked S0 for outside context as ask #{id}; wait for it at the end of step 2."
        ),
        (None, true) => {
            "Overseer will ask S0 for outside context; wait for it at the end of step 2.".into()
        }
        (None, false) => "S0 is not running, so there is no context ask; note \"no outside \
                          context\" at step 2."
            .into(),
    }
}

/// The kickoff steps for `key`, with `{key}` filled in. `{text_file}` is
/// left for the slot to pass on to `request_go`.
pub fn steps_for(steps: &str, key: &str) -> String {
    steps.replace("{key}", key)
}

/// The item a plan entry's kickoff is keyed on: its first item, else its
/// first move (builder ruling 3).
pub fn kickoff_key(ps: &PlanSlot) -> Option<&str> {
    ps.items.iter().chain(&ps.moves).next().map(String::as_str)
}

impl CoordService {
    /// Starts `slot`'s kickoff for plan entry `ps`: one row keyed on its
    /// first item, at step 1, replacing any earlier one. `items` is the
    /// work view, to tell a bead from a ticket; `wt` is `(repo, worktree)`.
    /// When S0 is running a context ask is filed for it, and its id is
    /// returned. `Ok(None)` when no ask was filed (or the entry has no
    /// items, which starts no kickoff).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_kickoff(
        &self,
        slot: SlotId,
        ps: &PlanSlot,
        items: &[WorkItem],
        wt: Option<(&Path, &Path)>,
        s0_live: bool,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<Option<i64>> {
        let Some(key) = kickoff_key(ps) else {
            return Ok(None);
        };
        let all: Vec<String> = ps.items.iter().chain(&ps.moves).cloned().collect();
        let bead = items
            .iter()
            .find(|i| i.key == key)
            .is_some_and(|i| i.kind == ItemKind::Bead);
        let branch = ps
            .worktree
            .as_ref()
            .map_or(key, |w| w.ticket.as_str())
            .to_string();
        let new = NewKickoff {
            slot,
            item: key,
            items: &all,
            bead,
            branch: &branch,
            repo: wt.map(|(r, _)| r),
            path: wt.map(|(_, p)| p),
        };
        self.ledger
            .transaction(|conn| start_kickoff_on(conn, &new, now))?;
        // An earlier kickoff's context ask is for the old work.
        locks.change("withdraw old context ask", |conn| {
            for id in withdraw_asks_on(conn, slot, Some(&[AskKind::Context]), now)? {
                drop_ask_relays_on(conn, id, "a new kickoff started", now)?;
            }
            Ok(())
        })?;
        let mut ask = None;
        if s0_live {
            let question = context_question(key);
            let new = NewAsk {
                slot,
                item: Some(key),
                kind: AskKind::Context,
                question: &question,
                blocking: false,
                by_daemon: true,
            };
            let id = self.file_ask(&new, true, locks, now)?;
            self.ledger.set_kickoff_context(slot, id)?;
            ask = Some(id);
        }
        self.announce();
        Ok(ask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::tests::rig;
    use overseer_proto::msg::{AskState, PlanWorktree, Response, StepState};
    use overseer_proto::KickoffState;
    use std::path::PathBuf;

    pub(crate) fn entry(slot: SlotId, key: &str) -> PlanSlot {
        PlanSlot {
            slot,
            label: String::new(),
            items: vec![key.into()],
            moves: vec![],
            targets: vec![],
            worktree: Some(PlanWorktree {
                repo: PathBuf::from("/r/demo-api"),
                ticket: "demo-12-fix-timeout".into(),
            }),
            cwd: None,
            kickoff: String::new(),
            rules: vec![],
        }
    }

    fn ticket(key: &str, kind: ItemKind) -> WorkItem {
        WorkItem {
            key: key.into(),
            kind,
            title: format!("Title of {key}"),
            status: "open".into(),
            priority: None,
            parent: None,
            owner: Some(3),
            in_list: true,
            folder: None,
            stage: None,
            stage_since: None,
        }
    }

    #[test]
    fn begin_kickoff_files_a_context_ask() {
        let r = rig();
        let items = [ticket("DEMO-12", ItemKind::Ticket)];
        let wt = (Path::new("/r/demo-api"), Path::new("/w/demo-api-demo-12"));
        let id = r
            .coord
            .begin_kickoff(
                3,
                &entry(3, "DEMO-12"),
                &items,
                Some(wt),
                true,
                &r.locks,
                10,
            )
            .unwrap()
            .expect("a context ask");
        let a = r.ledger.ask(id).unwrap().unwrap();
        assert_eq!(a.kind, AskKind::Context);
        assert!(a.by_daemon && !a.blocking);
        assert_eq!(a.item.as_deref(), Some("DEMO-12"));
        assert_eq!(a.state, AskState::Open);
        assert_eq!(a.question, context_question("DEMO-12"));
        let k = r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!(k.context_ask, Some(id));
        assert_eq!((k.step, k.step_state), (1, StepState::Doing));
        assert_eq!(k.state, KickoffState::Running);
        assert_eq!(k.branch, "demo-12-fix-timeout");
        assert_eq!(k.path.as_deref(), Some(Path::new("/w/demo-api-demo-12")));
        assert!(!k.bead);
        // A new kickoff for the slot closes the old one's context ask.
        let second = r
            .coord
            .begin_kickoff(
                3,
                &entry(3, "DEMO-12"),
                &items,
                Some(wt),
                true,
                &r.locks,
                20,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            r.ledger.ask(id).unwrap().unwrap().state,
            AskState::Withdrawn
        );
        assert_eq!(r.ledger.ask(second).unwrap().unwrap().state, AskState::Open);

        // S0 not running: a kickoff, but no ask.
        let r = rig();
        let beads = [ticket("ov-3", ItemKind::Bead)];
        let mut ps = entry(4, "ov-3");
        ps.worktree = None;
        let none = r
            .coord
            .begin_kickoff(4, &ps, &beads, None, false, &r.locks, 10)
            .unwrap();
        assert_eq!(none, None);
        assert!(r.ledger.live_asks().unwrap().is_empty());
        let k = r.ledger.kickoff(4).unwrap().unwrap();
        assert!(k.bead);
        assert_eq!(k.branch, "ov-3");
        assert_eq!(k.context_ask, None);
    }

    #[test]
    fn report_takes_a_kickoff_step() {
        let r = rig();
        let items = [ticket("DEMO-12", ItemKind::Ticket)];
        r.coord
            .begin_kickoff(3, &entry(3, "DEMO-12"), &items, None, false, &r.locks, 10)
            .unwrap();
        let ok = r
            .coord
            .report(3, "prep", Some((3, StepState::Doing)), false, &r.locks, 20);
        assert_eq!(ok, Response::Ok);
        let k = r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!(
            (k.step, k.step_state, k.step_since),
            (3, StepState::Doing, 20)
        );
        for bad in [
            Some((11, StepState::Done)),
            Some((0, StepState::Done)),
            Some((3, StepState::Other)),
        ] {
            assert_eq!(
                r.coord.report(3, "x", bad, false, &r.locks, 30),
                Response::Error {
                    message: "step must be 1 to 10 with step_state doing, done, skipped or blocked"
                        .into()
                }
            );
        }
        assert_eq!(r.ledger.kickoff(3).unwrap().unwrap().step, 3);
        r.coord.report(
            3,
            "on the fix",
            Some((10, StepState::Done)),
            false,
            &r.locks,
            40,
        );
        let k = r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!((k.step, k.state), (10, KickoffState::Done));
        // A slot with no kickoff keeps the report and ignores the step.
        assert_eq!(
            r.coord.report(
                5,
                "reading",
                Some((2, StepState::Doing)),
                false,
                &r.locks,
                50
            ),
            Response::Ok
        );
        assert!(r.ledger.kickoff(5).unwrap().is_none());
        assert_eq!(r.ledger.slot_reports(5).unwrap()[0].text, "reading");
    }

    #[test]
    fn the_context_line_and_steps() {
        assert_eq!(
            context_line(Some(7), true),
            "Overseer asked S0 for outside context as ask #7; wait for it at the end of step 2."
        );
        assert!(context_line(None, false).starts_with("S0 is not running"));
        let steps = steps_for(crate::launch::KICKOFF_STEPS, "DEMO-12");
        assert!(steps.contains("/prep-backlog DEMO-12"), "{steps}");
        assert!(steps.contains("--body-file {text_file}"), "{steps}");
        assert!(!steps.contains("{key}"));
        assert_eq!(step_name(3), "prep");
        assert_eq!(step_name(12), "step 12");
    }
}
