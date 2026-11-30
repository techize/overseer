//! The per-slot re-entry card: what a slot did, kept as plain facts.

pub mod envs;
pub mod facts;
pub mod haiku;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use overseer_proto::{
    Event, HookEvent, RanCommand, ReentryCard, Report, SelfReport, SlotId, Stamped,
};
use tokio::sync::broadcast;

use crate::ledger::Ledger;
use crate::locks::targets::Pattern;
use envs::{envs_in, is_write};
use facts::{Fact, FactKind, Facts};

/// Commands shown on a card.
const RAN_SHOWN: usize = 8;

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
            FactKind::Edited(_) => None,
        })
        .collect();
    let ran = ran[ran.len().saturating_sub(RAN_SHOWN)..]
        .iter()
        .map(|line| RanCommand {
            line: (*line).to_string(),
            envs: envs_in(line),
            write: is_write(line, patterns),
        })
        .collect();
    Some(ReentryCard {
        slot,
        since,
        edited: edited.into_iter().map(short_path).collect(),
        ran,
        self_report: report.map(|r| SelfReport {
            text: r.text.clone(),
            at: r.at,
            stale: facts.iter().filter(|f| f.at > r.at).count() as u32,
        }),
        haiku,
    })
}

/// Holds what each slot did and when Jonathan last looked, and answers the
/// card for a slot.
pub struct ReentryService {
    ledger: Arc<Ledger>,
    events: broadcast::Sender<Event>,
    patterns: Arc<[Pattern]>,
    facts: Mutex<Facts>,
    /// The last Haiku summary per slot, set by the summary runner.
    haiku: Mutex<HashMap<SlotId, Stamped>>,
}

impl ReentryService {
    pub fn new(
        ledger: Arc<Ledger>,
        events: broadcast::Sender<Event>,
        patterns: Arc<[Pattern]>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ledger,
            events,
            patterns,
            facts: Mutex::new(Facts::new()),
            haiku: Mutex::new(HashMap::new()),
        })
    }

    /// Keeps the hook's edit or command, if it is one. True when it was.
    pub fn record(&self, ev: &HookEvent, now: i64) -> bool {
        self.facts.lock().unwrap().record(ev.slot, now, ev)
    }

    pub fn set_haiku(&self, slot: SlotId, summary: Stamped) {
        self.haiku.lock().unwrap().insert(slot, summary);
    }

    /// The slot's stored Haiku summary, whatever run it belongs to.
    pub fn haiku(&self, slot: SlotId) -> Option<Stamped> {
        self.haiku.lock().unwrap().get(&slot).cloned()
    }

    /// Drops the slot's stored summary. True when there was one.
    pub fn clear_haiku(&self, slot: SlotId) -> bool {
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
        // started is an earlier run's and never shows.
        let haiku = self.haiku(slot).filter(|h| h.at >= start);
        build_card(slot, since, &facts, report, haiku, &self.patterns)
    }

    /// Sends the card to the clients.
    pub fn announce(&self, card: ReentryCard) {
        let _ = self.events.send(Event::ReentryChanged(card));
    }

    /// Whether anyone is listening for events.
    pub fn watched(&self) -> bool {
        self.events.receiver_count() > 0
    }

    /// Jonathan looked at the slot: the next card counts from `now`.
    pub fn mark_seen(&self, slot: SlotId, now: i64) -> anyhow::Result<()> {
        self.ledger.set_slot_seen(slot, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locks::targets::{default_patterns, load_patterns};
    use overseer_proto::{EnvName, ReportKind};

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
            prompt: None,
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
        assert_eq!(card.self_report.unwrap().stale, 1);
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
        assert_eq!(card.self_report.unwrap().stale, 2);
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
}
