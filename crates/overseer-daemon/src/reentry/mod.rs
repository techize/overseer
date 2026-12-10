//! The per-slot re-entry card: what a slot did, kept as plain facts.

pub mod envs;
pub mod facts;
pub mod haiku;
pub mod version;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use overseer_proto::handback;
use overseer_proto::{
    Compaction, EnvName, Event, HookEvent, RanCommand, ReentryCard, RefusedCall, Report,
    SelfReport, SideRemark, SlotId, Stamped,
};
use tokio::sync::broadcast;

use crate::ledger::Ledger;
use crate::locks::targets::Pattern;
use envs::{envs_in, is_write};
use facts::{Fact, FactKind, Facts};

/// Commands shown on a card.
const RAN_SHOWN: usize = 8;
/// Side agents' remarks shown on a card.
const REMARKS_SHOWN: usize = 3;
/// Refused calls shown on a card.
const REFUSED_SHOWN: usize = 8;

/// The tools whose detail is a file path rather than a command.
fn is_file_tool(tool: &str) -> bool {
    matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
}

/// A path as its last three components.
fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    parts[parts.len().saturating_sub(3)..].join("/")
}

/// The card for `slot` from the `facts` since `since` (unix seconds), its
/// own newest `report` and the last Haiku summary. `patterns` are the
/// daemon's live lock patterns, which decide whether a command writes.
/// `None` when no fact is after `since` and no report is. `facts` may reach
/// back before `since`, to the report, so that its stale count covers what
/// came after it; the card's edits and commands are only those after `since`.
pub fn build_card(
    slot: SlotId,
    since: i64,
    facts: &[Fact],
    report: Option<&Report>,
    haiku: Option<Stamped>,
    patterns: &[Pattern],
) -> Option<ReentryCard> {
    let new_facts = || facts.iter().filter(|f| f.at > since);
    if new_facts().next().is_none() && !report.is_some_and(|r| r.at > since) {
        return None;
    }
    let mut edited: Vec<&str> = Vec::new();
    for f in new_facts() {
        if let FactKind::Edited(path) = &f.kind {
            edited.retain(|p| p != path);
            edited.push(path);
        }
    }
    let ran: Vec<&str> = new_facts()
        .filter_map(|f| match &f.kind {
            FactKind::Ran(line) => Some(line.as_str()),
            _ => None,
        })
        .collect();
    let remarks: Vec<SideRemark> = new_facts()
        .filter_map(|f| match &f.kind {
            FactKind::Remark { agent, text } => Some(SideRemark {
                agent: agent.clone(),
                text: text.clone(),
                at: f.at,
            }),
            _ => None,
        })
        .collect();
    let remarks_from = remarks.len().saturating_sub(REMARKS_SHOWN);
    let refused: Vec<RefusedCall> = new_facts()
        .filter_map(|f| match &f.kind {
            FactKind::Refused(r) => Some(RefusedCall {
                tool: r.tool.clone(),
                line: if is_file_tool(&r.tool) {
                    short_path(&r.line)
                } else {
                    r.line.clone()
                },
                by: r.by,
                reason: r.reason.clone(),
                at: f.at,
            }),
            _ => None,
        })
        .collect();
    let refused_from = refused.len().saturating_sub(REFUSED_SHOWN);
    let compacted: Vec<Compaction> = new_facts()
        .filter_map(|f| match f.kind {
            FactKind::Compacted { auto } => Some(Compaction { at: f.at, auto }),
            _ => None,
        })
        .collect();
    // Every command after `since` counts for what was touched and applied,
    // not only the ones shown.
    let judged: Vec<RanCommand> = ran
        .iter()
        .map(|line| RanCommand {
            line: (*line).to_string(),
            envs: envs_in(line),
            write: is_write(line, patterns),
        })
        .collect();
    let mut touched: Vec<EnvName> = judged.iter().flat_map(|r| r.envs.clone()).collect();
    touched.sort();
    touched.dedup();
    let mut applied: Vec<String> = Vec::new();
    for r in judged.iter().filter(|r| r.write) {
        applied.retain(|l| *l != r.line);
        applied.push(r.line.clone());
    }
    let shown = judged.len().saturating_sub(RAN_SHOWN);
    Some(ReentryCard {
        slot,
        since,
        edited: edited.into_iter().map(short_path).collect(),
        ran: judged.into_iter().skip(shown).collect(),
        touched,
        applied,
        remarks: remarks.into_iter().skip(remarks_from).collect(),
        refused: refused.into_iter().skip(refused_from).collect(),
        compacted,
        version_note: None,
        self_report: report.map(|r| {
            // Only work makes a report stale; a side agent talking does not.
            let after = || facts.iter().filter(|f| f.at > r.at && f.kind.is_work());
            SelfReport {
                text: r.text.clone(),
                at: r.at,
                stale: after().count() as u32,
                stale_commands: after()
                    .filter(|f| matches!(f.kind, FactKind::Ran(_)))
                    .count() as u32,
            }
        }),
        haiku,
    })
}

