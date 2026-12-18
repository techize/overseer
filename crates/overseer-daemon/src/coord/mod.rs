//! The coordinator's side of the board: the summary S0 keeps, progress
//! reports and status requests, and the state timeline of every slot.
//!
//! Plans live in `plan`. Every change is announced with
//! `Event::CoordChanged`.

pub mod asks;
pub mod idle;
pub mod kickoff;
pub mod passes;
pub mod plan;
pub mod start;
pub mod worktree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use overseer_proto::msg::{
    slot_name, ActivityKind, ApprovalDecision, CoordView, Event, HookEvent, HookKind, RelayKind,
    ReportKind, Response, Sender, SlotCoord, SlotId, SlotInfo, SlotState, WorkView,
};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::ledger::{add_passes_on, Ledger, NewApproval};
use crate::locks::table::queue_kind_on;
use crate::locks::targets::segments;
use crate::locks::{local_hhmm, LockService};
use crate::manager::valid_id;
use crate::session_logs::local_day_start;
use crate::work::store::unix_now;

use crate::outward::{parse_command, plain_cd, Outward, Planned};
pub use passes::{Call, OutwardVerdict, NOT_APPROVED};

/// The longest summary or report, in characters.
pub const MAX_TEXT: usize = 2000;
/// Reports and state changes in `CoordView.reports`.
const VIEW_REPORTS: usize = 100;
/// Plans in `CoordView.plans`.
const VIEW_PLANS: usize = 20;
/// The longest approval title, in characters.
pub const MAX_APPROVAL_TITLE: usize = 200;
/// The longest approval draft, in characters.
pub const MAX_APPROVAL_DRAFT: usize = 4000;
/// The longest approval target or notify line, in characters.
pub const MAX_APPROVAL_LINE: usize = 200;
/// The most commands one approval may carry.
pub const MAX_COMMANDS: usize = 3;

/// A slot's `request_approval`.
#[derive(Debug, Clone, Default)]
pub struct ApprovalAsk {
    pub title: String,
    pub kind: String,
    pub draft: String,
    /// Where it goes, in one line.
    pub target: String,
    /// Who it notifies, in one line; may be empty.
    pub notify: String,
    /// The exact commands the slot will run once approved (#242).
    pub commands: Vec<String>,
}

/// How long S0 has for an ask (#244): `answer_secs` once its relay was
/// typed in, `ask_secs` from when it was asked. Doubled for an ask that
/// does not block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AskLimits {
    pub answer_secs: i64,
    pub ask_secs: i64,
}

impl Default for AskLimits {
    fn default() -> Self {
        AskLimits {
            answer_secs: 600,
            ask_secs: 1200,
        }
    }
}

/// How often the ask ticker checks deadlines and idle slots.
pub const ASK_TICK: std::time::Duration = std::time::Duration::from_secs(5);

pub struct CoordService {
    ledger: Arc<Ledger>,
    events: broadcast::Sender<Event>,
    /// The name plan notices use for the person who approves.
    user: String,
    /// The repo the last drop-to-start used, offered first next time.
    last_repo: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Held while a dropped ticket starts, so two drops on one slot cannot
    /// both find it free.
    starting: tokio::sync::Mutex<()>,
    /// Where approved texts are written, `<state>/approvals`.
    approvals_dir: PathBuf,
    /// The outward actions an approval's commands must be.
    outward: Outward,
    /// The deadlines for asks.
    limits: AskLimits,
    /// Each worker's last main-session `Stop`, for idle pickup. In memory
    /// only: after a restart a slot is picked up after its next `Stop`.
    stops: std::sync::Mutex<HashMap<SlotId, idle::StopMemo>>,
    /// Each worker's idle reason from the last tick, for the board.
    reasons: std::sync::Mutex<HashMap<SlotId, String>>,
}

fn error(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

/// `text` trimmed, em dashes turned into hyphens, and checked to be 1 to
/// 2000 characters. `what` names it in the refusal (`summary`, `report`).
pub fn clean_text(text: &str, what: &str) -> Result<String, String> {
    clean_text_up_to(text, what, MAX_TEXT)
}

/// `clean_text` with a limit of `max` characters.
pub fn clean_text_up_to(text: &str, what: &str, max: usize) -> Result<String, String> {
    let text = text.replace('\u{2014}', "-");
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("the {what} is empty"));
    }
    if text.chars().count() > max {
        return Err(format!("the {what} is longer than {max} characters"));
    }
    Ok(text.to_string())
}

/// The relay that tells a slot the user's answer to approval `id`. With
/// `filled` commands (their text path or text filled in) it tells the slot
/// to run exactly those, once, and names the text file `path` if any.
pub fn approval_relay(
    id: i64,
    title: &str,
    decision: &ApprovalDecision,
    filled: &[String],
    path: Option<&Path>,
) -> String {
    if filled.is_empty() || *decision == ApprovalDecision::Skip {
        return match decision {
            ApprovalDecision::Approve => format!("Approved: {title} (#{id}). Go ahead."),
            ApprovalDecision::Edit { text } => {
                format!("Approved with changes: {title} (#{id}). Use this text instead:\n{text}")
            }
            ApprovalDecision::Skip => format!("Skipped: {title} (#{id}). Do not do it."),
        };
    }
    let (head, which) = match decision {
        ApprovalDecision::Edit { .. } => ("Approved with changes", "The edited text"),
        _ => ("Approved", "The text"),
    };
    let text = match (path, decision) {
        (Some(p), _) => format!(" {which} is in {}. ", p.display()),
        // No command reads the text file, so the edit goes in the relay.
        (None, ApprovalDecision::Edit { text }) => format!(" Use this text instead:\n{text}\n"),
        (None, _) => " ".into(),
    };
    format!(
        "{head}: {title} (#{id}).{text}Run exactly this, once:\n{}",
        filled.join("\n")
    )
}

