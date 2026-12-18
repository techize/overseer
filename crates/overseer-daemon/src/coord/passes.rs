//! Approval passes (#242): an outward action runs in a worker slot only
//! when it matches an approved command. The guard (`PreToolUse`) arms the
//! pass, the `PermissionRequest` hook is answered for an armed pass, and
//! the call's `PostToolUse` (or `PostToolUseFailure`) uses it.

use std::path::PathBuf;

use overseer_proto::msg::{slot_name, HookEvent, HookKind, ReportKind, SlotId};
use serde_json::Value;

use super::CoordService;
use crate::ledger::Pass;
use crate::outward::same_bb_action;

/// Why an outward action with no matching approval is refused.
pub const NOT_APPROVED: &str = "This is an outward action. Put it on the board with \
request_approval, giving the exact command in commands, and wait for the answer. If your \
request_approval has no commands field, give the exact command alone as the draft. Once it is \
approved, run the command the answer gives. Do not ask in the terminal.";

/// Why an outward action is refused when Claude Code gave no id for the
/// call: its pass could not be tied to the call's end, so it would stay
/// usable.
pub const NO_CALL_ID: &str = "This outward action could not be matched to its approval \
because the call has no id, so it was not run. Do not ask in the terminal.";

/// A tool call as the hooks see it.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Bash { command: String, cwd: PathBuf },
    Tool { tool: String, input: Value },
}

impl Call {
    /// The call a hook's `tool_name` and `tool_input` describe: Bash reads
    /// only `command`, so `dangerouslyDisableSandbox` and the rest never
    /// count.
    pub fn of(tool: &str, input: &Value, cwd: Option<PathBuf>) -> Call {
        if tool == "Bash" {
            Call::Bash {
                command: input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                cwd: cwd.unwrap_or_default(),
            }
        } else {
            Call::Tool {
                tool: tool.to_string(),
                input: input.clone(),
            }
        }
    }
}

/// What the guard decides for a call.
#[derive(Debug, Clone, PartialEq)]
pub enum OutwardVerdict {
    /// Not an outward action, or a slot that is not checked.
    NotOutward,
    /// An approved outward action: its passes are armed.
    Armed,
    Deny(String),
}

/// One pass of `passes` for each of `wanted`, each pass used once; `None`
/// when one has none.
fn pick<'a, T>(
    wanted: &[T],
    passes: &'a [Pass],
    fits: impl Fn(&T, &Pass) -> bool,
) -> Option<Vec<&'a Pass>> {
    let mut chosen: Vec<&Pass> = Vec::with_capacity(wanted.len());
    for w in wanted {
        let p = passes
            .iter()
            .find(|p| fits(w, p) && !chosen.iter().any(|c| c.id == p.id))?;
        chosen.push(p);
    }
    Some(chosen)
}

/// True when the tool input `input` is the one pass `p` holds.
fn same_input(input: &Value, p: &Pass) -> bool {
    serde_json::from_str::<Value>(&p.command).is_ok_and(|v| &v == input)
}

impl CoordService {
    /// What the outward actions in `call` need: `(tool, one entry per
    /// outward command)`, or `None` when it has none. S0 is never checked.
    fn outward_parts(&self, slot: SlotId, call: &Call) -> Option<(String, Vec<String>)> {
        if slot == 0 {
            return None;
        }
        match call {
            Call::Bash { command, cwd } => {
                let hits = self.outward().bash_hits(command, cwd);
                (!hits.is_empty()).then(|| ("Bash".to_string(), hits))
            }
            Call::Tool { tool, input } => self
                .outward()
                .tool_matches(tool)
                .then(|| (tool.clone(), vec![input.to_string()])),
        }
    }

    /// True when pass `p` is for the outward command `want` of `call`.
    fn fits(call: &Call, want: &str, p: &Pass) -> bool {
        match call {
            Call::Bash { .. } => p.command == want || same_bb_action(&p.command, want),
            Call::Tool { input, .. } => same_input(input, p),
        }
    }

