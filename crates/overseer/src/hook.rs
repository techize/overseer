//! `overseer hook <Event>`: relays one Claude Code hook event to the daemon.
//!
//! Claude runs this on every hook, so it must be fast and silent. Stdout of
//! some hook events is fed back into the conversation, so nothing is
//! printed, except the deny decision of `PreToolUse` and the allow decision
//! of a `PermissionRequest` for an approved outward action (#242). Every
//! failure exits 0 so a hook problem never disturbs a session.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use overseer_daemon::outward::{read_slot_file, Outward};
use overseer_proto::handback;
use overseer_proto::msg::{PromptInfo, Question};
use overseer_proto::{
    paths, spool, BashCheck, Client, HookEvent, HookKind, Request, Response, SlotId, WriteCheck,
    CHECK_ENV,
};

/// Total budget for connect plus the round trip. A hook that waits longer
/// would slow Claude down, and a missed event is cheaper than a slow session.
const DELIVER_WITHIN: Duration = Duration::from_millis(50);
/// Budget for the `PreToolUse` lock check, connect included. Past it the
/// command is allowed: a slow daemon never stops work.
const CHECK_WITHIN: Duration = Duration::from_secs(1);
/// Why a checked call is refused when no daemon is listening. Held slots
/// outlive the daemon, so without this a stopped or crashed daemon would
/// lift the lock and 2ndBrain checks for every slot still running.
pub const DAEMON_DOWN: &str = "Overseer's daemon is not running, so this slot's locks and \
2ndBrain writes cannot be checked, and this call was not run. Wait for Overseer to start \
again, then retry. Do not work around this check.";
/// Why an outward action (#242) is refused when the daemon is there but
/// did not answer: it could not be checked against the approvals, and an
/// outward action never goes out unchecked.
pub const OUTWARD_UNCHECKED: &str = "Overseer's daemon did not answer, so this outward action \
could not be checked against your approvals and was not run. Retry in a moment. Do not ask in \
the terminal and do not work around this check.";
const DETAIL_MAX: usize = 80;
/// Auto mode's reason for a refusal is kept to this many chars.
const REASON_MAX: usize = 200;
/// A file path is sent whole up to this many chars (macOS `PATH_MAX`), so
/// the daemon can shorten it to the parts that end with the file name.
const PATH_DETAIL_MAX: usize = 1024;
/// Slots are S0 to S6; the daemon's manager owns the same bound.
const SLOT_COUNT: SlotId = 7;

fn kind(name: &str) -> Option<HookKind> {
    Some(match name {
        "SessionStart" => HookKind::SessionStart,
        "UserPromptSubmit" => HookKind::UserPromptSubmit,
        "Notification" => HookKind::Notification,
        "Stop" => HookKind::Stop,
        "PostToolUse" => HookKind::PostToolUse,
        "PostToolUseFailure" => HookKind::PostToolUseFailure,
        "PreToolUse" => HookKind::PreToolUse,
        "PermissionRequest" => HookKind::PermissionRequest,
        "SubagentStop" => HookKind::SubagentStop,
        "Interrupt" => HookKind::Interrupt,
        "PermissionDenied" => HookKind::PermissionDenied,
        "StopFailure" => HookKind::StopFailure,
        "Elicitation" => HookKind::Elicitation,
        "ElicitationResult" => HookKind::ElicitationResult,
        "PostCompact" => HookKind::PostCompact,
        _ => return None,
    })
}

/// `OVERSEER_SLOT` is `S<n>`; anything else is not one of our slots.
pub(crate) fn slot(env: &str) -> Option<SlotId> {
    let n: SlotId = env.strip_prefix('S')?.parse().ok()?;
    (n < SLOT_COUNT).then_some(n)
}

/// First line of the tool input's command, file path or pattern, cut to
/// `DETAIL_MAX` chars (never mid-character). A file path is kept whole up
/// to `PATH_DETAIL_MAX` chars, and past that keeps its end, so the file
/// name is never cut off.
fn detail(input: &serde_json::Value) -> Option<String> {
    // The keys and order of the daemon's transcript summaries, so a hook's
    // detail and a transcript call can be matched (the daemon compares the
    // shorter one's length, so a longer path still matches).
    let (key, text) = ["command", "file_path", "pattern", "description", "url"]
        .iter()
        .find_map(|k| Some((*k, input.get(*k)?.as_str()?)))?;
    let line = text.lines().next().unwrap_or("");
    if key == "file_path" {
        let skip = line.chars().count().saturating_sub(PATH_DETAIL_MAX);
        return Some(line.chars().skip(skip).collect());
    }
    Some(line.chars().take(DETAIL_MAX).collect())
}

/// What the session is asking, for the events that carry a prompt: an
/// `AskUserQuestion` call (seen at `PreToolUse`) or a `PermissionRequest`.
/// Any other event, or a tool that is not `AskUserQuestion` at `PreToolUse`,
/// has none.
pub fn prompt_of(event: &str, json: &serde_json::Value) -> Option<PromptInfo> {
    let tool = json.get("tool_name")?.as_str()?;
    let input = json.get("tool_input").unwrap_or(&serde_json::Value::Null);
    match event {
        "PreToolUse" if tool == "AskUserQuestion" => Some(PromptInfo::Question {
            questions: Question::list_of(input)?,
        }),
        "PermissionRequest" => Some(PromptInfo::Permission {
            tool: tool.to_owned(),
            summary: detail(input).unwrap_or_else(|| tool.to_owned()),
            plan: (tool == "ExitPlanMode")
                .then(|| input.get("plan")?.as_str().map(String::from))
                .flatten(),
        }),
        _ => None,
    }
}

/// True for a `PreToolUse` that only reports a question: the daemon is
/// never asked to decide it and the hook prints nothing.
fn is_question(json: &serde_json::Value) -> bool {
    json.get("tool_name").and_then(|t| t.as_str()) == Some("AskUserQuestion")
}

/// A typed side agent, for `SubagentStop`. Claude Code's own helpers stop
/// with no `agent_type`; they are not side agents and say nothing here.
fn is_side_agent(json: &serde_json::Value) -> bool {
    json.get("agent_type")
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.is_empty())
}

/// What a side agent said last, for `SubagentStop`. A side agent answers
/// with a `SubagentHandback` tool call and often writes no closing text, so
/// the last handback in its transcript wins over `last_assistant_message`.
/// An interactive session writes that transcript only after this event;
/// the daemon then reads it from `agent_transcript`.
fn side_agent_words(json: &serde_json::Value) -> Option<String> {
    if !is_side_agent(json) {
        return None;
    }
    json.get("agent_transcript_path")
        .and_then(|p| p.as_str())
        .and_then(|p| handback::last_handback(std::path::Path::new(p)))
        .or_else(|| Some(json.get("last_assistant_message")?.as_str()?.to_string()))
}

/// The first line of `text`, cut to `max` chars (never mid-character).
fn one_line(text: &str, max: usize) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(max)
        .collect()
}