/// `line` trimmed and checked to be one line of at most
/// [`MAX_APPROVAL_LINE`] characters; empty only when `may_be_empty`.
fn clean_line(line: &str, what: &str, may_be_empty: bool) -> Result<String, String> {
    let line = line.replace('\u{2014}', "-");
    let line = line.trim();
    if line.contains('\n') {
        return Err(format!("the {what} must be one line"));
    }
    if line.is_empty() && !may_be_empty {
        return Err(format!("the {what} is empty"));
    }
    if line.chars().count() > MAX_APPROVAL_LINE {
        return Err(format!(
            "the {what} is longer than {MAX_APPROVAL_LINE} characters"
        ));
    }
    Ok(line.to_string())
}

/// The commands of a `request_approval`, parsed and checked against the
/// outward actions.
fn check_commands(commands: &[String], outward: &Outward) -> Result<Vec<Planned>, String> {
    if commands.len() > MAX_COMMANDS {
        return Err(format!("give at most {MAX_COMMANDS} commands"));
    }
    let mut planned = Vec::with_capacity(commands.len());
    for (i, c) in commands.iter().enumerate() {
        let n = i + 1;
        let p = parse_command(c).map_err(|e| format!("command {n}: {e}"))?;
        let outward_one = match &p {
            Planned::Bash { command } => {
                // A plain `cd <dir>` may come first (#257): the pass is for
                // the command alone.
                let segs = segments(command, Path::new("/"));
                let others = segs.iter().filter(|s| !plain_cd(&s.words)).count();
                if others != 1 || segs.last().is_none_or(|s| plain_cd(&s.words)) {
                    return Err(format!(
                        "command {n} runs more than one command; give each one on its own"
                    ));
                }
                !outward.bash_hits(command, Path::new("/")).is_empty()
            }
            Planned::Tool { tool, .. } => outward.tool_matches(tool),
        };
        if !outward_one {
            return Err(format!("command {n} does not match any outward action"));
        }
        planned.push(p);
    }
    Ok(planned)
}

/// The pass a filled command gives: `("Bash", the command as its one
/// segment reads)` or `(tool, input JSON)`; and the line the relay shows.
fn pass_of(filled: &Planned) -> ((String, String), String) {
    match filled {
        Planned::Bash { command } => {
            let seg = segments(command, Path::new("/"))
                .into_iter()
                .find(|s| !plain_cd(&s.words))
                .map_or_else(|| command.trim().to_string(), |s| s.text.trim().to_string());
            (("Bash".to_string(), seg), command.clone())
        }
        Planned::Tool { tool, input } => {
            let json = input.to_string();
            ((tool.clone(), json.clone()), format!("{tool} {json}"))
        }
    }
}

/// Writes `text` to `path`, readable by the user only, in a folder only
/// the user can open.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// `S1`, `S1 and S4`, `S1, S2 and S4`.
fn name_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Refuses anyone but S0 and the user (`from` of `None`, through `ctl`).
/// `what` completes the refusal, such as `set the board summary`.
pub fn coordinator_only(from: Option<SlotId>, what: &str) -> Result<(), String> {
    match from {
        None | Some(0) => Ok(()),
        Some(_) => Err(format!("only the coordinator (S0) can {what}")),
    }
}

