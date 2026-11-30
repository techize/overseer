//! What each slot edited and ran, and what its side agents said last, from
//! its hook events.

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
    /// A side agent's last words when it stopped: its kind and the text.
    Remark { agent: String, text: String },
}

impl FactKind {
    /// An edit or a command: work done in the main conversation, the kind
    /// that makes an older self-report stale.
    pub fn is_work(&self) -> bool {
        matches!(self, FactKind::Edited(_) | FactKind::Ran(_))
    }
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
    /// command, and a typed side agent's `SubagentStop` that said something;
    /// ignore everything else. True when a fact was kept.
    pub fn record(&mut self, slot: SlotId, at: i64, ev: &HookEvent) -> bool {
        if ev.event == HookKind::SubagentStop {
            // No kind means one of Claude Code's own helpers, not a side
            // agent the session started.
            let (Some(text), Some(agent)) = (
                ev.remark.clone(),
                ev.agent_type.clone().filter(|a| !a.is_empty()),
            ) else {
                return false;
            };
            self.push(
                slot,
                Fact {
                    at,
                    kind: FactKind::Remark { agent, text },
                },
            );
            return true;
        }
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
        self.push(slot, Fact { at, kind });
        true
    }

    fn push(&mut self, slot: SlotId, fact: Fact) {
        let facts = self.by_slot.entry(slot).or_default();
        facts.push_back(fact);
        if facts.len() > CAP {
            facts.pop_front();
        }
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
            agent_type: None,
            remark: None,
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
    fn records_a_side_agents_last_words() {
        let mut f = Facts::new();
        let mut e = ev(HookKind::SubagentStop, "", "");
        e.tool = None;
        e.detail = None;
        e.agent_id = Some("ag-1".into());
        e.agent_type = Some("reviewer".into());
        e.remark = Some("prod limit below p99 on Mondays".into());
        assert!(f.record(3, 10, &e));
        // No words, nothing kept; no kind (one of Claude Code's own
        // helpers), nothing kept either.
        e.remark = None;
        assert!(!f.record(3, 11, &e));
        e.remark = Some("Keep".into());
        e.agent_type = None;
        assert!(!f.record(3, 12, &e));
        e.agent_type = Some(String::new());
        assert!(!f.record(3, 12, &e));
        let got: Vec<FactKind> = f.since(3, 0).into_iter().map(|f| f.kind).collect();
        assert_eq!(
            got,
            vec![FactKind::Remark {
                agent: "reviewer".into(),
                text: "prod limit below p99 on Mondays".into()
            },]
        );
        assert!(!got[0].is_work());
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