/// Empty stdin is a valid event (only slot and kind are needed); non-empty
/// stdin that is not a JSON object is not.
pub fn parse_hook(event: &str, slot_env: &str, stdin: &[u8]) -> Option<HookEvent> {
    let event_name = event;
    let event = kind(event)?;
    let slot = slot(slot_env)?;
    let json: serde_json::Value = if stdin.iter().all(u8::is_ascii_whitespace) {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(stdin).ok()?
    };
    let text = |k: &str| json.get(k)?.as_str().map(String::from);
    Some(HookEvent {
        slot,
        event,
        session_id: text("session_id"),
        tool: text("tool_name"),
        detail: match event {
            HookKind::Stop => still_running(&json),
            HookKind::PostCompact => text("trigger"),
            _ => json.get("tool_input").and_then(detail),
        },
        notification: match event {
            HookKind::Elicitation => Some(elicitation_text(
                text("mcp_server_name").as_deref(),
                text("message").as_deref(),
                text("mode").as_deref(),
            )),
            _ => text("message"),
        },
        tool_use_id: text("tool_use_id"),
        notification_type: text("notification_type"),
        run: std::env::var("OVERSEER_RUN").ok(),
        agent_id: text("agent_id"),
        transcript_path: text("transcript_path"),
        agent_type: text("agent_type"),
        remark: (event == HookKind::SubagentStop)
            .then(|| side_agent_words(&json))
            .flatten()
            .and_then(|t| handback::remark(&t)),
        agent_transcript: (event == HookKind::SubagentStop && is_side_agent(&json))
            .then(|| text("agent_transcript_path"))
            .flatten(),
        interrupt_source: (event == HookKind::Interrupt)
            .then(|| text("source"))
            .flatten(),
        start_source: (event == HookKind::SessionStart)
            .then(|| text("source"))
            .flatten(),
        reason: match event {
            HookKind::PermissionDenied => text("reason"),
            HookKind::StopFailure => Some(failure_text(
                text("error").as_deref(),
                text("error_details").as_deref(),
            )),
            _ => None,
        }
        .map(|r| one_line(&r, REASON_MAX)),
        prompt: prompt_of(event_name, &json),
        last_words: (event == HookKind::Stop && text("agent_id").is_none())
            .then(|| text("last_assistant_message"))
            .flatten()
            .and_then(|m| last_words(&m)),
    })
}

/// Lines of a main-session `Stop`'s last message kept for S0's idle pickup.
const LAST_WORDS_LINES: usize = 20;
/// Characters of it kept at most.
const LAST_WORDS_MAX: usize = 2000;

/// The first [`LAST_WORDS_LINES`] lines of `message`, at most
/// [`LAST_WORDS_MAX`] characters; `None` when it says nothing.
fn last_words(message: &str) -> Option<String> {
    let text = message
        .trim()
        .lines()
        .take(LAST_WORDS_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let text: String = text.chars().take(LAST_WORDS_MAX).collect();
    (!text.trim().is_empty()).then_some(text)
}

/// What an MCP server's `Elicitation` asks of the user, in one line:
/// `demo-api asks: Pick a project`, or `demo-api asks you to open a link`
/// when it sends a URL and no message.
pub fn elicitation_text(server: Option<&str>, message: Option<&str>, mode: Option<&str>) -> String {
    let server = server
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("An MCP server");
    match message
        .map(|m| one_line(m, REASON_MAX))
        .filter(|m| !m.is_empty())
    {
        Some(m) => format!("{server} asks: {m}"),
        None if mode == Some("url") => format!("{server} asks you to open a link"),
        None => format!("{server} asks for input"),
    }
}

/// What a `Stop` leaves running or scheduled (#183), from its
/// `background_tasks` and `session_crons`: `background monitor: tail logs`
/// for one task, else `2 background tasks`, then `1 scheduled wake-up`.
/// `None` when both are empty or missing.
pub fn still_running(json: &serde_json::Value) -> Option<String> {
    let list = |k: &str| {
        json.get(k)
            .and_then(|v| v.as_array())
            .map_or(&[][..], |a| a.as_slice())
    };
    let (tasks, crons) = (list("background_tasks"), list("session_crons"));
    let mut parts = Vec::new();
    match tasks {
        [] => {}
        [one] => {
            let field = |k: &str| one.get(k).and_then(|v| v.as_str()).map(str::trim);
            let kind = field("type").filter(|t| !t.is_empty()).unwrap_or("task");
            parts.push(match field("description").filter(|d| !d.is_empty()) {
                Some(d) => format!("background {kind}: {}", one_line(d, DETAIL_MAX)),
                None => format!("1 background {kind}"),
            });
        }
        many => parts.push(format!("{} background tasks", many.len())),
    }
    match crons.len() {
        0 => {}
        1 => parts.push("1 scheduled wake-up".into()),
        n => parts.push(format!("{n} scheduled wake-ups")),
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// What a `StopFailure`'s `error` means, as a person reads it, with its
/// details: `API error: usage limit reached (429 Too Many Requests)`.
pub fn failure_text(error: Option<&str>, details: Option<&str>) -> String {
    let what = match error.unwrap_or("unknown") {
        "rate_limit" => "usage limit reached",
        "authentication_failed" => "not signed in",
        "oauth_org_not_allowed" => "organization not allowed",
        "account_on_hold" => "account on hold",
        "billing_error" => "billing problem",
        "invalid_request" => "invalid request",
        "model_not_found" => "model not found",
        "server_error" => "API server error",
        "max_output_tokens" => "reply hit the output limit",
        "cloud_credential_error" => "cloud credentials failed",
        _ => "unknown",
    };
    match details.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => format!("API error: {what} ({d})"),
        None => format!("API error: {what}"),
    }
}

/// The check for a `PreToolUse` event, or `None` when the daemon need not
/// be asked: a Bash command is a `CheckBash`; the file tools are a
/// `CheckWrite` of their `file_path` (`notebook_path` for `NotebookEdit`);
/// an MCP tool other than Overseer's own is a `CheckTool`, which the daemon
/// answers for outward actions (#242). This is the one place that decides
/// which tools are checked.
pub fn parse_pre_tool_use(
    slot_env: &str,
    stdin: &[u8],
    env: impl Fn(&str) -> Option<String>,
) -> Option<Request> {
    let slot = slot(slot_env)?;
    let json: serde_json::Value = serde_json::from_slice(stdin).ok()?;
    let text = |k: &str| json.get(k)?.as_str().map(String::from);
    let tool = text("tool_name")?;
    let input = json.get("tool_input")?;
    let path_key = match tool.as_str() {
        "Bash" => {
            let command = input.get("command")?.as_str()?.to_owned();
            return Some(Request::CheckBash(BashCheck {
                slot,
                session_id: text("session_id"),
                tool_use_id: text("tool_use_id"),
                command,
                cwd: text("cwd").map(PathBuf::from),
                env: CHECK_ENV
                    .iter()
                    .filter_map(|k| Some((k.to_string(), env(k)?)))
                    .collect(),
            }));
        }
        "Edit" | "Write" | "MultiEdit" => "file_path",
        "NotebookEdit" => "notebook_path",
        t if t.starts_with("mcp__") && !t.starts_with("mcp__overseer__") => {
            return Some(Request::CheckTool {
                slot,
                tool_use_id: text("tool_use_id"),
                input: input.clone(),
                tool,
            });
        }
        _ => return None,
    };
    let path = input.get(path_key)?.as_str().filter(|p| !p.is_empty())?;
    Some(Request::CheckWrite(WriteCheck {
        slot,
        tool,
        paths: vec![PathBuf::from(path)],
        cwd: text("cwd").map(PathBuf::from),
    }))
}

/// Claude Code's decision JSON denying a tool call, with `reason` shown to
/// the session.
pub fn deny_json(reason: &str) -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
    .to_string()
}

/// What the hook prints for the daemon's answer to a `SessionStart`: the
/// text it sends back, as context for the session. Nothing for any other
/// answer.
pub fn session_start_json(answer: &Response) -> Option<String> {
    match answer {
        Response::Text { text } => Some(
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": text,
                }
            })
            .to_string(),
        ),
        _ => None,
    }
}