impl CoordService {
    pub fn new(
        ledger: Arc<Ledger>,
        events: broadcast::Sender<Event>,
        user: String,
        approvals_dir: PathBuf,
        outward: Outward,
        limits: AskLimits,
    ) -> Arc<Self> {
        Arc::new(CoordService {
            ledger,
            events,
            user,
            last_repo: std::sync::Mutex::new(None),
            starting: tokio::sync::Mutex::new(()),
            approvals_dir,
            outward,
            limits,
            stops: std::sync::Mutex::new(HashMap::new()),
            reasons: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// Remembers a worker's main-session `Stop` and its last words for idle
    /// pickup. S0 and side agents are ignored.
    pub fn note_hook(&self, ev: &HookEvent, now: i64) {
        if ev.event != HookKind::Stop || ev.agent_id.is_some() || ev.slot == 0 || !valid_id(ev.slot)
        {
            return;
        }
        let memo = idle::StopMemo {
            at: now,
            last_words: ev.last_words.clone(),
            picked: false,
        };
        self.stops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ev.slot, memo);
    }

    /// What `info`'s slot waits on, for idle pickup.
    fn waits(
        &self,
        info: &SlotInfo,
        lock_view: &overseer_proto::LockView,
        asks: &[overseer_proto::msg::Ask],
        approvals: &[overseer_proto::msg::Approval],
        work: &WorkView,
        now: i64,
    ) -> idle::SlotWaits {
        use overseer_proto::msg::{AskKind, AskState, KickoffState};
        let slot = info.id;
        let memo = self
            .stops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&slot)
            .cloned();
        let a = info.activity.as_ref();
        let kind = a.map(|a| a.kind);
        let needs_you = kind == Some(ActivityKind::NeedsYou);
        let idle_now =
            kind == Some(ActivityKind::Idle) || (needs_you && a.is_some_and(|a| a.idle_wait));
        let mine = |a: &&overseer_proto::msg::Ask| a.slot == slot;
        let report = self.last_report(slot);
        let done = match report.as_ref().and_then(|(_, t)| t.strip_prefix("done:")) {
            Some(rest) => Some(rest.trim().to_string()),
            None => {
                let owned = crate::locks::owned_items(work, slot);
                work.prs
                    .iter()
                    .find(|p| p.ticket.as_ref().is_some_and(|t| owned.contains(t)))
                    .map(|p| format!("PR #{} up", p.id))
            }
        };
        idle::SlotWaits {
            slot,
            running: matches!(info.state, SlotState::Running { .. }),
            working: kind == Some(ActivityKind::Working),
            asked: needs_you && a.is_some_and(|a| a.question),
            permission: needs_you && a.is_some_and(|a| !a.question && !a.idle_wait && !a.failed),
            idle_since: a.filter(|_| idle_now).map(|a| a.since),
            last_stop: memo.as_ref().map(|m| m.at),
            picked_stop: memo.as_ref().filter(|m| m.picked).map(|m| m.at),
            pending_relays: lock_view.pending_for(slot),
            // Its own blocking ask, or the context ask its kickoff waits
            // on at step 2: either way it waits on S0.
            blocking_ask: asks
                .iter()
                .filter(mine)
                .find(|a| {
                    a.state == AskState::Open
                        && ((!a.by_daemon && a.blocking) || a.kind == AskKind::Context)
                })
                .map(|a| (a.id, a.at)),
            idle_ask: asks
                .iter()
                .filter(mine)
                .find(|a| a.kind == AskKind::Idle && a.state == AskState::Open)
                .map(|a| (a.id, a.at)),
            escalated_ask: asks
                .iter()
                .filter(mine)
                .find(|a| a.state == AskState::Escalated)
                .map(|a| a.id),
            approval: approvals.iter().find(|a| a.slot == slot).map(|a| a.id),
            live_pass: self.ledger.has_live_pass(slot, now).unwrap_or(false),
            kickoff_waiting: self
                .ledger
                .kickoff(slot)
                .ok()
                .flatten()
                .is_some_and(|k| k.state == KickoffState::WaitingGo),
            done,
            last_words: memo.and_then(|m| m.last_words),
        }
    }

    /// `slot`'s newest own report: `(at, text)`.
    fn last_report(&self, slot: SlotId) -> Option<(i64, String)> {
        self.ledger
            .slot_reports(slot)
            .ok()?
            .into_iter()
            .find(|r| r.kind == ReportKind::Report)
            .map(|r| (r.at, r.text))
    }

    /// One round of the ask ticker: asks past their deadline move on, then
    /// each idle worker (S1 to S6) nobody is waiting on is picked up: an
    /// `idle` ask goes to S0, or to the user when S0 is not running or the
    /// loop guard trips. One pickup per `Stop`.
    pub fn tick(&self, slots: &[SlotInfo], locks: &LockService, work: &WorkView, now: i64) {
        use overseer_proto::msg::AskKind;
        self.expire_asks(locks, now);
        let s0_live = slots
            .iter()
            .any(|s| s.id == 0 && matches!(s.state, SlotState::Running { .. }));
        let lock_view = locks.view();
        let asks = self.ledger.live_asks().unwrap_or_default();
        let approvals = self.ledger.pending_approvals().unwrap_or_default();
        let mut reasons: HashMap<SlotId, String> = HashMap::new();
        for info in slots.iter().filter(|s| (1..=6).contains(&s.id)) {
            let mut w = self.waits(info, &lock_view, &asks, &approvals, work, now);
            if !idle::pickup_due(&w, now) {
                if let Some(r) = idle::idle_reason(&w, now) {
                    reasons.insert(info.id, r);
                }
                continue;
            }
            let slot = info.id;
            let kickoff = self.ledger.kickoff(slot).ok().flatten();
            let item = kickoff
                .as_ref()
                .map(|k| k.item.clone())
                .or_else(|| crate::locks::owned_items(work, slot).into_iter().next());
            let report = self.last_report(slot);
            let question = idle::idle_question(
                slot,
                &w,
                report.as_ref().map(|(_, t)| t.as_str()),
                kickoff.as_ref(),
                item.as_deref(),
                now,
            );
            let question: String = question.chars().take(asks::MAX_QUESTION).collect();
            let new = crate::ledger::NewAsk {
                slot,
                item: item.as_deref(),
                kind: AskKind::Idle,
                question: &question,
                blocking: false,
                by_daemon: true,
            };
            let pickups = self
                .ledger
                .idle_pickups_since(slot, now - idle::LOOP_WINDOW)
                .unwrap_or_default();
            let off_track = idle::to_user(&pickups, report.map(|(at, _)| at), now);
            let filed = if off_track {
                self.file_off_track(&new, locks, now)
            } else {
                self.file_ask(&new, s0_live, locks, now)
            };
            match filed {
                Ok(id) if off_track || !s0_live => w.escalated_ask = Some(id),
                Ok(id) => w.idle_ask = Some((id, now)),
                Err(e) => tracing::warn!("picking up idle {}: {e:#}", slot_name(slot)),
            }
            if let Some(r) = idle::idle_reason(&w, now) {
                reasons.insert(slot, r);
            }
            if let Some(m) = self
                .stops
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&slot)
            {
                m.picked = true;
            }
        }
        let changed = {
            let mut kept = self.reasons.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *kept != reasons;
            *kept = reasons;
            changed
        };
        if changed {
            self.announce();
        }
    }

