//! What each slot edited and ran, and what its side agents said last, from
//! its hook events.

use std::collections::{HashMap, VecDeque};

use overseer_proto::{HookEvent, HookKind, RefusedBy, SlotId};
use serde::{Deserialize, Serialize};

/// Facts kept per slot; the oldest are dropped past this.
pub const CAP: usize = 500;

/// How long a side agent's transcript is waited for, in seconds, before
/// its stop is dropped with no words.
pub const PENDING_FOR: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactKind {
    /// A file the slot's session edited (the hook's one-line detail).
    Edited(String),
    /// A shell command the slot's session ran (the hook's detail).
    Ran(String),
    /// A side agent's last words when it stopped: its kind and the text.
    Remark { agent: String, text: String },
    /// A side agent that stopped before its transcript held its last words
    /// (an interactive session writes it just after the event): its kind
    /// and the transcript to read them from. Never on a card; it becomes a
    /// `Remark` once the words are there.
    Pending { agent: String, path: String },
    /// A tool call that was refused, so never run.
    Refused(Refusal),
    /// The main conversation was compacted; true when Claude Code did it
    /// on its own rather than on `/compact`.
    Compacted { auto: bool },
}

/// A refused tool call: what it was, who refused it and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub tool: String,
    /// The hook's or the transcript's one-line detail of the call.
    pub line: String,
    pub by: RefusedBy,
    #[serde(default)]
    pub reason: Option<String>,
    /// Claude Code's `tool_use_id`, when known, so a call read twice (a
    /// transcript read again from the start) is kept once.
    #[serde(default)]
    pub id: Option<String>,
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
    /// command, a typed side agent's `SubagentStop` that said something, an
    /// auto mode refusal and a compaction; ignore everything else. A side agent with no words yet but a
    /// transcript to read them from is kept as `Pending`. True when a fact
    /// was kept.
    pub fn record(&mut self, slot: SlotId, at: i64, ev: &HookEvent) -> bool {
        if ev.event == HookKind::SubagentStop {
            // No kind means one of Claude Code's own helpers, not a side
            // agent the session started.
            let Some(agent) = ev.agent_type.clone().filter(|a| !a.is_empty()) else {
                return false;
            };
            let kind = match (ev.remark.clone(), ev.agent_transcript.clone()) {
                (Some(text), _) => FactKind::Remark { agent, text },
                (None, Some(path)) => FactKind::Pending { agent, path },
                (None, None) => return false,
            };
            self.push(slot, Fact { at, kind });
            return true;
        }
        if ev.event == HookKind::PermissionDenied {
            let (None, Some(tool), Some(line)) = (&ev.agent_id, &ev.tool, &ev.detail) else {
                return false;
            };
            let refusal = Refusal {
                tool: tool.clone(),
                line: line.clone(),
                by: RefusedBy::AutoMode,
                reason: ev.reason.clone(),
                id: ev.tool_use_id.clone(),
            };
            return self.refuse(slot, at, refusal).is_some();
        }
        // A subagent's own compaction leaves the main conversation whole.
        if ev.event == HookKind::PostCompact {
            if ev.agent_id.is_some() {
                return false;
            }
            let auto = ev.detail.as_deref() != Some("manual");
            self.push(
                slot,
                Fact {
                    at,
                    kind: FactKind::Compacted { auto },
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

    /// Keeps a refused call, unless one with the same `tool_use_id` is
    /// already kept. The fact kept, if it was.
    pub fn refuse(&mut self, slot: SlotId, at: i64, refusal: Refusal) -> Option<Fact> {
        let seen = |f: &Fact| matches!(&f.kind, FactKind::Refused(r) if r.id.is_some() && r.id == refusal.id);
        if self
            .by_slot
            .get(&slot)
            .is_some_and(|facts| facts.iter().any(seen))
        {
            return None;
        }
        let fact = Fact {
            at,
            kind: FactKind::Refused(refusal),
        };
        self.push(slot, fact.clone());
        Some(fact)
    }

    /// Puts back a fact kept from before the daemon restarted. They come
    /// oldest first.
    pub fn restore(&mut self, slot: SlotId, fact: Fact) {
        self.push(slot, fact);
    }

    /// The slot's newest fact.
    pub fn newest(&self, slot: SlotId) -> Option<&Fact> {
        self.by_slot.get(&slot)?.back()
    }

    fn push(&mut self, slot: SlotId, fact: Fact) {
        let facts = self.by_slot.entry(slot).or_default();
        facts.push_back(fact);
        if facts.len() > CAP {
            facts.pop_front();
        }
    }

    /// Facts strictly after `at`, oldest first, leaving out side agents
    /// whose words are still pending.
    pub fn since(&self, slot: SlotId, at: i64) -> Vec<Fact> {
        self.by_slot
            .get(&slot)
            .map(|f| {
                f.iter()
                    .filter(|f| f.at > at && !matches!(f.kind, FactKind::Pending { .. }))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The slot's side agents still waiting for their words: when each
    /// stopped and its transcript.
    pub fn pending(&self, slot: SlotId) -> Vec<(i64, String)> {
        self.by_slot
            .get(&slot)
            .map(|f| {
                f.iter()
                    .filter_map(|f| match &f.kind {
                        FactKind::Pending { path, .. } => Some((f.at, path.clone())),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Settles the pending side agent that stopped `at` with transcript
    /// `path`: with words it becomes a `Remark`; with none it waits, unless
    /// it stopped more than `PENDING_FOR` before `now`, when it is dropped.
    /// The `Remark` it became, if it did.
    pub fn settle(
        &mut self,
        slot: SlotId,
        at: i64,
        path: &str,
        text: Option<String>,
        now: i64,
    ) -> Option<Fact> {
        let facts = self.by_slot.get_mut(&slot)?;
        let i = facts.iter().position(|f| {
            f.at == at && matches!(&f.kind, FactKind::Pending { path: p, .. } if p == path)
        })?;
        match text {
            Some(text) => {
                if let FactKind::Pending { agent, .. } = &facts[i].kind {
                    facts[i].kind = FactKind::Remark {
                        agent: agent.clone(),
                        text,
                    };
                }
                Some(facts[i].clone())
            }
            None if at < now - PENDING_FOR => {
                facts.remove(i);
                None
            }
            None => None,
        }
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

    fn refusal(id: &str, by: RefusedBy) -> Refusal {
        Refusal {
            tool: "Bash".into(),
            line: "git push".into(),
            by,
            reason: None,
            id: Some(id.into()),
        }
    }

    #[test]
    fn auto_modes_refusal_is_kept_with_its_reason() {
        let mut f = Facts::new();
        let mut e = ev(HookKind::PermissionDenied, "Bash", "git push --force");
        e.tool_use_id = Some("tu-1".into());
        e.reason = Some("Force push.".into());
        assert!(f.record(3, 10, &e));
        let got = f.since(3, 0);
        assert_eq!(
            got[0].kind,
            FactKind::Refused(Refusal {
                tool: "Bash".into(),
                line: "git push --force".into(),
                by: RefusedBy::AutoMode,
                reason: Some("Force push.".into()),
                id: Some("tu-1".into()),
            })
        );
        assert!(!got[0].kind.is_work(), "a refused call is not work");
        // The same call again, and one inside a side agent, add nothing.
        assert!(!f.record(3, 11, &e));
        e.tool_use_id = Some("tu-2".into());
        e.agent_id = Some("a1".into());
        assert!(!f.record(3, 12, &e));
        assert_eq!(f.since(3, 0).len(), 1);
    }

    #[test]
    fn a_refusal_is_kept_once_per_call() {
        let mut f = Facts::new();
        assert!(f.refuse(1, 5, refusal("t1", RefusedBy::You)).is_some());
        assert!(f.refuse(1, 6, refusal("t1", RefusedBy::You)).is_none());
        assert!(f.refuse(1, 7, refusal("t2", RefusedBy::You)).is_some());
        let mut no_id = refusal("x", RefusedBy::Overseer);
        no_id.id = None;
        assert!(f.refuse(1, 8, no_id.clone()).is_some());
        assert!(f.refuse(1, 9, no_id).is_some(), "no id, nothing to match");
        assert!(f.refuse(2, 5, refusal("t1", RefusedBy::You)).is_some());
        assert_eq!(f.since(1, 0).len(), 4);
    }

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
            agent_transcript: None,
            interrupt_source: None,
            start_source: None,
            reason: None,
            prompt: None,
            last_words: None,
        }
    }

    #[test]
    fn records_main_conversation_compactions() {
        let mut f = Facts::new();
        let compact = |trigger: &str| {
            let mut e = ev(HookKind::PostCompact, "", trigger);
            e.tool = None;
            e
        };
        assert!(f.record(3, 10, &compact("auto")));
        assert!(f.record(3, 20, &compact("manual")));
        let mut side = compact("auto");
        side.agent_id = Some("a1".into());
        assert!(!f.record(3, 30, &side), "a subagent's own compaction");
        let kinds: Vec<FactKind> = f.since(3, 0).into_iter().map(|x| x.kind).collect();
        assert_eq!(
            kinds,
            [
                FactKind::Compacted { auto: true },
                FactKind::Compacted { auto: false }
            ]
        );
        assert!(!FactKind::Compacted { auto: true }.is_work());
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
        // A transcript is no words either, for a helper with no kind.
        e.agent_transcript = Some("/nonexistent/h.jsonl".into());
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
    fn a_side_agent_with_words_to_come_waits_for_them() {
        let mut f = Facts::new();
        let mut e = ev(HookKind::SubagentStop, "", "");
        e.tool = None;
        e.detail = None;
        e.agent_type = Some("Explore".into());
        e.agent_transcript = Some("/nonexistent/a.jsonl".into());
        assert!(f.record(3, 10, &e));
        e.agent_transcript = Some("/nonexistent/b.jsonl".into());
        assert!(f.record(3, 11, &e));
        // Pending stops never show, but are listed to settle.
        assert!(f.since(3, 0).is_empty());
        assert_eq!(
            f.pending(3),
            vec![
                (10, "/nonexistent/a.jsonl".to_string()),
                (11, "/nonexistent/b.jsonl".to_string())
            ]
        );
        // Words turn one into a remark; another path or time settles nothing.
        f.settle(3, 10, "/nonexistent/b.jsonl", Some("wrong".into()), 20);
        f.settle(
            3,
            10,
            "/nonexistent/a.jsonl",
            Some("the cache is stale".into()),
            20,
        );
        assert_eq!(
            f.since(3, 0),
            vec![Fact {
                at: 10,
                kind: FactKind::Remark {
                    agent: "Explore".into(),
                    text: "the cache is stale".into()
                }
            }]
        );
        // No words yet: it waits, then is dropped past the wait.
        f.settle(3, 11, "/nonexistent/b.jsonl", None, 11 + PENDING_FOR);
        assert_eq!(f.pending(3).len(), 1);
        f.settle(3, 11, "/nonexistent/b.jsonl", None, 12 + PENDING_FOR);
        assert!(f.pending(3).is_empty());
        assert_eq!(f.since(3, 0).len(), 1);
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