/// Claude Code's decision JSON allowing a tool call with its Bash command
/// replaced by `command`. `input` is the original `tool_input`: it is
/// copied and only `command` replaced, so `timeout`, `description` and
/// `run_in_background` survive whether Claude Code merges or replaces it.
pub fn rewrite_json(command: &str, input: Option<&serde_json::Value>) -> String {
    let mut updated = match input {
        Some(serde_json::Value::Object(o)) => o.clone(),
        _ => serde_json::Map::new(),
    };
    updated.insert("command".into(), command.into());
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": updated,
        }
    })
    .to_string()
}

/// What the hook prints for the daemon's answer: a deny wins over a
/// rewrite; an allow prints nothing.
pub fn decision_json(answer: &Response, input: Option<&serde_json::Value>) -> Option<String> {
    match answer {
        Response::Verdict {
            deny: Some(reason), ..
        } => Some(deny_json(reason)),
        Response::Verdict {
            rewrite: Some(command),
            ..
        } => Some(rewrite_json(command, input)),
        _ => None,
    }
}

pub(crate) fn read_stdin() -> Vec<u8> {
    let mut stdin = Vec::new();
    // A terminal would block forever waiting for EOF.
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().read_to_end(&mut stdin);
    }
    stdin
}

pub(crate) fn runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
}

/// What came of asking the daemon about a checked call.
#[derive(Debug)]
pub enum CheckOutcome {
    /// Nothing listens on the socket: it is missing or refuses connections.
    Down,
    /// A daemon is there but did not answer within `CHECK_WITHIN`, or the
    /// connection failed some other way.
    NoAnswer,
    Answer(Box<Response>),
}

/// Sorts a failed connect: only a missing socket or a refused connection
/// means no daemon. Anything else (a full backlog, say) is a daemon that is
/// there but busy, which never stops work.
pub fn connect_failure(e: &std::io::Error) -> CheckOutcome {
    match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => CheckOutcome::Down,
        _ => CheckOutcome::NoAnswer,
    }
}

/// What the hook prints for a check's outcome: the daemon's deny or
/// rewrite, a deny when no daemon is running, and nothing for a slow or
/// confused daemon, unless the call is an `outward` action, which a slow
/// or confused daemon denies too (fail closed).
pub fn outcome_json(
    outcome: &CheckOutcome,
    input: Option<&serde_json::Value>,
    outward: bool,
) -> Option<String> {
    match outcome {
        CheckOutcome::Down => Some(deny_json(DAEMON_DOWN)),
        CheckOutcome::NoAnswer if outward => Some(deny_json(OUTWARD_UNCHECKED)),
        CheckOutcome::NoAnswer => None,
        CheckOutcome::Answer(a) => match a.as_ref() {
            Response::Verdict { .. } => decision_json(a, input),
            // An older daemon's error for `CheckTool`, or any other answer.
            _ if outward => Some(deny_json(OUTWARD_UNCHECKED)),
            _ => None,
        },
    }
}

/// True when the checked call `req` is an outward action by the slot's
/// own patterns, read without the daemon.
pub fn is_outward(req: &Request, outward: &Outward) -> bool {
    match req {
        Request::CheckBash(c) => !outward
            .bash_hits(&c.command, c.cwd.as_deref().unwrap_or(Path::new("/")))
            .is_empty(),
        Request::CheckTool { tool, .. } => outward.tool_matches(tool),
        _ => false,
    }
}

/// True when a hook's `tool_name` and `tool_input` (and `cwd`) in `json`
/// make an outward action by `outward`.
fn json_is_outward(json: &serde_json::Value, outward: &Outward) -> bool {
    let Some(tool) = json.get("tool_name").and_then(|t| t.as_str()) else {
        return false;
    };
    if tool == "Bash" {
        let command = json
            .get("tool_input")
            .and_then(|i| i.get("command"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        let cwd = json.get("cwd").and_then(|c| c.as_str()).unwrap_or("/");
        !outward.bash_hits(command, Path::new(cwd)).is_empty()
    } else {
        outward.tool_matches(tool)
    }
}

/// The slot's outward patterns, from the file the daemon wrote at launch.
fn slot_outward(slot_env: &str) -> Outward {
    slot(slot_env).map_or_else(Outward::default, |s| read_slot_file(&paths::state_dir(), s))
}

/// Claude Code's `PermissionRequest` decision allowing the call without
/// asking.
pub fn permission_allow_json() -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": {"behavior": "allow"},
        }
    })
    .to_string()
}

/// What the hook prints for the daemon's answer to `AnswerPermission`:
/// the allow decision only for `Permission { allow: true }`, else nothing,
/// so the user sees Claude Code's prompt as before.
pub fn permission_json(answer: &Response) -> Option<String> {
    matches!(answer, Response::Permission { allow: true }).then(permission_allow_json)
}

/// How long the hook waits to deliver `ev`: a call that ran or was
/// refused uses or frees an approval pass, so for an outward call it gets
/// the check's budget rather than the observer's.
fn deliver_within(ev: &HookEvent, json: &serde_json::Value, outward: &Outward) -> Duration {
    if ends_outward_call(ev, json, outward) {
        CHECK_WITHIN
    } else {
        DELIVER_WITHIN
    }
}

/// True when `ev` is the end (ran, failed or refused) of an outward call.
fn ends_outward_call(ev: &HookEvent, json: &serde_json::Value, outward: &Outward) -> bool {
    let ends_a_call = matches!(
        ev.event,
        HookKind::PostToolUse | HookKind::PostToolUseFailure | HookKind::PermissionDenied
    );
    ends_a_call && json_is_outward(json, outward)
}

/// How a hook event's delivery went.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Delivery {
    Delivered,
    /// No daemon is listening.
    Unreachable,
    /// A daemon was reached but did not answer in time.
    TimedOut,
}

/// True when the event is left in the spool for the next daemon: none
/// listened, or it is an outward call's end that a slow daemon may have
/// missed (its pass must still be used or freed).
fn spool_after(delivery: Delivery, ends_outward: bool) -> bool {
    match delivery {
        Delivery::Delivered => false,
        Delivery::Unreachable => true,
        Delivery::TimedOut => ends_outward,
    }
}

/// Sends `req` and waits up to `CHECK_WITHIN` for the answer.
fn ask_daemon(rt: &tokio::runtime::Runtime, req: Request) -> CheckOutcome {
    rt.block_on(async {
        tokio::time::timeout(CHECK_WITHIN, async {
            match Client::connect(paths::socket_path()).await {
                Err(e) => connect_failure(&e),
                Ok(client) => client
                    .request(req)
                    .await
                    .map_or(CheckOutcome::NoAnswer, |a| {
                        CheckOutcome::Answer(Box::new(a))
                    }),
            }
        })
        .await
        .unwrap_or(CheckOutcome::NoAnswer)
    })
}

/// For a `PermissionRequest` of an outward call: asks the daemon whether
/// its approval pass is armed and prints the allow decision if so. Any
/// other answer, or none in time, prints nothing.
fn answer_permission(slot_env: &str, json: &serde_json::Value, outward: &Outward) {
    let Some(slot) = slot(slot_env) else { return };
    if !json_is_outward(json, outward) {
        return;
    }
    let Some(tool) = json.get("tool_name").and_then(|t| t.as_str()) else {
        return;
    };
    let req = Request::AnswerPermission {
        slot,
        tool: tool.to_string(),
        input: json
            .get("tool_input")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        cwd: json.get("cwd").and_then(|c| c.as_str()).map(PathBuf::from),
    };
    let Some(rt) = runtime() else { return };
    if let CheckOutcome::Answer(a) = ask_daemon(&rt, req) {
        if let Some(out) = permission_json(&a) {
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{out}");
            let _ = stdout.flush();
        }
    }
}