    /// The guard's check of `call` from `slot`: an outward action is armed
    /// when every outward command in it has its own usable pass, else
    /// denied. A ledger failure denies: an outward action never goes out
    /// unchecked.
    pub fn check_outward(
        &self,
        slot: SlotId,
        call: &Call,
        tool_use_id: Option<&str>,
        now: i64,
    ) -> OutwardVerdict {
        if let Call::Bash { command, cwd } = call {
            if self.push_before_go(slot, command, cwd) {
                return OutwardVerdict::Deny(super::kickoff::NO_PUSH_BEFORE_GO.into());
            }
        }
        let Some((tool, wanted)) = self.outward_parts(slot, call) else {
            return OutwardVerdict::NotOutward;
        };
        let Some(id) = tool_use_id.filter(|i| !i.is_empty()) else {
            return OutwardVerdict::Deny(NO_CALL_ID.into());
        };
        let usable = match self.ledger.usable_passes(slot, &tool, now) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("{}'s approval passes: {e:#}", slot_name(slot));
                return OutwardVerdict::Deny(NOT_APPROVED.into());
            }
        };
        let Some(chosen) = pick(&wanted, &usable, |w, p| Self::fits(call, w, p)) else {
            return OutwardVerdict::Deny(NOT_APPROVED.into());
        };
        for p in chosen {
            if !self.ledger.arm_pass(p.id, Some(id), now).unwrap_or(false) {
                // Another call took it first: free what this one armed.
                let _ = self.ledger.disarm_pass(slot, id);
                return OutwardVerdict::Deny(NOT_APPROVED.into());
            }
        }
        OutwardVerdict::Armed
    }

    /// Frees the passes `slot`'s call `tool_use_id` armed when another of
    /// the guard's checks denied it after the outward check: the call never
    /// runs, so it costs nothing.
    pub fn free_call(&self, slot: SlotId, tool_use_id: Option<&str>) {
        let Some(id) = tool_use_id.filter(|i| !i.is_empty()) else {
            return;
        };
        if let Err(e) = self.ledger.disarm_pass(slot, id) {
            tracing::warn!("freeing {}'s pass: {e:#}", slot_name(slot));
        }
    }

    /// The `PermissionRequest` answer: true only when every outward command
    /// in `call` has a pass armed for `slot` in the last minute, and a Bash
    /// line holds nothing else but plain `cd`s. The allow covers the whole
    /// line, so anything more is left to the user's prompt.
    pub fn answer_permission(&self, slot: SlotId, call: &Call, now: i64) -> bool {
        let Some((tool, wanted)) = self.outward_parts(slot, call) else {
            return false;
        };
        if let Call::Bash { command, cwd } = call {
            if !self.outward().only_outward_and_cd(command, cwd) {
                return false;
            }
        }
        match self.ledger.armed_passes(slot, &tool, now) {
            Ok(armed) => pick(&wanted, &armed, |w, p| Self::fits(call, w, p)).is_some(),
            Err(e) => {
                tracing::warn!("{}'s armed passes: {e:#}", slot_name(slot));
                false
            }
        }
    }

    /// Uses or frees the passes a hook event's call armed: a call that ran
    /// (`PostToolUse`, `PostToolUseFailure`) uses them and puts
    /// `Ran approved #7: <target>` on the slot's timeline; a refused one
    /// (`PermissionDenied`) frees them.
    pub fn pass_hook(&self, ev: &HookEvent, now: i64) {
        let Some(id) = ev.tool_use_id.as_deref().filter(|i| !i.is_empty()) else {
            return;
        };
        match ev.event {
            HookKind::PostToolUse | HookKind::PostToolUseFailure => {
                let used = match self.ledger.use_pass(ev.slot, id, now) {
                    Ok(used) => used,
                    Err(e) => {
                        tracing::warn!("using {}'s pass: {e:#}", slot_name(ev.slot));
                        return;
                    }
                };
                let mut seen = Vec::new();
                for p in &used {
                    if seen.contains(&p.approval) {
                        continue;
                    }
                    seen.push(p.approval);
                    let line = format!("Ran approved #{}: {}", p.approval, p.label);
                    if let Err(e) = self
                        .ledger
                        .add_report(ev.slot, ReportKind::State, &line, now)
                    {
                        tracing::warn!("timeline row for {}: {e:#}", slot_name(ev.slot));
                    }
                }
                if !used.is_empty() {
                    self.announce();
                }
            }
            HookKind::PermissionDenied => {
                if let Err(e) = self.ledger.disarm_pass(ev.slot, id) {
                    tracing::warn!("freeing {}'s pass: {e:#}", slot_name(ev.slot));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::tests::{ask, rig, Rig, COMMENT};
    use crate::coord::ApprovalAsk;
    use overseer_proto::msg::ApprovalDecision;
    use serde_json::json;

    const RAW: &str = "acli jira workitem comment create --key DEMO-12 --body-file x";

    fn bash(command: &str) -> Call {
        Call::Bash {
            command: command.into(),
            cwd: PathBuf::from("/w/demo-api"),
        }
    }

    fn hook(event: HookKind, id: &str) -> HookEvent {
        HookEvent {
            slot: 3,
            event,
            session_id: None,
            tool: Some("Bash".into()),
            detail: None,
            notification: None,
            tool_use_id: Some(id.into()),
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

    /// Asks for `commands` with `draft` from S3, approves it at 20 and
    /// delivers the relay at `delivered`; returns the relay's text.
    fn approve(r: &Rig, draft: &str, commands: &[&str], delivered: i64) -> String {
        assert!(matches!(
            r.coord.request_approval(3, &ask(draft, commands), 10),
            overseer_proto::Response::Text { .. }
        ));
        let id = r.ledger.pending_approvals().unwrap().last().unwrap().id;
        assert_eq!(
            r.coord
                .decide_approval(id, &ApprovalDecision::Approve, &r.locks, 20),
            overseer_proto::Response::Ok
        );
        let relay = r
            .ledger
            .lock_view(10, 3600)
            .unwrap()
            .relays
            .into_iter()
            .find(|x| x.to == 3 && x.delivered_at.is_none())
            .unwrap();
        r.ledger
            .mark_relays_delivered(&[relay.id], delivered)
            .unwrap();
        relay.text
    }

    /// The filled comment command for approval 1.
    fn filled(r: &Rig) -> String {
        format!(
            "acli jira workitem comment create --key DEMO-12 --body-file '{}'",
            r.coord.text_path(1).display()
        )
    }

    #[test]
    fn unapproved_outward_is_denied_and_reads_pass() {
        let r = rig();
        assert_eq!(
            r.coord.check_outward(3, &bash(RAW), Some("t1"), 100),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        assert_eq!(
            r.coord
                .check_outward(3, &bash("acli jira workitem view DEMO-12"), Some("t1"), 100),
            OutwardVerdict::NotOutward
        );
        assert_eq!(
            r.coord.check_outward(0, &bash(RAW), Some("t1"), 100),
            OutwardVerdict::NotOutward
        );
        assert!(!r.coord.answer_permission(3, &bash(RAW), 100));
    }

    #[test]
    fn an_approved_command_arms_once() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let call = bash(&filled(&r));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        assert!(r.coord.answer_permission(3, &call, 111));
        assert!(!r.coord.answer_permission(4, &call, 111), "another slot");
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t2"), 120),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        r.coord.pass_hook(&hook(HookKind::PostToolUse, "t1"), 130);
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t3"), 140),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        assert!(!r.coord.answer_permission(3, &call, 140));
        let reports = r.ledger.slot_reports(3).unwrap();
        assert!(
            reports
                .iter()
                .any(|x| x.text == "Ran approved #1: DEMO-12 comment"),
            "{reports:?}"
        );
    }

    #[test]
    fn a_chained_command_still_matches() {
        let r = rig();
        approve(&r, "", &["bb pr create --title t"], 100);
        assert_eq!(
            r.coord.check_outward(
                3,
                &bash("cd demo-api && bb pr create --title t"),
                Some("t1"),
                110
            ),
            OutwardVerdict::Armed
        );
        assert!(r
            .coord
            .answer_permission(3, &bash("cd demo-api && bb pr create --title t"), 111));
    }

    #[test]
    fn the_prompt_is_answered_only_for_the_approved_commands_and_cd() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let cmd = filled(&r);
        assert_eq!(
            r.coord.check_outward(3, &bash(&cmd), Some("t1"), 110),
            OutwardVerdict::Armed
        );
        assert!(r.coord.answer_permission(3, &bash(&cmd), 111));
        assert!(r
            .coord
            .answer_permission(3, &bash(&format!("cd demo-api && {cmd}")), 111));
        for line in [
            format!("{cmd} && aws s3 rm s3://demo-bucket/x --profile demo"),
            format!("aws s3 ls; {cmd}"),
            format!("{cmd} | tee out.txt"),
            format!("cd $(mktemp -d) && {cmd}"),
            format!("cd demo-api extra && {cmd}"),
        ] {
            assert!(!r.coord.answer_permission(3, &bash(&line), 111), "{line}");
        }
    }

    #[test]
    fn two_outward_commands_need_two_passes() {
        let r = rig();
        approve(&r, "", &["bb pr merge 4"], 100);
        assert_eq!(
            r.coord
                .check_outward(3, &bash("bb pr merge 4 && bb pr merge 4"), Some("t1"), 110),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        // The refused call left nothing armed.
        assert_eq!(
            r.coord
                .check_outward(3, &bash("bb pr merge 4"), Some("t2"), 111),
            OutwardVerdict::Armed
        );
    }

    #[test]
    fn a_bb_command_with_its_flags_moved_uses_the_pass() {
        // #258: bb needs --repository before --source, so the slot moves
        // the flags of the approved command; it is the same action.
        let r = rig();
        approve(
            &r,
            "",
            &["bb pr create --source b --workspace ws --repository demo-api --title t"],
            100,
        );
        let moved = bash("bb --workspace ws --repository demo-api pr create --source b --title t");
        assert_eq!(
            r.coord.check_outward(3, &moved, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        assert!(r.coord.answer_permission(3, &moved, 111));
        let elsewhere = bash("bb --workspace ws --repository other pr create --source b --title t");
        assert_eq!(
            r.coord.check_outward(3, &elsewhere, Some("t2"), 112),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
    }

    #[test]
    fn an_approval_run_from_a_folder_matches_the_command_alone() {
        let r = rig();
        approve(
            &r,
            "",
            &["cd /w/demo-api && bb pr update 7 --draft=false"],
            100,
        );
        assert_eq!(
            r.coord
                .check_outward(3, &bash("bb pr update 7 --draft=false"), Some("t1"), 110),
            OutwardVerdict::Armed
        );
    }

    #[test]
    fn a_draft_holding_the_command_is_its_command() {
        // #245: a request_approval with no commands field, from a slot
        // whose tool list predates it, still gives a pass.
        let r = rig();
        let old = ApprovalAsk {
            title: "Move DEMO-12 to Done".into(),
            kind: "write".into(),
            draft: "acli jira workitem transition --key DEMO-12 --status Done".into(),
            ..ApprovalAsk::default()
        };
        assert!(matches!(
            r.coord.request_approval(3, &old, 10),
            overseer_proto::Response::Text { .. }
        ));
        let id = r.ledger.pending_approvals().unwrap().last().unwrap().id;
        r.coord
            .decide_approval(id, &ApprovalDecision::Approve, &r.locks, 20);
        let relay = r.ledger.lock_view(10, 3600).unwrap().relays;
        let ids: Vec<i64> = relay.iter().filter(|x| x.to == 3).map(|x| x.id).collect();
        r.ledger.mark_relays_delivered(&ids, 25).unwrap();
        let call = bash("acli jira workitem transition --key DEMO-12 --status Done");
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 30),
            OutwardVerdict::Armed
        );
    }

    #[test]
    fn a_changed_command_is_denied() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let other = filled(&r).replace("DEMO-12", "DEMO-13");
        assert_eq!(
            r.coord.check_outward(3, &bash(&other), Some("t1"), 110),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        assert!(!r.coord.answer_permission(3, &bash(&other), 111));
    }

    #[test]
    fn a_failed_run_still_uses_the_pass() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let call = bash(&filled(&r));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        r.coord
            .pass_hook(&hook(HookKind::PostToolUseFailure, "t1"), 120);
        // Long past the arm window: still used.
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t2"), 300),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
    }

    #[test]
    fn a_denied_call_costs_nothing() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let call = bash(&filled(&r));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        r.coord
            .pass_hook(&hook(HookKind::PermissionDenied, "t1"), 115);
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t2"), 120),
            OutwardVerdict::Armed
        );
    }

    #[test]
    fn an_armed_pass_is_not_reused_by_a_new_call() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let call = bash(&filled(&r));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        // t1 is slow and its end has not come: still one run only.
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t2"), 400),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        r.coord.pass_hook(&hook(HookKind::PostToolUse, "t1"), 500);
        let reports = r.ledger.slot_reports(3).unwrap();
        assert!(reports
            .iter()
            .any(|x| x.text.starts_with("Ran approved #1")));
    }

    #[test]
    fn a_call_our_own_checks_deny_frees_its_pass() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        let call = bash(&filled(&r));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t1"), 110),
            OutwardVerdict::Armed
        );
        r.coord.free_call(3, Some("t1"));
        assert_eq!(
            r.coord.check_outward(3, &call, Some("t2"), 115),
            OutwardVerdict::Armed
        );
    }

    #[test]
    fn a_call_with_no_id_is_denied() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        assert_eq!(
            r.coord.check_outward(3, &bash(&filled(&r)), None, 110),
            OutwardVerdict::Deny(NO_CALL_ID.into())
        );
    }

    #[test]
    fn the_pass_expires_15_minutes_after_delivery() {
        let r = rig();
        approve(&r, "Fixed.", &[COMMENT], 100);
        assert_eq!(
            r.coord
                .check_outward(3, &bash(&filled(&r)), Some("t1"), 1000),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
    }

    #[test]
    fn a_slack_tool_matches_its_input_with_the_text() {
        let r = rig();
        let text = approve(
            &r,
            "Hi",
            &[r#"mcp__demo_slack__slack_send_message {"channel_id":"C1","message":"{text_file}"}"#],
            100,
        );
        assert!(text.contains(r#""message":"Hi""#), "{text}");
        let call = |message: &str| Call::Tool {
            tool: "mcp__demo_slack__slack_send_message".into(),
            input: json!({"message": message, "channel_id": "C1"}),
        };
        assert_eq!(
            r.coord.check_outward(3, &call("Hello"), Some("t1"), 110),
            OutwardVerdict::Deny(NOT_APPROVED.into())
        );
        assert_eq!(
            r.coord.check_outward(3, &call("Hi"), Some("t2"), 110),
            OutwardVerdict::Armed
        );
        assert!(r.coord.answer_permission(3, &call("Hi"), 111));
        assert!(!r.coord.answer_permission(3, &call("Hello"), 111));
        assert_eq!(
            r.coord.check_outward(
                3,
                &Call::Tool {
                    tool: "mcp__demo_slack__slack_read_channel".into(),
                    input: json!({}),
                },
                Some("t3"),
                110
            ),
            OutwardVerdict::NotOutward
        );
    }

    #[test]
    fn call_of_reads_only_the_command() {
        let input = json!({"command": "bb pr merge 4", "dangerouslyDisableSandbox": true});
        assert_eq!(
            Call::of("Bash", &input, None),
            Call::Bash {
                command: "bb pr merge 4".into(),
                cwd: PathBuf::new()
            }
        );
    }
}
