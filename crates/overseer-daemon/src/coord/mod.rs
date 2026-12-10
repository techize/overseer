//! The coordinator's side of the board: the summary S0 keeps, progress
//! reports and status requests, and the state timeline of every slot.
//!
//! Plans live in `plan`. Every change is announced with
//! `Event::CoordChanged`.

pub mod plan;
pub mod start;
pub mod worktree;

use std::collections::HashMap;
use std::sync::Arc;

use overseer_proto::msg::{
    slot_name, ActivityKind, ApprovalDecision, CoordView, Event, RelayKind, ReportKind, Response,
    Sender, SlotId, SlotInfo, SlotState,
};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::ledger::Ledger;
use crate::locks::table::queue_kind_on;
use crate::locks::{local_hhmm, LockService};
use crate::manager::valid_id;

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

/// The relay that tells a slot the user's answer to approval `id`.
pub fn approval_relay(id: i64, title: &str, decision: &ApprovalDecision) -> String {
    match decision {
        ApprovalDecision::Approve => format!("Approved: {title} (#{id}). Go ahead."),
        ApprovalDecision::Edit { text } => {
            format!("Approved with changes: {title} (#{id}). Use this text instead:\n{text}")
        }
        ApprovalDecision::Skip => format!("Skipped: {title} (#{id}). Do not do it."),
    }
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
    pub fn new(ledger: Arc<Ledger>, events: broadcast::Sender<Event>, user: String) -> Arc<Self> {
        Arc::new(CoordService {
            ledger,
            events,
            user,
            last_repo: std::sync::Mutex::new(None),
            starting: tokio::sync::Mutex::new(()),
        })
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
        }
    }

    fn announce(&self) {
        let _ = self.events.send(Event::CoordChanged(self.view()));
    }

    /// A slot's session ended or was replaced: a status request it never
    /// answered goes, so the board does not show it against a session
    /// that is gone and a fresh session does not inherit it.
    /// Its pending approval requests are dropped the same way.
    pub fn session_ended(&self, slot: SlotId) {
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
        if changed {
            self.announce();
        }
    }

    /// Queues a relay from Overseer for `to`; announced as a lock change.
    fn tell(&self, locks: &LockService, to: SlotId, text: &str, now: i64) -> anyhow::Result<()> {
        self.tell_as(locks, to, text, &RelayKind::Note, now)
    }

    /// `tell`, for a relay of `kind`.
    fn tell_as(
        &self,
        locks: &LockService,
        to: SlotId,
        text: &str,
        kind: &RelayKind,
        now: i64,
    ) -> anyhow::Result<()> {
        locks.change("coordinator relay", |conn| {
            queue_kind_on(conn, &Sender::Overseer, to, text, None, kind, now).map(|_| ())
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
    pub fn report(
        &self,
        slot: SlotId,
        text: &str,
        live_s0: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if !valid_id(slot) {
            return error(format!("invalid slot id {slot}"));
        }
        let text = match clean_text(text, "report") {
            Ok(t) => t,
            Err(message) => return error(message),
        };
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
    pub fn request_approval(
        &self,
        slot: SlotId,
        title: &str,
        kind: &str,
        draft: &str,
        now: i64,
    ) -> Response {
        if !valid_id(slot) {
            return error(format!("invalid slot id {slot}"));
        }
        let title = match clean_text_up_to(title, "title", MAX_APPROVAL_TITLE) {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        let draft = match clean_text_up_to(draft, "draft", MAX_APPROVAL_DRAFT) {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        let kind = match kind.trim() {
            "" => "write".to_string(),
            k => k.chars().take(40).collect(),
        };
        let ask = crate::ledger::NewApproval {
            slot,
            title: &title,
            kind: &kind,
            draft: &draft,
            target: "",
            notify: "",
            commands: &[],
        };
        let id = match self.ledger.add_approval(&ask, now) {
            Ok(id) => id,
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        self.announce();
        Response::Text {
            text: format!("approval #{id} is on the board; wait for the answer"),
        }
    }

    /// `decide_approval`: relays the user's answer to approval `id` to its
    /// slot and takes it off the board.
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
        let relay = approval_relay(id, &approval.title, &decision);
        if let Err(e) = self.tell(locks, approval.slot, &relay, now) {
            // Nothing was sent: leave it on the board.
            let _ = self.ledger.reopen_approval(id);
            return error(format!("ledger: {e:#}"));
        }
        self.announce();
        Response::Ok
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
mod tests {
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
            let text = approval_relay(7, "Merge demo-api #12", &d);
            assert!(
                relay(Sender::Overseer, text.clone()).is_approval_answer(),
                "{text}"
            );
            assert!(!relay(Sender::Slot { slot: 0 }, text).is_approval_answer());
        }
        assert!(!relay(Sender::Overseer, "Approved: no id".into()).is_approval_answer());
    }
}