/// Holds what each slot did and when the user last looked, and answers the
/// card for a slot. What each slot did and its summary are kept in the
/// ledger as well, so a restarted daemon (an install restarts it) still
/// has the cards the old one had.
pub struct ReentryService {
    ledger: Arc<Ledger>,
    events: broadcast::Sender<Event>,
    patterns: Arc<[Pattern]>,
    facts: Mutex<Facts>,
    /// The last Haiku summary per slot, set by the summary runner.
    haiku: Mutex<HashMap<SlotId, Stamped>>,
    /// The Claude Code version each slot's transcript last named. Not kept
    /// in the ledger: a restarted daemon reads the transcripts again.
    versions: Mutex<HashMap<SlotId, String>>,
}

impl ReentryService {
    pub fn new(
        ledger: Arc<Ledger>,
        events: broadcast::Sender<Event>,
        patterns: Arc<[Pattern]>,
    ) -> Arc<Self> {
        // An unreadable store costs only the cards from before the restart.
        let mut facts = Facts::new();
        match ledger.slot_facts() {
            Ok(kept) => kept
                .into_iter()
                .for_each(|(slot, f)| facts.restore(slot, f)),
            Err(e) => tracing::warn!("cards from before the restart unreadable: {e:#}"),
        }
        let haiku = ledger.slot_haikus().unwrap_or_else(|e| {
            tracing::warn!("summaries from before the restart unreadable: {e:#}");
            Vec::new()
        });
        Arc::new(Self {
            ledger,
            events,
            patterns,
            facts: Mutex::new(facts),
            haiku: Mutex::new(haiku.into_iter().collect()),
            versions: Mutex::new(HashMap::new()),
        })
    }

    /// Keeps the hook's edit or command, if it is one. True when it was.
    pub fn record(&self, ev: &HookEvent, now: i64) -> bool {
        let kept = {
            let mut facts = self.facts.lock().unwrap();
            if !facts.record(ev.slot, now, ev) {
                return false;
            }
            facts.newest(ev.slot).cloned()
        };
        if let Some(fact) = kept {
            self.keep(ev.slot, &fact);
        }
        true
    }

    /// Notes the Claude Code version the slot runs. True when the card's
    /// version warning changed, so it is worth announcing.
    pub fn set_version(&self, slot: SlotId, version: String) -> bool {
        let before = self.versions.lock().unwrap().insert(slot, version.clone());
        before.as_deref().and_then(version::note) != version::note(&version)
    }

    /// Keeps a refused call, once per `tool_use_id`. True when it was new.
    pub fn refuse(&self, slot: SlotId, at: i64, refusal: facts::Refusal) -> bool {
        let kept = self.facts.lock().unwrap().refuse(slot, at, refusal);
        match kept {
            Some(fact) => {
                self.keep(slot, &fact);
                true
            }
            None => false,
        }
    }

    /// Writes a fact to the ledger. A failed write costs only that fact
    /// after a restart, so it is logged and the card goes on.
    fn keep(&self, slot: SlotId, fact: &Fact) {
        if let Err(e) = self.ledger.put_slot_fact(slot, fact, facts::CAP) {
            tracing::warn!("cannot keep slot {slot}'s card fact: {e:#}");
        }
    }

