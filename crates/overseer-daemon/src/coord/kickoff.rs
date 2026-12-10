//! The ticket kickoff (#244): every plan entry with work items runs the
//! ten steps of `roles/kickoff_steps.md` before work on the fix starts.
//! The daemon keeps one row per slot with the step it is on, files a
//! context ask for S0 when the kickoff starts, and on the user's go makes
//! the ticket's branch in the slot's worktree.

use std::path::Path;

use overseer_proto::msg::{
    slot_name, ApprovalDecision, AskKind, DoneCheck, ExpectedApproval, ItemKind, KickoffDecision,
    KickoffState, PlanSlot, Response, SlotId, WorkItem,
};

use super::worktree::{start_branch, BranchOutcome};
use super::{clean_text, clean_text_up_to, ApprovalAsk, CoordService, MAX_APPROVAL_DRAFT};
use crate::ledger::{
    set_kickoff_go_request_on, set_kickoff_state_on, start_kickoff_on, withdraw_asks_on, GoRequest,
    NewApproval, NewAsk, NewKickoff,
};
use crate::locks::table::drop_ask_relays_on;
use crate::locks::LockService;

/// The longest kickoff plan, in characters.
pub const MAX_PLAN: usize = 4000;
/// The most done checks on one kickoff card.
pub const MAX_CHECKS: usize = 20;
/// The most expected approvals on one kickoff card.
pub const MAX_APPROVALS: usize = 10;
/// The most targets on one kickoff card.
pub const MAX_TARGETS: usize = 20;

/// A slot's `request_go`: what goes on its kickoff card.
#[derive(Debug, Clone, Default)]
pub struct GoAsk {
    pub plan: String,
    pub checks: Vec<DoneCheck>,
    pub approvals: Vec<ExpectedApproval>,
    pub targets: Vec<String>,
    pub split: Option<String>,
    pub move_commands: Vec<String>,
    pub move_comment: String,
}

fn error(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

/// The line that tells the slot it has its go. `branch` and `path` when
/// the kickoff has a worktree; `taken` is the name go could not use.
pub fn go_line(
    key: &str,
    branch: Option<(&str, &Path)>,
    taken: Option<&str>,
    keep_stage: bool,
) -> String {
    let mut line = match branch {
        Some((name, path)) => {
            let taken = taken.map_or_else(String::new, |t| format!(" ({t} was taken)"));
            format!(
                "Go on {key}. Your branch is {name}{taken}, in {}. Check that the draft fix is on it, then start the fix.",
                path.display()
            )
        }
        None => format!("Go on {key}. Start the fix."),
    };
    if keep_stage {
        line.push_str(&format!(
            " Do not run the move commands; {key} stays in To Do."
        ));
    }
    line
}

/// The guard's reason for a `git push` before the kickoff's go.
pub const NO_PUSH_BEFORE_GO: &str = "No git push before go: this slot's kickoff is not at Go yet. \
     Finish the kickoff steps, call request_go and wait for go on the board.";

/// True when `words` (one shell segment) runs `git push`: a `git` word,
/// its global options skipped, then `push`.
fn is_git_push(words: &[String]) -> bool {
    words.iter().enumerate().any(|(i, w)| {
        if w.rsplit('/').next() != Some("git") {
            return false;
        }
        let mut rest = words[i + 1..].iter();
        while let Some(w) = rest.next() {
            match w.as_str() {
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                    rest.next();
                }
                o if o.starts_with('-') => {}
                sub => return sub == "push",
            }
        }
        false
    })
}

impl CoordService {
    /// True when `command` pushes with git while `slot` has a kickoff that
    /// has not had its go (#244): before go nothing leaves the worktree.
    pub fn push_before_go(&self, slot: SlotId, command: &str, cwd: &Path) -> bool {
        let pushes = crate::locks::targets::segments(command, cwd)
            .iter()
            .any(|s| is_git_push(&s.words));
        pushes
            && self
                .ledger
                .kickoff(slot)
                .ok()
                .flatten()
                .is_some_and(|k| !matches!(k.state, KickoffState::Go | KickoffState::Done))
    }
}