    /// Starts the ask ticker: every [`ASK_TICK`], [`Self::tick`] with the
    /// slots and the work view read fresh, holding no lock across an
    /// await. Nothing runs once the daemon is stopping. Abort the handle to
    /// stop.
    pub fn spawn_ticker(
        self: &Arc<Self>,
        manager: Arc<std::sync::Mutex<crate::manager::SlotManager>>,
        locks: Arc<LockService>,
        store: Arc<crate::work::store::WorkStore>,
    ) -> JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(ASK_TICK);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                if locks.is_stopping() {
                    continue;
                }
                let slots = manager.lock().unwrap_or_else(|e| e.into_inner()).list();
                let work = store.view();
                this.tick(&slots, &locks, &work, unix_now());
            }
        })
    }

    /// The file approval `id`'s approved text is written to.
    pub fn text_path(&self, id: i64) -> PathBuf {
        self.approvals_dir.join(format!("{id}.txt"))
    }

    /// The outward actions this daemon checks.
    pub fn outward(&self) -> &Outward {
        &self.outward
    }

    pub fn view(&self) -> CoordView {
        fn or_default<T: Default>(what: &str, r: anyhow::Result<T>) -> T {
            r.unwrap_or_else(|e| {
                tracing::warn!("coordinator {what} unreadable: {e:#}");
                T::default()
            })
        }
        CoordView {
            summary: or_default("summary", self.ledger.summary()),
            plans: or_default("plans", self.ledger.plans(VIEW_PLANS)),
            reports: or_default("reports", self.ledger.reports(VIEW_REPORTS)),
            status_asked: or_default("status requests", self.ledger.status_asked()),
            status_round: or_default("status round", self.ledger.status_round()),
            approvals: or_default("approvals", self.ledger.pending_approvals()),
            asks: or_default("asks", self.ledger.asks_since(local_day_start(unix_now()))),
            kickoffs: or_default("kickoffs", self.ledger.kickoffs()),
            slots: (1..=6)
                .map(|slot| SlotCoord {
                    slot,
                    last_decision: or_default("last decision", self.ledger.last_decision(slot)),
                    idle_reason: self
                        .reasons
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&slot)
                        .cloned(),
                })
                .collect(),
        }
    }

    /// A view holding only `slot`'s own reports and state changes, enough
    /// for `CoordView::session_start` and `last_report` of that slot; one
    /// ledger query instead of the whole board's four.
    pub fn slot_view(&self, slot: SlotId) -> CoordView {
        CoordView {
            summary: None,
            plans: Vec::new(),
            reports: self.ledger.slot_reports(slot).unwrap_or_else(|e| {
                tracing::warn!("{}'s reports unreadable: {e:#}", slot_name(slot));
                Vec::new()
            }),
            status_asked: Vec::new(),
            status_round: None,
            approvals: Vec::new(),
            asks: Vec::new(),
            kickoffs: Vec::new(),
            slots: Vec::new(),
        }
    }

    fn announce(&self) {
        let _ = self.events.send(Event::CoordChanged(self.view()));
    }

    /// Tells the board an ask changed outside this service (#251).
    pub(crate) fn asks_changed(&self) {
        self.announce();
    }

    /// A slot's session ended or was replaced: a status request it never
    /// answered goes, so the board does not show it against a session
    /// that is gone and a fresh session does not inherit it.
    /// Its pending approval requests are dropped the same way, and its asks
    /// are withdrawn. When S0 ends, the asks it had open go to the user
    /// (#244).
    pub fn session_ended(&self, slot: SlotId, locks: &LockService) {
        let mut changed = match self.ledger.answer_status(slot) {
            Ok(answered) => answered.is_some(),
            Err(e) => {
                tracing::warn!("dropping {}'s status request: {e:#}", slot_name(slot));
                false
            }
        };
        let now = crate::work::store::unix_now();
        match self.ledger.drop_approvals(slot, now) {
            Ok(n) => changed |= n > 0,
            Err(e) => tracing::warn!("dropping {}'s approvals: {e:#}", slot_name(slot)),
        }
        // The kickoff goes with the session (#244): a stale row would
        // block every later plan entry for the slot.
        if slot != 0 {
            match self.drop_kickoff(slot, locks, now) {
                Ok(dropped) => changed |= dropped.is_some(),
                Err(e) => tracing::warn!("cancelling {}'s kickoff: {e:#}", slot_name(slot)),
            }
        }
        match self.asks_on_session_end(slot, locks, now) {
            Ok(c) => changed |= c,
            Err(e) => tracing::warn!("closing {}'s asks: {e:#}", slot_name(slot)),
        }
        if changed {
            self.announce();
        }
    }

    /// Queues a relay from Overseer for `to`; announced as a lock change.
    fn tell(&self, locks: &LockService, to: SlotId, text: &str, now: i64) -> anyhow::Result<()> {
        self.tell_as(locks, to, text, &RelayKind::Note, now)
            .map(|_| ())
    }

    /// `tell`, for a relay of `kind`; returns the relay's id.
    fn tell_as(
        &self,
        locks: &LockService,
        to: SlotId,
        text: &str,
        kind: &RelayKind,
        now: i64,
    ) -> anyhow::Result<i64> {
        locks.change("coordinator relay", |conn| {
            queue_kind_on(conn, &Sender::Overseer, to, text, None, kind, now)
        })
    }

    /// `set_board_summary`: S0 (or the user) replaces the summary.
    pub fn set_summary(&self, from: Option<SlotId>, text: &str, now: i64) -> Response {
        if let Err(message) = coordinator_only(from, "set the board summary") {
            return error(message);
        }
        let text = match clean_text(text, "summary") {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        if let Err(e) = self.ledger.set_summary(&text, now) {
            return error(format!("ledger: {e:#}"));
        }
        self.announce();
        Response::Ok
    }

    /// `report_progress`: records `slot`'s report. When S0 had asked that
    /// slot for a status and is live (`live_s0`), the answer is relayed.
    /// With `step`, the slot's kickoff moves to that step (#244); a slot
    /// with no kickoff, or a finished one, keeps only the report. Step 10
    /// done finishes the kickoff.
    pub fn report(
        &self,
        slot: SlotId,
        text: &str,
        step: Option<(u8, overseer_proto::msg::StepState)>,
        live_s0: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        use overseer_proto::msg::{KickoffState, StepState};
        if !valid_id(slot) {
            return error(format!("invalid slot id {slot}"));
        }
        if let Some((n, state)) = step {
            if !(1..=10).contains(&n) || state == StepState::Other {
                return error(
                    "step must be 1 to 10 with step_state doing, done, skipped or blocked",
                );
            }
        }
        let text = match clean_text(text, "report") {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        if let Some((n, state)) = step {
            let kickoff = self.ledger.kickoff(slot).ok().flatten();
            let running = kickoff
                .as_ref()
                .is_some_and(|k| k.state != KickoffState::Done);
            let finishing = n == 10 && state == StepState::Done;
            if running && finishing && kickoff.is_some_and(|k| k.state != KickoffState::Go) {
                return error(
                    "step 10 is done only after go: call request_go and wait for go on the board",
                );
            }
            if running {
                let moved = self
                    .ledger
                    .set_kickoff_step(slot, n, state, now)
                    .and_then(|_| {
                        if n == 10 && state == StepState::Done {
                            self.ledger.transaction(|conn| {
                                crate::ledger::set_kickoff_state_on(
                                    conn,
                                    slot,
                                    KickoffState::Done,
                                    None,
                                    now,
                                )
                            })?;
                        }
                        Ok(())
                    });
                if let Err(e) = moved {
                    return error(format!("ledger: {e:#}"));
                }
            }
        }
        let answered = self
            .ledger
            .add_report(slot, ReportKind::Report, &text, now)
            .and_then(|_| self.ledger.answer_status(slot));
        let answered = match answered {
            Ok(a) => a,
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        // Only S0's own requests are answered in S0: a round the user
        // started shows in the panel instead (#238).
        if answered == Some(false) && live_s0 && slot != 0 {
            let relay = format!("{} reports: {text}", slot_name(slot));
            if let Err(e) = self.tell(locks, 0, &relay, now) {
                return error(format!("ledger: {e:#}"));
            }
        }
        self.announce();
        Response::Ok
    }

    /// `request_approval`: records `slot`'s draft for the user to approve.
    /// With `commands`, each must be one outward action, and a draft must
    /// be referenced as `{text_file}` by one of them.
    pub fn request_approval(&self, slot: SlotId, ask: &ApprovalAsk, now: i64) -> Response {
        // That kind is the kickoff card's own move (#244).
        if ask.kind.trim() == "kickoff" {
            return error("kind kickoff is for request_go; give another kind");
        }
        let from_draft = self.draft_as_command(ask);
        let ask = from_draft.as_ref().unwrap_or(ask);
        match self.check_ask(slot, ask) {
            Ok((title, kind, draft, target, notify)) => {
                let new = NewApproval {
                    slot,
                    title: &title,
                    kind: &kind,
                    draft: &draft,
                    target: &target,
                    notify: &notify,
                    commands: &ask.commands,
                };
                let id = match self.ledger.add_approval(&new, now) {
                    Ok(id) => id,
                    Err(e) => return error(format!("ledger: {e:#}")),
                };
                self.announce();
                Response::Text {
                    text: format!("approval #{id} is on the board; wait for the answer"),
                }
            }
            Err(message) => error(message),
        }
    }

    /// An ask with no commands whose draft is one outward command, read as
    /// that command with no draft (#245): a slot whose tool list predates
    /// `commands` can only give the command as its draft, and an approval
    /// with no command gives no pass, so the approved command could never
    /// run. `None` for any other ask.
    fn draft_as_command(&self, ask: &ApprovalAsk) -> Option<ApprovalAsk> {
        let draft = ask.draft.trim();
        if !ask.commands.is_empty() || draft.is_empty() || draft.contains('\n') {
            return None;
        }
        check_commands(&[draft.to_string()], &self.outward).ok()?;
        Some(ApprovalAsk {
            target: if ask.target.trim().is_empty() {
                ask.title.clone()
            } else {
                ask.target.clone()
            },
            draft: String::new(),
            commands: vec![draft.to_string()],
            ..ask.clone()
        })
    }

    /// The ask's title, kind, draft, target and notify line, cleaned.
    #[allow(clippy::type_complexity)]
    fn check_ask(
        &self,
        slot: SlotId,
        ask: &ApprovalAsk,
    ) -> Result<(String, String, String, String, String), String> {
        if !valid_id(slot) {
            return Err(format!("invalid slot id {slot}"));
        }
        let title = clean_text_up_to(&ask.title, "title", MAX_APPROVAL_TITLE)?;
        let with_commands = !ask.commands.is_empty();
        // An older `overseer mcp` sends no target; one with commands must.
        let target = clean_line(&ask.target, "target", !with_commands)?;
        let notify = clean_line(&ask.notify, "notify line", true)?;
        let draft = if with_commands && ask.draft.trim().is_empty() {
            String::new()
        } else {
            clean_text_up_to(&ask.draft, "draft", MAX_APPROVAL_DRAFT)?
        };
        if with_commands {
            let planned = check_commands(&ask.commands, &self.outward)?;
            let uses_text = planned.iter().any(Planned::uses_text);
            if !draft.is_empty() && !uses_text {
                return Err(
                    "the draft is not used: reference it in a command as {text_file}".into(),
                );
            }
            if draft.is_empty() && uses_text {
                return Err("a command uses {text_file} but the draft is empty".into());
            }
        }
        let kind = match ask.kind.trim() {
            "" => "write".to_string(),
            k => k.chars().take(40).collect(),
        };
        Ok((title, kind, draft, target, notify))
    }

    /// `decide_approval`: relays the user's answer to approval `id` to its
    /// slot and takes it off the board. An approval with commands gets its
    /// final text written to [`Self::text_path`] and one pass per command,
    /// queued in the same transaction as the relay.
    pub fn decide_approval(
        &self,
        id: i64,
        decision: &ApprovalDecision,
        locks: &LockService,
        now: i64,
    ) -> Response {
        let state = match decision {
            ApprovalDecision::Approve => "approved",
            ApprovalDecision::Edit { .. } => "edited",
            ApprovalDecision::Skip => "skipped",
        };
        let decision = match decision {
            ApprovalDecision::Edit { text } => {
                match clean_text_up_to(text, "edited draft", MAX_APPROVAL_DRAFT) {
                    Ok(text) => ApprovalDecision::Edit { text },
                    Err(message) => return error(message),
                }
            }
            d => d.clone(),
        };
        // Marked first, so two answers to one request cannot both relay.
        let approval = match self.ledger.decide_approval(id, state, now) {
            Ok(Some(a)) => a,
            Ok(None) => return error(format!("no approval #{id} is waiting")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        let sent = if approval.commands.is_empty() || decision == ApprovalDecision::Skip {
            let relay = approval_relay(id, &approval.title, &decision, &[], None);
            self.tell(locks, approval.slot, &relay, now)
                .map_err(|e| anyhow::anyhow!("ledger: {e:#}"))
        } else {
            self.relay_with_passes(&approval, &decision, None, locks, now)
        };
        if let Err(e) = sent {
            // Nothing was sent: leave it on the board.
            let _ = self.ledger.reopen_approval(id);
            return error(format!("{e:#}"));
        }
        self.announce();
        Response::Ok
    }

    /// Writes the approved text, then queues the relay and the passes for
    /// `approval`'s commands together. `extra` goes on the end of the
    /// relay after a blank line (a kickoff's go line).
    fn relay_with_passes(
        &self,
        approval: &overseer_proto::msg::Approval,
        decision: &ApprovalDecision,
        extra: Option<&str>,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<()> {
        let planned = approval
            .commands
            .iter()
            .map(|c| parse_command(c))
            .collect::<Result<Vec<_>, String>>()
            .map_err(|e| anyhow::anyhow!("approval #{}: {e}", approval.id))?;
        let text = match decision {
            ApprovalDecision::Edit { text } => text.as_str(),
            _ => approval.draft.as_str(),
        };
        let path = self.text_path(approval.id);
        let uses_text = planned.iter().any(Planned::uses_text);
        let edited = matches!(decision, ApprovalDecision::Edit { .. });
        if uses_text || edited {
            write_private(&path, text)
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
        }
        let (passes, lines): (Vec<_>, Vec<_>) = planned
            .iter()
            .map(|p| pass_of(&p.fill(&path, text)))
            .unzip();
        let relay = approval_relay(
            approval.id,
            &approval.title,
            decision,
            &lines,
            uses_text.then_some(path.as_path()),
        );
        let relay = match extra {
            Some(line) => format!("{relay}\n\n{line}"),
            None => relay,
        };
        let (id, slot) = (approval.id, approval.slot);
        locks
            .change("approval relay", |conn| {
                let relay = queue_kind_on(
                    conn,
                    &Sender::Overseer,
                    slot,
                    &relay,
                    None,
                    &RelayKind::Note,
                    now,
                )?;
                add_passes_on(conn, id, slot, relay, &passes)
            })
            .map_err(|e| anyhow::anyhow!("ledger: {e:#}"))
    }

    /// `request_status`: asks `slot` (`running` says it has a live session)
    /// for a short status, once until it answers.
    pub fn request_status(
        &self,
        from: Option<SlotId>,
        slot: SlotId,
        running: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if let Err(message) = coordinator_only(from, "ask for a status") {
            return error(message);
        }
        if !valid_id(slot) {
            return error(format!("invalid slot id {slot}"));
        }
        if slot == 0 {
            return error("S0 is the coordinator; ask S1 to S6 for a status");
        }
        if !running {
            return error(format!("{} is not running", slot_name(slot)));
        }
        let by_user = from.is_none();
        let before = match self.ledger.ask_status(slot, now, by_user) {
            Ok(b) => b,
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        if let Some(asked) = before {
            self.announce();
            return Response::Text {
                text: format!("already asked {} at {}", slot_name(slot), local_hhmm(asked)),
            };
        }
        let who = if by_user { "The user" } else { "S0" };
        let ask = format!(
            "{who} asks for a short status. Answer with the report_progress tool in two or three lines."
        );
        if let Err(e) = self.tell(locks, slot, &ask, now) {
            // Nothing was sent, so nothing is waiting for an answer.
            let _ = self.ledger.answer_status(slot);
            return error(format!("ledger: {e:#}"));
        }
        self.announce();
        Response::Text {
            text: format!(
                "Asked {} for a status. Its answer will be typed in here.",
                slot_name(slot)
            ),
        }
    }

    /// `request_status_all`: the user asks every slot in `running` (S1 to
    /// S6 with a live session) for a short status, as `request_status`
    /// does, and the round's time is kept for the panel (#238).
    pub fn request_status_all(
        &self,
        running: &[SlotId],
        locks: &LockService,
        now: i64,
    ) -> Response {
        let mut asked = Vec::new();
        for &slot in running.iter().filter(|&&s| s != 0 && valid_id(s)) {
            match self.request_status(None, slot, true, locks, now) {
                Response::Text { .. } => asked.push(slot_name(slot)),
                Response::Error { message } => {
                    tracing::warn!("asking {} for a status: {message}", slot_name(slot))
                }
                _ => {}
            }
        }
        if asked.is_empty() {
            return error("No slot is running.");
        }
        if let Err(e) = self.ledger.set_status_round(now) {
            return error(format!("ledger: {e:#}"));
        }
        self.announce();
        Response::Text {
            text: format!("Asked {} for a status.", name_list(&asked)),
        }
    }

    /// Starts the timeline task: a row for each change of a slot's state or
    /// activity. It holds no lock across an await. Abort the handle to stop.
    pub fn watch(self: &Arc<Self>, mut events: broadcast::Receiver<Event>) -> JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            // The last (state, activity) seen per slot, to spot changes.
            let mut last: HashMap<SlotId, (u8, Option<ActivityKind>)> = HashMap::new();
            loop {
                match events.recv().await {
                    Ok(Event::SlotChanged(info)) => this.note_change(&mut last, &info),
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("coordinator timeline lagged by {n} events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    fn note_change(&self, last: &mut HashMap<SlotId, (u8, Option<ActivityKind>)>, info: &SlotInfo) {
        let (state, activity) = match &info.state {
            SlotState::Running { .. } => (1, info.activity.as_ref()),
            SlotState::Exited { .. } => (2, None),
            // No session to speak of: forget the slot's last state.
            SlotState::Empty | SlotState::Resumable { .. } => {
                last.remove(&info.id);
                return;
            }
        };
        let key = (state, activity.map(|a| a.kind));
        let before = last.insert(info.id, key);
        if before == Some(key) {
            return;
        }
        let text = match (state, activity) {
            (2, _) => "exited".to_string(),
            (_, None) => {
                // Activity cleared while running is not a new start.
                if before.is_some_and(|(s, _)| s == 1) {
                    return;
                }
                "started".to_string()
            }
            (_, Some(a)) => match a.kind {
                ActivityKind::Working => "working".to_string(),
                ActivityKind::Idle => "idle".to_string(),
                ActivityKind::NeedsYou => match a.reason.as_deref().filter(|r| !r.is_empty()) {
                    Some(reason) => format!("needs you: {reason}"),
                    None => "needs you".to_string(),
                },
            },
        };
        let now = crate::work::store::unix_now();
        match self
            .ledger
            .add_report(info.id, ReportKind::State, &text, now)
        {
            Ok(_) => self.announce(),
            Err(e) => tracing::warn!("timeline row for {}: {e:#}", slot_name(info.id)),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use overseer_proto::{Relay, RelayKind, RelayState, Sender};

    fn relay(from: Sender, text: String) -> Relay {
        Relay {
            id: 1,
            at: 0,
            from,
            to: 4,
            text,
            state: RelayState::Pending,
            delivered_at: None,
            dropped_at: None,
            kind: RelayKind::Note,
            drop_reason: None,
            held: None,
            held_since: None,
        }
    }

    #[test]
    fn approval_answers_are_known_to_the_app() {
        for d in [
            ApprovalDecision::Approve,
            ApprovalDecision::Edit {
                text: "new text".into(),
            },
            ApprovalDecision::Skip,
        ] {
            let text = approval_relay(7, "Merge demo-api #12", &d, &[], None);
            assert!(
                relay(Sender::Overseer, text.clone()).is_approval_answer(),
                "{text}"
            );
            assert!(!relay(Sender::Slot { slot: 0 }, text).is_approval_answer());
        }
        assert!(!relay(Sender::Overseer, "Approved: no id".into()).is_approval_answer());
        let with = approval_relay(
            7,
            "Comment on DEMO-12",
            &ApprovalDecision::Approve,
            &["bb pr merge 4".into()],
            None,
        );
        assert!(relay(Sender::Overseer, with).is_approval_answer());
    }

    /// A coordinator and a lock service over one ledger, with the default
    /// outward actions and approvals written under a temp folder.
    pub(crate) struct Rig {
        pub coord: Arc<CoordService>,
        pub locks: Arc<LockService>,
        pub ledger: Arc<Ledger>,
        pub dir: tempfile::TempDir,
    }

    pub(crate) fn rig() -> Rig {
        rig_with(Ledger::in_memory())
    }

    /// `rig` over the ledger file at `path`, as a daemon start opens it.
    pub(crate) fn rig_on(path: &Path) -> Rig {
        rig_with(Ledger::open(path).unwrap())
    }

    fn rig_with(ledger: Ledger) -> Rig {
        let ledger = Arc::new(ledger);
        let (events, _) = broadcast::channel(64);
        let dir = tempfile::tempdir().unwrap();
        let outward = Outward::new(&crate::outward::DEFAULT_OUTWARD.map(String::from));
        let coord = CoordService::new(
            ledger.clone(),
            events.clone(),
            "Demo".into(),
            dir.path().join("approvals"),
            outward,
            AskLimits::default(),
        );
        let locks = LockService::new(
            ledger.clone(),
            Vec::new(),
            events,
            crate::env::BaseEnv::ready(Vec::new()),
            std::time::Duration::from_secs(3600),
            85,
            "Demo".into(),
        );
        Rig {
            coord,
            locks,
            ledger,
            dir,
        }
    }

    pub(crate) const COMMENT: &str =
        "acli jira workitem comment create --key DEMO-12 --body-file {text_file}";

    pub(crate) fn ask(draft: &str, commands: &[&str]) -> ApprovalAsk {
        ApprovalAsk {
            title: "Comment on DEMO-12".into(),
            kind: "comment".into(),
            draft: draft.into(),
            target: "DEMO-12 comment".into(),
            notify: "watchers of DEMO-12".into(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
        }
    }

    fn refusal(r: Response) -> String {
        match r {
            Response::Error { message } => message,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn commands_must_be_outward_actions() {
        let r = rig();
        assert_eq!(
            refusal(r.coord.request_approval(3, &ask("", &["bb pr list"]), 10)),
            "command 1 does not match any outward action"
        );
        assert_eq!(
            refusal(r.coord.request_approval(
                3,
                &ask(
                    "",
                    &[
                        "bb pr merge 1",
                        "bb pr merge 2",
                        "bb pr merge 3",
                        "bb pr merge 4"
                    ]
                ),
                10
            )),
            "give at most 3 commands"
        );
        assert_eq!(
            refusal(r.coord.request_approval(
                3,
                &ask("", &["bb pr merge 1", "bb pr merge 2 && bb pr merge 3"]),
                10
            )),
            "command 2 runs more than one command; give each one on its own"
        );
        assert_eq!(
            refusal(
                r.coord
                    .request_approval(3, &ask("", &["echo hi && bb pr merge 2"]), 10)
            ),
            "command 1 runs more than one command; give each one on its own"
        );

        assert_eq!(
            refusal(
                r.coord
                    .request_approval(3, &ask("Fixed.", &["bb pr merge 4"]), 10)
            ),
            "the draft is not used: reference it in a command as {text_file}"
        );
        let no_target = ApprovalAsk {
            target: " ".into(),
            ..ask("Fixed.", &[COMMENT])
        };
        assert_eq!(
            refusal(r.coord.request_approval(3, &no_target, 10)),
            "the target is empty"
        );
        let two_lines = ApprovalAsk {
            notify: "alex\nsam".into(),
            ..ask("Fixed.", &[COMMENT])
        };
        assert_eq!(
            refusal(r.coord.request_approval(3, &two_lines, 10)),
            "the notify line must be one line"
        );
        let kickoff_kind = ApprovalAsk {
            kind: " kickoff ".into(),
            ..ask("Fixed.", &[COMMENT])
        };
        assert_eq!(
            refusal(r.coord.request_approval(3, &kickoff_kind, 10)),
            "kind kickoff is for request_go; give another kind"
        );
        assert!(r.ledger.pending_approvals().unwrap().is_empty());
        // A merge has no text.
        assert!(matches!(
            r.coord
                .request_approval(3, &ask("", &["bb pr merge 4"]), 10),
            Response::Text { .. }
        ));
    }

    #[test]
    fn a_cd_first_and_other_bb_spellings_are_accepted() {
        let r = rig();
        // #257: a plain cd before it, the long spelling, --repo and update.
        for ok in [
            "cd /w/demo-api && bb pr create --title t",
            "bb pullrequest create --repo ws/demo-api --title t",
            "bb pr update 7 --draft=false --reviewer alex",
        ] {
            assert!(
                matches!(
                    r.coord.request_approval(3, &ask("", &[ok]), 10),
                    Response::Text { .. }
                ),
                "{ok}"
            );
        }
    }

    #[test]
    fn an_ask_without_commands_works_as_today() {
        let r = rig();
        let plain = ApprovalAsk {
            target: String::new(),
            notify: String::new(),
            ..ask("Deploy demo-api to staging.", &[])
        };
        assert_eq!(
            r.coord.request_approval(3, &plain, 10),
            Response::Text {
                text: "approval #1 is on the board; wait for the answer".into()
            }
        );
        assert_eq!(
            refusal(r.coord.request_approval(3, &ask(" ", &[]), 10)),
            "the draft is empty"
        );
        assert_eq!(
            r.coord
                .decide_approval(1, &ApprovalDecision::Approve, &r.locks, 20),
            Response::Ok
        );
        let pending = r.ledger.lock_view(10, 3600).unwrap().relays;
        assert_eq!(
            pending[0].text,
            "Approved: Comment on DEMO-12 (#1). Go ahead."
        );
        assert!(!r.dir.path().join("approvals").exists());
    }

    #[test]
    fn approving_writes_the_text_and_makes_passes() {
        use std::os::unix::fs::PermissionsExt;
        let r = rig();
        r.coord.request_approval(3, &ask("Fixed.", &[COMMENT]), 10);
        assert_eq!(r.ledger.pending_approvals().unwrap()[0].commands, [COMMENT]);
        let edit = ApprovalDecision::Edit {
            text: "Fixed in demo-api.".into(),
        };
        assert_eq!(
            r.coord.decide_approval(1, &edit, &r.locks, 20),
            Response::Ok
        );
        let path = r.coord.text_path(1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Fixed in demo-api."
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let relays = r.ledger.lock_view(10, 3600).unwrap().relays;
        let relay = &relays[0];
        assert_eq!(relay.to, 3);
        let filled = format!(
            "acli jira workitem comment create --key DEMO-12 --body-file '{}'",
            path.display()
        );
        assert_eq!(
            relay.text,
            format!(
                "Approved with changes: Comment on DEMO-12 (#1). The edited text is in {}. \
                 Run exactly this, once:\n{filled}",
                path.display()
            )
        );
        assert!(r.ledger.usable_passes(3, "Bash", 30).unwrap().is_empty());
        r.ledger.mark_relays_delivered(&[relay.id], 30).unwrap();
        let passes = r.ledger.usable_passes(3, "Bash", 30).unwrap();
        assert_eq!(passes.len(), 1);
        assert_eq!(passes[0].command, filled);
        assert_eq!(passes[0].label, "DEMO-12 comment");
    }

    #[test]
    fn an_edit_with_no_text_file_still_relays_the_text() {
        let r = rig();
        r.coord
            .request_approval(3, &ask("", &["bb pr merge 4"]), 10);
        let edit = ApprovalDecision::Edit {
            text: "Merging after the build.".into(),
        };
        assert_eq!(
            r.coord.decide_approval(1, &edit, &r.locks, 20),
            Response::Ok
        );
        let path = r.coord.text_path(1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Merging after the build."
        );
        let relays = r.ledger.lock_view(10, 3600).unwrap().relays;
        assert_eq!(
            relays[0].text,
            "Approved with changes: Comment on DEMO-12 (#1). Use this text instead:\n\
             Merging after the build.\nRun exactly this, once:\nbb pr merge 4"
        );
    }

    #[test]
    fn skip_makes_no_pass_and_no_file() {
        let r = rig();
        r.coord.request_approval(3, &ask("Fixed.", &[COMMENT]), 10);
        assert_eq!(
            r.coord
                .decide_approval(1, &ApprovalDecision::Skip, &r.locks, 20),
            Response::Ok
        );
        assert!(!r.coord.text_path(1).exists());
        let relays = r.ledger.lock_view(10, 3600).unwrap().relays;
        assert_eq!(
            relays[0].text,
            "Skipped: Comment on DEMO-12 (#1). Do not do it."
        );
        r.ledger.mark_relays_delivered(&[relays[0].id], 30).unwrap();
        assert!(r.ledger.usable_passes(3, "Bash", 30).unwrap().is_empty());
    }
}