    /// Reads the last words of the slot's side agents that stopped before
    /// their transcripts held them, and drops those waited on too long.
    /// The files are read outside the lock.
    pub fn resolve(&self, slot: SlotId, now: i64) {
        let pending = self.facts.lock().unwrap().pending(slot);
        if pending.is_empty() {
            return;
        }
        let read: Vec<(i64, String, Option<String>)> = pending
            .into_iter()
            .map(|(at, path)| {
                let text = handback::last_handback(std::path::Path::new(&path))
                    .and_then(|t| handback::remark(&t));
                (at, path, text)
            })
            .collect();
        let settled: Vec<Fact> = {
            let mut facts = self.facts.lock().unwrap();
            read.into_iter()
                .filter_map(|(at, path, text)| facts.settle(slot, at, &path, text, now))
                .collect()
        };
        for fact in &settled {
            self.keep(slot, fact);
        }
    }

    /// Whether a side agent of the slot is still waiting for its words.
    pub fn has_pending(&self, slot: SlotId) -> bool {
        !self.facts.lock().unwrap().pending(slot).is_empty()
    }

    pub fn set_haiku(&self, slot: SlotId, summary: Stamped) {
        if let Err(e) = self.ledger.set_slot_haiku(slot, &summary) {
            tracing::warn!("cannot keep slot {slot}'s summary: {e:#}");
        }
        self.haiku.lock().unwrap().insert(slot, summary);
    }

    /// The slot's stored Haiku summary, whatever run it belongs to.
    pub fn haiku(&self, slot: SlotId) -> Option<Stamped> {
        self.haiku.lock().unwrap().get(&slot).cloned()
    }

    /// Drops the slot's stored summary. True when there was one.
    pub fn clear_haiku(&self, slot: SlotId) -> bool {
        if let Err(e) = self.ledger.clear_slot_haiku(slot) {
            tracing::warn!("cannot drop slot {slot}'s kept summary: {e:#}");
        }
        self.haiku.lock().unwrap().remove(&slot).is_some()
    }

    /// When the slot's newest fact happened.
    pub fn last_fact_at(&self, slot: SlotId) -> Option<i64> {
        self.facts.lock().unwrap().last_at(slot)
    }

    /// The slot's card. `session_start` and `report` are the slot's, by the
    /// board's rule (`CoordView::session_start` and `last_report`); no start
    /// means no session, so no card. The card counts from the later of the
    /// last look and the session start, so an earlier run's facts never show.
    pub fn card(
        &self,
        slot: SlotId,
        session_start: Option<i64>,
        report: Option<&Report>,
    ) -> Option<ReentryCard> {
        let start = session_start?;
        self.resolve(slot, crate::work::store::unix_now());
        let seen = self.ledger.slot_seen(slot).unwrap_or_else(|e| {
            tracing::warn!("last look at slot {slot} unreadable: {e:#}");
            None
        });
        // `since` is exclusive, so an edit in the very second the session
        // started still counts.
        let since = seen.map_or(start.saturating_sub(1), |s| s.max(start.saturating_sub(1)));
        // Only a report of this session counts.
        let report = report.filter(|r| r.at >= start);
        let back_to = report.map_or(since, |r| r.at.min(since));
        let facts = self.facts.lock().unwrap().since(slot, back_to);
        // A summary belongs to one run: one written before this session
        // started is an earlier run's and never shows. One written before
        // the last look was read then, and is not news either.
        let haiku = self.haiku(slot).filter(|h| h.at >= start && h.at > since);
        let note = self
            .versions
            .lock()
            .unwrap()
            .get(&slot)
            .and_then(|v| version::note(v));
        build_card(slot, since, &facts, report, haiku, &self.patterns).map(|mut card| {
            card.version_note = note;
            card
        })
    }

    /// Sends the card to the clients.
    pub fn announce(&self, card: ReentryCard) {
        let _ = self.events.send(Event::ReentryChanged(card));
    }

    /// The user looked at the slot: the next card counts from `now`.
    pub fn mark_seen(&self, slot: SlotId, now: i64) -> anyhow::Result<()> {
        self.ledger.set_slot_seen(slot, now)
    }
}

/// Builds a slot's card from the server's state.
pub type CardFn = Box<dyn Fn(SlotId) -> Option<ReentryCard> + Send + Sync>;