/// Asks the daemon about a Bash command or file write and prints its deny
/// or rewrite decision if it gives one. No daemon means deny; a slow or
/// confused one means allow.
fn pre_tool_use(slot_env: &str, stdin: &[u8]) {
    let stdin = stdin.to_vec();
    let Some(check) = parse_pre_tool_use(slot_env, &stdin, |k| std::env::var(k).ok()) else {
        return;
    };
    let outward = is_outward(&check, &slot_outward(slot_env));
    let input = serde_json::from_slice::<serde_json::Value>(&stdin)
        .ok()
        .and_then(|j| j.get("tool_input").cloned());
    let Some(rt) = runtime() else {
        // No runtime, no check: an outward action is still refused.
        if outward {
            println!("{}", deny_json(OUTWARD_UNCHECKED));
        }
        return;
    };
    let outcome = ask_daemon(&rt, check);
    if let Some(out) = outcome_json(&outcome, input.as_ref(), outward) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
}

/// Runs the hook. Prints nothing (but a `PreToolUse` deny or a
/// `PermissionRequest` allow) and always returns, so the caller exits 0.
pub fn run(event: &str) {
    let Ok(slot_env) = std::env::var("OVERSEER_SLOT") else {
        return;
    };
    let stdin = read_stdin();
    // An `AskUserQuestion` is only reported, like any other event; every
    // other PreToolUse is a lock or write check.
    if event == "PreToolUse" {
        let asks = serde_json::from_slice::<serde_json::Value>(&stdin)
            .ok()
            .is_some_and(|j| is_question(&j));
        if !asks {
            pre_tool_use(&slot_env, &stdin);
            return;
        }
    }
    let json = serde_json::from_slice::<serde_json::Value>(&stdin).unwrap_or_default();
    let outward = slot_outward(&slot_env);
    // An approved outward action's second prompt is answered here (#242);
    // the event is still reported below, as for every call.
    if event == "PermissionRequest" {
        answer_permission(&slot_env, &json, &outward);
    }
    let Some(ev) = parse_hook(event, &slot_env, &stdin) else {
        return;
    };
    let within = deliver_within(&ev, &json, &outward);
    let ends_outward = ends_outward_call(&ev, &json, &outward);
    let Some(rt) = runtime() else {
        return;
    };
    // Plain connect: a hook must never start a daemon.
    // The timeout is built inside the async block: it needs the runtime's
    // timer, which only exists once `block_on` is running.
    let mut said = None;
    let delivery = rt.block_on(async {
        tokio::time::timeout(within, async {
            match Client::connect(paths::socket_path()).await {
                Ok(client) => {
                    said = client
                        .request(Request::Hook(Box::new(ev.clone())))
                        .await
                        .ok()
                        .as_ref()
                        .and_then(session_start_json);
                    Delivery::Delivered
                }
                Err(_) => Delivery::Unreachable,
            }
        })
        .await
        .unwrap_or(Delivery::TimedOut)
    });
    if let Some(out) = said.filter(|_| ev.event == HookKind::SessionStart) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
    // No daemon is listening: leave the event for the next one to apply. A
    // daemon that answered too slowly was reached, so nothing else is
    // spooled; an outward call's end is, as its pass depends on it (the
    // ledger uses a pass once, so a second delivery is harmless).
    if spool_after(delivery, ends_outward) {
        let _ = spool::append(&paths::state_dir(), &ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::HookKind;
    use serde_json::json;

    #[test]
    fn parses_post_tool_use_bash() {
        let long = format!("echo {}\nsecond line", "é".repeat(100));
        let json = serde_json::json!({
            "session_id": "sid-1",
            "tool_name": "Bash",
            "tool_input": {"command": long}
        })
        .to_string();
        let ev = parse_hook("PostToolUse", "S2", json.as_bytes()).unwrap();
        assert_eq!(ev.slot, 2);
        assert_eq!(ev.event, HookKind::PostToolUse);
        assert_eq!(ev.session_id.as_deref(), Some("sid-1"));
        assert_eq!(ev.tool.as_deref(), Some("Bash"));
        let d = ev.detail.unwrap();
        assert_eq!(d.chars().count(), 80);
        assert!(d.starts_with("echo é"));
        assert!(!d.contains('\n'));
    }

    #[test]
    fn detail_falls_back_to_file_path_then_pattern() {
        let f = br#"{"tool_name":"Edit","tool_input":{"file_path":"/a/b.rs"}}"#;
        let ev = parse_hook("PostToolUse", "S0", f).unwrap();
        assert_eq!(ev.detail.as_deref(), Some("/a/b.rs"));
        let g = br#"{"tool_name":"Grep","tool_input":{"pattern":"foo"}}"#;
        let ev = parse_hook("PostToolUse", "S0", g).unwrap();
        assert_eq!(ev.detail.as_deref(), Some("foo"));
        let n = br#"{"tool_name":"Task","tool_input":{}}"#;
        assert_eq!(parse_hook("PostToolUse", "S0", n).unwrap().detail, None);
    }

    #[test]
    fn a_long_file_path_keeps_its_file_name() {
        let path = format!(
            "/private/tmp/demo-runner/{}/pane-test/notes2.md",
            "w".repeat(90)
        );
        let f = format!(r#"{{"tool_name":"Edit","tool_input":{{"file_path":"{path}"}}}}"#);
        let ev = parse_hook("PostToolUse", "S0", f.as_bytes()).unwrap();
        assert_eq!(ev.detail.as_deref(), Some(path.as_str()));
        let huge = format!("/{}/notes2.md", "\u{e9}".repeat(PATH_DETAIL_MAX));
        let f = serde_json::json!({"tool_name":"Write","tool_input":{"file_path":huge}});
        let ev = parse_hook("PostToolUse", "S0", f.to_string().as_bytes()).unwrap();
        let d = ev.detail.unwrap();
        assert!(d.ends_with("/notes2.md"));
        assert_eq!(d.chars().count(), PATH_DETAIL_MAX);
    }

    #[test]
    fn detail_takes_a_description_then_a_url() {
        let t =
            br#"{"tool_name":"Task","tool_input":{"description":"demo-api tests","prompt":"p"}}"#;
        let ev = parse_hook("PostToolUse", "S0", t).unwrap();
        assert_eq!(ev.detail.as_deref(), Some("demo-api tests"));
        let w = br#"{"tool_name":"WebFetch","tool_input":{"url":"https://demo.example.test/a"}}"#;
        let ev = parse_hook("PostToolUse", "S0", w).unwrap();
        assert_eq!(ev.detail.as_deref(), Some("https://demo.example.test/a"));
    }

    #[test]
    fn parses_notification_message() {
        let json = br#"{"session_id":"s","message":"Claude needs your permission","notification_type":"permission_prompt"}"#;
        let ev = parse_hook("Notification", "S6", json).unwrap();
        assert_eq!(ev.event, HookKind::Notification);
        assert_eq!(
            ev.notification.as_deref(),
            Some("Claude needs your permission")
        );
    }

    #[test]
    fn parse_hook_fills_tool_use_id_and_notification_type() {
        let post = br#"{"tool_name":"Bash","tool_use_id":"tu-9","tool_input":{"command":"ls"}}"#;
        let ev = parse_hook("PostToolUse", "S1", post).unwrap();
        assert_eq!(ev.tool_use_id.as_deref(), Some("tu-9"));
        assert_eq!(ev.notification_type, None);
        let note = br#"{"message":"waiting","notification_type":"idle_prompt"}"#;
        let ev = parse_hook("Notification", "S1", note).unwrap();
        assert_eq!(ev.notification_type.as_deref(), Some("idle_prompt"));
        assert_eq!(ev.tool_use_id, None);
    }

    #[test]
    fn stop_carries_the_last_words() {
        let lines: Vec<String> = (1..=25).map(|n| format!("line {n}")).collect();
        let stdin = json!({"last_assistant_message": lines.join("\n")}).to_string();
        let ev = parse_hook("Stop", "S3", stdin.as_bytes()).unwrap();
        let words = ev.last_words.unwrap();
        assert_eq!(words.lines().count(), 20);
        assert!(words.starts_with("line 1\n") && words.ends_with("line 20"));
        let side = json!({"agent_id": "ag-1", "last_assistant_message": "Done."}).to_string();
        assert_eq!(
            parse_hook("Stop", "S3", side.as_bytes())
                .unwrap()
                .last_words,
            None
        );
        let other = json!({"last_assistant_message": "Done."}).to_string();
        assert_eq!(
            parse_hook("SubagentStop", "S3", other.as_bytes())
                .unwrap()
                .last_words,
            None
        );
        let long = json!({"last_assistant_message": "x".repeat(3000)}).to_string();
        let ev = parse_hook("Stop", "S3", long.as_bytes()).unwrap();
        assert_eq!(ev.last_words.unwrap().chars().count(), 2000);
    }

    #[test]
    fn parse_hook_marks_a_subagent_event() {
        let sub = br#"{"tool_name":"Bash","agent_id":"ag-1","agent_type":"Explore","tool_input":{"command":"ls"}}"#;
        let ev = parse_hook("PostToolUse", "S1", sub).unwrap();
        assert_eq!(ev.agent_id.as_deref(), Some("ag-1"));
        let main = br#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#;
        assert_eq!(
            parse_hook("PostToolUse", "S1", main).unwrap().agent_id,
            None
        );
    }

    #[test]
    fn subagent_stop_carries_the_agent_and_its_last_words() {
        let stdin = br#"{"agent_id":"ag-2","agent_type":"reviewer","last_assistant_message":"Prod limit\n\n  below p99   on Mondays."}"#;
        let ev = parse_hook("SubagentStop", "S3", stdin).unwrap();
        assert_eq!(ev.event, HookKind::SubagentStop);
        assert_eq!(ev.agent_id.as_deref(), Some("ag-2"));
        assert_eq!(ev.agent_type.as_deref(), Some("reviewer"));
        assert_eq!(
            ev.remark.as_deref(),
            Some("Prod limit below p99 on Mondays.")
        );
        let quiet =
            br#"{"agent_id":"ag-2","agent_type":"reviewer","last_assistant_message":"  \n "}"#;
        assert_eq!(
            parse_hook("SubagentStop", "S3", quiet).unwrap().remark,
            None
        );
        // Only a side agent's stop is a remark, never the main Stop.
        let main = br#"{"last_assistant_message":"Done."}"#;
        assert_eq!(parse_hook("Stop", "S3", main).unwrap().remark, None);
    }

    #[test]
    fn session_start_carries_how_it_started_and_prints_the_daemons_text() {
        let ev = parse_hook(
            "SessionStart",
            "S4",
            br#"{"session_id":"b","source":"clear"}"#,
        )
        .unwrap();
        assert_eq!(ev.start_source.as_deref(), Some("clear"));
        assert_eq!(ev.interrupt_source, None);
        let stop = parse_hook("Interrupt", "S4", br#"{"source":"user"}"#).unwrap();
        assert_eq!(stop.start_source, None);
        let out = session_start_json(&Response::Text {
            text: "Your session note is n-part2.md".into(),
        })
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(
            v["hookSpecificOutput"]["additionalContext"],
            "Your session note is n-part2.md"
        );
        assert_eq!(session_start_json(&Response::Ok), None);
    }

    #[test]
    fn interrupt_carries_who_stopped_the_turn() {
        // The 2.1.335 payload: common fields plus source, reason and via.
        let json = br#"{"session_id":"s","transcript_path":"/tmp/demo/t.jsonl","hook_event_name":"Interrupt","source":"session","reason":"stop","via":"client"}"#;
        let ev = parse_hook("Interrupt", "S2", json).unwrap();
        assert_eq!(ev.event, HookKind::Interrupt);
        assert_eq!(ev.interrupt_source.as_deref(), Some("session"));
        assert_eq!(ev.transcript_path.as_deref(), Some("/tmp/demo/t.jsonl"));
        // Only an interrupt reads source: SessionStart has one too.
        let start = br#"{"source":"resume"}"#;
        assert_eq!(
            parse_hook("SessionStart", "S2", start)
                .unwrap()
                .interrupt_source,
            None
        );
    }

    /// One transcript line: an assistant turn that calls `tool` with `input`.
    fn tool_line(tool: &str, input: serde_json::Value) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu", "name": tool, "input": input}
            ]}
        })
        .to_string()
    }

    #[test]
    fn subagent_stop_reads_the_handback_from_the_agent_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-ag-3.jsonl");
        let lines = [
            tool_line("SubagentHandback", serde_json::json!({"message": "first try"})),
            tool_line("Bash", serde_json::json!({"command": "ls"})),
            "not json".to_string(),
            tool_line(
                "SubagentHandback",
                serde_json::json!({"message": "Found it:\n  the cache\n is stale."}),
            ),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu","content":"ok"}]}}"#.to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let stdin = serde_json::json!({
            "agent_id": "ag-3",
            "agent_type": "Explore",
            "agent_transcript_path": path,
            "last_assistant_message": "",
        })
        .to_string();
        let ev = parse_hook("SubagentStop", "S2", stdin.as_bytes()).unwrap();
        assert_eq!(ev.remark.as_deref(), Some("Found it: the cache is stale."));

        // No handback in the transcript, or no transcript: the last text.
        std::fs::write(&path, tool_line("Bash", serde_json::json!({})) + "\n").unwrap();
        let stdin = serde_json::json!({
            "agent_type": "Explore",
            "agent_transcript_path": path,
            "last_assistant_message": "Plain words.",
        })
        .to_string();
        let ev = parse_hook("SubagentStop", "S2", stdin.as_bytes()).unwrap();
        assert_eq!(ev.remark.as_deref(), Some("Plain words."));
        let gone = r#"{"agent_type":"Explore","agent_transcript_path":"/nonexistent/a.jsonl","last_assistant_message":"Still here."}"#;
        let ev = parse_hook("SubagentStop", "S2", gone.as_bytes()).unwrap();
        assert_eq!(ev.remark.as_deref(), Some("Still here."));
    }

    #[test]
    fn an_interactive_stop_passes_the_transcript_on() {
        // An interactive session writes the agent's transcript just after
        // the event and sends no last text: no words yet, but the daemon
        // gets the path to read them from later.
        let stdin = r#"{"agent_id":"ag-5","agent_type":"Explore","agent_transcript_path":"/nonexistent/agent-ag-5.jsonl"}"#;
        let ev = parse_hook("SubagentStop", "S2", stdin.as_bytes()).unwrap();
        assert_eq!(ev.remark, None);
        assert_eq!(
            ev.agent_transcript.as_deref(),
            Some("/nonexistent/agent-ag-5.jsonl")
        );
        // Not for a helper with no type, and only on SubagentStop.
        let helper = r#"{"agent_id":"ag-6","agent_transcript_path":"/nonexistent/h.jsonl"}"#;
        let ev = parse_hook("SubagentStop", "S2", helper.as_bytes()).unwrap();
        assert_eq!(ev.agent_transcript, None);
        let post = r#"{"tool_name":"Bash","agent_type":"Explore","agent_transcript_path":"/nonexistent/p.jsonl"}"#;
        let ev = parse_hook("PostToolUse", "S2", post.as_bytes()).unwrap();
        assert_eq!(ev.agent_transcript, None);
    }

    #[test]
    fn a_subagent_with_no_type_makes_no_remark() {
        // Claude Code's own helpers (reply suggestions and the like) stop
        // with no agent_type; their words are not a side agent's.
        let stdin = br#"{"agent_id":"ag-4","last_assistant_message":"Keep"}"#;
        assert_eq!(
            parse_hook("SubagentStop", "S1", stdin).unwrap().remark,
            None
        );
        let blank = br#"{"agent_id":"ag-4","agent_type":"","last_assistant_message":"Keep"}"#;
        assert_eq!(
            parse_hook("SubagentStop", "S1", blank).unwrap().remark,
            None
        );
    }

    #[test]
    fn a_long_remark_is_cut_on_a_char() {
        use overseer_proto::handback::REMARK_MAX;
        let long = "\u{e9}".repeat(REMARK_MAX + 10);
        let stdin = format!(r#"{{"agent_type":"Explore","last_assistant_message":"{long}"}}"#);
        let ev = parse_hook("SubagentStop", "S1", stdin.as_bytes()).unwrap();
        let text = ev.remark.unwrap();
        assert!(text.ends_with("..."));
        assert_eq!(text.chars().count(), REMARK_MAX + 3);
    }

    #[test]
    fn pre_tool_use_reads_bash_and_the_file_tools() {
        let env = |k: &str| (k == "KUBECONFIG").then(|| "/k".to_string());
        let bash = br#"{"session_id":"s","tool_name":"Bash","tool_use_id":"tu-1","cwd":"/w","tool_input":{"command":"git push"}}"#;
        let Some(Request::CheckBash(c)) = parse_pre_tool_use("S3", bash, env) else {
            panic!("not a bash check");
        };
        assert_eq!(c.slot, 3);
        assert_eq!(c.command, "git push");
        assert_eq!(c.tool_use_id.as_deref(), Some("tu-1"));
        assert_eq!(c.session_id.as_deref(), Some("s"));
        assert_eq!(c.cwd, Some(PathBuf::from("/w")));
        assert_eq!(c.env, [("KUBECONFIG".to_string(), "/k".to_string())]);
        let grep = br#"{"tool_name":"Grep","tool_input":{"pattern":"x"}}"#;
        assert!(parse_pre_tool_use("S3", grep, env).is_none());
        let no_command = br#"{"tool_name":"Bash","tool_input":{}}"#;
        assert!(parse_pre_tool_use("S3", no_command, env).is_none());
        assert!(parse_pre_tool_use("S9", bash, env).is_none());
        assert!(parse_pre_tool_use("S3", b"junk", env).is_none());
    }

    #[test]
    fn edit_of_a_file_tool_becomes_check_write() {
        let env = |_: &str| None;
        for tool in ["Edit", "Write", "MultiEdit"] {
            let json = format!(
                r#"{{"tool_name":"{tool}","cwd":"/w","tool_input":{{"file_path":"/v/a.md","old_string":"x"}}}}"#
            );
            let Some(Request::CheckWrite(c)) = parse_pre_tool_use("S2", json.as_bytes(), env)
            else {
                panic!("{tool}: not a write check");
            };
            assert_eq!(c.slot, 2);
            assert_eq!(c.tool, tool);
            assert_eq!(c.paths, [PathBuf::from("/v/a.md")]);
            assert_eq!(c.cwd, Some(PathBuf::from("/w")));
        }
        let nb = br#"{"tool_name":"NotebookEdit","tool_input":{"notebook_path":"/v/n.ipynb"}}"#;
        let Some(Request::CheckWrite(c)) = parse_pre_tool_use("S2", nb, env) else {
            panic!("not a write check");
        };
        assert_eq!(c.tool, "NotebookEdit");
        assert_eq!(c.paths, [PathBuf::from("/v/n.ipynb")]);
        let none = br#"{"tool_name":"Edit","tool_input":{}}"#;
        assert!(parse_pre_tool_use("S2", none, env).is_none());
    }

    #[test]
    fn rewrite_prints_updated_input() {
        let v: serde_json::Value =
            serde_json::from_str(&rewrite_json("overseer ctl bd -- close ov-3", None)).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": {"command": "overseer ctl bd -- close ov-3"},
            }})
        );
        assert_eq!(
            decision_json(
                &Response::Verdict {
                    deny: None,
                    rewrite: Some("x".into())
                },
                None
            )
            .as_deref(),
            Some(rewrite_json("x", None).as_str())
        );
        assert_eq!(
            decision_json(
                &Response::Verdict {
                    deny: Some("no".into()),
                    rewrite: Some("x".into())
                },
                None
            )
            .as_deref(),
            Some(deny_json("no").as_str())
        );
        assert_eq!(
            decision_json(
                &Response::Verdict {
                    deny: None,
                    rewrite: None
                },
                None
            ),
            None
        );
    }

    #[test]
    fn rewrite_keeps_the_other_tool_input_fields() {
        let input = serde_json::json!({
            "command": "bd close ov-3",
            "description": "close it",
            "timeout": 5000,
            "run_in_background": true
        });
        let v: serde_json::Value =
            serde_json::from_str(&rewrite_json("overseer ctl bd -- close ov-3", Some(&input)))
                .unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["updatedInput"],
            serde_json::json!({
                "command": "overseer ctl bd -- close ov-3",
                "description": "close it",
                "timeout": 5000,
                "run_in_background": true
            })
        );
    }

    #[test]
    fn no_daemon_denies_and_a_busy_one_allows() {
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let busy = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(matches!(connect_failure(&gone), CheckOutcome::Down));
        assert!(matches!(connect_failure(&refused), CheckOutcome::Down));
        assert!(matches!(connect_failure(&busy), CheckOutcome::NoAnswer));
        assert_eq!(
            outcome_json(&CheckOutcome::Down, None, false).as_deref(),
            Some(deny_json(DAEMON_DOWN).as_str())
        );
        assert_eq!(outcome_json(&CheckOutcome::NoAnswer, None, false), None);
        let allow = Response::Verdict {
            deny: None,
            rewrite: None,
        };
        assert_eq!(
            outcome_json(&CheckOutcome::Answer(Box::new(allow)), None, false),
            None
        );
    }

    fn defaults() -> Outward {
        Outward::new(&overseer_daemon::outward::DEFAULT_OUTWARD.map(String::from))
    }

    #[test]
    fn kind_reads_post_tool_use_failure() {
        let json = br#"{"tool_name":"Bash","tool_use_id":"tu-9","tool_input":{"command":"bb pr merge 4"}}"#;
        let ev = parse_hook("PostToolUseFailure", "S2", json).unwrap();
        assert_eq!(ev.event, HookKind::PostToolUseFailure);
        assert_eq!(ev.tool_use_id.as_deref(), Some("tu-9"));
    }

    #[test]
    fn pre_tool_use_checks_mcp_tools_but_not_overseers() {
        let env = |_: &str| None;
        let slack = br#"{"tool_name":"mcp__demo_slack__slack_send_message","tool_use_id":"tu-1","tool_input":{"channel_id":"C1","message":"Hi"}}"#;
        let Some(Request::CheckTool {
            slot,
            tool,
            tool_use_id,
            input,
        }) = parse_pre_tool_use("S3", slack, env)
        else {
            panic!("not a tool check");
        };
        assert_eq!(slot, 3);
        assert_eq!(tool, "mcp__demo_slack__slack_send_message");
        assert_eq!(tool_use_id.as_deref(), Some("tu-1"));
        assert_eq!(
            input,
            serde_json::json!({"channel_id": "C1", "message": "Hi"})
        );
        let ours = br#"{"tool_name":"mcp__overseer__report_progress","tool_input":{"text":"x"}}"#;
        assert!(parse_pre_tool_use("S3", ours, env).is_none());
    }

    #[test]
    fn outward_calls_fail_closed() {
        assert_eq!(
            outcome_json(&CheckOutcome::NoAnswer, None, true),
            Some(deny_json(OUTWARD_UNCHECKED))
        );
        assert_eq!(outcome_json(&CheckOutcome::NoAnswer, None, false), None);
        for outward in [true, false] {
            assert_eq!(
                outcome_json(&CheckOutcome::Down, None, outward),
                Some(deny_json(DAEMON_DOWN))
            );
        }
        let old = Response::Error {
            message: "unknown variant `CheckTool`".into(),
        };
        assert_eq!(
            outcome_json(&CheckOutcome::Answer(Box::new(old.clone())), None, true),
            Some(deny_json(OUTWARD_UNCHECKED))
        );
        assert_eq!(
            outcome_json(&CheckOutcome::Answer(Box::new(old)), None, false),
            None
        );
    }

    #[test]
    fn permission_allow_is_claude_codes_shape() {
        let v: serde_json::Value = serde_json::from_str(&permission_allow_json()).unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "allow");
        assert_eq!(
            permission_json(&Response::Permission { allow: true }),
            Some(permission_allow_json())
        );
        assert_eq!(
            permission_json(&Response::Permission { allow: false }),
            None
        );
        assert_eq!(permission_json(&Response::Ok), None);
    }

    #[test]
    fn is_outward_reads_the_slot_patterns() {
        let env = |_: &str| None;
        let check = |cmd: &str| {
            let json = serde_json::json!({"tool_name": "Bash", "tool_use_id": "t", "tool_input": {"command": cmd}});
            parse_pre_tool_use("S3", json.to_string().as_bytes(), env).unwrap()
        };
        assert!(is_outward(&check("bb pr merge 4"), &defaults()));
        assert!(!is_outward(&check("bb pr view 4"), &defaults()));
        assert!(!is_outward(&check("bb pr merge 4"), &Outward::default()));
        let slack = br#"{"tool_name":"mcp__demo_slack__slack_send_message","tool_input":{}}"#;
        assert!(is_outward(
            &parse_pre_tool_use("S3", slack, env).unwrap(),
            &defaults()
        ));
    }

    #[test]
    fn outward_post_tool_use_waits_longer() {
        let run = |event: &str, cmd: &str| {
            let json = serde_json::json!({"tool_name": "Bash", "tool_use_id": "t", "cwd": "/w", "tool_input": {"command": cmd}});
            let ev = parse_hook(event, "S3", json.to_string().as_bytes()).unwrap();
            deliver_within(&ev, &json, &defaults())
        };
        // The command is past the 80 chars `detail` keeps.
        let long = format!("cd demo-api && bb pr create --title {}", "t".repeat(100));
        assert_eq!(run("PostToolUse", &long), CHECK_WITHIN);
        assert_eq!(run("PostToolUseFailure", "bb pr merge 4"), CHECK_WITHIN);
        assert_eq!(run("PermissionDenied", "bb pr merge 4"), CHECK_WITHIN);
        assert_eq!(run("PostToolUse", "ls"), DELIVER_WITHIN);
        assert_eq!(run("Stop", "bb pr merge 4"), DELIVER_WITHIN);
    }

    #[test]
    fn an_outward_end_is_spooled_when_the_daemon_is_slow() {
        assert!(spool_after(Delivery::Unreachable, false));
        assert!(spool_after(Delivery::Unreachable, true));
        assert!(spool_after(Delivery::TimedOut, true));
        assert!(!spool_after(Delivery::TimedOut, false));
        assert!(!spool_after(Delivery::Delivered, true));
    }

    #[test]
    fn deny_json_is_claude_codes_shape() {
        let v: serde_json::Value = serde_json::from_str(&deny_json("held \"x\"")).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecisionReason"],
            "held \"x\""
        );
    }

    #[test]
    fn no_slot_env_gives_none() {
        assert!(parse_hook("Stop", "", b"{}").is_none());
        assert!(parse_hook("Stop", "7", b"{}").is_none());
        assert!(parse_hook("Stop", "S7", b"{}").is_none());
        assert!(parse_hook("Stop", "Sx", b"{}").is_none());
    }

    #[test]
    fn bad_json_gives_none() {
        assert!(parse_hook("Stop", "S1", b"not json").is_none());
        assert!(parse_hook("Bogus", "S1", b"{}").is_none());
    }

    #[test]
    fn permission_denied_carries_the_call_and_auto_modes_reason() {
        let json = br#"{"tool_name":"Bash","tool_use_id":"tu-4","tool_input":{"command":"git push --force\necho done"},"reason":"Force push to a shared branch.\nMore."}"#;
        let ev = parse_hook("PermissionDenied", "S2", json).unwrap();
        assert_eq!(ev.event, HookKind::PermissionDenied);
        assert_eq!(ev.tool.as_deref(), Some("Bash"));
        assert_eq!(ev.detail.as_deref(), Some("git push --force"));
        assert_eq!(ev.tool_use_id.as_deref(), Some("tu-4"));
        assert_eq!(ev.reason.as_deref(), Some("Force push to a shared branch."));
        let stop = parse_hook("Stop", "S2", br#"{"reason":"x"}"#).unwrap();
        assert_eq!(stop.reason, None);
    }

    #[test]
    fn transcript_path_is_forwarded() {
        let ev = parse_hook("Stop", "S1", br#"{"transcript_path":"/tmp/demo/t.jsonl"}"#).unwrap();
        assert_eq!(ev.transcript_path.as_deref(), Some("/tmp/demo/t.jsonl"));
        assert_eq!(
            parse_hook("Stop", "S1", b"{}").unwrap().transcript_path,
            None
        );
    }

    fn ask_json() -> serde_json::Value {
        serde_json::json!({
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [
                {"header": "Target", "question": "Which service?", "multiSelect": true,
                 "options": [{"label": "demo-api", "description": "x"}, {"label": "demo-ws"}]},
                {"header": "Mode", "question": "How?", "options": [{"label": "fast"}]}
            ]}
        })
    }

    #[test]
    fn ask_user_question_becomes_a_question_prompt() {
        let ev = parse_hook("PreToolUse", "S1", ask_json().to_string().as_bytes()).unwrap();
        assert_eq!(ev.event, HookKind::PreToolUse);
        let Some(PromptInfo::Question { questions }) = ev.prompt else {
            panic!("not a question");
        };
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].header, "Target");
        assert_eq!(questions[0].question, "Which service?");
        assert_eq!(questions[0].options, ["demo-api", "demo-ws"]);
        assert!(questions[0].multi);
        assert_eq!(questions[1].options, ["fast"]);
        assert!(!questions[1].multi);
    }

    #[test]
    fn permission_request_becomes_a_permission_prompt() {
        let json = br#"{"tool_name":"Bash","tool_input":{"command":"rm -rf target"}}"#;
        let ev = parse_hook("PermissionRequest", "S1", json).unwrap();
        assert_eq!(ev.event, HookKind::PermissionRequest);
        assert_eq!(
            ev.prompt,
            Some(PromptInfo::Permission {
                tool: "Bash".into(),
                summary: "rm -rf target".into(),
                plan: None
            })
        );
        let bare = br#"{"tool_name":"mcp__demo__go","tool_input":{}}"#;
        let ev = parse_hook("PermissionRequest", "S1", bare).unwrap();
        let Some(PromptInfo::Permission { summary, .. }) = ev.prompt else {
            panic!("not a permission");
        };
        assert_eq!(summary, "mcp__demo__go");
    }

    #[test]
    fn permission_request_detail_matches_its_tool_use_events() {
        // The daemon ties a permission prompt to its call by tool and detail.
        for input in [
            r#"{"command":"rm -rf /tmp/demo/target\nls"}"#,
            r#"{"file_path":"/tmp/demo/a.rs"}"#,
            r#"{"url":"https://demo.example.test"}"#,
        ] {
            let json = format!(r#"{{"tool_name":"Bash","tool_input":{input}}}"#);
            let of = |event| parse_hook(event, "S1", json.as_bytes()).unwrap().detail;
            let asked = of("PermissionRequest");
            assert_eq!(asked, of("PreToolUse"), "{input}");
            assert_eq!(asked, of("PostToolUse"), "{input}");
        }
        let json = br#"{"tool_name":"Bash","tool_input":{"command":"rm -rf /tmp/demo/target"}}"#;
        assert_eq!(
            parse_hook("PermissionRequest", "S1", json)
                .unwrap()
                .detail
                .as_deref(),
            Some("rm -rf /tmp/demo/target")
        );
    }

    #[test]
    fn exit_plan_mode_carries_the_plan() {
        let json = br#"{"tool_name":"ExitPlanMode","tool_input":{"plan":"1. do it"}}"#;
        let ev = parse_hook("PermissionRequest", "S1", json).unwrap();
        let Some(PromptInfo::Permission { tool, plan, .. }) = ev.prompt else {
            panic!("not a permission");
        };
        assert_eq!(tool, "ExitPlanMode");
        assert_eq!(plan.as_deref(), Some("1. do it"));
    }

    #[test]
    fn other_events_carry_no_prompt() {
        let json = br#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#;
        assert_eq!(parse_hook("PostToolUse", "S1", json).unwrap().prompt, None);
        let ev = parse_hook("PreToolUse", "S1", json).unwrap();
        assert_eq!(ev.prompt, None);
    }

    #[test]
    fn pre_tool_use_for_ask_user_question_prints_nothing() {
        let bytes = ask_json().to_string();
        assert!(is_question(&ask_json()));
        assert!(!is_question(&serde_json::json!({"tool_name":"Bash"})));
        // No daemon check is made for it, so there is no decision to print.
        assert!(parse_pre_tool_use("S1", bytes.as_bytes(), |_| None).is_none());
    }

    #[test]
    fn empty_stdin_is_still_an_event() {
        let ev = parse_hook("Stop", "S1", b"").unwrap();
        assert_eq!(ev.event, HookKind::Stop);
        assert_eq!(ev.session_id, None);
    }

    #[test]
    fn an_elicitation_names_its_server_and_what_it_asks() {
        let json = serde_json::json!({
            "session_id": "sid-1",
            "mcp_server_name": "demo-api",
            "message": "Pick a project\nfrom the list",
            "mode": "form",
            "elicitation_id": "e1",
            "requested_schema": {"type": "object"}
        })
        .to_string();
        let ev = parse_hook("Elicitation", "S2", json.as_bytes()).unwrap();
        assert_eq!(ev.event, HookKind::Elicitation);
        assert_eq!(
            ev.notification.as_deref(),
            Some("demo-api asks: Pick a project")
        );
        let result = br#"{"mcp_server_name":"demo-api","action":"accept","mode":"form"}"#;
        let ev = parse_hook("ElicitationResult", "S2", result).unwrap();
        assert_eq!(ev.event, HookKind::ElicitationResult);
    }

    #[test]
    fn elicitation_text_without_a_message() {
        assert_eq!(
            elicitation_text(Some("demo-api"), None, Some("url")),
            "demo-api asks you to open a link"
        );
        assert_eq!(
            elicitation_text(Some(" "), Some("  "), Some("form")),
            "An MCP server asks for input"
        );
    }

    #[test]
    fn a_post_compact_carries_its_trigger() {
        let json = br#"{"session_id":"s","trigger":"auto","compact_summary":"long text"}"#;
        let ev = parse_hook("PostCompact", "S1", json).unwrap();
        assert_eq!(ev.event, HookKind::PostCompact);
        assert_eq!(ev.detail.as_deref(), Some("auto"));
    }

    #[test]
    fn a_stop_failure_carries_its_error_in_words() {
        let json = serde_json::json!({
            "session_id": "sid-1",
            "error": "rate_limit",
            "error_details": "429 Too Many Requests",
            "last_assistant_message": "API Error: Rate limit reached"
        })
        .to_string();
        let ev = parse_hook("StopFailure", "S4", json.as_bytes()).unwrap();
        assert_eq!(ev.event, HookKind::StopFailure);
        assert_eq!(
            ev.reason.as_deref(),
            Some("API error: usage limit reached (429 Too Many Requests)")
        );
        assert_eq!(
            failure_text(Some("server_error"), Some(" ")),
            "API error: API server error"
        );
        assert_eq!(failure_text(Some("brand_new"), None), "API error: unknown");
        assert_eq!(failure_text(None, None), "API error: unknown");
    }

    #[test]
    fn a_stop_says_what_it_left_running() {
        let stop = |v: serde_json::Value| {
            parse_hook("Stop", "S1", v.to_string().as_bytes())
                .unwrap()
                .detail
        };
        let task = |kind: &str, d: &str| serde_json::json!({"id": "t", "type": kind, "status": "running", "description": d});
        let cron = serde_json::json!({"id": "c", "schedule": "0 9 * * 1-5", "recurring": true, "prompt": "check"});
        assert_eq!(
            stop(serde_json::json!({"background_tasks": [], "session_crons": []})),
            None
        );
        assert_eq!(stop(serde_json::json!({})), None);
        assert_eq!(
            stop(serde_json::json!({"background_tasks": [task("monitor", "tail logs")]}))
                .as_deref(),
            Some("background monitor: tail logs")
        );
        assert_eq!(
            stop(serde_json::json!({
                "background_tasks": [task("shell", "a"), task("subagent", "b")],
                "session_crons": [cron.clone()]
            }))
            .as_deref(),
            Some("2 background tasks, 1 scheduled wake-up")
        );
        assert_eq!(
            stop(serde_json::json!({"session_crons": [cron.clone(), cron]})).as_deref(),
            Some("2 scheduled wake-ups")
        );
    }
}