/// The relay for a steer.
pub fn steer_relay(key: &str, text: &str) -> String {
    format!(
        "The user steers the kickoff for {key}: {text}. Rework the plan and call request_go again."
    )
}

/// The kickoff steps by number (index 0 is step 1).
pub use overseer_proto::msg::STEP_NAMES;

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

/// The relay that tells a slot its kickoff was cancelled by `by`.
pub fn cancel_relay(key: &str, by: &str) -> String {
    format!(
        "{by} cancelled the kickoff for {key}. Stop the kickoff steps and wait for the next message."
    )
}

impl CoordService {
    /// Removes `slot`'s kickoff: its context ask is withdrawn, its move
    /// approval dropped and its unused passes spent. `Ok(None)` when it has
    /// none. Announces nothing.
    pub(crate) fn drop_kickoff(
        &self,
        slot: SlotId,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<Option<String>> {
        locks.change("cancel kickoff", |conn| {
            let Some(k) = crate::ledger::cancel_kickoff_on(conn, slot, now)? else {
                return Ok(None);
            };
            for id in withdraw_asks_on(conn, slot, Some(&[AskKind::Context]), now)? {
                drop_ask_relays_on(conn, id, "the kickoff was cancelled", now)?;
            }
            Ok(Some(k.item))
        })
    }

    /// `cancel_kickoff`: S0 (`from` 0) or the user (`from` none) cancels
    /// `slot`'s kickoff, so a stale one blocks no later plan entry. The
    /// slot is told to stop the kickoff steps.
    pub fn cancel_kickoff(
        &self,
        from: Option<SlotId>,
        slot: SlotId,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if let Err(message) = super::coordinator_only(from, "cancel a kickoff") {
            return error(message);
        }
        if !super::valid_id(slot) || slot == 0 {
            return error(format!("invalid slot id {slot}"));
        }
        let name = slot_name(slot);
        let key = match self.drop_kickoff(slot, locks, now) {
            Ok(Some(key)) => key,
            Ok(None) => return error(format!("{name} has no kickoff")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        let by = if from.is_some() { "S0" } else { "The user" };
        if let Err(e) = self.tell(locks, slot, &cancel_relay(&key, by), now) {
            tracing::warn!("telling {name} its kickoff was cancelled: {e:#}");
        }
        self.announce();
        Response::Text {
            text: format!("The kickoff for {key} on {name} is cancelled."),
        }
    }

    /// `request_go` (step 8): puts `slot`'s kickoff on the board for the
    /// user's go. A ticket's In Progress move commands are checked as a
    /// `request_approval`'s are and stored as an approval of kind
    /// `kickoff`; a bead has none. Nothing is stored on a refusal.
    pub fn request_go(&self, slot: SlotId, go: &GoAsk, now: i64) -> Response {
        let k = match self.ledger.kickoff(slot) {
            Ok(Some(k)) => k,
            Ok(None) => return error("there is no kickoff waiting for request_go"),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        match k.state {
            KickoffState::Running | KickoffState::Steered => {}
            KickoffState::WaitingGo => return error("the kickoff is already waiting for go"),
            _ => return error("there is no kickoff waiting for request_go"),
        }
        let plan = match clean_text_up_to(&go.plan, "plan", MAX_PLAN) {
            Ok(p) => p,
            Err(message) => return error(message),
        };
        if go.checks.len() > MAX_CHECKS {
            return error(format!("give at most {MAX_CHECKS} checks"));
        }
        if go.approvals.len() > MAX_APPROVALS {
            return error(format!("give at most {MAX_APPROVALS} approvals"));
        }
        if go.targets.len() > MAX_TARGETS {
            return error(format!("give at most {MAX_TARGETS} targets"));
        }
        let split = go
            .split
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('\u{2014}', "-"));
        let key = k.item.as_str();
        let move_ask = if k.bead {
            if !go.move_commands.is_empty() {
                return error("a bead has no In Progress move; mark step 9 skipped");
            }
            None
        } else {
            if go.move_commands.is_empty() {
                return error(format!(
                    "give the In Progress move for {key} as 1 to 3 move_commands"
                ));
            }
            let ask = ApprovalAsk {
                title: format!("Move {key} to In Progress"),
                kind: "kickoff".into(),
                draft: go.move_comment.clone(),
                target: format!("{key} (assign, In Progress, comment)"),
                notify: format!("watchers of {key}"),
                commands: go.move_commands.clone(),
            };
            if let Err(message) = self.check_ask(slot, &ask) {
                return error(message);
            }
            Some(ask)
        };
        let g = GoRequest {
            plan: &plan,
            checks: &go.checks,
            approvals: &go.approvals,
            targets: &go.targets,
            split: split.as_deref(),
        };
        let stored = self.ledger.transaction(|conn| {
            let id = match &move_ask {
                Some(a) => {
                    let draft = if a.draft.trim().is_empty() {
                        String::new()
                    } else {
                        a.draft.trim().replace('\u{2014}', "-")
                    };
                    let new = NewApproval {
                        slot,
                        title: &a.title,
                        kind: &a.kind,
                        draft: &draft,
                        target: &a.target,
                        notify: &a.notify,
                        commands: &a.commands,
                    };
                    Some(crate::ledger::add_approval_on(conn, &new, now)?)
                }
                None => None,
            };
            set_kickoff_go_request_on(conn, slot, &g, id, now)
        });
        if let Err(e) = stored {
            return error(format!("ledger: {e:#}"));
        }
        self.announce();
        Response::Text {
            text: format!("The kickoff for {key} is on the board; wait for go."),
        }
    }

    /// The user's answer to `slot`'s kickoff card. Go (and Edit comment,
    /// which is Go with the comment edited) makes the ticket's branch in
    /// the worktree, approves the In Progress move with its passes and
    /// tells the slot, in one relay. Go, keep in To Do skips the move.
    /// Steer sends the text back and the slot asks again. `slot_live` says
    /// the slot's session can still be told.
    pub async fn decide_kickoff(
        &self,
        slot: SlotId,
        d: &KickoffDecision,
        slot_live: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        // One answer at a time, so two clicks cannot both go.
        let _one_at_a_time = self.starting.lock().await;
        let name = slot_name(slot);
        let k = match self.ledger.kickoff(slot) {
            Ok(Some(k)) if k.state == KickoffState::WaitingGo => k,
            Ok(_) => return error(format!("{name} has no kickoff waiting for go")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        if !slot_live {
            return error(format!("{name} has ended"));
        }
        let key = k.item.clone();
        let move_id = k.move_approval.as_ref().map(|a| a.id);
        let skip_move = |why: &str| -> anyhow::Result<()> {
            if let Some(id) = move_id {
                self.ledger.decide_approval(id, why, now)?;
            }
            Ok(())
        };
        let decision = match d {
            KickoffDecision::Steer { text } => {
                let text = match clean_text(text, "steer") {
                    Ok(t) => t,
                    Err(message) => return error(message),
                };
                let done = skip_move("skipped")
                    .and_then(|_| {
                        self.ledger.transaction(|conn| {
                            set_kickoff_state_on(conn, slot, KickoffState::Steered, None, now)
                        })
                    })
                    .and_then(|_| self.tell(locks, slot, &steer_relay(&key, &text), now));
                if let Err(e) = done {
                    return error(format!("ledger: {e:#}"));
                }
                self.announce();
                return Response::Ok;
            }
            KickoffDecision::Go => ApprovalDecision::Approve,
            KickoffDecision::GoKeepStage => ApprovalDecision::Skip,
            KickoffDecision::EditComment { text } => {
                match clean_text_up_to(text, "edited comment", MAX_APPROVAL_DRAFT) {
                    Ok(text) => ApprovalDecision::Edit { text },
                    Err(message) => return error(message),
                }
            }
        };
        // The branch first: a git failure changes nothing.
        let (branch, taken) = match (&k.path, &k.repo) {
            (Some(path), Some(repo)) => match start_branch(path, repo, &k.branch).await {
                Ok(BranchOutcome::Created(b)) => {
                    let taken = (b != k.branch).then(|| k.branch.clone());
                    (Some(b), taken)
                }
                Ok(BranchOutcome::AlreadyOn(b)) => (Some(b), None),
                Err(e) => return error(e),
            },
            _ => (None, None),
        };
        let keep = decision == ApprovalDecision::Skip;
        let line = go_line(
            &key,
            branch.as_deref().zip(k.path.as_deref()),
            taken.as_deref(),
            keep,
        );
        let state = match &decision {
            ApprovalDecision::Approve => "approved",
            ApprovalDecision::Edit { .. } => "edited",
            ApprovalDecision::Skip => "skipped",
        };
        let approval = match move_id {
            Some(id) => match self.ledger.decide_approval(id, state, now) {
                Ok(a) => a,
                Err(e) => return error(format!("ledger: {e:#}")),
            },
            None => None,
        };
        let sent = match approval.filter(|_| !keep) {
            Some(a) => self.relay_with_passes(&a, &decision, Some(&line), locks, now),
            None => self.tell(locks, slot, &line, now),
        };
        if let Err(e) = sent {
            if let Some(id) = move_id {
                let _ = self.ledger.reopen_approval(id);
            }
            return error(format!("{e:#}"));
        }
        let decided = self.ledger.transaction(|conn| {
            set_kickoff_state_on(conn, slot, KickoffState::Go, branch.as_deref(), now)
        });
        if let Err(e) = decided {
            tracing::warn!("{name}'s kickoff went but was not marked: {e:#}");
        }
        self.announce();
        Response::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::tests::rig;
    use crate::coord::tests::Rig;
    use crate::coord::worktree::{ensure_kickoff_worktree, Worktree};
    use overseer_proto::msg::{AskState, PlanWorktree, StepState};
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
        // Step 10 done before go is refused, and nothing moves.
        assert_eq!(
            r.coord.report(
                3,
                "on the fix",
                Some((10, StepState::Done)),
                false,
                &r.locks,
                35,
            ),
            Response::Error {
                message:
                    "step 10 is done only after go: call request_go and wait for go on the board"
                        .into()
            }
        );
        let k = r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!((k.step, k.state), (3, KickoffState::Running));
        assert!(r.ledger.slot_reports(3).unwrap()[0].text != "on the fix");
        r.ledger
            .transaction(|c| set_kickoff_state_on(c, 3, KickoffState::Go, None, 38))
            .unwrap();
        assert_eq!(
            r.coord.report(
                3,
                "on the fix",
                Some((10, StepState::Done)),
                false,
                &r.locks,
                40,
            ),
            Response::Ok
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

    const ASSIGN: &str = "acli jira workitem assign --key DEMO-12 --assignee @me";
    const MOVE: &str = "acli jira workitem transition --key DEMO-12 --status \"In Progress\"";
    const COMMENT: &str = "acli jira workitem comment create --key DEMO-12 --body-file {text_file}";
    const BRANCH: &str = "demo-12-fix-timeout";

    fn refusal(r: Response) -> String {
        match r {
            Response::Error { message } => message,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// A rig with S3's kickoff for DEMO-12 (or bead `ov-3`) in a detached
    /// worktree of a temp `demo-api` repo with no remote.
    struct Kick {
        r: Rig,
        repo: PathBuf,
        path: PathBuf,
    }

    async fn kick(bead: bool, branch_exists: bool) -> Kick {
        let r = rig();
        let repo = r.dir.path().join("demo-api");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        if branch_exists {
            git(&repo, &["branch", BRANCH]);
        }
        let root = r.dir.path().join("worktrees");
        let path = match ensure_kickoff_worktree(&root, &repo, BRANCH).await.unwrap() {
            Worktree::Created(p) | Worktree::Reused(p) => p,
        };
        let key = if bead { "ov-3" } else { "DEMO-12" };
        let kind = if bead {
            ItemKind::Bead
        } else {
            ItemKind::Ticket
        };
        r.coord
            .begin_kickoff(
                3,
                &entry(3, key),
                &[ticket(key, kind)],
                Some((&repo, &path)),
                false,
                &r.locks,
                10,
            )
            .unwrap();
        Kick { r, repo, path }
    }

    fn go(commands: &[&str]) -> GoAsk {
        GoAsk {
            plan: "Add backoff to the retry.".into(),
            checks: vec![DoneCheck {
                command: "cargo test retry".into(),
                passes: "all pass".into(),
                criterion: "1".into(),
            }],
            approvals: vec![ExpectedApproval {
                what: "PR into main".into(),
                target: "demo-api".into(),
                notify: "team default".into(),
            }],
            targets: vec!["repo:demo-api:main".into()],
            split: None,
            move_commands: commands.iter().map(|c| c.to_string()).collect(),
            move_comment: if commands.contains(&COMMENT) {
                "Picked up.".into()
            } else {
                String::new()
            },
        }
    }

    fn pending_to(r: &Rig, to: SlotId) -> Vec<overseer_proto::Relay> {
        r.ledger
            .lock_view(10, 3600)
            .unwrap()
            .relays
            .into_iter()
            .filter(|x| x.to == to && x.state == overseer_proto::RelayState::Pending)
            .collect()
    }

    fn approval_state(r: &Rig, id: i64) -> String {
        r.ledger
            .transaction(|c| {
                Ok(c.query_row(
                    "SELECT state FROM approvals WHERE id = ?1",
                    rusqlite::params![id],
                    |row| row.get::<_, String>(0),
                )?)
            })
            .unwrap()
    }

    #[tokio::test]
    async fn request_go_checks_the_move_commands_as_242_does() {
        let k = kick(false, false).await;
        let c = &k.r.coord;
        assert_eq!(
            refusal(c.request_go(3, &go(&["acli jira workitem view DEMO-12"]), 20)),
            "command 1 does not match any outward action"
        );
        assert_eq!(
            refusal(c.request_go(3, &go(&[ASSIGN, MOVE, COMMENT, ASSIGN]), 20)),
            "give at most 3 commands"
        );
        assert_eq!(
            refusal(c.request_go(3, &go(&[]), 20)),
            "give the In Progress move for DEMO-12 as 1 to 3 move_commands"
        );
        let mut no_text = go(&[COMMENT]);
        no_text.move_comment.clear();
        assert_eq!(
            refusal(c.request_go(3, &no_text, 20)),
            "a command uses {text_file} but the draft is empty"
        );
        assert_eq!(
            refusal(c.request_go(4, &go(&[ASSIGN]), 20)),
            "there is no kickoff waiting for request_go"
        );
        // Nothing stored on a refusal.
        let kick_row = k.r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!(kick_row.state, KickoffState::Running);
        assert!(kick_row.move_approval.is_none());
        // A bead refuses move commands.
        let b = kick(true, false).await;
        assert_eq!(
            refusal(b.r.coord.request_go(3, &go(&[ASSIGN]), 20)),
            "a bead has no In Progress move; mark step 9 skipped"
        );
    }

    #[tokio::test]
    async fn request_go_puts_one_card_on_the_board() {
        let k = kick(false, false).await;
        assert_eq!(
            k.r.coord.request_go(3, &go(&[ASSIGN, MOVE, COMMENT]), 20),
            Response::Text {
                text: "The kickoff for DEMO-12 is on the board; wait for go.".into()
            }
        );
        let v = k.r.coord.view();
        assert!(v.approvals.is_empty());
        let card = &v.kickoffs[0];
        assert_eq!((card.step, card.state), (8, KickoffState::WaitingGo));
        assert_eq!(card.plan.as_deref(), Some("Add backoff to the retry."));
        assert_eq!(card.checks.len(), 1);
        let a = card.move_approval.as_ref().unwrap();
        assert_eq!(a.commands, [ASSIGN, MOVE, COMMENT]);
        assert_eq!(a.kind, "kickoff");
        assert_eq!(a.title, "Move DEMO-12 to In Progress");
        assert_eq!(a.target, "DEMO-12 (assign, In Progress, comment)");
        assert_eq!(a.notify, "watchers of DEMO-12");
        assert_eq!(a.draft, "Picked up.");
        assert_eq!(
            refusal(k.r.coord.request_go(3, &go(&[ASSIGN]), 30)),
            "the kickoff is already waiting for go"
        );
    }

    #[tokio::test]
    async fn go_makes_passes_and_the_branch() {
        let k = kick(false, false).await;
        k.r.coord.request_go(3, &go(&[ASSIGN, MOVE, COMMENT]), 20);
        let resp =
            k.r.coord
                .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 30)
                .await;
        assert_eq!(resp, Response::Ok);
        assert_eq!(git(&k.path, &["branch", "--show-current"]), BRANCH);
        let relays = pending_to(&k.r, 3);
        assert_eq!(relays.len(), 1);
        let text = &relays[0].text;
        assert!(
            text.starts_with("Approved: Move DEMO-12 to In Progress"),
            "{text}"
        );
        assert!(text.contains("Run exactly this, once:"), "{text}");
        assert!(
            text.ends_with(&format!(
                "Go on DEMO-12. Your branch is {BRANCH}, in {}. Check that the draft fix is on it, then start the fix.",
                k.path.display()
            )),
            "{text}"
        );
        assert!(k.r.ledger.usable_passes(3, "Bash", 40).unwrap().is_empty());
        k.r.ledger
            .mark_relays_delivered(&[relays[0].id], 40)
            .unwrap();
        assert_eq!(k.r.ledger.usable_passes(3, "Bash", 40).unwrap().len(), 3);
        let row = k.r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!(row.state, KickoffState::Go);
        assert_eq!(row.decided_at, Some(30));
        assert_eq!(row.branch, BRANCH);
        // A second click finds nothing waiting.
        assert_eq!(
            refusal(
                k.r.coord
                    .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 50)
                    .await
            ),
            "S3 has no kickoff waiting for go"
        );
    }

    #[tokio::test]
    async fn go_keep_in_to_do_makes_no_pass() {
        let k = kick(false, false).await;
        k.r.coord.request_go(3, &go(&[ASSIGN, MOVE, COMMENT]), 20);
        let id =
            k.r.ledger
                .kickoff(3)
                .unwrap()
                .unwrap()
                .move_approval
                .unwrap()
                .id;
        let resp =
            k.r.coord
                .decide_kickoff(3, &KickoffDecision::GoKeepStage, true, &k.r.locks, 30)
                .await;
        assert_eq!(resp, Response::Ok);
        assert_eq!(approval_state(&k.r, id), "skipped");
        let relays = pending_to(&k.r, 3);
        assert!(
            relays[0].text.contains("DEMO-12 stays in To Do"),
            "{}",
            relays[0].text
        );
        assert!(!relays[0].text.contains("Run exactly"));
        k.r.ledger
            .mark_relays_delivered(&[relays[0].id], 40)
            .unwrap();
        assert!(k.r.ledger.usable_passes(3, "Bash", 40).unwrap().is_empty());
        assert_eq!(git(&k.path, &["branch", "--show-current"]), BRANCH);
    }

    #[tokio::test]
    async fn steer_goes_back_to_step_8() {
        let k = kick(false, false).await;
        k.r.coord.request_go(3, &go(&[ASSIGN]), 20);
        let id =
            k.r.ledger
                .kickoff(3)
                .unwrap()
                .unwrap()
                .move_approval
                .unwrap()
                .id;
        let steer = KickoffDecision::Steer {
            text: "Fix the timeout only".into(),
        };
        assert_eq!(
            k.r.coord
                .decide_kickoff(3, &steer, true, &k.r.locks, 30)
                .await,
            Response::Ok
        );
        let row = k.r.ledger.kickoff(3).unwrap().unwrap();
        assert_eq!(
            (row.state, row.step, row.step_state),
            (KickoffState::Steered, 8, StepState::Doing)
        );
        assert_eq!(approval_state(&k.r, id), "skipped");
        assert_eq!(
            pending_to(&k.r, 3)[0].text,
            "The user steers the kickoff for DEMO-12: Fix the timeout only. Rework the plan and call request_go again."
        );
        // No branch, no pass.
        assert!(git(&k.path, &["branch", "--show-current"]).is_empty());
        assert!(k.r.ledger.usable_passes(3, "Bash", 40).unwrap().is_empty());
        assert!(matches!(
            k.r.coord.request_go(3, &go(&[ASSIGN]), 40),
            Response::Text { .. }
        ));
    }

    #[tokio::test]
    async fn edit_comment_approves_with_the_edit() {
        let k = kick(false, false).await;
        k.r.coord.request_go(3, &go(&[ASSIGN, MOVE, COMMENT]), 20);
        let id =
            k.r.ledger
                .kickoff(3)
                .unwrap()
                .unwrap()
                .move_approval
                .unwrap()
                .id;
        let edit = KickoffDecision::EditComment {
            text: "Picked up; fix by Friday.".into(),
        };
        assert_eq!(
            k.r.coord
                .decide_kickoff(3, &edit, true, &k.r.locks, 30)
                .await,
            Response::Ok
        );
        assert_eq!(
            std::fs::read_to_string(k.r.coord.text_path(id)).unwrap(),
            "Picked up; fix by Friday."
        );
        assert_eq!(approval_state(&k.r, id), "edited");
        assert!(pending_to(&k.r, 3)[0]
            .text
            .starts_with("Approved with changes:"));
    }

    #[tokio::test]
    async fn a_taken_branch_gets_the_next_suffix() {
        let k = kick(false, false).await;
        git(&k.repo, &["branch", BRANCH]);
        k.r.coord.request_go(3, &go(&[ASSIGN]), 20);
        k.r.coord
            .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 30)
            .await;
        let name = format!("{BRANCH}-2");
        assert_eq!(git(&k.path, &["branch", "--show-current"]), name);
        let text = &pending_to(&k.r, 3)[0].text;
        assert!(
            text.contains(&format!("Your branch is {name} ({BRANCH} was taken)")),
            "{text}"
        );
        assert_eq!(k.r.ledger.kickoff(3).unwrap().unwrap().branch, name);
    }

    #[tokio::test]
    async fn an_existing_branch_is_left_alone() {
        let k = kick(false, true).await;
        let tip = git(&k.path, &["rev-parse", "HEAD"]);
        assert_eq!(git(&k.path, &["branch", "--show-current"]), BRANCH);
        k.r.coord.request_go(3, &go(&[ASSIGN]), 20);
        assert_eq!(
            k.r.coord
                .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 30)
                .await,
            Response::Ok
        );
        assert_eq!(git(&k.path, &["branch", "--show-current"]), BRANCH);
        assert_eq!(git(&k.path, &["rev-parse", "HEAD"]), tip);
        assert!(!pending_to(&k.r, 3)[0].text.contains("was taken"));
    }

    #[tokio::test]
    async fn a_bead_skips_step_9() {
        let k = kick(true, false).await;
        assert!(matches!(
            k.r.coord.request_go(3, &go(&[]), 20),
            Response::Text { .. }
        ));
        assert!(k
            .r
            .ledger
            .kickoff(3)
            .unwrap()
            .unwrap()
            .move_approval
            .is_none());
        k.r.coord
            .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 30)
            .await;
        let text = &pending_to(&k.r, 3)[0].text;
        assert!(text.starts_with("Go on ov-3."), "{text}");
        assert!(!text.contains("Run exactly"), "{text}");
    }

    #[tokio::test]
    async fn no_push_before_go() {
        use crate::coord::{Call, OutwardVerdict};
        let k = kick(false, true).await;
        let c = &k.r.coord;
        let bash = |command: &str| Call::Bash {
            command: command.into(),
            cwd: k.path.clone(),
        };
        let denied =
            |command: &str, at: i64| match c.check_outward(3, &bash(command), Some("t1"), at) {
                OutwardVerdict::Deny(reason) => reason,
                other => panic!("{command}: not denied: {other:?}"),
            };
        for line in [
            "git push",
            "git push origin HEAD:demo-12-fix-timeout",
            "git -C . push -u origin demo-12-fix-timeout",
            "cargo test && git push --force-with-lease",
            "cd /w/x; command git push origin main",
        ] {
            assert_eq!(denied(line, 20), NO_PUSH_BEFORE_GO, "{line}");
        }
        // Not a push, and another slot without a kickoff.
        assert_eq!(
            c.check_outward(3, &bash("git status && git log -1"), Some("t1"), 20),
            OutwardVerdict::NotOutward
        );
        assert_eq!(
            c.check_outward(4, &bash("git push"), Some("t1"), 20),
            OutwardVerdict::NotOutward
        );
        // Waiting for go still holds the push back; after go it is allowed.
        c.request_go(3, &go(&[ASSIGN]), 30);
        assert_eq!(denied("git push", 31), NO_PUSH_BEFORE_GO);
        c.decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 40)
            .await;
        assert_eq!(
            c.check_outward(3, &bash("git push"), Some("t1"), 50),
            OutwardVerdict::NotOutward
        );
    }

    #[tokio::test]
    async fn an_ended_slot_cannot_go() {
        let k = kick(false, false).await;
        k.r.coord.request_go(3, &go(&[ASSIGN]), 20);
        let id =
            k.r.ledger
                .kickoff(3)
                .unwrap()
                .unwrap()
                .move_approval
                .unwrap()
                .id;
        assert_eq!(
            refusal(
                k.r.coord
                    .decide_kickoff(3, &KickoffDecision::Go, false, &k.r.locks, 30)
                    .await
            ),
            "S3 has ended"
        );
        // The session's end cancels the kickoff, so a stale row blocks no
        // later plan entry.
        k.r.coord.session_ended(3, &k.r.locks);
        assert_eq!(approval_state(&k.r, id), "dropped");
        assert!(k.r.ledger.kickoff(3).unwrap().is_none());
        // A late Go finds no card.
        assert_eq!(
            refusal(
                k.r.coord
                    .decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 40)
                    .await
            ),
            "S3 has no kickoff waiting for go"
        );
        assert_eq!(
            refusal(k.r.coord.request_go(3, &go(&[ASSIGN]), 50)),
            "there is no kickoff waiting for request_go"
        );
    }

    #[tokio::test]
    async fn s0_or_the_user_cancels_a_kickoff() {
        let r = rig();
        let items = [ticket("DEMO-12", ItemKind::Ticket)];
        let ask = r
            .coord
            .begin_kickoff(3, &entry(3, "DEMO-12"), &items, None, true, &r.locks, 10)
            .unwrap()
            .unwrap();
        r.coord.request_go(3, &go(&[ASSIGN]), 20);
        let id = r
            .ledger
            .kickoff(3)
            .unwrap()
            .unwrap()
            .move_approval
            .unwrap()
            .id;
        assert_eq!(
            refusal(r.coord.cancel_kickoff(Some(2), 3, &r.locks, 30)),
            "only the coordinator (S0) can cancel a kickoff"
        );
        assert_eq!(
            r.coord.cancel_kickoff(Some(0), 3, &r.locks, 30),
            Response::Text {
                text: "The kickoff for DEMO-12 on S3 is cancelled.".into()
            }
        );
        assert!(r.ledger.kickoff(3).unwrap().is_none());
        assert!(r.coord.view().kickoffs.is_empty());
        assert_eq!(approval_state(&r, id), "dropped");
        assert_eq!(
            r.ledger.ask(ask).unwrap().unwrap().state,
            AskState::Withdrawn
        );
        assert_eq!(
            pending_to(&r, 3).last().unwrap().text,
            "S0 cancelled the kickoff for DEMO-12. Stop the kickoff steps and wait for the next message."
        );
        // Nothing left: a second cancel says so, and git push is no longer held.
        assert_eq!(
            refusal(r.coord.cancel_kickoff(None, 3, &r.locks, 40)),
            "S3 has no kickoff"
        );
        assert!(!r.coord.push_before_go(3, "git push", Path::new("/w")));
    }

    #[tokio::test]
    async fn cancel_after_go_withdraws_the_passes() {
        let k = kick(false, false).await;
        let c = &k.r.coord;
        c.request_go(3, &go(&[ASSIGN, MOVE, COMMENT]), 20);
        c.decide_kickoff(3, &KickoffDecision::Go, true, &k.r.locks, 30)
            .await;
        let relays = pending_to(&k.r, 3);
        k.r.ledger
            .mark_relays_delivered(&[relays[0].id], 40)
            .unwrap();
        assert_eq!(k.r.ledger.usable_passes(3, "Bash", 40).unwrap().len(), 3);
        assert!(matches!(
            c.cancel_kickoff(None, 3, &k.r.locks, 50),
            Response::Text { .. }
        ));
        assert!(k.r.ledger.usable_passes(3, "Bash", 50).unwrap().is_empty());
        assert!(!k.r.ledger.has_live_pass(3, 50).unwrap());
        assert!(pending_to(&k.r, 3)
            .last()
            .unwrap()
            .text
            .starts_with("The user cancelled the kickoff for DEMO-12."));
    }
}