/// How long an announce waits, gathering a slot's facts into one.
pub const ANNOUNCE_EVERY: Duration = Duration::from_secs(1);

/// Sends slots' cards to the clients off the hook path: a fact schedules
/// one announce for its slot after `every`, and the facts that land
/// meanwhile ride on it, so a slot is announced at most once per `every`.
pub struct Announcer {
    reentry: Arc<ReentryService>,
    build: CardFn,
    every: Duration,
    pending: Mutex<HashSet<SlotId>>,
}

impl Announcer {
    pub fn new(reentry: Arc<ReentryService>, build: CardFn, every: Duration) -> Arc<Self> {
        Arc::new(Self {
            reentry,
            build,
            every,
            pending: Mutex::new(HashSet::new()),
        })
    }

    /// Announces `slot`'s card after `every`, unless an announce for it is
    /// already waiting. Needs a Tokio runtime.
    pub fn schedule(self: &Arc<Self>, slot: SlotId) {
        if !self.pending.lock().unwrap().insert(slot) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(this.every).await;
            // Cleared first, so a fact that lands while the card is built
            // schedules the next announce.
            this.pending.lock().unwrap().remove(&slot);
            if let Some(card) = (this.build)(slot) {
                this.reentry.announce(card);
            }
            // A side agent's words are written just after it stops: look
            // again until they are there or it is given up on.
            if this.reentry.has_pending(slot) {
                this.schedule(slot);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::targets::{default_patterns, load_patterns};
    use overseer_proto::ReportKind;

    fn edit(at: i64, path: &str) -> Fact {
        Fact {
            at,
            kind: FactKind::Edited(path.into()),
        }
    }

    fn ran(at: i64, line: &str) -> Fact {
        Fact {
            at,
            kind: FactKind::Ran(line.into()),
        }
    }

    fn hook_edit(path: &str) -> HookEvent {
        HookEvent {
            slot: 3,
            event: overseer_proto::HookKind::PostToolUse,
            session_id: None,
            tool: Some("Edit".into()),
            detail: Some(path.into()),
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

    fn report(at: i64, text: &str) -> Report {
        Report {
            id: 1,
            at,
            slot: 3,
            kind: ReportKind::Report,
            text: text.into(),
        }
    }

    #[test]
    fn card_is_none_without_facts_or_report() {
        let p = default_patterns();
        assert_eq!(build_card(3, 10, &[], None, None, &p), None);
        // A report from before `since` is not news.
        assert_eq!(
            build_card(3, 10, &[], Some(&report(5, "old")), None, &p),
            None
        );
        // A report alone is.
        let card = build_card(3, 10, &[], Some(&report(20, "new")), None, &p).unwrap();
        assert_eq!(card.self_report.unwrap().stale, 0);
    }

    fn said(at: i64, agent: &str, text: &str) -> Fact {
        Fact {
            at,
            kind: FactKind::Remark {
                agent: agent.into(),
                text: text.into(),
            },
        }
    }

    fn refused(at: i64, tool: &str, line: &str, by: overseer_proto::RefusedBy) -> Fact {
        Fact {
            at,
            kind: FactKind::Refused(facts::Refusal {
                tool: tool.into(),
                line: line.into(),
                by,
                reason: Some("why".into()),
                id: None,
            }),
        }
    }

    #[test]
    fn card_shows_compactions_since_the_look() {
        let compacted = |at, auto| Fact {
            at,
            kind: FactKind::Compacted { auto },
        };
        let facts = [
            compacted(5, true),
            compacted(20, false),
            compacted(30, true),
        ];
        let card = build_card(3, 10, &facts, None, None, &default_patterns()).unwrap();
        assert_eq!(
            card.compacted,
            [
                Compaction {
                    at: 20,
                    auto: false
                },
                Compaction { at: 30, auto: true }
            ]
        );
        assert!(card.ran.is_empty() && card.edited.is_empty());
        // A compaction alone is news: the card exists.
        assert!(build_card(3, 25, &facts, None, None, &default_patterns()).is_some());
        assert!(build_card(3, 30, &facts, None, None, &default_patterns()).is_none());
    }

    #[test]
    fn card_shows_refused_calls_apart_from_the_work() {
        use overseer_proto::RefusedBy;
        let p = default_patterns();
        let facts = [
            refused(5, "Bash", "old", RefusedBy::You),
            ran(20, "cargo test"),
            refused(21, "Bash", "git push --force", RefusedBy::AutoMode),
            refused(
                22,
                "Edit",
                "/w/demo-api/src/deep/main.rs",
                RefusedBy::Overseer,
            ),
        ];
        let card = build_card(3, 10, &facts, None, None, &p).unwrap();
        assert_eq!(card.ran.len(), 1, "a refused call never ran");
        assert_eq!(
            card.refused,
            [
                RefusedCall {
                    tool: "Bash".into(),
                    line: "git push --force".into(),
                    by: RefusedBy::AutoMode,
                    reason: Some("why".into()),
                    at: 21,
                },
                RefusedCall {
                    tool: "Edit".into(),
                    line: "src/deep/main.rs".into(),
                    by: RefusedBy::Overseer,
                    reason: Some("why".into()),
                    at: 22,
                },
            ]
        );
        // A refusal alone is news, and only the latest few are shown.
        let many: Vec<Fact> = (0..12)
            .map(|i| refused(20 + i, "Bash", &format!("c{i}"), RefusedBy::You))
            .collect();
        let card = build_card(3, 10, &many, None, None, &p).unwrap();
        assert_eq!(card.refused.len(), REFUSED_SHOWN);
        assert_eq!(card.refused.last().unwrap().line, "c11");
    }

    #[test]
    fn card_shows_the_last_side_agent_remarks_since() {
        let p = default_patterns();
        // A remark alone is news.
        let card =
            build_card(3, 10, &[said(20, "reviewer", "looks fine")], None, None, &p).unwrap();
        assert_eq!(
            card.remarks,
            [SideRemark {
                agent: "reviewer".into(),
                text: "looks fine".into(),
                at: 20
            }]
        );
        let facts = [
            said(5, "Explore", "before you looked"),
            said(20, "Explore", "one"),
            said(30, "reviewer", "two"),
            said(40, "Explore", "three"),
            said(50, "reviewer", "prod limit below p99 on Mondays"),
        ];
        let card = build_card(3, 10, &facts, None, None, &p).unwrap();
        let texts: Vec<&str> = card.remarks.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["two", "three", "prod limit below p99 on Mondays"]);
        assert!(card.edited.is_empty() && card.ran.is_empty());
    }

    #[test]
    fn a_remark_does_not_make_the_report_stale() {
        let facts = [said(60, "reviewer", "ok"), ran(70, "cargo test -p demo")];
        let r = report(50, "doing: tests / next: ask");
        let card = build_card(3, 0, &facts, Some(&r), None, &default_patterns()).unwrap();
        assert_eq!(card.self_report.unwrap().stale, 1);
    }

    #[test]
    fn card_dedupes_edits_and_marks_stale_report() {
        let facts = [
            edit(10, "/w/demo/charts/demo-api/values-uat.yaml"),
            edit(20, "/w/demo/charts/demo-api/values-prod.yaml"),
            edit(30, "/w/demo/charts/demo-api/values-uat.yaml"),
            ran(60, "cargo test -p demo"),
        ];
        let r = report(50, "uat values done");
        let card = build_card(3, 0, &facts, Some(&r), None, &default_patterns()).unwrap();
        assert_eq!(
            card.edited,
            [
                "charts/demo-api/values-prod.yaml",
                "charts/demo-api/values-uat.yaml"
            ]
        );
        let s = card.self_report.unwrap();
        assert_eq!(
            (s.stale, s.stale_commands),
            (1, 1),
            "the one after is a command"
        );
    }

    #[test]
    fn edits_keep_last_edit_order_with_the_first_two_distinct() {
        let facts = [
            edit(10, "/w/demo/charts/demo-api/values-uat.yaml"),
            edit(20, "/w/demo/charts/demo-api/values-prod.yaml"),
        ];
        let card = build_card(3, 0, &facts, None, None, &default_patterns()).unwrap();
        assert_eq!(
            card.edited,
            [
                "charts/demo-api/values-uat.yaml",
                "charts/demo-api/values-prod.yaml"
            ]
        );
        assert_eq!(short_path("a.txt"), "a.txt");
    }

    #[test]
    fn a_seen_report_stays_and_counts_the_facts_after_it() {
        // Report at 5, looked at 10, one command at 30 and one at 8.
        let facts = [ran(8, "cargo fmt"), ran(30, "cargo build")];
        let old = report(5, "seen already");
        let card = build_card(3, 10, &facts, Some(&old), None, &default_patterns()).unwrap();
        let s = card.self_report.unwrap();
        assert_eq!((s.stale, s.stale_commands), (2, 2));
        assert_eq!(card.ran.len(), 1, "only facts after since are listed");
        // With nothing new after the look, there is no card.
        assert_eq!(
            build_card(3, 10, &[ran(8, "x")], Some(&old), None, &default_patterns()),
            None
        );
    }

    #[test]
    fn report_from_before_the_session_start_is_dropped() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        svc.record(&hook_edit("/w/demo/a.rs"), 100);
        let card = svc
            .card(3, Some(50), Some(&report(20, "last run")))
            .unwrap();
        assert_eq!(card.self_report, None);
        let card = svc
            .card(3, Some(50), Some(&report(60, "this run")))
            .unwrap();
        assert_eq!(card.self_report.unwrap().stale, 1);
    }

    #[test]
    fn ran_keeps_the_latest_eight_newest_last_with_envs_and_writes() {
        let mut facts: Vec<Fact> = (0..10).map(|i| ran(10 + i, &format!("echo {i}"))).collect();
        facts.push(ran(30, "argocd app sync demo-api-uat"));
        let card = build_card(3, 0, &facts, None, None, &default_patterns()).unwrap();
        assert_eq!(card.ran.len(), 8);
        assert_eq!(card.ran[0].line, "echo 3");
        let last = card.ran.last().unwrap();
        assert_eq!(last.line, "argocd app sync demo-api-uat");
        assert_eq!(last.envs, [EnvName::Uat]);
        assert!(last.write);
        assert!(!card.ran[0].write && card.ran[0].envs.is_empty());
    }

    #[test]
    fn touched_and_applied_cover_every_command_since_the_look() {
        // An old sync before the look, a sync and an env read that scroll
        // out of the eight shown, then ten local commands.
        let mut facts = vec![
            ran(5, "argocd app sync demo-api-prod"),
            ran(20, "argocd app sync demo-api-uat"),
            ran(21, "kubectl get pods -n test"),
            ran(22, "argocd app sync demo-api-uat"),
        ];
        facts.extend((0..10).map(|i| ran(30 + i, &format!("echo {i}"))));
        let card = build_card(3, 10, &facts, None, None, &default_patterns()).unwrap();
        assert_eq!(card.ran.len(), 8);
        assert!(card.ran.iter().all(|r| r.envs.is_empty() && !r.write));
        assert_eq!(card.touched, [EnvName::Test, EnvName::Uat]);
        assert_eq!(card.applied, ["argocd app sync demo-api-uat"]);
    }

    #[test]
    fn a_write_with_no_env_is_applied_and_touches_nothing() {
        let facts = [
            ran(20, "git push origin demo-1"),
            ran(21, "kubectl get pods -n uat"),
            ran(22, "echo kubectl prod"),
        ];
        let card = build_card(3, 10, &facts, None, None, &default_patterns()).unwrap();
        assert_eq!(card.touched, [EnvName::Uat]);
        assert_eq!(card.applied, ["git push origin demo-1"]);
    }

    #[test]
    fn a_custom_live_pattern_makes_a_command_a_write() {
        let dir = std::env::temp_dir().join(format!("overseer-reentry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("targets.toml");
        std::fs::write(
            &file,
            "[[pattern]]\nname = \"ship\"\ncommand = '^make\\s+ship\\b'\ntarget = \"custom:ship\"\n",
        )
        .unwrap();
        let facts = [ran(10, "make ship demo-api")];
        let defaults = build_card(3, 0, &facts, None, None, &default_patterns()).unwrap();
        assert!(!defaults.ran[0].write);
        let (live, err) = load_patterns(&file);
        assert!(err.is_none(), "{err:?}");
        let card = build_card(3, 0, &facts, None, None, &live).unwrap();
        assert!(card.ran[0].write);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_slot_far_from_the_tested_version_says_so_on_its_card() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        assert!(svc.record(&hook_edit("/w/demo/a.rs"), 100));
        // The tested version: no warning, nothing to announce.
        assert!(!svc.set_version(3, "2.1.335".into()));
        assert_eq!(svc.card(3, Some(50), None).unwrap().version_note, None);
        // An older one warns, once.
        assert!(svc.set_version(3, "2.1.300".into()));
        assert!(!svc.set_version(3, "2.1.300".into()));
        let note = svc.card(3, Some(50), None).unwrap().version_note.unwrap();
        assert!(note.contains("2.1.300 is older than 2.1.335"), "{note}");
        // Another slot is its own.
        assert!(svc.record(
            &HookEvent {
                slot: 4,
                ..hook_edit("/w/demo/b.rs")
            },
            100
        ));
        assert_eq!(svc.card(4, Some(50), None).unwrap().version_note, None);
    }

    #[test]
    fn service_counts_from_the_last_look_or_the_session_start() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        let ev = hook_edit("/w/demo/a.rs");
        assert!(svc.record(&ev, 100));
        assert!(svc.card(3, None, None).is_none(), "no session, no card");
        // Session started before the edit: it shows.
        assert_eq!(svc.card(3, Some(50), None).unwrap().edited, ["w/demo/a.rs"]);
        // A session started after it does not inherit it.
        assert!(svc.card(3, Some(150), None).is_none());
        // Looking at the slot clears it; a later edit shows alone.
        svc.mark_seen(3, 120).unwrap();
        assert!(svc.card(3, Some(50), None).is_none());
        assert!(svc.record(&ev, 130));
        assert_eq!(svc.card(3, Some(50), None).unwrap().since, 120);
        // An edit in the second the session started shows.
        assert!(svc.card(3, Some(130), None).is_some());
    }

    #[test]
    fn a_summary_shows_only_in_the_run_it_was_written_in() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        svc.record(&hook_edit("/w/demo/a.rs"), 100);
        let summary = Stamped {
            text: "Edited a.rs.".into(),
            at: 110,
        };
        svc.set_haiku(3, summary.clone());
        assert_eq!(svc.card(3, Some(50), None).unwrap().haiku, Some(summary));
        // The slot restarted at 105 and did something: the old text is gone.
        svc.record(&hook_edit("/w/demo/b.rs"), 120);
        assert_eq!(svc.card(3, Some(115), None).unwrap().haiku, None);
        assert_eq!(svc.last_fact_at(3), Some(120));
    }

    #[tokio::test]
    async fn facts_in_a_burst_are_announced_once_after_the_wait() {
        let every = Duration::from_millis(100);
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, mut rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (for_build, counter) = (svc.clone(), built.clone());
        let announcer = Announcer::new(
            svc.clone(),
            Box::new(move |slot| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                for_build.card(slot, Some(50), None)
            }),
            every,
        );
        for (i, at) in (100..105).enumerate() {
            svc.record(&hook_edit(&format!("/w/demo/{i}.rs")), at);
            announcer.schedule(3);
        }
        // Nothing is built or sent on the hook path.
        tokio::task::yield_now().await;
        assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
        tokio::time::sleep(every * 3).await;
        let Ok(Event::ReentryChanged(card)) = rx.try_recv() else {
            panic!("no card announced");
        };
        assert_eq!(card.edited.len(), 5);
        assert!(rx.try_recv().is_err(), "one announce for the burst");
        assert_eq!(built.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A later fact gets an announce of its own.
        svc.record(&hook_edit("/w/demo/z.rs"), 110);
        announcer.schedule(3);
        tokio::time::sleep(every * 3).await;
        assert!(matches!(rx.try_recv(), Ok(Event::ReentryChanged(_))));
    }

    #[test]
    fn a_summary_written_before_the_last_look_does_not_show() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        svc.record(&hook_edit("/w/demo/a.rs"), 100);
        svc.set_haiku(
            3,
            Stamped {
                text: "Edited a.rs.".into(),
                at: 110,
            },
        );
        // Looked at it at 120, after the summary; then it went on working.
        svc.mark_seen(3, 120).unwrap();
        svc.record(&hook_edit("/w/demo/b.rs"), 130);
        let card = svc.card(3, Some(50), None).unwrap();
        assert_eq!(card.edited, ["w/demo/b.rs"]);
        assert_eq!(card.haiku, None);
        // A summary written after the look shows.
        svc.set_haiku(
            3,
            Stamped {
                text: "Edited b.rs.".into(),
                at: 140,
            },
        );
        assert_eq!(svc.card(3, Some(50), None).unwrap().haiku.unwrap().at, 140);
    }

    #[test]
    fn a_side_agents_words_written_after_it_stopped_show_when_the_card_is_built() {
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger, tx, default_patterns().into());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-demo.jsonl");
        let now = crate::work::store::unix_now();
        let mut stop = hook_edit("");
        stop.event = overseer_proto::HookKind::SubagentStop;
        stop.tool = None;
        stop.detail = None;
        stop.agent_type = Some("Explore".into());
        stop.agent_transcript = Some(path.to_string_lossy().into_owned());
        assert!(svc.record(&stop, now));
        // Not written yet: no card, and still waiting.
        assert!(svc.card(3, Some(now - 10), None).is_none());
        assert!(svc.has_pending(3));
        // Written: the words show, and nothing waits any more.
        let line = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu", "name": "SubagentHandback",
                 "input": {"message": "the cache\nis stale"}}
            ]}
        });
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let card = svc.card(3, Some(now - 10), None).unwrap();
        assert_eq!(card.remarks.len(), 1);
        assert_eq!(card.remarks[0].agent, "Explore");
        assert_eq!(card.remarks[0].text, "the cache is stale");
        assert!(!svc.has_pending(3));
        // One that never gets its words is given up on.
        let mut late = stop.clone();
        late.agent_transcript = Some("/nonexistent/agent-gone.jsonl".into());
        svc.record(&late, now - facts::PENDING_FOR - 5);
        assert!(svc.has_pending(3));
        svc.resolve(3, now);
        assert!(!svc.has_pending(3));
        // The words that came late are kept for a restarted daemon too.
        let (tx, _rx) = broadcast::channel(8);
        let again = ReentryService::new(ledger_of(&svc), tx, default_patterns().into());
        let card = again.card(3, Some(now - 10), None).unwrap();
        assert_eq!(card.remarks[0].text, "the cache is stale");
        assert!(!again.has_pending(3));
    }

    fn ledger_of(svc: &ReentryService) -> Arc<Ledger> {
        svc.ledger.clone()
    }

    #[test]
    fn a_restarted_daemon_keeps_the_card() {
        // Installing restarts the daemon; what the slot did and its summary
        // are read back, so the card is the one the old daemon had.
        let ledger = Arc::new(Ledger::in_memory());
        let (tx, _rx) = broadcast::channel(8);
        let svc = ReentryService::new(ledger.clone(), tx.clone(), default_patterns().into());
        svc.record(&hook_edit("/w/demo/a.rs"), 100);
        let mut cmd = hook_edit("");
        cmd.tool = Some("Bash".into());
        cmd.detail = Some("cargo test".into());
        svc.record(&cmd, 101);
        let mut stop = hook_edit("");
        stop.event = overseer_proto::HookKind::SubagentStop;
        stop.tool = None;
        stop.detail = None;
        stop.agent_type = Some("reviewer".into());
        stop.remark = Some("Looks fine.".into());
        svc.record(&stop, 102);
        svc.set_haiku(
            3,
            Stamped {
                text: "Edited a.rs and ran the tests.".into(),
                at: 110,
            },
        );
        let before = svc.card(3, Some(50), None).unwrap();
        assert_eq!(before.remarks.len(), 1);
        drop(svc);
        let again = ReentryService::new(ledger.clone(), tx.clone(), default_patterns().into());
        assert_eq!(again.card(3, Some(50), None), Some(before));
        assert_eq!(again.last_fact_at(3), Some(102));
        // A summary given up on stays gone after a restart.
        assert!(again.clear_haiku(3));
        drop(again);
        let third = ReentryService::new(ledger, tx, default_patterns().into());
        assert_eq!(third.haiku(3), None);
        assert!(third.card(3, Some(50), None).is_some());
    }
}
