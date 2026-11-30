//! What each slot edited and ran, from its hook events.

use std::collections::{HashMap, VecDeque};

use overseer_proto::{HookEvent, HookKind, SlotId};

/// Facts kept per slot; the oldest are dropped past this.
const CAP: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactKind {
    /// A file the slot's session edited (the hook's one-line detail).
    Edited(String),
    /// A shell command the slot's session ran (the hook's detail).
    Ran(String),
}

/// One thing a slot did, `at` in unix seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    pub at: i64,
    pub kind: FactKind,
}

#[derive(Debug, Default)]
pub struct Facts {
    by_slot: HashMap<SlotId, VecDeque<Fact>>,
}

impl Facts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a main-conversation `PostToolUse` that edited a file or ran a
    /// command; ignore everything else. True when a fact was kept.
    pub fn record(&mut self, slot: SlotId, at: i64, ev: &HookEvent) -> bool {
        if ev.event != HookKind::PostToolUse || ev.agent_id.is_some() {
            return false;
        }
        let (Some(tool), Some(detail)) = (ev.tool.as_deref(), ev.detail.as_ref()) else {
            return false;
        };
        let kind = match tool {
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => FactKind::Edited(detail.clone()),
            "Bash" => FactKind::Ran(detail.clone()),
            _ => return false,
        };
        let facts = self.by_slot.entry(slot).or_default();
        facts.push_back(Fact { at, kind });
        if facts.len() > CAP {
            facts.pop_front();
        }
        true
    }

    /// Facts strictly after `at`, oldest first.
    pub fn since(&self, slot: SlotId, at: i64) -> Vec<Fact> {
        self.by_slot
            .get(&slot)
            .map(|f| f.iter().filter(|f| f.at > at).cloned().collect())
            .unwrap_or_default()
    }

    /// When the slot's latest fact happened.
    pub fn last_at(&self, slot: SlotId) -> Option<i64> {
        self.by_slot.get(&slot)?.back().map(|f| f.at)
    }

    pub fn clear(&mut self, slot: SlotId) {
        self.by_slot.remove(&slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: HookKind, tool: &str, detail: &str) -> HookEvent {
        HookEvent {
            slot: 3,
            event: kind,
            session_id: None,
            tool: Some(tool.to_string()),
            detail: Some(detail.to_string()),
            notification: None,
            tool_use_id: None,
            notification_type: None,
            run: None,
            agent_id: None,
            transcript_path: None,
            prompt: None,
        }
    }

    #[test]
    fn records_edits_and_commands_only() {
        let mut f = Facts::new();
        let post = HookKind::PostToolUse;
        f.record(3, 10, &ev(post, "Edit", "charts/demo-api/values-uat.yaml"));
        f.record(
            3,
            11,
            &ev(post, "Bash", "kubectl top pods -n demo --context demo-uat"),
        );
        f.record(3, 12, &ev(post, "Read", "src/main.rs"));
        f.record(3, 13, &ev(HookKind::PreToolUse, "Bash", "ls"));
        let got: Vec<FactKind> = f.since(3, 0).into_iter().map(|f| f.kind).collect();
        assert_eq!(
            got,
            vec![
                FactKind::Edited("charts/demo-api/values-uat.yaml".into()),
                FactKind::Ran("kubectl top pods -n demo --context demo-uat".into()),
            ]
        );
    }

    #[test]
    fn ignores_side_agent_events() {
        let mut f = Facts::new();
        let mut e = ev(HookKind::PostToolUse, "Edit", "src/lib.rs");
        e.agent_id = Some("agent-1".into());
        f.record(3, 10, &e);
        assert!(f.since(3, 0).is_empty());
        assert_eq!(f.last_at(3), None);
    }

    #[test]
    fn since_is_strict_and_capped() {
        let mut f = Facts::new();
        let e = ev(HookKind::PostToolUse, "Bash", "ls");
        for t in 1..=510 {
            f.record(3, t, &e);
        }
        assert_eq!(f.since(3, 0).len(), 500);
        assert_eq!(f.since(3, 0)[0].at, 11);
        assert_eq!(f.since(3, 510).len(), 0);
        assert_eq!(f.since(3, 509).len(), 1);
        assert_eq!(f.last_at(3), Some(510));
        f.clear(3);
        assert_eq!(f.last_at(3), None);
    }
}
