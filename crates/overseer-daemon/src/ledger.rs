//! The session ledger: which Claude Code session ran in each slot.
//!
//! The ledger is what lets the daemon offer `claude --resume <id>` for the
//! sessions that were live when it last went down. It holds one row per slot,
//! replaced on every start, in a small SQLite file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use overseer_proto::msg::{
    AnsweredBy, Approval, Ask, AskKind, AskReply, AskState, BuildState, DoneCheck, EscalatedWhy,
    ExpectedApproval, Kickoff, KickoffState, LockView, Notice, Plan, PlanRecord, PlanState,
    PullRequest, QueueEntry, QueueState, Report, ReportKind, Sender, SlotId, Stage, Stamped,
    StepState, Summary,
};
use rusqlite::Connection;

use crate::locks::table;
use crate::reentry::facts::{Fact, FactKind};

/// One slot session's cost, tokens and active time on one day.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRow {
    pub slot: SlotId,
    pub session_id: String,
    /// Unix seconds of the day's local midnight.
    pub day: i64,
    /// The slot's label when the figures first came in.
    pub label: Option<String>,
    pub totals: crate::otel::Totals,
}

/// What the ledger remembers about the session in a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub slot: SlotId,
    pub session_id: String,
    pub label: String,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    /// Unix seconds.
    pub started: i64,
}

/// A synchronous SQLite-backed ledger. It is `Send + Sync` so it can sit in
/// an `Arc` and be shared across tasks.
///
/// Every call takes a mutex and does disk I/O. The daemon calls it directly
/// on the async runtime, under the slot manager's mutex: each write is a
/// single-row statement, and the start path already forks a process
/// synchronously, so a `spawn_blocking` hop would buy nothing.
pub struct Ledger {
    conn: Mutex<Connection>,
}

/// The version 1 schema: sessions only.
const SESSIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS sessions (
    slot INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    label TEXT,
    cwd TEXT,
    command TEXT,
    started INTEGER,
    exited INTEGER,
    exit_code INTEGER
)";

/// What version 2 adds: which slot owns which work item, a log of changes,
/// and notices waiting for a slot.
const V2_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS assignments (
    key TEXT PRIMARY KEY,
    slot INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS history (
    id INTEGER PRIMARY KEY,
    at INTEGER,
    key TEXT,
    slot INTEGER,
    event TEXT,
    detail TEXT
);
CREATE TABLE IF NOT EXISTS notices (
    id INTEGER PRIMARY KEY,
    slot INTEGER,
    at INTEGER,
    text TEXT
)";

/// What version 3 adds: claims on write targets, the slots queued for
/// them, and relays between sessions.
const V3_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS claims (
    target TEXT PRIMARY KEY,
    slot INTEGER NOT NULL,
    kind TEXT NOT NULL,
    reason TEXT,
    item TEXT,
    tool_use_id TEXT,
    pin_revision TEXT,
    relay_id INTEGER,
    back_on TEXT,
    since INTEGER NOT NULL,
    last_used INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS waits (
    id INTEGER PRIMARY KEY,
    target TEXT NOT NULL,
    slot INTEGER NOT NULL,
    via TEXT NOT NULL,
    reason TEXT,
    item TEXT,
    at INTEGER NOT NULL,
    UNIQUE(target, slot)
);
CREATE TABLE IF NOT EXISTS relays (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    sender TEXT NOT NULL,
    from_slot INTEGER,
    to_slot INTEGER NOT NULL,
    text TEXT NOT NULL,
    reply_to INTEGER,
    delivered_at INTEGER,
    dropped_at INTEGER
)";

/// What version 4 adds: the 2ndBrain commit queue, the record of the last
/// backup and sync, and each session's note path. The `ALTER` is not
/// idempotent, so it runs only for files older than version 4.
const V4_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS brain_queue (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    sender TEXT NOT NULL,
    paths TEXT NOT NULL,
    message TEXT NOT NULL,
    state TEXT NOT NULL,
    commit_sha TEXT,
    pushed INTEGER,
    error TEXT,
    attempts INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS brain_runs (
    kind TEXT PRIMARY KEY,
    at INTEGER NOT NULL,
    ok INTEGER NOT NULL,
    detail TEXT
);
ALTER TABLE sessions ADD COLUMN session_note TEXT";

/// What version 5 adds: the coordinator's plans, the report timeline, the
/// board summary and pending status requests. `plan` is what runs (the
/// edited plan after an approval with edits); `proposed` never changes.
const V5_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS plans (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    state TEXT NOT NULL,
    plan TEXT NOT NULL,
    proposed TEXT NOT NULL,
    decided_at INTEGER,
    edited INTEGER NOT NULL DEFAULT 0,
    warnings TEXT NOT NULL DEFAULT '[]',
    outcome TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS reports (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    slot INTEGER NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS board_summary (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    at INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS status_requests (
    slot INTEGER PRIMARY KEY,
    at INTEGER NOT NULL
)";

/// What version 6 adds: when each queue entry committed, apart from when
/// it was queued. Not idempotent, like V4.
const V6_SCHEMA: &str = "ALTER TABLE brain_queue ADD COLUMN committed_at INTEGER";

/// What version 7 adds: when each ticket entered its current Jira stage, so
/// a card's stage age survives a daemon restart. `moved` is 0 for a ticket
/// first seen in its stage (the real entry time is unknown) and 1 once the
/// daemon has watched it change stage.
const V7_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS ticket_stages (
    key TEXT PRIMARY KEY,
    stage TEXT NOT NULL,
    since INTEGER NOT NULL,
    moved INTEGER NOT NULL
)";

/// What version 8 does: the board's stages were renamed (Waiting to Blocked,
/// InReview to InProgress, Testing to ToBeTested). The stored names change in
/// place so `record_stages_on` sees no move and every ticket keeps its age.
const V8_SCHEMA: &str = "UPDATE ticket_stages SET stage = 'Blocked' WHERE stage = 'Waiting';
UPDATE ticket_stages SET stage = 'InProgress' WHERE stage = 'InReview';
UPDATE ticket_stages SET stage = 'ToBeTested' WHERE stage = 'Testing'";

/// What version 9 adds: what each relay is about (`kind`: `note`, `kickoff`
/// or `lock`, NULL reading as `note`; `ref`: a kickoff's plan id or a lock
/// notice's target) and why a dropped one was dropped. Before it the only
/// drop was a session ending. Not idempotent, like V4.
const V9_SCHEMA: &str = "ALTER TABLE relays ADD COLUMN kind TEXT;
ALTER TABLE relays ADD COLUMN ref TEXT;
ALTER TABLE relays ADD COLUMN drop_reason TEXT;
UPDATE relays SET drop_reason = 'session ended'
 WHERE dropped_at IS NOT NULL AND delivered_at IS NULL";

/// What the user last saw of each open PR, and when each attention item on
/// it was first noticed, so ages survive a restart.
const V10_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS pr_seen (
    repo TEXT NOT NULL, id INTEGER NOT NULL,
    comments INTEGER, at INTEGER NOT NULL,
    build_failed_since INTEGER, changes_since INTEGER, comments_since INTEGER,
    PRIMARY KEY (repo, id))";

/// Stretches of a session's activity and the waits inside them, so the day
/// timeline survives a restart.
const V11_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS stretches (
    slot INTEGER NOT NULL, session TEXT NOT NULL,
    first INTEGER NOT NULL, last INTEGER NOT NULL, ended INTEGER,
    PRIMARY KEY (slot, session, first));
CREATE TABLE IF NOT EXISTS stretch_waits (
    slot INTEGER NOT NULL, session TEXT NOT NULL,
    start INTEGER NOT NULL, end INTEGER,
    PRIMARY KEY (slot, start))";

/// The transcript file of each slot's current session, so a restart can
/// read a running slot's conversation again from the start.
const V12_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS slot_transcripts (
    slot INTEGER PRIMARY KEY, session TEXT, path TEXT)";

/// Rows the user dismissed from the attention list, with the `since` and
/// `text` they had, so the row stays hidden until either changes.
const V13_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS attention_dismissed (
    key TEXT PRIMARY KEY, since INTEGER NOT NULL, text TEXT NOT NULL)";

/// What each PR last showed of its head, raw comment count and build, and
/// when one of them last changed, for the quiet-PR nudge.
const V14_SCHEMA: &str = "ALTER TABLE pr_seen ADD COLUMN head TEXT;
ALTER TABLE pr_seen ADD COLUMN comments_read INTEGER;
ALTER TABLE pr_seen ADD COLUMN build TEXT;
ALTER TABLE pr_seen ADD COLUMN active_since INTEGER";

/// When the user last looked at each slot, for its re-entry card.
const V15_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS slot_seen (
    slot INTEGER PRIMARY KEY, at INTEGER NOT NULL)";

/// What each slot edited, ran and heard from its side agents, and its last
/// Haiku summary, for its re-entry card, so a restarted daemon still has
/// them. `kind` is `edited`, `ran` or `remark`; `agent` is a remark's.
const V16_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS slot_facts (
    slot INTEGER NOT NULL, at INTEGER NOT NULL, kind TEXT NOT NULL,
    agent TEXT, text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS slot_facts_slot ON slot_facts (slot, at);
CREATE TABLE IF NOT EXISTS slot_haiku (
    slot INTEGER PRIMARY KEY, text TEXT NOT NULL, at INTEGER NOT NULL)";

/// What version 17 adds: each slot session's cost, tokens and active time
/// per day, from Claude Code's telemetry (#184). `label` is the slot's label
/// when the session's first figures came in, so the ticket outlives the slot.
const V17_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS usage (
    slot INTEGER NOT NULL, session_id TEXT NOT NULL, day INTEGER NOT NULL,
    label TEXT, cost REAL NOT NULL DEFAULT 0,
    input INTEGER NOT NULL DEFAULT 0, output INTEGER NOT NULL DEFAULT 0,
    cache_read INTEGER NOT NULL DEFAULT 0, cache_write INTEGER NOT NULL DEFAULT 0,
    active REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (slot, session_id, day));
CREATE INDEX IF NOT EXISTS usage_day ON usage (day)";

/// What version 18 adds: drafts a slot asks the user to approve (#224).
/// `state` is `pending`, `approved`, `edited`, `skipped` or `dropped`.
const V18_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS approvals (
    id INTEGER PRIMARY KEY, slot INTEGER NOT NULL, title TEXT NOT NULL,
    kind TEXT NOT NULL, draft TEXT NOT NULL, at INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending', decided_at INTEGER);
CREATE INDEX IF NOT EXISTS approvals_state ON approvals (state, at)";

/// What version 19 adds: the run a session-log notice was about, so it
/// can be checked again and cleared once the logs cover the run (#230).
/// Other notices leave these empty.
const V19_SCHEMA: &str = "ALTER TABLE notices ADD COLUMN run_started INTEGER;
ALTER TABLE notices ADD COLUMN run_ended INTEGER;
ALTER TABLE notices ADD COLUMN run_worked INTEGER";

/// What version 20 adds: whether the user (not S0) asked for a pending
/// status, so the answer is not typed into S0, and when the user last asked
/// every slot at once (#238).
const V20_SCHEMA: &str =
    "ALTER TABLE status_requests ADD COLUMN by_user INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS status_round (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    at INTEGER NOT NULL
)";

/// What version 21 adds: where an approval goes, who it notifies and the
/// commands the slot will run (#242), and one pass per approved command.
/// A pass is usable for [`PASS_SECS`] from the delivery of its approval's
/// relay (`relay`), is armed by the guard for one call, and is used once
/// that call ran. An armed pass is freed only when its call is refused. `commands` is a JSON array.
const V21_SCHEMA: &str = "ALTER TABLE approvals ADD COLUMN target TEXT NOT NULL DEFAULT '';
ALTER TABLE approvals ADD COLUMN notify TEXT NOT NULL DEFAULT '';
ALTER TABLE approvals ADD COLUMN commands TEXT NOT NULL DEFAULT '[]';
CREATE TABLE IF NOT EXISTS passes (
    id INTEGER PRIMARY KEY, approval INTEGER NOT NULL, slot INTEGER NOT NULL,
    tool TEXT NOT NULL, command TEXT NOT NULL, relay INTEGER NOT NULL,
    armed_at INTEGER, armed_tool_use TEXT, used_at INTEGER);
CREATE INDEX IF NOT EXISTS passes_slot ON passes (slot, used_at)";

/// What version 22 adds: a slot's questions to S0 and what happened to
/// them (#244), and one kickoff row per slot. An ask's `delivered_at` is
/// its current relay's (`relay`), read by a join; `round_at` is when the
/// current round with S0 began (the ask, or the user's latest pointer).
/// `checked`, `items`, `checks`, `approvals` and `targets` are JSON arrays.
const V22_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS asks (
    id INTEGER PRIMARY KEY, slot INTEGER NOT NULL, item TEXT, kind TEXT NOT NULL,
    question TEXT NOT NULL, blocking INTEGER NOT NULL, by_daemon INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL, round_at INTEGER NOT NULL, relay INTEGER,
    state TEXT NOT NULL DEFAULT 'open', answer TEXT, source TEXT, answered_at INTEGER, answered_by TEXT,
    need TEXT, checked TEXT NOT NULL DEFAULT '[]', default_answer TEXT,
    escalated_at INTEGER, escalated_why TEXT, pointed INTEGER NOT NULL DEFAULT 0,
    reply_kind TEXT, reply TEXT, overruled_at INTEGER, overrule TEXT);
CREATE INDEX IF NOT EXISTS asks_state ON asks (state, slot);
CREATE TABLE IF NOT EXISTS kickoffs (
    slot INTEGER PRIMARY KEY, item TEXT NOT NULL, items TEXT NOT NULL DEFAULT '[]',
    bead INTEGER NOT NULL DEFAULT 0, step INTEGER NOT NULL DEFAULT 1,
    step_state TEXT NOT NULL DEFAULT 'doing', step_since INTEGER NOT NULL,
    plan TEXT, checks TEXT NOT NULL DEFAULT '[]', approvals TEXT NOT NULL DEFAULT '[]',
    targets TEXT NOT NULL DEFAULT '[]', split TEXT, move_approval INTEGER, context_ask INTEGER,
    branch TEXT NOT NULL, repo TEXT, path TEXT,
    state TEXT NOT NULL DEFAULT 'running', started_at INTEGER NOT NULL, decided_at INTEGER)";

const VERSION: i64 = 22;

/// How long a pass stays usable after its approval's relay was delivered.
pub const PASS_SECS: i64 = 900;
/// How long after the guard armed a pass its `PermissionRequest` may be
/// answered. The pass itself stays armed until its call ends.
pub const ARMED_SECS: i64 = 60;

/// An approved outward command the slot may run once (#242).
#[derive(Debug, Clone, PartialEq)]
pub struct Pass {
    pub id: i64,
    pub approval: i64,
    pub slot: SlotId,
    /// `Bash`, or the MCP tool's name.
    pub tool: String,
    /// The Bash command with its text path filled in, or the tool's input
    /// as JSON with the text filled in.
    pub command: String,
    /// The approval's target, else its title.
    pub label: String,
}

/// A new approval request.
pub struct NewApproval<'a> {
    pub slot: SlotId,
    pub title: &'a str,
    pub kind: &'a str,
    pub draft: &'a str,
    pub target: &'a str,
    pub notify: &'a str,
    pub commands: &'a [String],
}

const APPROVAL_COLS: &str = "id, slot, title, kind, draft, at, target, notify, commands";

fn approval_row(r: &rusqlite::Row) -> rusqlite::Result<Approval> {
    let commands: String = r.get(8)?;
    Ok(Approval {
        id: r.get(0)?,
        slot: r.get(1)?,
        title: r.get(2)?,
        kind: r.get(3)?,
        draft: r.get(4)?,
        at: r.get(5)?,
        target: r.get(6)?,
        notify: r.get(7)?,
        commands: serde_json::from_str(&commands).unwrap_or_default(),
    })
}

const PASS_COLS: &str = "p.id, p.approval, p.slot, p.tool, p.command,
    CASE WHEN a.target != '' THEN a.target ELSE a.title END";

fn pass_row(r: &rusqlite::Row) -> rusqlite::Result<Pass> {
    Ok(Pass {
        id: r.get(0)?,
        approval: r.get(1)?,
        slot: r.get(2)?,
        tool: r.get(3)?,
        command: r.get(4)?,
        label: r.get(5)?,
    })
}

/// Adds one pass per `(tool, command)` for approval `approval`, usable once
/// relay `relay` is delivered to `slot`. Runs inside the caller's
/// transaction, beside the relay it waits on.
pub(crate) fn add_passes_on(
    conn: &Connection,
    approval: i64,
    slot: SlotId,
    relay: i64,
    passes: &[(String, String)],
) -> Result<()> {
    let mut stmt = conn.prepare(
        "INSERT INTO passes (approval, slot, tool, command, relay) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (tool, command) in passes {
        stmt.execute(rusqlite::params![approval, slot, tool, command, relay])?;
    }
    Ok(())
}

/// A new ask (#244).
pub struct NewAsk<'a> {
    pub slot: SlotId,
    pub item: Option<&'a str>,
    pub kind: AskKind,
    pub question: &'a str,
    pub blocking: bool,
    /// Filed by the daemon for the slot (context and idle asks).
    pub by_daemon: bool,
}

/// What turns an ask into a user item.
pub struct Escalation<'a> {
    pub need: &'a str,
    pub checked: &'a [String],
    pub default: Option<&'a str>,
    pub why: EscalatedWhy,
}

/// The ask columns, with `delivered_at` from its current relay.
const ASK_COLS: &str = "a.id, a.slot, a.item, a.kind, a.question, a.blocking, a.by_daemon,
    a.state, a.at, r.delivered_at, a.answer, a.source, a.answered_at, a.answered_by,
    a.need, a.checked, a.default_answer, a.escalated_at, a.escalated_why, a.pointed,
    a.reply_kind, a.reply, a.overruled_at, a.overrule, a.round_at";

/// `asks a` joined to its current relay `r`.
const ASK_FROM: &str = "asks a LEFT JOIN relays r ON r.id = a.relay";

/// The stored `(reply_kind, reply)` of a user's reply.
fn reply_cols(reply: &AskReply) -> (&'static str, Option<&str>) {
    match reply {
        AskReply::Answer { text } => ("answer", Some(text)),
        AskReply::Pointer { text } => ("pointer", Some(text)),
        AskReply::GoWithYours => ("go_with_yours", None),
    }
}

fn reply_from(kind: Option<&str>, text: Option<String>) -> Option<AskReply> {
    let text = text.unwrap_or_default();
    match kind? {
        "answer" => Some(AskReply::Answer { text }),
        "pointer" => Some(AskReply::Pointer { text }),
        "go_with_yours" => Some(AskReply::GoWithYours),
        _ => None,
    }
}

fn ask_row(r: &rusqlite::Row) -> rusqlite::Result<Ask> {
    let kind: String = r.get(3)?;
    let state: String = r.get(7)?;
    let by: Option<String> = r.get(13)?;
    let checked: String = r.get(15)?;
    let why: Option<String> = r.get(18)?;
    let reply_kind: Option<String> = r.get(20)?;
    Ok(Ask {
        id: r.get(0)?,
        slot: r.get(1)?,
        item: r.get(2)?,
        kind: enum_from_name(&kind).unwrap_or(AskKind::Other),
        question: r.get(4)?,
        blocking: r.get(5)?,
        by_daemon: r.get(6)?,
        state: enum_from_name(&state).unwrap_or(AskState::Other),
        at: r.get(8)?,
        delivered_at: r.get(9)?,
        answer: r.get(10)?,
        source: r.get(11)?,
        answered_at: r.get(12)?,
        answered_by: by.and_then(|b| enum_from_name(&b)),
        need: r.get(14)?,
        checked: serde_json::from_str(&checked).unwrap_or_default(),
        default_answer: r.get(16)?,
        escalated_at: r.get(17)?,
        escalated_why: why.and_then(|w| enum_from_name(&w)),
        pointed: r.get(19)?,
        reply: reply_from(reply_kind.as_deref(), r.get(21)?),
        overruled_at: r.get(22)?,
        overrule: r.get(23)?,
        round_at: r.get(24)?,
    })
}

fn asks_where(conn: &Connection, filter: &str, params: impl rusqlite::Params) -> Result<Vec<Ask>> {
    let mut stmt = conn.prepare(&format!("SELECT {ASK_COLS} FROM {ASK_FROM} {filter}"))?;
    let rows = stmt.query_map(params, ask_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Records a new open ask at `now`; returns its id.
pub(crate) fn add_ask_on(conn: &Connection, a: &NewAsk, now: i64) -> Result<i64> {
    conn.execute(
        "INSERT INTO asks (slot, item, kind, question, blocking, by_daemon, at, round_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        rusqlite::params![
            a.slot,
            a.item,
            enum_name(&a.kind),
            a.question,
            a.blocking,
            a.by_daemon,
            now
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Sets ask `id`'s current relay to S0 and when its round began.
pub(crate) fn set_ask_relay_on(
    conn: &Connection,
    id: i64,
    relay: i64,
    round_at: i64,
) -> Result<()> {
    conn.execute(
        "UPDATE asks SET relay = ?2, round_at = ?3 WHERE id = ?1",
        rusqlite::params![id, relay, round_at],
    )?;
    Ok(())
}

/// Ask `id`, whatever its state.
pub(crate) fn ask_on(conn: &Connection, id: i64) -> Result<Option<Ask>> {
    Ok(asks_where(conn, "WHERE a.id = ?1", rusqlite::params![id])?
        .into_iter()
        .next())
}

/// The slot's own (not daemon-filed) ask that is open or escalated.
pub(crate) fn slot_ask_on(conn: &Connection, slot: SlotId) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT id FROM asks WHERE slot = ?1 AND by_daemon = 0
               AND state IN ('open', 'escalated') ORDER BY id LIMIT 1",
            rusqlite::params![slot],
            |r| r.get(0),
        )
        .optional()?)
}

/// Every ask of the slot that is open or escalated, oldest first.
pub(crate) fn slot_live_asks_on(conn: &Connection, slot: SlotId) -> Result<Vec<Ask>> {
    asks_where(
        conn,
        "WHERE a.slot = ?1 AND a.state IN ('open', 'escalated') ORDER BY a.id",
        rusqlite::params![slot],
    )
}

/// Any ask of the slot that is open or escalated.
#[cfg(test)]
pub(crate) fn any_open_ask_on(conn: &Connection, slot: SlotId) -> Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            "SELECT id FROM asks WHERE slot = ?1
               AND state IN ('open', 'escalated') ORDER BY id LIMIT 1",
            rusqlite::params![slot],
            |r| r.get(0),
        )
        .optional()?)
}

/// Answers ask `id` if it is open or escalated, moving it to `state`
/// (`answered` or `settled`). False when it was not waiting.
#[allow(clippy::too_many_arguments)]
pub(crate) fn answer_ask_on(
    conn: &Connection,
    id: i64,
    answer: &str,
    source: &str,
    by: AnsweredBy,
    state: AskState,
    reply: Option<&AskReply>,
    now: i64,
) -> Result<bool> {
    let (reply_kind, reply_text) = match reply {
        Some(r) => {
            let (k, t) = reply_cols(r);
            (Some(k), t)
        }
        None => (None, None),
    };
    let n = conn.execute(
        "UPDATE asks SET state = ?2, answer = ?3, source = ?4, answered_by = ?5,
             answered_at = ?6, reply_kind = COALESCE(?7, reply_kind),
             reply = CASE WHEN ?7 IS NULL THEN reply ELSE ?8 END
         WHERE id = ?1 AND state IN ('open', 'escalated')",
        rusqlite::params![
            id,
            enum_name(&state),
            answer,
            source,
            enum_name(&by),
            now,
            reply_kind,
            reply_text
        ],
    )?;
    Ok(n == 1)
}

/// Escalates open ask `id` to the user. A default already kept (a late
/// answer, or an earlier escalation) stays when `e.default` is `None`.
/// False when it was not open.
pub(crate) fn escalate_ask_on(
    conn: &Connection,
    id: i64,
    e: &Escalation,
    now: i64,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE asks SET state = 'escalated', need = ?2, checked = ?3,
             default_answer = COALESCE(?4, default_answer),
             escalated_at = ?5, escalated_why = ?6
         WHERE id = ?1 AND state = 'open'",
        rusqlite::params![
            id,
            e.need,
            serde_json::to_string(e.checked)?,
            e.default,
            now,
            enum_name(&e.why)
        ],
    )?;
    Ok(n == 1)
}

/// The user points S0 somewhere: escalated ask `id` is open again, marked
/// pointed, its round restarted at `now` and its relay cleared until
/// `set_ask_relay_on`. False when it was not escalated.
pub(crate) fn point_ask_on(conn: &Connection, id: i64, reply: &AskReply, now: i64) -> Result<bool> {
    let (kind, text) = reply_cols(reply);
    let n = conn.execute(
        "UPDATE asks SET state = 'open', pointed = 1, round_at = ?2, relay = NULL,
             reply_kind = ?3, reply = ?4
         WHERE id = ?1 AND state = 'escalated'",
        rusqlite::params![id, now, kind, text],
    )?;
    Ok(n == 1)
}

/// Keeps `default` as ask `id`'s default, only when it has none.
pub(crate) fn set_ask_default_on(conn: &Connection, id: i64, default: &str) -> Result<bool> {
    let n = conn.execute(
        "UPDATE asks SET default_answer = ?2 WHERE id = ?1 AND default_answer IS NULL",
        rusqlite::params![id, default],
    )?;
    Ok(n == 1)
}

/// Withdraws `slot`'s open and escalated asks, only those of `kinds` when
/// given; returns their ids. Withdrawn asks keep no time of their own.
pub(crate) fn withdraw_asks_on(
    conn: &Connection,
    slot: SlotId,
    kinds: Option<&[AskKind]>,
    _now: i64,
) -> Result<Vec<i64>> {
    let live = asks_where(
        conn,
        "WHERE a.slot = ?1 AND a.state IN ('open', 'escalated') ORDER BY a.id",
        rusqlite::params![slot],
    )?;
    let mut ids = Vec::new();
    for a in live {
        if kinds.is_some_and(|k| !k.contains(&a.kind)) {
            continue;
        }
        conn.execute(
            "UPDATE asks SET state = 'withdrawn' WHERE id = ?1",
            rusqlite::params![a.id],
        )?;
        ids.push(a.id);
    }
    Ok(ids)
}

/// Records the user's overrule of answered or settled ask `id`, once.
pub(crate) fn overrule_ask_on(conn: &Connection, id: i64, text: &str, now: i64) -> Result<bool> {
    let n = conn.execute(
        "UPDATE asks SET overruled_at = ?2, overrule = ?3
         WHERE id = ?1 AND state IN ('answered', 'settled') AND overruled_at IS NULL",
        rusqlite::params![id, now, text],
    )?;
    Ok(n == 1)
}

/// Open and escalated asks, oldest first.
pub(crate) fn live_asks_on(conn: &Connection) -> Result<Vec<Ask>> {
    asks_where(
        conn,
        "WHERE a.state IN ('open', 'escalated') ORDER BY a.at, a.id",
        [],
    )
}

/// A slot's kickoff (#244), with its plan of work once it asked for go.
pub struct NewKickoff<'a> {
    pub slot: SlotId,
    pub item: &'a str,
    pub items: &'a [String],
    pub bead: bool,
    pub branch: &'a str,
    pub repo: Option<&'a Path>,
    pub path: Option<&'a Path>,
}

/// What a slot's `request_go` puts on the kickoff card.
pub struct GoRequest<'a> {
    pub plan: &'a str,
    pub checks: &'a [DoneCheck],
    pub approvals: &'a [ExpectedApproval],
    pub targets: &'a [String],
    pub split: Option<&'a str>,
}

const KICKOFF_COLS: &str = "slot, item, items, bead, step, step_state, step_since, plan,
    checks, approvals, targets, split, move_approval, context_ask, branch, repo, path,
    state, started_at, decided_at";

/// A kickoff row and its move approval's id.
fn kickoff_row(r: &rusqlite::Row) -> rusqlite::Result<(Kickoff, Option<i64>)> {
    fn json<T: serde::de::DeserializeOwned + Default>(s: String) -> T {
        serde_json::from_str(&s).unwrap_or_default()
    }
    let step_state: String = r.get(5)?;
    let state: String = r.get(17)?;
    let repo: Option<String> = r.get(15)?;
    let path: Option<String> = r.get(16)?;
    Ok((
        Kickoff {
            slot: r.get(0)?,
            item: r.get(1)?,
            items: json(r.get(2)?),
            bead: r.get(3)?,
            step: r.get(4)?,
            step_state: enum_from_name(&step_state).unwrap_or(StepState::Other),
            step_since: r.get(6)?,
            plan: r.get(7)?,
            checks: json(r.get(8)?),
            approvals: json(r.get(9)?),
            targets: json(r.get(10)?),
            split: r.get(11)?,
            move_approval: None,
            context_ask: r.get(13)?,
            branch: r.get(14)?,
            repo: repo.map(PathBuf::from),
            path: path.map(PathBuf::from),
            state: enum_from_name(&state).unwrap_or(KickoffState::Other),
            started_at: r.get(18)?,
            decided_at: r.get(19)?,
        },
        r.get(12)?,
    ))
}

/// Stores a pending approval request; returns its id.
pub(crate) fn add_approval_on(conn: &Connection, a: &NewApproval, now: i64) -> Result<i64> {
    let commands = serde_json::to_string(a.commands)?;
    conn.execute(
        "INSERT INTO approvals (slot, title, kind, draft, at, target, notify, commands)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![a.slot, a.title, a.kind, a.draft, now, a.target, a.notify, commands],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Approval `id`, whatever its state.
pub(crate) fn approval_on(conn: &Connection, id: i64) -> Result<Option<Approval>> {
    use rusqlite::OptionalExtension;
    Ok(conn
        .query_row(
            &format!("SELECT {APPROVAL_COLS} FROM approvals WHERE id = ?1"),
            rusqlite::params![id],
            approval_row,
        )
        .optional()?)
}

/// Kickoff rows, with their move approvals filled in.
fn kickoffs_where(
    conn: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Kickoff>> {
    let mut stmt = conn.prepare(&format!("SELECT {KICKOFF_COLS} FROM kickoffs {filter}"))?;
    let rows = stmt
        .query_map(params, kickoff_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (mut k, approval) in rows {
        if let Some(id) = approval {
            k.move_approval = approval_on(conn, id)?;
        }
        out.push(k);
    }
    Ok(out)
}

/// Starts `k.slot`'s kickoff at step 1, replacing any earlier one: one row
/// per slot.
pub(crate) fn start_kickoff_on(conn: &Connection, k: &NewKickoff, now: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO kickoffs
             (slot, item, items, bead, step, step_state, step_since, branch, repo, path,
              state, started_at)
         VALUES (?1, ?2, ?3, ?4, 1, 'doing', ?5, ?6, ?7, ?8, 'running', ?5)",
        rusqlite::params![
            k.slot,
            k.item,
            serde_json::to_string(k.items)?,
            k.bead,
            now,
            k.branch,
            k.repo.map(|p| p.to_string_lossy().into_owned()),
            k.path.map(|p| p.to_string_lossy().into_owned()),
        ],
    )?;
    Ok(())
}

/// Puts `slot`'s go request on its kickoff: step 8 `doing`, state
/// `waiting_go`. False when the slot has no kickoff.
pub(crate) fn set_kickoff_go_request_on(
    conn: &Connection,
    slot: SlotId,
    g: &GoRequest,
    move_approval: Option<i64>,
    now: i64,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE kickoffs SET plan = ?2, checks = ?3, approvals = ?4, targets = ?5, split = ?6,
             move_approval = ?7, step = 8, step_state = 'doing', step_since = ?8,
             state = 'waiting_go'
         WHERE slot = ?1",
        rusqlite::params![
            slot,
            g.plan,
            serde_json::to_string(g.checks)?,
            serde_json::to_string(g.approvals)?,
            serde_json::to_string(g.targets)?,
            g.split,
            move_approval,
            now
        ],
    )?;
    Ok(n == 1)
}

/// Sets `slot`'s kickoff `state`, and its branch when given. `go` and
/// `steered` are the user's decisions and keep `now` as `decided_at`;
/// `steered` also goes back to step 8 `doing`. False when the slot has no
/// kickoff.
pub(crate) fn set_kickoff_state_on(
    conn: &Connection,
    slot: SlotId,
    state: KickoffState,
    branch: Option<&str>,
    now: i64,
) -> Result<bool> {
    let decided = matches!(state, KickoffState::Go | KickoffState::Steered);
    let steered = state == KickoffState::Steered;
    let n = conn.execute(
        "UPDATE kickoffs SET state = ?2, branch = COALESCE(?3, branch),
             decided_at = CASE WHEN ?4 THEN ?5 ELSE decided_at END,
             step = CASE WHEN ?6 THEN 8 ELSE step END,
             step_state = CASE WHEN ?6 THEN 'doing' ELSE step_state END,
             step_since = CASE WHEN ?6 THEN ?5 ELSE step_since END
         WHERE slot = ?1",
        rusqlite::params![slot, enum_name(&state), branch, decided, now, steered],
    )?;
    Ok(n == 1)
}

/// Removes `slot`'s kickoff (#244): its move approval, if still pending,
/// is dropped and the passes it made that are not used yet are spent.
/// Returns the kickoff as it was.
pub(crate) fn cancel_kickoff_on(
    conn: &Connection,
    slot: SlotId,
    now: i64,
) -> Result<Option<Kickoff>> {
    let Some(k) = kickoffs_where(conn, "WHERE slot = ?1", rusqlite::params![slot])?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    if let Some(a) = &k.move_approval {
        conn.execute(
            "UPDATE approvals SET state = 'dropped', decided_at = ?2
             WHERE id = ?1 AND state = 'pending'",
            rusqlite::params![a.id, now],
        )?;
        conn.execute(
            "UPDATE passes SET used_at = ?2 WHERE approval = ?1 AND used_at IS NULL",
            rusqlite::params![a.id, now],
        )?;
    }
    conn.execute(
        "DELETE FROM kickoffs WHERE slot = ?1",
        rusqlite::params![slot],
    )?;
    Ok(Some(k))
}

/// Reports and state changes kept per slot.
const REPORTS_PER_SLOT: i64 = 200;

/// Creates any missing tables and brings the file up to [`VERSION`]. An
/// older file keeps its rows; the new tables are added beside them. Each
/// step runs only for files older than it (V4 has a non-idempotent `ALTER`),
/// and the steps and the version bump commit together.
fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= VERSION {
        return Ok(());
    }
    let steps: [(i64, &str); 22] = [
        (1, SESSIONS_SCHEMA),
        (2, V2_SCHEMA),
        (3, V3_SCHEMA),
        (4, V4_SCHEMA),
        (5, V5_SCHEMA),
        (6, V6_SCHEMA),
        (7, V7_SCHEMA),
        (8, V8_SCHEMA),
        (9, V9_SCHEMA),
        (10, V10_SCHEMA),
        (11, V11_SCHEMA),
        (12, V12_SCHEMA),
        (13, V13_SCHEMA),
        (14, V14_SCHEMA),
        (15, V15_SCHEMA),
        (16, V16_SCHEMA),
        (17, V17_SCHEMA),
        (18, V18_SCHEMA),
        (19, V19_SCHEMA),
        (20, V20_SCHEMA),
        (21, V21_SCHEMA),
        (22, V22_SCHEMA),
    ];
    let mut batch = String::from("BEGIN;\n");
    for (n, sql) in steps {
        if version < n {
            batch.push_str(sql);
            batch.push_str(";\n");
        }
    }
    batch.push_str(&format!("PRAGMA user_version = {VERSION};\nCOMMIT;"));
    conn.execute_batch(&batch)?;
    Ok(())
}

/// The name an enum is stored under in a text column.
fn enum_name<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

fn enum_from_name<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> {
    serde_json::from_str(&format!("\"{name}\"")).ok()
}

const PLAN_COLS: &str = "id, at, state, plan, decided_at, edited, warnings, outcome";

/// A plan row, or `None` (logged) when it cannot be read.
fn plan_record(r: &rusqlite::Row) -> rusqlite::Result<Option<PlanRecord>> {
    let id: i64 = r.get(0)?;
    let state: String = r.get(2)?;
    let plan: String = r.get(3)?;
    let warnings: String = r.get(6)?;
    let outcome: String = r.get(7)?;
    let (Some(state), Ok(plan), Ok(warnings), Ok(outcome)) = (
        enum_from_name::<PlanState>(&state),
        serde_json::from_str::<Plan>(&plan),
        serde_json::from_str::<Vec<String>>(&warnings),
        serde_json::from_str::<Vec<String>>(&outcome),
    ) else {
        tracing::warn!("plan {id}: unreadable row, skipped");
        return Ok(None);
    };
    Ok(Some(PlanRecord {
        id,
        at: r.get(1)?,
        plan,
        state,
        decided_at: r.get(4)?,
        edited: r.get::<_, i64>(5)? != 0,
        warnings,
        outcome,
    }))
}

/// Records a new pending plan, superseding the one already pending.
/// Returns the new id and the superseded id.
pub(crate) fn add_plan_on(
    conn: &Connection,
    plan: &Plan,
    warnings: &[String],
    now: i64,
) -> Result<(i64, Option<i64>)> {
    let old: Option<i64> = conn
        .query_row(
            "SELECT id FROM plans WHERE state = ?1 ORDER BY id DESC LIMIT 1",
            rusqlite::params![enum_name(&PlanState::Pending)],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    if let Some(old) = old {
        conn.execute(
            "UPDATE plans SET state = ?2, decided_at = ?3 WHERE id = ?1",
            rusqlite::params![old, enum_name(&PlanState::Superseded), now],
        )?;
    }
    let json = serde_json::to_string(plan)?;
    conn.execute(
        "INSERT INTO plans (at, state, plan, proposed, warnings) VALUES (?1, ?2, ?3, ?3, ?4)",
        rusqlite::params![
            now,
            enum_name(&PlanState::Pending),
            json,
            serde_json::to_string(warnings)?
        ],
    )?;
    Ok((conn.last_insert_rowid(), old))
}

/// Up to `limit` plans: the pending one first, then newest first.
pub(crate) fn plans_on(conn: &Connection, limit: usize) -> Result<Vec<PlanRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PLAN_COLS} FROM plans
         ORDER BY (state = ?1) DESC, id DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(
        rusqlite::params![enum_name(&PlanState::Pending), limit as i64],
        plan_record,
    )?;
    let mut out = Vec::new();
    for r in rows {
        if let Some(p) = r? {
            out.push(p);
        }
    }
    Ok(out)
}

/// Plan `id`, or `None` when there is no such (readable) plan.
pub(crate) fn plan_on(conn: &Connection, id: i64) -> Result<Option<PlanRecord>> {
    let mut stmt = conn.prepare(&format!("SELECT {PLAN_COLS} FROM plans WHERE id = ?1"))?;
    let mut rows = stmt.query_map(rusqlite::params![id], plan_record)?;
    Ok(rows.next().transpose()?.flatten())
}

/// Settles a pending plan as `state`, storing `plan` as the version that
/// runs. False when plan `id` is not pending (decided already, or unknown).
pub fn decide_plan_on(
    conn: &Connection,
    id: i64,
    state: PlanState,
    plan: &Plan,
    edited: bool,
    now: i64,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE plans SET state = ?2, plan = ?3, edited = ?4, decided_at = ?5
         WHERE id = ?1 AND state = ?6",
        rusqlite::params![
            id,
            enum_name(&state),
            serde_json::to_string(plan)?,
            edited,
            now,
            enum_name(&PlanState::Pending)
        ],
    )?;
    Ok(n > 0)
}

/// A queue row, or `None` (logged) when its sender or state cannot be read:
/// a row nobody can attribute is left out rather than shown as the user's.
fn queue_entry(r: &rusqlite::Row) -> rusqlite::Result<Option<QueueEntry>> {
    let id: i64 = r.get(0)?;
    let sender: String = r.get(2)?;
    let paths: String = r.get(3)?;
    let state: String = r.get(5)?;
    let Ok(from) = serde_json::from_str::<Sender>(&sender) else {
        tracing::warn!("2ndBrain queue entry {id}: unreadable sender {sender:?}, skipped");
        return Ok(None);
    };
    let Some(state) = state_from_name(&state) else {
        tracing::warn!("2ndBrain queue entry {id}: unknown state {state:?}, skipped");
        return Ok(None);
    };
    let Ok(paths) = serde_json::from_str::<Vec<String>>(&paths) else {
        tracing::warn!("2ndBrain queue entry {id}: unreadable paths, skipped");
        return Ok(None);
    };
    Ok(Some(QueueEntry {
        id,
        at: r.get(1)?,
        from,
        paths,
        message: r.get(4)?,
        state,
        commit: r.get(6)?,
        pushed: r.get::<_, Option<i64>>(7)?.map(|p| p != 0),
        error: r.get(8)?,
        committed_at: r.get(9)?,
    }))
}

const QUEUE_COLS: &str =
    "id, at, sender, paths, message, state, commit_sha, pushed, error, committed_at";

/// The name a state is stored under; every query binds it rather than
/// spelling the literal.
fn state_name(state: QueueState) -> String {
    serde_json::to_string(&state)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string()
}

fn state_from_name(name: &str) -> Option<QueueState> {
    serde_json::from_str(&format!("\"{name}\"")).ok()
}

fn queue_rows(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<QueueEntry>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, queue_entry)?;
    let mut out = Vec::new();
    for r in rows {
        if let Some(e) = r? {
            out.push(e);
        }
    }
    Ok(out)
}

/// Adds a queued commit, returning its id.
pub(crate) fn queue_push_on(
    conn: &Connection,
    at: i64,
    from: &Sender,
    paths: &[String],
    message: &str,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO brain_queue (at, sender, paths, message, state) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            at,
            serde_json::to_string(from)?,
            serde_json::to_string(paths)?,
            message,
            state_name(QueueState::Queued)
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The oldest readable entry still queued.
pub(crate) fn queue_next_on(conn: &Connection) -> Result<Option<QueueEntry>> {
    Ok(queue_rows(
        conn,
        &format!("SELECT {QUEUE_COLS} FROM brain_queue WHERE state = ?1 ORDER BY id"),
        rusqlite::params![state_name(QueueState::Queued)],
    )?
    .into_iter()
    .next())
}

/// Records where an entry got to. Does not count as an attempt.
pub(crate) fn queue_set_on(
    conn: &Connection,
    id: i64,
    state: QueueState,
    sha: Option<&str>,
    pushed: Option<bool>,
    error: Option<&str>,
) -> Result<()> {
    // The first time it reads Committed is when it committed; a later push
    // result keeps that time.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let committed_at = (state == QueueState::Committed).then_some(now);
    conn.execute(
        "UPDATE brain_queue SET state = ?2, commit_sha = ?3, pushed = ?4, error = ?5,
             committed_at = CASE WHEN ?6 IS NULL THEN NULL ELSE COALESCE(committed_at, ?6) END
         WHERE id = ?1",
        rusqlite::params![id, state_name(state), sha, pushed, error, committed_at],
    )?;
    Ok(())
}

/// Counts a real commit attempt for an entry and returns how many it has had.
pub(crate) fn queue_begin_on(conn: &Connection, id: i64) -> Result<i64> {
    conn.execute(
        "UPDATE brain_queue SET attempts = attempts + 1 WHERE id = ?1",
        rusqlite::params![id],
    )?;
    Ok(conn.query_row(
        "SELECT attempts FROM brain_queue WHERE id = ?1",
        rusqlite::params![id],
        |r| r.get(0),
    )?)
}

/// How many commit attempts an entry has had.
pub(crate) fn queue_attempts_on(conn: &Connection, id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT attempts FROM brain_queue WHERE id = ?1",
        rusqlite::params![id],
        |r| r.get(0),
    )?)
}

/// Committed entries whose push has not succeeded, oldest first.
pub(crate) fn queue_unpushed_on(conn: &Connection) -> Result<Vec<QueueEntry>> {
    queue_rows(
        conn,
        &format!(
            "SELECT {QUEUE_COLS} FROM brain_queue
             WHERE state = ?1 AND (pushed = 0 OR pushed IS NULL) AND commit_sha IS NOT NULL
             ORDER BY id"
        ),
        rusqlite::params![state_name(QueueState::Committed)],
    )
}

/// Every queued entry plus the `n` most recent others, newest first.
pub(crate) fn queue_recent_on(conn: &Connection, n: usize) -> Result<Vec<QueueEntry>> {
    queue_rows(
        conn,
        &format!(
            "SELECT {QUEUE_COLS} FROM brain_queue WHERE state = ?2
             UNION ALL
             SELECT {QUEUE_COLS} FROM (SELECT * FROM brain_queue WHERE state <> ?2
                                       ORDER BY id DESC LIMIT ?1)
             ORDER BY id DESC"
        ),
        rusqlite::params![n as i64, state_name(QueueState::Queued)],
    )
}

// Connection-level forms of the work-item calls, for use inside
// `Ledger::transaction`, whose closure already holds the ledger's lock (the
// `&self` methods would deadlock there).

/// Every work item that has a slot, as `(key, slot)`.
pub(crate) fn assignments_on(conn: &Connection) -> Result<Vec<(String, SlotId)>> {
    let mut stmt = conn.prepare("SELECT key, slot FROM assignments ORDER BY key")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Gives `key` to `slot` at `at`, replacing any earlier owner.
pub(crate) fn assign_on(conn: &Connection, key: &str, slot: SlotId, at: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO assignments (key, slot, at) VALUES (?1, ?2, ?3)",
        rusqlite::params![key, slot, at],
    )?;
    Ok(())
}

/// Notes the stage each ticket in `seen` is in at `now`. A new key starts at
/// `now` with `moved = false`; a key whose stage changed restarts at `now`
/// with `moved = true`; an unchanged key is left alone. Keys not in `seen`
/// are kept, since a ticket can drop out of one Jira read.
pub fn record_stages_on(conn: &Connection, seen: &[(String, Stage)], now: i64) -> Result<()> {
    for (key, stage) in seen {
        let name = enum_name(stage);
        conn.execute(
            "INSERT INTO ticket_stages (key, stage, since, moved) VALUES (?1, ?2, ?3, 0)
             ON CONFLICT(key) DO UPDATE SET stage = ?2, since = ?3, moved = 1
             WHERE stage != ?2",
            rusqlite::params![key, name, now],
        )?;
    }
    Ok(())
}

/// One stretch of a session's activity, from its first to its last event.
/// `ended` is set once the session is known to have stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredStretch {
    pub slot: SlotId,
    pub session: String,
    pub first: i64,
    pub last: i64,
    pub ended: Option<i64>,
}

/// One wait inside a session's stretch; `end` is `None` while it goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredWait {
    pub slot: SlotId,
    pub session: String,
    pub start: i64,
    pub end: Option<i64>,
}

/// The stretches matching `clause` (the text after `WHERE`).
fn stretches_where(
    conn: &Connection,
    clause: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<StoredStretch>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT slot, session, first, last, ended FROM stretches WHERE {clause}"
    ))?;
    let rows = stmt.query_map(params, |r| {
        Ok(StoredStretch {
            slot: r.get(0)?,
            session: r.get(1)?,
            first: r.get(2)?,
            last: r.get(3)?,
            ended: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One PR's row in `pr_seen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSeen {
    pub repo: String,
    pub id: u64,
    /// The comment count the user last saw; `None` until a poll reads one.
    pub comments: Option<u32>,
    pub build_failed_since: Option<i64>,
    pub changes_since: Option<i64>,
    pub comments_since: Option<i64>,
    /// When the PR's head, comment count or build last changed, or it was
    /// first seen; `None` only for a row from before this was kept.
    pub active_since: Option<i64>,
}

/// Notes the PRs seen in one poll at `now`. A PR with no row is inserted with
/// its current comments counted as seen. A PR first seen with no count (a
/// `pr_command` poll) has none stored, and the first count read later is
/// taken as seen, so it does not show every comment as new. Each "since"
/// time is kept while its condition holds, set to `now` when it starts, and
/// cleared when it ends. New comments (more than the stored count) start
/// `comments_since`; fewer lower the stored count and clear it; a PR that
/// reports no count leaves both alone. Likewise a PR whose build or
/// approvals could not be read keeps that time as it was, so a poll that
/// missed them does not reset it. Rows for repos in `read_repos` whose PR is
/// not in `prs` are deleted; repos whose read failed are not in
/// `read_repos`, so their rows stay. With `targets` (every repo polled this
/// time), rows for repos not in it are deleted too, since those PRs leave the
/// board. Pass `None` when the list of targets is incomplete (the repo list
/// read failed), so a transient failure keeps the rows of repos that were
/// merely not listed. `active_since` is set to `now` when the PR is first
/// seen and whenever a head, comment count or build read this poll differs
/// from the last one read; a value the poll could not read changes nothing.
pub(crate) fn record_prs_on(
    conn: &Connection,
    prs: &[PullRequest],
    read_repos: &[String],
    targets: Option<&[String]>,
    now: i64,
) -> Result<()> {
    for pr in prs {
        let failed = pr.build == Some(BuildState::Failed);
        let changes = pr.approvals.is_some_and(|a| a.changes_requested);
        let count = pr.comments.map(i64::from);
        let build = pr.build.map(|b| enum_name(&b));
        conn.execute(
            "INSERT INTO pr_seen (repo, id, comments, at, build_failed_since, changes_since,
                                  head, comments_read, build, active_since)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?9, ?3, ?10, ?4)
             ON CONFLICT(repo, id) DO UPDATE SET
               active_since = CASE
                 WHEN active_since IS NULL
                   OR (?9 IS NOT NULL AND head IS NOT NULL AND ?9 <> head)
                   OR (?3 IS NOT NULL AND comments_read IS NOT NULL AND ?3 <> comments_read)
                   OR (?10 IS NOT NULL AND build IS NOT NULL AND ?10 <> build)
                 THEN ?4 ELSE active_since END,
               head = COALESCE(?9, head),
               comments_read = COALESCE(?3, comments_read),
               build = COALESCE(?10, build),
               build_failed_since = CASE WHEN NOT ?7 THEN build_failed_since
                 WHEN ?5 IS NULL THEN NULL
                 ELSE COALESCE(build_failed_since, ?5) END,
               changes_since = CASE WHEN NOT ?8 THEN changes_since
                 WHEN ?6 IS NULL THEN NULL
                 ELSE COALESCE(changes_since, ?6) END,
               comments_since = CASE
                 WHEN ?3 IS NULL OR comments IS NULL THEN comments_since
                 WHEN ?3 > comments THEN COALESCE(comments_since, ?4)
                 WHEN ?3 < comments THEN NULL
                 ELSE comments_since END,
               comments = CASE
                 WHEN ?3 IS NULL THEN comments
                 WHEN comments IS NULL OR ?3 < comments THEN ?3
                 ELSE comments END",
            rusqlite::params![
                pr.repo,
                pr.id as i64,
                count,
                now,
                failed.then_some(now),
                changes.then_some(now),
                pr.build.is_some(),
                pr.approvals.is_some(),
                pr.head,
                build,
            ],
        )?;
    }
    let mut stmt = conn.prepare("SELECT repo, id FROM pr_seen")?;
    let rows: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    for (repo, id) in rows {
        let gone = if targets.is_none_or(|t| t.contains(&repo)) {
            read_repos.contains(&repo) && !prs.iter().any(|p| p.repo == repo && p.id as i64 == id)
        } else {
            true
        };
        if gone {
            conn.execute(
                "DELETE FROM pr_seen WHERE repo = ?1 AND id = ?2",
                rusqlite::params![repo, id],
            )?;
        }
    }
    Ok(())
}

/// Records that the user has seen `comments` comments on a PR: stores the
/// count and clears the new-comments time.
pub(crate) fn mark_pr_seen_on(conn: &Connection, repo: &str, id: u64, comments: u32) -> Result<()> {
    conn.execute(
        "UPDATE pr_seen SET comments = ?3, comments_since = NULL WHERE repo = ?1 AND id = ?2",
        rusqlite::params![repo, id as i64, comments],
    )?;
    Ok(())
}

/// Every PR's seen row.
pub(crate) fn pr_seen_on(conn: &Connection) -> Result<Vec<PrSeen>> {
    let mut stmt = conn.prepare(
        "SELECT repo, id, comments, build_failed_since, changes_since, comments_since,
                active_since
         FROM pr_seen ORDER BY repo, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(PrSeen {
            repo: r.get(0)?,
            id: r.get::<_, i64>(1)? as u64,
            comments: r.get(2)?,
            build_failed_since: r.get(3)?,
            changes_since: r.get(4)?,
            comments_since: r.get(5)?,
            active_since: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every ticket's recorded stage as `(stage, since, moved)`. A row with a
/// stage name this build does not know is skipped.
pub fn stages_on(conn: &Connection) -> Result<HashMap<String, (Stage, i64, bool)>> {
    let mut stmt = conn.prepare("SELECT key, stage, since, moved FROM ticket_stages")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, stage, since, moved) = row?;
        if let Some(stage) = enum_from_name::<Stage>(&stage) {
            out.insert(key, (stage, since, moved != 0));
        }
    }
    Ok(out)
}

/// Drops the assignment for `key`, returning the slot that held it.
pub(crate) fn release_on(conn: &Connection, key: &str) -> Result<Option<SlotId>> {
    let slot = conn
        .query_row(
            "SELECT slot FROM assignments WHERE key = ?1",
            rusqlite::params![key],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    conn.execute(
        "DELETE FROM assignments WHERE key = ?1",
        rusqlite::params![key],
    )?;
    Ok(slot)
}

/// Appends an entry to the assignment history.
pub(crate) fn log_on(
    conn: &Connection,
    at: i64,
    key: &str,
    slot: Option<SlotId>,
    event: &str,
    detail: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO history (at, key, slot, event, detail) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![at, key, slot, event, detail],
    )?;
    Ok(())
}

/// Leaves a notice for a slot.
pub(crate) fn add_notice_on(conn: &Connection, slot: SlotId, at: i64, text: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO notices (slot, at, text) VALUES (?1, ?2, ?3)",
        rusqlite::params![slot, at, text],
    )?;
    Ok(())
}

/// Leaves a session-log notice for `run`'s slot that remembers the run, so
/// it can be checked again later.
pub(crate) fn add_run_notice_on(
    conn: &Connection,
    run: &crate::session_logs::Run,
    at: i64,
    text: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO notices (slot, at, text, run_started, run_ended, run_worked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![run.slot, at, text, run.started, run.ended, run.worked_until],
    )?;
    Ok(())
}

/// All notices, oldest first.
pub(crate) fn notices_on(conn: &Connection) -> Result<Vec<Notice>> {
    let mut stmt = conn.prepare("SELECT slot, at, text FROM notices ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok(Notice {
            slot: r.get(0)?,
            at: r.get::<_, Option<i64>>(1)?.unwrap_or_default(),
            text: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

impl Ledger {
    /// Opens (creating if needed) the ledger file, making its parent
    /// directories first. A fresh database is created at the current schema
    /// version; an older one is migrated in place.
    pub fn open(path: &Path) -> Result<Ledger> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        migrate(&conn)?;
        Ok(Ledger {
            conn: Mutex::new(conn),
        })
    }

    /// A throwaway ledger for tests and for running without persistence.
    /// Panics if SQLite cannot open an in-memory database.
    pub fn in_memory() -> Ledger {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        migrate(&conn).expect("create ledger schema");
        Ledger {
            conn: Mutex::new(conn),
        }
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        // A panic while holding the lock cannot leave a half-applied
        // statement, so a poisoned mutex is safe to keep using.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` inside one transaction: it commits if `f` returns `Ok` and
    /// rolls back otherwise, so an assignment's checks and writes land
    /// together. The ledger's lock is held throughout.
    pub fn transaction<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Every PR's seen row.
    pub fn pr_seen(&self) -> Result<Vec<PrSeen>> {
        pr_seen_on(&self.conn())
    }

    /// Notes a stretch's latest activity, inserting it if it is new.
    pub fn put_stretch(&self, slot: SlotId, session: &str, first: i64, last: i64) -> Result<()> {
        self.conn().execute(
            "INSERT INTO stretches (slot, session, first, last) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (slot, session, first) DO UPDATE SET last = excluded.last",
            rusqlite::params![slot, session, first, last],
        )?;
        Ok(())
    }

    /// Closes a stretch at `ended`, inserting it first if it was never stored.
    pub fn end_stretch(
        &self,
        slot: SlotId,
        session: &str,
        first: i64,
        last: i64,
        ended: i64,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO stretches (slot, session, first, last, ended) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (slot, session, first) DO UPDATE
             SET last = excluded.last, ended = excluded.ended",
            rusqlite::params![slot, session, first, last, ended],
        )?;
        Ok(())
    }

    /// Starts a wait on `slot`, unless it already has one open.
    pub fn open_wait(&self, slot: SlotId, session: &str, start: i64) -> Result<()> {
        let conn = self.conn();
        let open: i64 = conn.query_row(
            "SELECT COUNT(*) FROM stretch_waits WHERE slot = ?1 AND end IS NULL",
            [slot],
            |r| r.get(0),
        )?;
        if open == 0 {
            conn.execute(
                "INSERT OR IGNORE INTO stretch_waits (slot, session, start) VALUES (?1, ?2, ?3)",
                rusqlite::params![slot, session, start],
            )?;
        }
        Ok(())
    }

    /// Ends the wait `slot` has open, if any.
    pub fn close_wait(&self, slot: SlotId, end: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE stretch_waits SET end = ?2 WHERE slot = ?1 AND end IS NULL",
            rusqlite::params![slot, end],
        )?;
        Ok(())
    }

    /// Stretches with activity at or after `since`, by slot then start.
    pub fn stretches_since(&self, since: i64) -> Result<Vec<StoredStretch>> {
        stretches_where(
            &self.conn(),
            "last >= ?1 ORDER BY slot, first",
            rusqlite::params![since],
        )
    }

    /// Stretches that have not ended.
    pub fn open_stretches(&self) -> Result<Vec<StoredStretch>> {
        stretches_where(&self.conn(), "ended IS NULL ORDER BY slot, first", [])
    }

    /// Waits that are still open or ended at or after `since`.
    pub fn waits_since(&self, since: i64) -> Result<Vec<StoredWait>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT slot, session, start, end FROM stretch_waits
             WHERE end IS NULL OR end >= ?1 ORDER BY slot, start",
        )?;
        let rows = stmt.query_map([since], |r| {
            Ok(StoredWait {
                slot: r.get(0)?,
                session: r.get(1)?,
                start: r.get(2)?,
                end: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Deletes stretches last active, and waits ended, before `before`.
    pub fn prune_stretches(&self, before: i64) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM stretches WHERE last < ?1", [before])?;
        conn.execute("DELETE FROM stretch_waits WHERE end < ?1", [before])?;
        Ok(())
    }

    /// Records the transcript of `slot`'s current session, replacing the
    /// one before.
    pub fn put_transcript(&self, slot: SlotId, session: &str, path: &Path) -> Result<()> {
        self.conn().execute(
            "INSERT INTO slot_transcripts (slot, session, path) VALUES (?1, ?2, ?3)
             ON CONFLICT (slot) DO UPDATE SET session = excluded.session, path = excluded.path",
            rusqlite::params![slot, session, path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// The session and transcript path last recorded for `slot`.
    pub fn transcript(&self, slot: SlotId) -> Result<Option<(String, PathBuf)>> {
        let found = self.conn().query_row(
            "SELECT session, path FROM slot_transcripts WHERE slot = ?1",
            [slot],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    PathBuf::from(r.get::<_, String>(1)?),
                ))
            },
        );
        match found {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Records that the user looked at `slot` at `at`, replacing the last time.
    pub fn set_slot_seen(&self, slot: SlotId, at: i64) -> Result<()> {
        self.conn().execute(
            "INSERT INTO slot_seen (slot, at) VALUES (?1, ?2)
             ON CONFLICT(slot) DO UPDATE SET at = excluded.at",
            rusqlite::params![slot, at],
        )?;
        Ok(())
    }

    /// When the user last looked at `slot`, if they have.
    pub fn slot_seen(&self, slot: SlotId) -> Result<Option<i64>> {
        let found =
            self.conn()
                .query_row("SELECT at FROM slot_seen WHERE slot = ?1", [slot], |r| {
                    r.get::<_, i64>(0)
                });
        match found {
            Ok(at) => Ok(Some(at)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Keeps one of `slot`'s card facts, dropping its oldest past `cap`. A
    /// side agent still waiting for its words is not kept; it is once it
    /// has them.
    pub fn put_slot_fact(&self, slot: SlotId, fact: &Fact, cap: usize) -> Result<()> {
        // Text built here rather than borrowed from the fact.
        let owned;
        let (kind, agent, text) = match &fact.kind {
            FactKind::Edited(path) => ("edited", None, path),
            FactKind::Ran(line) => ("ran", None, line),
            FactKind::Remark { agent, text } => ("remark", Some(agent), text),
            FactKind::Pending { .. } => return Ok(()),
            FactKind::Compacted { auto } => {
                owned = if *auto { "auto" } else { "manual" }.to_string();
                ("compacted", None, &owned)
            }
            // Kept whole as JSON in `text`, so the table needs no new columns.
            FactKind::Refused(r) => {
                owned = serde_json::to_string(r)?;
                ("refused", None, &owned)
            }
        };
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO slot_facts (slot, at, kind, agent, text) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![slot, fact.at, kind, agent, text],
        )?;
        tx.execute(
            "DELETE FROM slot_facts WHERE slot = ?1 AND rowid NOT IN (
                SELECT rowid FROM slot_facts WHERE slot = ?1
                ORDER BY at DESC, rowid DESC LIMIT ?2)",
            rusqlite::params![slot, cap as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Every slot's kept card facts, each slot's oldest first. A row of a
    /// kind this build does not know is skipped.
    pub fn slot_facts(&self) -> Result<Vec<(SlotId, Fact)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT slot, at, kind, agent, text FROM slot_facts ORDER BY slot, at, rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, SlotId>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (slot, at, kind, agent, text) = row?;
            let kind = match (kind.as_str(), agent) {
                ("edited", _) => FactKind::Edited(text),
                ("ran", _) => FactKind::Ran(text),
                ("remark", Some(agent)) => FactKind::Remark { agent, text },
                ("compacted", _) => FactKind::Compacted {
                    auto: text != "manual",
                },
                ("refused", _) => match serde_json::from_str(&text) {
                    Ok(r) => FactKind::Refused(r),
                    Err(_) => continue,
                },
                _ => continue,
            };
            out.push((slot, Fact { at, kind }));
        }
        Ok(out)
    }

    /// Adds `adds` to the slot session's totals for `day` (unix seconds of
    /// its local midnight).
    pub fn add_usage(
        &self,
        slot: SlotId,
        session_id: &str,
        day: i64,
        adds: &crate::otel::Totals,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO usage (slot, session_id, day, label, cost, input, output,
                 cache_read, cache_write, active)
             VALUES (?1, ?2, ?3,
                 (SELECT label FROM sessions WHERE slot = ?1 AND session_id = ?2),
                 ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(slot, session_id, day) DO UPDATE SET
                 cost = cost + excluded.cost, input = input + excluded.input,
                 output = output + excluded.output,
                 cache_read = cache_read + excluded.cache_read,
                 cache_write = cache_write + excluded.cache_write,
                 active = active + excluded.active,
                 label = COALESCE(label, excluded.label)",
            rusqlite::params![
                slot,
                session_id,
                day,
                adds.cost,
                adds.input as i64,
                adds.output as i64,
                adds.cache_read as i64,
                adds.cache_write as i64,
                adds.active_secs
            ],
        )?;
        Ok(())
    }

    /// Every slot session's totals for `day` and after, oldest day first.
    pub fn usage_since(&self, day: i64) -> Result<Vec<UsageRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT slot, session_id, day, label, cost, input, output, cache_read,
                 cache_write, active
             FROM usage WHERE day >= ?1 ORDER BY day, slot, session_id",
        )?;
        let rows = stmt.query_map([day], |r| {
            Ok(UsageRow {
                slot: r.get(0)?,
                session_id: r.get(1)?,
                day: r.get(2)?,
                label: r.get(3)?,
                totals: crate::otel::Totals {
                    cost: r.get(4)?,
                    input: r.get::<_, i64>(5)? as u64,
                    output: r.get::<_, i64>(6)? as u64,
                    cache_read: r.get::<_, i64>(7)? as u64,
                    cache_write: r.get::<_, i64>(8)? as u64,
                    active_secs: r.get(9)?,
                },
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Keeps `slot`'s latest Haiku summary, replacing the one before.
    pub fn set_slot_haiku(&self, slot: SlotId, summary: &Stamped) -> Result<()> {
        self.conn().execute(
            "INSERT INTO slot_haiku (slot, text, at) VALUES (?1, ?2, ?3)
             ON CONFLICT(slot) DO UPDATE SET text = excluded.text, at = excluded.at",
            rusqlite::params![slot, summary.text, summary.at],
        )?;
        Ok(())
    }

    /// Drops `slot`'s summary. True when there was one.
    pub fn clear_slot_haiku(&self, slot: SlotId) -> Result<bool> {
        let n = self
            .conn()
            .execute("DELETE FROM slot_haiku WHERE slot = ?1", [slot])?;
        Ok(n > 0)
    }

    /// Every slot's kept summary.
    pub fn slot_haikus(&self) -> Result<Vec<(SlotId, Stamped)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT slot, text, at FROM slot_haiku ORDER BY slot")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, SlotId>(0)?,
                Stamped {
                    text: r.get(1)?,
                    at: r.get(2)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Records that the user dismissed the attention row `key` as it was at
    /// `since` with `text`, replacing an earlier dismissal of the same key.
    pub fn dismiss_attention(&self, key: &str, since: i64, text: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO attention_dismissed (key, since, text) VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET since = excluded.since, text = excluded.text",
            rusqlite::params![key, since, text],
        )?;
        Ok(())
    }

    /// Every dismissal, as `(key, since, text)`.
    pub fn attention_dismissed(&self) -> Result<Vec<(String, i64, String)>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT key, since, text FROM attention_dismissed ORDER BY key")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deletes the dismissals of `keys`, rows that went away, so one that
    /// later comes back is not hidden by an old entry.
    pub fn delete_attention_dismissed(&self, keys: &[&str]) -> Result<()> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        for key in keys {
            tx.execute("DELETE FROM attention_dismissed WHERE key = ?1", [key])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every work item that has a slot, as `(key, slot)`.
    pub fn assignments(&self) -> Result<Vec<(String, SlotId)>> {
        assignments_on(&self.conn())
    }

    /// Gives `key` to `slot` at `at`, replacing any earlier owner.
    pub fn assign(&self, key: &str, slot: SlotId, at: i64) -> Result<()> {
        assign_on(&self.conn(), key, slot, at)
    }

    /// Drops the assignment for `key`, returning the slot that held it.
    pub fn release(&self, key: &str) -> Result<Option<SlotId>> {
        release_on(&self.conn(), key)
    }

    /// Appends an entry to the assignment history.
    pub fn log(
        &self,
        at: i64,
        key: &str,
        slot: Option<SlotId>,
        event: &str,
        detail: &str,
    ) -> Result<()> {
        log_on(&self.conn(), at, key, slot, event, detail)
    }

    /// Leaves a notice for a slot.
    pub fn add_notice(&self, slot: SlotId, at: i64, text: &str) -> Result<()> {
        add_notice_on(&self.conn(), slot, at, text)
    }

    /// All notices, oldest first.
    pub fn notices(&self) -> Result<Vec<Notice>> {
        notices_on(&self.conn())
    }

    /// Removes every notice for a slot.
    pub fn clear_notices(&self, slot: SlotId) -> Result<()> {
        self.conn().execute(
            "DELETE FROM notices WHERE slot = ?1",
            rusqlite::params![slot],
        )?;
        Ok(())
    }

    /// Removes a slot's notices except the session-log notices that
    /// remember their run: those clear once the logs cover it. Returns
    /// how many went.
    pub fn clear_plain_notices(&self, slot: SlotId) -> Result<usize> {
        Ok(self.conn().execute(
            "DELETE FROM notices WHERE slot = ?1 AND run_started IS NULL",
            rusqlite::params![slot],
        )?)
    }

    /// The session-log notices that remember their run, oldest first:
    /// each notice's id and run.
    pub fn run_notices(&self) -> Result<Vec<(i64, crate::session_logs::Run)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, slot, run_started, run_ended, run_worked FROM notices
             WHERE run_started IS NOT NULL AND run_ended IS NOT NULL ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                crate::session_logs::Run {
                    slot: r.get(1)?,
                    started: r.get(2)?,
                    ended: r.get(3)?,
                    worked_until: r.get(4)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Removes one notice by id. Returns whether it was there.
    pub fn delete_notice(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM notices WHERE id = ?1", rusqlite::params![id])?
            > 0)
    }

    /// Marks relays delivered at `now`.
    pub fn mark_relays_delivered(&self, ids: &[i64], now: i64) -> Result<()> {
        self.transaction(|c| table::mark_delivered_on(c, ids, now))
    }

    /// Every claim and wait, every pending relay and the `recent` most
    /// recently delivered or dropped ones, read in one transaction.
    pub fn lock_view(&self, recent: usize, flag_after_secs: i64) -> Result<LockView> {
        self.transaction(|c| {
            Ok(LockView {
                claims: table::claims_on(c)?,
                waits: table::waits_on(c)?,
                relays: table::relays_on(c, recent)?,
                flag_after_secs,
                compact_warn_pct: overseer_proto::usage::DEFAULT_COMPACT_WARN_PCT,
            })
        })
    }

    /// Adds a commit to the 2ndBrain queue, returning its id.
    pub fn queue_push(
        &self,
        at: i64,
        from: &Sender,
        paths: &[String],
        message: &str,
    ) -> Result<i64> {
        queue_push_on(&self.conn(), at, from, paths, message)
    }

    /// The oldest entry still queued.
    pub fn queue_next(&self) -> Result<Option<QueueEntry>> {
        queue_next_on(&self.conn())
    }

    /// Counts a real commit attempt for an entry; returns its attempts so far.
    pub fn queue_begin(&self, id: i64) -> Result<i64> {
        queue_begin_on(&self.conn(), id)
    }

    pub fn queue_attempts(&self, id: i64) -> Result<i64> {
        queue_attempts_on(&self.conn(), id)
    }

    /// Records where a queue entry got to. Not an attempt: see `queue_begin`.
    pub fn queue_set(
        &self,
        id: i64,
        state: QueueState,
        sha: Option<&str>,
        pushed: Option<bool>,
        error: Option<&str>,
    ) -> Result<()> {
        queue_set_on(&self.conn(), id, state, sha, pushed, error)
    }

    /// Committed entries still waiting for a push, oldest first.
    pub fn queue_unpushed(&self) -> Result<Vec<QueueEntry>> {
        queue_unpushed_on(&self.conn())
    }

    /// Every queued entry plus the `n` most recent others, newest first.
    pub fn queue_recent(&self, n: usize) -> Result<Vec<QueueEntry>> {
        queue_recent_on(&self.conn(), n)
    }

    /// Records a new pending plan, superseding the pending one. Returns the
    /// new id and the superseded id.
    pub fn add_plan(
        &self,
        plan: &Plan,
        warnings: &[String],
        now: i64,
    ) -> Result<(i64, Option<i64>)> {
        self.transaction(|c| add_plan_on(c, plan, warnings, now))
    }

    /// Up to `limit` plans: pending first, then newest first.
    pub fn plans(&self, limit: usize) -> Result<Vec<PlanRecord>> {
        plans_on(&self.conn(), limit)
    }

    /// Plan `id`, if there is one.
    pub fn plan(&self, id: i64) -> Result<Option<PlanRecord>> {
        plan_on(&self.conn(), id)
    }

    /// Stores what running an approved plan did, one line per step.
    pub fn set_plan_outcome(&self, id: i64, outcome: &[String]) -> Result<()> {
        self.conn().execute(
            "UPDATE plans SET outcome = ?2 WHERE id = ?1",
            rusqlite::params![id, serde_json::to_string(outcome)?],
        )?;
        Ok(())
    }

    /// Adds a report or state change for a slot, keeping its newest 200.
    pub fn add_report(&self, slot: SlotId, kind: ReportKind, text: &str, now: i64) -> Result<i64> {
        self.transaction(|c| {
            c.execute(
                "INSERT INTO reports (at, slot, kind, text) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![now, slot, enum_name(&kind), text],
            )?;
            let id = c.last_insert_rowid();
            c.execute(
                "DELETE FROM reports WHERE slot = ?1 AND id NOT IN
                 (SELECT id FROM reports WHERE slot = ?1 ORDER BY id DESC LIMIT ?2)",
                rusqlite::params![slot, REPORTS_PER_SLOT],
            )?;
            Ok(id)
        })
    }

    /// The newest `limit` reports and state changes, newest first.
    pub fn reports(&self, limit: usize) -> Result<Vec<Report>> {
        self.query_reports(
            "SELECT id, at, slot, kind, text FROM reports ORDER BY id DESC LIMIT ?1",
            rusqlite::params![limit as i64],
        )
    }

    /// All the reports and state changes kept for `slot` (at most 200),
    /// newest first.
    pub fn slot_reports(&self, slot: SlotId) -> Result<Vec<Report>> {
        self.query_reports(
            "SELECT id, at, slot, kind, text FROM reports WHERE slot = ?1 ORDER BY id DESC",
            rusqlite::params![slot],
        )
    }

    fn query_reports(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Report>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, |r| {
            let id: i64 = r.get(0)?;
            let kind: String = r.get(3)?;
            let Some(kind) = enum_from_name::<ReportKind>(&kind) else {
                tracing::warn!("report {id}: unknown kind {kind:?}, skipped");
                return Ok(None);
            };
            Ok(Some(Report {
                id,
                at: r.get(1)?,
                slot: r.get(2)?,
                kind,
                text: r.get(4)?,
            }))
        })?;
        let mut out = Vec::new();
        for r in rows {
            if let Some(r) = r? {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Replaces the board summary.
    pub fn set_summary(&self, text: &str, now: i64) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO board_summary (id, at, text) VALUES (1, ?1, ?2)",
            rusqlite::params![now, text],
        )?;
        Ok(())
    }

    pub fn summary(&self) -> Result<Option<Summary>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT at, text FROM board_summary WHERE id = 1")?;
        let mut rows = stmt.query_map([], |r| {
            Ok(Summary {
                at: r.get(0)?,
                text: r.get(1)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Records a status request for `slot`, `by_user` when the user asked
    /// rather than S0. When one is already pending its time is replaced and
    /// the earlier time returned; once S0 has asked, the answer stays S0's.
    pub fn ask_status(&self, slot: SlotId, now: i64, by_user: bool) -> Result<Option<i64>> {
        self.transaction(|c| {
            let prev = c
                .query_row(
                    "SELECT at FROM status_requests WHERE slot = ?1",
                    rusqlite::params![slot],
                    |r| r.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(e),
                })?;
            c.execute(
                "INSERT INTO status_requests (slot, at, by_user) VALUES (?1, ?2, ?3)
                 ON CONFLICT (slot) DO UPDATE SET at = excluded.at,
                     by_user = status_requests.by_user AND excluded.by_user",
                rusqlite::params![slot, now, by_user],
            )?;
            Ok(prev)
        })
    }

    /// Clears a pending status request: `Some(by_user)` when there was one.
    pub fn answer_status(&self, slot: SlotId) -> Result<Option<bool>> {
        self.transaction(|c| {
            let by_user = c
                .query_row(
                    "SELECT by_user FROM status_requests WHERE slot = ?1",
                    rusqlite::params![slot],
                    |r| r.get::<_, bool>(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(e),
                })?;
            c.execute(
                "DELETE FROM status_requests WHERE slot = ?1",
                rusqlite::params![slot],
            )?;
            Ok(by_user)
        })
    }

    /// Records that the user asked every running slot for a status at `now`.
    pub fn set_status_round(&self, now: i64) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO status_round (id, at) VALUES (1, ?1)",
            rusqlite::params![now],
        )?;
        Ok(())
    }

    /// When the user last asked every running slot for a status.
    pub fn status_round(&self) -> Result<Option<i64>> {
        let conn = self.conn();
        let at = conn
            .query_row("SELECT at FROM status_round WHERE id = 1", [], |r| r.get(0))
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        Ok(at)
    }

    /// Pending status requests as `(slot, asked at)`, by slot.
    pub fn status_asked(&self) -> Result<Vec<(SlotId, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT slot, at FROM status_requests ORDER BY slot")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Records a pending approval request; returns its id.
    pub fn add_approval(&self, a: &NewApproval, now: i64) -> Result<i64> {
        add_approval_on(&self.conn(), a, now)
    }

    /// Pending approval requests, oldest first. A kickoff card's In
    /// Progress move is left out: it shows on the card (#244).
    pub fn pending_approvals(&self) -> Result<Vec<Approval>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {APPROVAL_COLS} FROM approvals
             WHERE state = 'pending'
               AND id NOT IN (SELECT move_approval FROM kickoffs
                              WHERE move_approval IS NOT NULL)
             ORDER BY at, id"
        ))?;
        let rows = stmt.query_map([], approval_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Sets pending approval `id` to `state`. `None` when no pending one has
    /// that id, else the request as it was.
    pub fn decide_approval(&self, id: i64, state: &str, now: i64) -> Result<Option<Approval>> {
        self.transaction(|c| {
            let found = c
                .query_row(
                    &format!(
                        "SELECT {APPROVAL_COLS} FROM approvals
                         WHERE id = ?1 AND state = 'pending'"
                    ),
                    rusqlite::params![id],
                    approval_row,
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(e),
                })?;
            if found.is_some() {
                c.execute(
                    "UPDATE approvals SET state = ?2, decided_at = ?3 WHERE id = ?1",
                    rusqlite::params![id, state, now],
                )?;
            }
            Ok(found)
        })
    }

    /// `slot`'s passes for `tool` that a call may arm at `now`: unused, its
    /// relay delivered less than [`PASS_SECS`] ago, and not armed by a call.
    pub fn usable_passes(&self, slot: SlotId, tool: &str, now: i64) -> Result<Vec<Pass>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PASS_COLS} FROM passes p
             JOIN relays r ON r.id = p.relay
             JOIN approvals a ON a.id = p.approval
             WHERE p.slot = ?1 AND p.tool = ?2 AND p.used_at IS NULL
               AND r.delivered_at IS NOT NULL AND r.dropped_at IS NULL
               AND r.delivered_at + {PASS_SECS} > ?3
               AND p.armed_at IS NULL
             ORDER BY p.id"
        ))?;
        let rows = stmt.query_map(rusqlite::params![slot, tool, now], pass_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Arms pass `id` for the call `tool_use_id`. False when another call
    /// armed or used it first.
    pub fn arm_pass(&self, id: i64, tool_use_id: Option<&str>, now: i64) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE passes SET armed_at = ?3, armed_tool_use = ?2
             WHERE id = ?1 AND used_at IS NULL AND armed_at IS NULL",
            rusqlite::params![id, tool_use_id, now],
        )?;
        Ok(n == 1)
    }

    /// `slot`'s passes for `tool` armed in the last [`ARMED_SECS`] and not
    /// used.
    pub fn armed_passes(&self, slot: SlotId, tool: &str, now: i64) -> Result<Vec<Pass>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PASS_COLS} FROM passes p
             JOIN approvals a ON a.id = p.approval
             WHERE p.slot = ?1 AND p.tool = ?2 AND p.used_at IS NULL
               AND p.armed_at IS NOT NULL AND p.armed_at > ?3 - {ARMED_SECS}
             ORDER BY p.id"
        ))?;
        let rows = stmt.query_map(rusqlite::params![slot, tool, now], pass_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Marks `slot`'s passes armed by the call `tool_use_id` used at `now`;
    /// returns them. The call ran, whatever its outcome.
    pub fn use_pass(&self, slot: SlotId, tool_use_id: &str, now: i64) -> Result<Vec<Pass>> {
        self.transaction(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {PASS_COLS} FROM passes p
                 JOIN approvals a ON a.id = p.approval
                 WHERE p.slot = ?1 AND p.armed_tool_use = ?2 AND p.used_at IS NULL
                 ORDER BY p.id"
            ))?;
            let used = stmt
                .query_map(rusqlite::params![slot, tool_use_id], pass_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut mark = c.prepare("UPDATE passes SET used_at = ?2 WHERE id = ?1")?;
            for p in &used {
                mark.execute(rusqlite::params![p.id, now])?;
            }
            Ok(used)
        })
    }

    /// Frees `slot`'s passes armed by the call `tool_use_id`, which did not
    /// run; returns how many.
    pub fn disarm_pass(&self, slot: SlotId, tool_use_id: &str) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE passes SET armed_at = NULL, armed_tool_use = NULL
             WHERE slot = ?1 AND armed_tool_use = ?2 AND used_at IS NULL",
            rusqlite::params![slot, tool_use_id],
        )?)
    }

    /// Puts decided approval `id` back to pending.
    pub fn reopen_approval(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE approvals SET state = 'pending', decided_at = NULL WHERE id = ?1",
            rusqlite::params![id],
        )?;
        Ok(())
    }

    /// Marks `slot`'s pending approvals `dropped`; returns how many.
    pub fn drop_approvals(&self, slot: SlotId, now: i64) -> Result<usize> {
        let n = self.conn().execute(
            "UPDATE approvals SET state = 'dropped', decided_at = ?2
             WHERE slot = ?1 AND state = 'pending'",
            rusqlite::params![slot, now],
        )?;
        Ok(n)
    }

    /// Ask `id`, whatever its state.
    pub fn ask(&self, id: i64) -> Result<Option<Ask>> {
        ask_on(&self.conn(), id)
    }

    /// Open and escalated asks, oldest first.
    pub fn live_asks(&self) -> Result<Vec<Ask>> {
        live_asks_on(&self.conn())
    }

    /// The live asks, then the asks answered or settled at `since` or
    /// later, newest first.
    pub fn asks_since(&self, since: i64) -> Result<Vec<Ask>> {
        asks_where(
            &self.conn(),
            "WHERE a.state IN ('open', 'escalated')
                OR (a.state IN ('answered', 'settled') AND a.answered_at >= ?1)
             ORDER BY COALESCE(a.answered_at, a.escalated_at, a.at) DESC, a.id DESC",
            rusqlite::params![since],
        )
    }

    /// The id of `slot`'s newest answered or settled ask.
    pub fn last_decision(&self, slot: SlotId) -> Result<Option<i64>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn()
            .query_row(
                "SELECT id FROM asks WHERE slot = ?1 AND state IN ('answered', 'settled')
                 ORDER BY answered_at DESC, id DESC LIMIT 1",
                rusqlite::params![slot],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// When `slot`'s idle pickups at `since` or later were filed, oldest
    /// first.
    pub fn idle_pickups_since(&self, slot: SlotId, since: i64) -> Result<Vec<i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT at FROM asks WHERE slot = ?1 AND kind = 'idle' AND at >= ?2
             ORDER BY at, id",
        )?;
        let rows = stmt.query_map(rusqlite::params![slot, since], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// `slot`'s kickoff, if it has one.
    pub fn kickoff(&self, slot: SlotId) -> Result<Option<Kickoff>> {
        Ok(
            kickoffs_where(&self.conn(), "WHERE slot = ?1", rusqlite::params![slot])?
                .into_iter()
                .next(),
        )
    }

    /// Every kickoff, by slot.
    pub fn kickoffs(&self) -> Result<Vec<Kickoff>> {
        kickoffs_where(&self.conn(), "ORDER BY slot", [])
    }

    /// Sets `slot`'s kickoff step and its state, since `now`. False when
    /// the slot has no kickoff.
    pub fn set_kickoff_step(
        &self,
        slot: SlotId,
        step: u8,
        state: StepState,
        now: i64,
    ) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE kickoffs SET step = ?2, step_state = ?3, step_since = ?4 WHERE slot = ?1",
            rusqlite::params![slot, step, enum_name(&state), now],
        )?;
        Ok(n == 1)
    }

    /// Records the context ask filed for `slot`'s kickoff.
    pub fn set_kickoff_context(&self, slot: SlotId, ask: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE kickoffs SET context_ask = ?2 WHERE slot = ?1",
            rusqlite::params![slot, ask],
        )?;
        Ok(())
    }

    /// True when `slot` holds an approved pass it has not used: armed, or
    /// its relay not dropped and not delivered more than [`PASS_SECS`] ago.
    pub fn has_live_pass(&self, slot: SlotId, now: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM passes p JOIN relays r ON r.id = p.relay
                 WHERE p.slot = ?1 AND p.used_at IS NULL AND r.dropped_at IS NULL
                   AND (p.armed_at IS NOT NULL OR r.delivered_at IS NULL
                        OR r.delivered_at + {PASS_SECS} > ?2))"
            ),
            rusqlite::params![slot, now],
            |r| r.get(0),
        )?)
    }

    /// Approval `id`, whatever its state.
    pub fn approval(&self, id: i64) -> Result<Option<Approval>> {
        approval_on(&self.conn(), id)
    }

    /// Records the last `backup` or `sync` run as `(at, ok, detail)`.
    pub fn set_brain_run(&self, kind: &str, at: i64, ok: bool, detail: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO brain_runs (kind, at, ok, detail) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![kind, at, ok, detail],
        )?;
        Ok(())
    }

    pub fn brain_run(&self, kind: &str) -> Result<Option<(i64, bool, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT at, ok, detail FROM brain_runs WHERE kind = ?1")?;
        let mut rows = stmt.query_map(rusqlite::params![kind], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })?;
        Ok(rows.next().transpose()?)
    }

    /// When the slot's last session started and, once seen, exited.
    pub fn session_times(&self, slot: SlotId) -> Result<Option<(i64, Option<i64>)>> {
        let conn = self.conn();
        let row = conn
            .query_row(
                "SELECT started, exited FROM sessions WHERE slot = ?1",
                rusqlite::params![slot],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .ok();
        Ok(row.and_then(|(s, e)| s.map(|s| (s, e))))
    }

    /// Fixes the slot's session note path (relative to the vault).
    pub fn set_session_note(&self, slot: SlotId, rel: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET session_note = ?2 WHERE slot = ?1",
            rusqlite::params![slot, rel],
        )?;
        Ok(())
    }

    pub fn session_note(&self, slot: SlotId) -> Result<Option<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT session_note FROM sessions WHERE slot = ?1")?;
        let mut rows =
            stmt.query_map(rusqlite::params![slot], |r| r.get::<_, Option<String>>(0))?;
        Ok(rows.next().transpose()?.flatten())
    }

    /// Records a session starting in a slot, replacing whatever row the slot
    /// had (so `exited` and `exit_code` are cleared).
    pub fn record_start(&self, s: &SessionRow) -> Result<()> {
        let command = serde_json::to_string(&s.command)?;
        self.conn().execute(
            "INSERT OR REPLACE INTO sessions
                 (slot, session_id, label, cwd, command, started, exited, exit_code)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
            rusqlite::params![
                s.slot,
                s.session_id,
                s.label,
                s.cwd.to_string_lossy(),
                command,
                s.started
            ],
        )?;
        Ok(())
    }

    /// Replaces the session id for a slot, for when Claude reports the real
    /// id after the session has started.
    pub fn set_session_id(&self, slot: SlotId, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET session_id = ?2 WHERE slot = ?1",
            rusqlite::params![slot, id],
        )?;
        Ok(())
    }

    /// Marks the slot's session as exited at `at` (unix seconds).
    pub fn record_exit(&self, slot: SlotId, code: Option<i32>, at: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET exited = ?2, exit_code = ?3 WHERE slot = ?1",
            rusqlite::params![slot, at, code],
        )?;
        Ok(())
    }

    /// Sessions that started and never recorded an exit, by slot. After a
    /// daemon restart these are the ones that were running when it went down.
    pub fn live_at_shutdown(&self) -> Result<Vec<SessionRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT slot, session_id, label, cwd, command, started
             FROM sessions WHERE exited IS NULL ORDER BY slot",
        )?;
        let rows = stmt.query_map([], |r| {
            let command: Option<String> = r.get(4)?;
            let command = command
                .and_then(|c| serde_json::from_str(&c).ok())
                .unwrap_or_default();
            Ok(SessionRow {
                slot: r.get(0)?,
                session_id: r.get(1)?,
                label: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                cwd: PathBuf::from(r.get::<_, Option<String>>(3)?.unwrap_or_default()),
                command,
                started: r.get::<_, Option<i64>>(5)?.unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Makes the slot's row live again after a resume: clears the exit, sets
    /// the start to `at` (this run's), keeps the session id and the rest.
    pub fn mark_resumed(&self, slot: SlotId, at: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE sessions SET exited = NULL, exit_code = NULL, started = ?2 WHERE slot = ?1",
            rusqlite::params![slot, at],
        )?;
        Ok(())
    }

    /// The label of the slot's last session.
    pub fn session_label(&self, slot: SlotId) -> Result<Option<String>> {
        let found =
            self.conn()
                .query_row("SELECT label FROM sessions WHERE slot = ?1", [slot], |r| {
                    r.get::<_, Option<String>>(0)
                });
        match found {
            Ok(label) => Ok(label),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The work items `slot` was given, held or let go of since `since`,
    /// each once, in the order first seen.
    pub fn slot_keys_since(&self, slot: SlotId, since: i64) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT key FROM history WHERE slot = ?1 AND at >= ?2 AND key IS NOT NULL
             GROUP BY key ORDER BY MIN(at), MIN(id)",
        )?;
        let rows = stmt.query_map(rusqlite::params![slot, since], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The approvals `slot` asked for since `since`, oldest first, as
    /// (title, kind, state).
    pub fn slot_approvals_since(
        &self,
        slot: SlotId,
        since: i64,
    ) -> Result<Vec<(String, String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT title, kind, state FROM approvals WHERE slot = ?1 AND at >= ?2
             ORDER BY at, id",
        )?;
        let rows = stmt.query_map(rusqlite::params![slot, since], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(slot: SlotId, id: &str) -> SessionRow {
        SessionRow {
            slot,
            session_id: id.into(),
            label: format!("label {slot}"),
            cwd: PathBuf::from("/tmp/work"),
            command: vec!["claude".into(), "--model".into(), "opus".into()],
            started: 1_700_000_000,
        }
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("overseer-ledger-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("nested").join("ledger.db")
    }

    #[test]
    fn start_then_exit_is_not_live() {
        let l = Ledger::in_memory();
        l.record_start(&row(0, "a")).unwrap();
        l.record_exit(0, Some(0), 1_700_000_100).unwrap();
        assert!(l.live_at_shutdown().unwrap().is_empty());
    }

    #[test]
    fn start_without_exit_is_live_after_reopen() {
        let path = temp_db("reopen");
        let r = row(2, "abc");
        {
            let l = Ledger::open(&path).unwrap();
            l.record_start(&r).unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(l.live_at_shutdown().unwrap(), vec![r]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn session_id_update_replaces_the_id() {
        let l = Ledger::in_memory();
        l.record_start(&row(1, "old")).unwrap();
        l.set_session_id(1, "new").unwrap();
        assert_eq!(l.live_at_shutdown().unwrap()[0].session_id, "new");
    }

    #[test]
    fn restart_replaces_the_row() {
        let l = Ledger::in_memory();
        l.record_start(&row(3, "first")).unwrap();
        l.record_exit(3, None, 1_700_000_050).unwrap();
        l.record_start(&row(3, "second")).unwrap();
        let live = l.live_at_shutdown().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "second");
    }

    #[test]
    fn mark_resumed_makes_the_row_live_again() {
        let l = Ledger::in_memory();
        l.record_start(&row(4, "keep")).unwrap();
        l.record_exit(4, Some(1), 1_700_000_100).unwrap();
        assert!(l.live_at_shutdown().unwrap().is_empty());
        l.mark_resumed(4, 1_700_000_200).unwrap();
        let live = l.live_at_shutdown().unwrap();
        // The start is this run's, so a later Resumable card shows when the
        // session last ran, not when it first started.
        let mut want = row(4, "keep");
        want.started = 1_700_000_200;
        assert_eq!(live, vec![want]);
    }

    #[test]
    fn live_rows_are_ordered_by_slot() {
        let l = Ledger::in_memory();
        l.record_start(&row(5, "e")).unwrap();
        l.record_start(&row(1, "b")).unwrap();
        let slots: Vec<_> = l
            .live_at_shutdown()
            .unwrap()
            .iter()
            .map(|r| r.slot)
            .collect();
        assert_eq!(slots, vec![1, 5]);
    }

    fn user_version(l: &Ledger) -> i64 {
        l.conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    fn lock_tables_are_empty(l: &Ledger) {
        let v = l.lock_view(50, 3600).unwrap();
        assert!(v.claims.is_empty() && v.waits.is_empty() && v.relays.is_empty());
    }

    #[test]
    fn version_1_file_migrates_to_5() {
        let path = temp_db("migrate");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SESSIONS_SCHEMA).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
            conn.execute(
                "INSERT INTO sessions (slot, session_id, label, cwd, command, started)
                 VALUES (2, 'old-id', 'old label', '/tmp/work', '[\"claude\"]', 1700000000)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        let live = l.live_at_shutdown().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "old-id");
        assert!(l.assignments().unwrap().is_empty());
        assert!(l.notices().unwrap().is_empty());
        l.log(1, "k", None, "e", "d").unwrap();
        lock_tables_are_empty(&l);
        assert_eq!(user_version(&l), VERSION);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn version_2_file_migrates_to_5_keeping_assignments() {
        let path = temp_db("migrate-v2");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SESSIONS_SCHEMA).unwrap();
            conn.execute_batch(V2_SCHEMA).unwrap();
            conn.execute_batch("PRAGMA user_version = 2").unwrap();
            conn.execute(
                "INSERT INTO assignments (key, slot, at) VALUES ('DEMO-12', 3, 100)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO notices (slot, at, text) VALUES (3, 101, 'moved')",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.assignments().unwrap(), vec![("DEMO-12".to_string(), 3)]);
        assert_eq!(l.notices().unwrap()[0].text, "moved");
        lock_tables_are_empty(&l);
        drop(l);
        // Opening a v5 file again changes nothing.
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.assignments().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn fresh_file_is_created_at_5() {
        let path = temp_db("fresh");
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        lock_tables_are_empty(&l);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn version_3_file_migrates_to_5() {
        let path = temp_db("migrate-v3");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SESSIONS_SCHEMA).unwrap();
            conn.execute_batch(V2_SCHEMA).unwrap();
            conn.execute_batch(V3_SCHEMA).unwrap();
            conn.execute_batch("PRAGMA user_version = 3").unwrap();
            conn.execute(
                "INSERT INTO sessions (slot, session_id, label, cwd, command, started)
                 VALUES (2, 'old-id', 'lane', '/tmp/work', '[\"claude\"]', 1700000000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO claims (target, slot, kind, since, last_used)
                 VALUES ('uat/root', 2, 'claim', 10, 11)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        let live = l.live_at_shutdown().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, "old-id");
        assert_eq!(l.lock_view(50, 3600).unwrap().claims.len(), 1);
        assert!(l.queue_next().unwrap().is_none());
        assert!(l.queue_recent(10).unwrap().is_empty());
        assert_eq!(l.session_note(2).unwrap(), None);
        drop(l);
        // Opening a v5 file again changes nothing.
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.live_at_shutdown().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    fn tplan(slot: SlotId) -> Plan {
        Plan {
            summary: format!("lane {slot}"),
            slots: vec![overseer_proto::msg::PlanSlot {
                slot,
                label: String::new(),
                items: vec![],
                moves: vec![],
                targets: vec![],
                worktree: None,
                cwd: None,
                kickoff: String::new(),
                rules: vec![],
            }],
        }
    }

    /// The v4 file as the previous release wrote it.
    fn v4_file(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\nPRAGMA user_version = 4;"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (slot, session_id, label, cwd, command, started, session_note)
             VALUES (2, 'old-id', 'lane', '/tmp/work', '[\"claude\"]', 1700000000, 'Sessions/n.md')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO brain_queue (at, sender, paths, message, state)
             VALUES (5, '{\"type\":\"You\"}', '[]', 'msg', 'Queued')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v4_file_migrates_to_v5_keeping_rows() {
        let path = temp_db("migrate-v4");
        v4_file(&path);
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.live_at_shutdown().unwrap().len(), 1);
        assert_eq!(l.session_note(2).unwrap().as_deref(), Some("Sessions/n.md"));
        assert_eq!(l.queue_recent(10).unwrap().len(), 1);
        assert_eq!(l.add_plan(&tplan(3), &[], 10).unwrap(), (1, None));
        drop(l);
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.plans(10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v3_file_migrates_to_v5() {
        let path = temp_db("migrate-v3-to-5");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\nPRAGMA user_version = 3;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO claims (target, slot, kind, since, last_used)
                 VALUES ('uat/root', 2, 'claim', 10, 11)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.lock_view(50, 3600).unwrap().claims.len(), 1);
        assert_eq!(l.session_note(2).unwrap(), None);
        assert!(l.plans(10).unwrap().is_empty());
        l.set_summary("hi", 1).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn fresh_file_is_v5() {
        let path = temp_db("fresh-v5");
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert!(l.plans(10).unwrap().is_empty());
        assert!(l.reports(10).unwrap().is_empty());
        assert_eq!(l.summary().unwrap(), None);
        assert!(l.status_asked().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn second_plan_supersedes_the_pending_one() {
        let l = Ledger::in_memory();
        assert_eq!(l.add_plan(&tplan(1), &["w".into()], 10).unwrap(), (1, None));
        assert_eq!(l.add_plan(&tplan(2), &[], 20).unwrap(), (2, Some(1)));
        let plans = l.plans(10).unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!((plans[0].id, plans[0].state), (2, PlanState::Pending));
        assert_eq!((plans[1].id, plans[1].state), (1, PlanState::Superseded));
        assert_eq!(plans[1].warnings, vec!["w".to_string()]);
        assert_eq!(plans[1].decided_at, Some(20));
    }

    #[test]
    fn pending_plan_lists_first_even_when_older() {
        let l = Ledger::in_memory();
        l.add_plan(&tplan(1), &[], 10).unwrap();
        l.transaction(|c| decide_plan_on(c, 1, PlanState::Rejected, &tplan(1), false, 11))
            .unwrap();
        l.add_plan(&tplan(2), &[], 12).unwrap();
        l.transaction(|c| decide_plan_on(c, 2, PlanState::Approved, &tplan(2), false, 13))
            .unwrap();
        l.add_plan(&tplan(3), &[], 14).unwrap();
        l.transaction(|c| decide_plan_on(c, 3, PlanState::Rejected, &tplan(3), false, 15))
            .unwrap();
        let (id, _) = l.add_plan(&tplan(4), &[], 16).unwrap();
        let ids: Vec<i64> = l.plans(10).unwrap().iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![id, 3, 2, 1]);
        assert_eq!(l.plans(2).unwrap().len(), 2);
    }

    #[test]
    fn deciding_twice_runs_once() {
        let l = Ledger::in_memory();
        let (id, _) = l.add_plan(&tplan(3), &[], 10).unwrap();
        let edited = tplan(4);
        assert!(l
            .transaction(|c| decide_plan_on(c, id, PlanState::Approved, &edited, true, 11))
            .unwrap());
        assert!(!l
            .transaction(|c| decide_plan_on(c, id, PlanState::Rejected, &tplan(3), false, 12))
            .unwrap());
        assert!(!l
            .transaction(|c| decide_plan_on(c, 99, PlanState::Approved, &edited, false, 12))
            .unwrap());
        let p = &l.plans(10).unwrap()[0];
        assert_eq!(p.state, PlanState::Approved);
        assert!(p.edited);
        assert_eq!(p.plan, edited);
        assert_eq!(p.decided_at, Some(11));
        l.set_plan_outcome(id, &["S4: started in /x".into()])
            .unwrap();
        assert_eq!(l.plans(10).unwrap()[0].outcome, vec!["S4: started in /x"]);
    }

    #[test]
    fn reports_keep_200_per_slot() {
        let l = Ledger::in_memory();
        for i in 0..205 {
            l.add_report(3, ReportKind::Report, &format!("r{i}"), i)
                .unwrap();
        }
        for i in 0..3 {
            l.add_report(4, ReportKind::State, "working", 1000 + i)
                .unwrap();
        }
        let all = l.reports(1000).unwrap();
        assert_eq!(all.iter().filter(|r| r.slot == 3).count(), 200);
        assert_eq!(all.iter().filter(|r| r.slot == 4).count(), 3);
        assert_eq!(all[0].slot, 4, "newest first");
        assert!(all.iter().any(|r| r.text == "r204"));
        assert!(!all.iter().any(|r| r.text == "r4"));
        assert_eq!(l.reports(5).unwrap().len(), 5);
    }

    #[test]
    fn summary_is_replaced() {
        let l = Ledger::in_memory();
        assert_eq!(l.summary().unwrap(), None);
        l.set_summary("one", 1).unwrap();
        l.set_summary("two", 2).unwrap();
        assert_eq!(
            l.summary().unwrap(),
            Some(Summary {
                at: 2,
                text: "two".into()
            })
        );
    }

    #[test]
    fn status_ask_and_answer() {
        let l = Ledger::in_memory();
        assert_eq!(l.ask_status(3, 100, false).unwrap(), None);
        assert_eq!(l.ask_status(3, 200, false).unwrap(), Some(100));
        assert_eq!(l.status_asked().unwrap(), vec![(3, 200)]);
        assert_eq!(l.answer_status(3).unwrap(), Some(false));
        assert_eq!(l.answer_status(3).unwrap(), None);
        assert!(l.status_asked().unwrap().is_empty());
    }

    #[test]
    fn status_requests_remember_who_asked() {
        let l = Ledger::in_memory();
        l.ask_status(3, 100, true).unwrap();
        assert_eq!(l.answer_status(3).unwrap(), Some(true));
        l.ask_status(4, 100, false).unwrap();
        assert_eq!(l.answer_status(4).unwrap(), Some(false));
        assert_eq!(l.answer_status(5).unwrap(), None);
        // Once S0 has asked, the answer stays S0's whoever asks next.
        l.ask_status(6, 100, true).unwrap();
        l.ask_status(6, 110, false).unwrap();
        l.ask_status(6, 120, true).unwrap();
        assert_eq!(l.status_asked().unwrap(), vec![(6, 120)]);
        assert_eq!(l.answer_status(6).unwrap(), Some(false));
    }

    #[test]
    fn status_round_round_trips() {
        let l = Ledger::in_memory();
        assert_eq!(l.status_round().unwrap(), None);
        l.set_status_round(50).unwrap();
        assert_eq!(l.status_round().unwrap(), Some(50));
        l.set_status_round(70).unwrap();
        assert_eq!(l.status_round().unwrap(), Some(70));
    }

    #[test]
    fn session_note_is_per_slot_and_kept() {
        let l = Ledger::in_memory();
        l.record_start(&row(3, "id3")).unwrap();
        assert_eq!(l.session_note(3).unwrap(), None);
        l.set_session_note(3, "Sessions/2026/11-November/2026-11-13-s3-lane.md")
            .unwrap();
        assert_eq!(
            l.session_note(3).unwrap().as_deref(),
            Some("Sessions/2026/11-November/2026-11-13-s3-lane.md")
        );
        assert_eq!(l.session_note(4).unwrap(), None);
        // Marking the slot resumed keeps its note.
        l.mark_resumed(3, 1_700_000_300).unwrap();
        assert!(l.session_note(3).unwrap().is_some());
    }

    #[test]
    fn a_commit_records_when_it_committed_not_when_it_was_queued() {
        use overseer_proto::msg::{QueueState, Sender};
        let l = Ledger::in_memory();
        let id = l
            .queue_push(100, &Sender::You, &["a.md".into()], "m")
            .unwrap();
        let entry = |l: &Ledger| {
            l.queue_recent(10)
                .unwrap()
                .into_iter()
                .find(|e| e.id == id)
                .unwrap()
        };
        assert_eq!(entry(&l).committed_at, None);
        l.queue_set(id, QueueState::Committed, Some("abc"), None, None)
            .unwrap();
        let first = entry(&l);
        assert_eq!(first.at, 100, "the queue time stays");
        let committed = first.committed_at.expect("commit time set");
        assert!(committed > 100);
        assert_eq!(first.when(), committed);
        // The push result later keeps the commit time.
        l.conn()
            .execute(
                "UPDATE brain_queue SET committed_at = 200 WHERE id = ?1",
                rusqlite::params![id],
            )
            .unwrap();
        l.queue_set(id, QueueState::Committed, Some("abc"), Some(true), None)
            .unwrap();
        assert_eq!(entry(&l).committed_at, Some(200));
        // An entry that never committed shows its queue time.
        l.queue_set(id, QueueState::Failed, None, None, Some("boom"))
            .unwrap();
        assert_eq!((entry(&l).committed_at, entry(&l).when()), (None, 100));
    }

    #[test]
    fn queue_is_fifo_and_survives_reopen() {
        use overseer_proto::msg::{QueueState, Sender};
        let path = temp_db("queue");
        let (a, b);
        {
            let l = Ledger::open(&path).unwrap();
            a = l
                .queue_push(
                    10,
                    &Sender::Slot { slot: 3 },
                    &["a.md".to_string()],
                    "first",
                )
                .unwrap();
            b = l
                .queue_push(
                    11,
                    &Sender::You,
                    &["b.md".to_string(), "c.md".to_string()],
                    "second",
                )
                .unwrap();
            assert!(b > a);
            let next = l.queue_next().unwrap().unwrap();
            assert_eq!(next.id, a);
            assert_eq!(next.from, Sender::Slot { slot: 3 });
            assert_eq!(next.state, QueueState::Queued);
            l.queue_set(a, QueueState::Committed, Some("abc1234"), Some(true), None)
                .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        let next = l.queue_next().unwrap().unwrap();
        assert_eq!(next.id, b);
        assert_eq!(next.paths, vec!["b.md", "c.md"]);
        assert_eq!(next.message, "second");
        l.queue_set(b, QueueState::Failed, None, None, Some("boom"))
            .unwrap();
        assert!(l.queue_next().unwrap().is_none());
        let recent = l.queue_recent(10).unwrap();
        assert_eq!(recent.iter().map(|e| e.id).collect::<Vec<_>>(), vec![b, a]);
        assert_eq!(recent[0].error.as_deref(), Some("boom"));
        assert_eq!(recent[1].commit.as_deref(), Some("abc1234"));
        assert_eq!(recent[1].pushed, Some(true));
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn unpushed_lists_committed_entries_not_pushed() {
        use overseer_proto::msg::{QueueState, Sender};
        let l = Ledger::in_memory();
        let a = l.queue_push(1, &Sender::You, &[], "a").unwrap();
        let b = l.queue_push(2, &Sender::You, &[], "b").unwrap();
        let c = l.queue_push(3, &Sender::You, &[], "c").unwrap();
        l.queue_set(a, QueueState::Committed, Some("1"), Some(true), None)
            .unwrap();
        l.queue_set(
            b,
            QueueState::Committed,
            Some("2"),
            Some(false),
            Some("conflict"),
        )
        .unwrap();
        l.queue_set(c, QueueState::NothingToCommit, None, None, None)
            .unwrap();
        let un = l.queue_unpushed().unwrap();
        assert_eq!(un.iter().map(|e| e.id).collect::<Vec<_>>(), vec![b]);
    }

    #[test]
    fn attempts_count_only_real_attempts() {
        use overseer_proto::msg::{QueueState, Sender};
        let l = Ledger::in_memory();
        let a = l.queue_push(1, &Sender::You, &[], "a").unwrap();
        assert_eq!(l.queue_attempts(a).unwrap(), 0);
        l.queue_set(a, QueueState::Queued, None, None, Some("index.lock held"))
            .unwrap();
        l.queue_set(a, QueueState::Queued, None, None, None)
            .unwrap();
        assert_eq!(l.queue_attempts(a).unwrap(), 0);
        assert_eq!(l.queue_begin(a).unwrap(), 1);
        assert_eq!(l.queue_begin(a).unwrap(), 2);
        l.queue_set(a, QueueState::Committed, Some("1"), Some(true), None)
            .unwrap();
        assert_eq!(l.queue_attempts(a).unwrap(), 2);
    }

    #[test]
    fn unreadable_sender_is_skipped_not_jonathan() {
        use overseer_proto::msg::Sender;
        let l = Ledger::in_memory();
        let bad = l.queue_push(1, &Sender::You, &[], "bad").unwrap();
        let good = l
            .queue_push(2, &Sender::Slot { slot: 2 }, &[], "good")
            .unwrap();
        l.conn()
            .execute(
                "UPDATE brain_queue SET sender = 'garbage' WHERE id = ?1",
                rusqlite::params![bad],
            )
            .unwrap();
        let next = l.queue_next().unwrap().unwrap();
        assert_eq!(next.id, good);
        let ids: Vec<i64> = l.queue_recent(10).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![good]);
    }

    #[test]
    fn recent_view_is_every_queued_plus_20_others() {
        use overseer_proto::msg::{QueueState, Sender};
        let l = Ledger::in_memory();
        let first = l.queue_push(1, &Sender::You, &[], "old queued").unwrap();
        for i in 0..25 {
            let id = l.queue_push(10 + i, &Sender::You, &[], "done").unwrap();
            l.queue_set(id, QueueState::NothingToCommit, None, None, None)
                .unwrap();
        }
        let v = l.queue_recent(20).unwrap();
        assert_eq!(v.len(), 21);
        assert_eq!(v.last().unwrap().id, first);
        assert!(v.windows(2).all(|w| w[0].id > w[1].id));
    }

    #[test]
    fn brain_runs_record_backup_and_sync() {
        let l = Ledger::in_memory();
        assert_eq!(l.brain_run("backup").unwrap(), None);
        l.set_brain_run("backup", 100, true, "").unwrap();
        l.set_brain_run("backup", 200, false, "no remote").unwrap();
        assert_eq!(
            l.brain_run("backup").unwrap(),
            Some((200, false, "no remote".to_string()))
        );
        assert_eq!(l.brain_run("sync").unwrap(), None);
    }

    #[test]
    fn locks_waits_and_relays_survive_reopen() {
        use crate::locks::table::{
            claim_on, mark_delivered_on, queue_relay_on, ClaimOutcome, NewClaim, Via,
        };
        use overseer_proto::msg::{ClaimKind, RelayState, Sender};

        let path = temp_db("locks-reopen");
        let ask = |slot, via| NewClaim {
            target: "argo:uat/root",
            slot,
            kind: ClaimKind::Command,
            reason: Some("sync"),
            item: Some("DEMO-12"),
            tool_use_id: None,
            pin_revision: None,
            via,
        };
        {
            let l = Ledger::open(&path).unwrap();
            l.transaction(|c| {
                assert_eq!(claim_on(c, &ask(1, Via::Tool), 10)?, ClaimOutcome::Granted);
                claim_on(c, &ask(3, Via::Hook), 11)?;
                claim_on(c, &ask(2, Via::Tool), 12)?;
                let done = queue_relay_on(c, &Sender::You, 1, "seen", None, 13)?;
                mark_delivered_on(c, &[done], 14)?;
                queue_relay_on(c, &Sender::Slot { slot: 0 }, 2, "waiting", None, 15)?;
                Ok(())
            })
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        let v = l.lock_view(50, 600).unwrap();
        assert_eq!(v.flag_after_secs, 600);
        assert_eq!(v.claims.len(), 1);
        assert_eq!(v.claims[0].slot, 1);
        assert_eq!(v.claims[0].item.as_deref(), Some("DEMO-12"));
        let waits: Vec<_> = v.waits.iter().map(|w| (w.slot, w.at)).collect();
        assert_eq!(waits, vec![(3, 11), (2, 12)]);
        let relays: Vec<_> = v
            .relays
            .iter()
            .map(|r| (r.text.as_str(), r.state, r.from))
            .collect();
        assert_eq!(
            relays,
            vec![
                ("waiting", RelayState::Pending, Sender::Slot { slot: 0 }),
                ("seen", RelayState::Delivered, Sender::You),
            ]
        );
        assert_eq!(v.pending_for(2), 1);
        assert_eq!(v.waiting_on(3), vec!["argo:uat/root"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn assign_release_round_trip() {
        let l = Ledger::in_memory();
        l.assign("DEMO-1", 2, 10).unwrap();
        l.assign("DEMO-2", 3, 11).unwrap();
        l.assign("DEMO-1", 4, 12).unwrap();
        let mut got = l.assignments().unwrap();
        got.sort();
        assert_eq!(
            got,
            vec![("DEMO-1".to_string(), 4), ("DEMO-2".to_string(), 3)]
        );
        assert_eq!(l.release("DEMO-1").unwrap(), Some(4));
        assert_eq!(l.release("DEMO-1").unwrap(), None);
        l.log(13, "DEMO-2", Some(3), "assigned", "by hand").unwrap();
    }

    #[test]
    fn assignment_survives_reopen() {
        let path = temp_db("assign-reopen");
        {
            let l = Ledger::open(&path).unwrap();
            l.assign("DEMO-9", 5, 20).unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(l.assignments().unwrap(), vec![("DEMO-9".to_string(), 5)]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn notices_per_slot_and_clear() {
        let l = Ledger::in_memory();
        l.add_notice(1, 10, "one").unwrap();
        l.add_notice(2, 11, "two").unwrap();
        l.add_notice(1, 12, "three").unwrap();
        let all = l.notices().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].text, "one");
        l.clear_notices(1).unwrap();
        let left = l.notices().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].slot, 2);
    }

    #[test]
    fn transaction_rolls_back_on_error() {
        let l = Ledger::in_memory();
        let r: Result<()> = l.transaction(|c| {
            c.execute(
                "INSERT INTO assignments (key, slot, at) VALUES ('k', 1, 1)",
                [],
            )?;
            anyhow::bail!("nope")
        });
        assert!(r.is_err());
        assert!(l.assignments().unwrap().is_empty());
        l.transaction(|c| {
            c.execute(
                "INSERT INTO assignments (key, slot, at) VALUES ('k', 1, 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(l.assignments().unwrap().len(), 1);
    }

    #[test]
    fn work_writes_inside_a_transaction_do_not_deadlock() {
        let l = Ledger::in_memory();
        l.transaction(|c| {
            assign_on(c, "DEMO-1", 2, 1)?;
            log_on(c, 1, "DEMO-1", Some(2), "assigned", "")?;
            add_notice_on(c, 3, 1, "heads up")?;
            assert_eq!(assignments_on(c)?, vec![("DEMO-1".to_string(), 2)]);
            assert_eq!(release_on(c, "DEMO-1")?, Some(2));
            assert_eq!(notices_on(c)?.len(), 1);
            Ok(())
        })
        .unwrap();
        assert!(l.assignments().unwrap().is_empty());
        assert_eq!(l.notices().unwrap()[0].text, "heads up");
    }

    #[test]
    fn stage_records_keep_when_a_ticket_moved() {
        let l = Ledger::in_memory();
        l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::ToDo)], 100))
            .unwrap();
        l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::ToDo)], 200))
            .unwrap();
        assert_eq!(
            l.transaction(stages_on).unwrap()["DEMO-1"],
            (Stage::ToDo, 100, false)
        );
        l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::ToBeTested)], 300))
            .unwrap();
        assert_eq!(
            l.transaction(stages_on).unwrap()["DEMO-1"],
            (Stage::ToBeTested, 300, true)
        );
        // A ticket missing from one read keeps its record.
        l.transaction(|c| record_stages_on(c, &[("DEMO-2".into(), Stage::Done)], 400))
            .unwrap();
        let all = l.transaction(stages_on).unwrap();
        assert_eq!(all["DEMO-1"], (Stage::ToBeTested, 300, true));
        assert_eq!(all["DEMO-2"], (Stage::Done, 400, false));
    }

    #[test]
    fn stage_records_survive_a_reopen() {
        let path = temp_db("stages-reopen");
        {
            let l = Ledger::open(&path).unwrap();
            l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::InProgress)], 50))
                .unwrap();
            l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::ToBeTested)], 60))
                .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(
            l.transaction(stages_on).unwrap()["DEMO-1"],
            (Stage::ToBeTested, 60, true)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v6_file_keeps_its_rows_and_gains_ticket_stages() {
        let path = temp_db("migrate-v6");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\nPRAGMA user_version = 6;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO claims (target, slot, kind, since, last_used)
                 VALUES ('uat/root', 2, 'claim', 10, 11)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.lock_view(50, 3600).unwrap().claims.len(), 1);
        assert!(l.transaction(stages_on).unwrap().is_empty());
        l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::ToDo)], 5))
            .unwrap();
        assert_eq!(l.transaction(stages_on).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    fn demo_pr(repo: &str, id: u64, comments: Option<u32>) -> PullRequest {
        PullRequest {
            repo: repo.into(),
            id,
            title: format!("DEMO-{id} change"),
            branch: format!("feature/DEMO-{id}"),
            url: None,
            author: None,
            created: None,
            ticket: None,
            approvals: None,
            comments,
            build: None,
            head: None,
        }
    }

    fn rec(l: &Ledger, prs: &[PullRequest], read: &[&str], now: i64) {
        let read: Vec<String> = read.iter().map(|r| r.to_string()).collect();
        l.transaction(|c| record_prs_on(c, prs, &read, Some(&read), now))
            .unwrap();
    }

    #[test]
    fn pr_seen_active_since_moves_with_a_push_a_comment_or_a_build_only() {
        let l = Ledger::in_memory();
        let active = |l: &Ledger| l.pr_seen().unwrap()[0].active_since;
        let mut pr = demo_pr("demo-api", 1, Some(2));
        pr.head = Some("aaa".into());
        pr.build = Some(BuildState::Running);
        rec(&l, &[pr.clone()], &["demo-api"], 10);
        assert_eq!(active(&l), Some(10));
        rec(&l, &[pr.clone()], &["demo-api"], 20);
        assert_eq!(active(&l), Some(10), "nothing changed");
        // A poll that could not read them changes nothing.
        let unread = PullRequest {
            head: None,
            build: None,
            comments: None,
            ..pr.clone()
        };
        rec(&l, &[unread], &["demo-api"], 30);
        assert_eq!(active(&l), Some(10), "unread values");
        pr.build = Some(BuildState::Passed);
        rec(&l, &[pr.clone()], &["demo-api"], 40);
        assert_eq!(active(&l), Some(40), "build");
        pr.comments = Some(3);
        rec(&l, &[pr.clone()], &["demo-api"], 50);
        assert_eq!(active(&l), Some(50), "comment");
        pr.head = Some("bbb".into());
        rec(&l, &[pr.clone()], &["demo-api"], 60);
        assert_eq!(active(&l), Some(60), "push");
        // Marking comments seen is not activity.
        l.transaction(|c| mark_pr_seen_on(c, "demo-api", 1, 3))
            .unwrap();
        rec(&l, &[pr], &["demo-api"], 70);
        assert_eq!(active(&l), Some(60), "marked seen");
    }

    #[test]
    fn pr_seen_first_sighting_records_without_new_comments() {
        let l = Ledger::in_memory();
        rec(&l, &[demo_pr("demo-api", 1, Some(5))], &["demo-api"], 10);
        let rows = l.pr_seen().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].comments, Some(5));
        assert_eq!(rows[0].comments_since, None);
    }

    #[test]
    fn pr_seen_first_count_after_an_uncounted_sighting_is_the_baseline() {
        let l = Ledger::in_memory();
        // First seen by a poll that reads no counts, as `pr_command` does.
        rec(&l, &[demo_pr("demo-api", 1, None)], &["demo-api"], 5);
        assert_eq!(l.pr_seen().unwrap()[0].comments, None);
        rec(&l, &[demo_pr("demo-api", 1, Some(5))], &["demo-api"], 10);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(5), None));
        rec(&l, &[demo_pr("demo-api", 1, Some(6))], &["demo-api"], 20);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(5), Some(20)));
    }

    #[test]
    fn pr_seen_new_comments_keep_their_first_time() {
        let l = Ledger::in_memory();
        rec(&l, &[demo_pr("demo-api", 1, Some(5))], &["demo-api"], 5);
        rec(&l, &[demo_pr("demo-api", 1, Some(7))], &["demo-api"], 10);
        rec(&l, &[demo_pr("demo-api", 1, Some(8))], &["demo-api"], 20);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(5), Some(10)));
        rec(&l, &[demo_pr("demo-api", 1, None)], &["demo-api"], 30);
        assert_eq!(l.pr_seen().unwrap()[0].comments_since, Some(10));
    }

    #[test]
    fn pr_seen_mark_clears_and_fewer_comments_lower_the_count() {
        let l = Ledger::in_memory();
        rec(&l, &[demo_pr("demo-api", 1, Some(5))], &["demo-api"], 5);
        rec(&l, &[demo_pr("demo-api", 1, Some(8))], &["demo-api"], 10);
        l.transaction(|c| mark_pr_seen_on(c, "demo-api", 1, 8))
            .unwrap();
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(8), None));
        rec(&l, &[demo_pr("demo-api", 1, Some(6))], &["demo-api"], 20);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(6), None));
    }

    #[test]
    fn pr_seen_failed_build_and_changes_since() {
        let l = Ledger::in_memory();
        let mut pr = demo_pr("demo-api", 1, Some(0));
        pr.build = Some(BuildState::Failed);
        pr.approvals = Some(overseer_proto::msg::Approvals {
            changes_requested: true,
            ..Default::default()
        });
        rec(&l, &[pr.clone()], &["demo-api"], 10);
        rec(&l, &[pr.clone()], &["demo-api"], 20);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!(
            (row.build_failed_since, row.changes_since),
            (Some(10), Some(10))
        );
        pr.build = Some(BuildState::Passed);
        pr.approvals = Some(overseer_proto::msg::Approvals::default());
        rec(&l, &[pr], &["demo-api"], 30);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.build_failed_since, row.changes_since), (None, None));
    }

    #[test]
    fn pr_seen_unknown_build_and_approvals_keep_their_since() {
        let l = Ledger::in_memory();
        let mut pr = demo_pr("demo-api", 1, Some(0));
        pr.build = Some(BuildState::Failed);
        pr.approvals = Some(overseer_proto::msg::Approvals {
            changes_requested: true,
            ..Default::default()
        });
        rec(&l, &[pr.clone()], &["demo-api"], 10);
        // A poll that could not read the build or the approvals.
        pr.build = None;
        pr.approvals = None;
        rec(&l, &[pr.clone()], &["demo-api"], 20);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!(
            (row.build_failed_since, row.changes_since),
            (Some(10), Some(10))
        );
        pr.build = Some(BuildState::Passed);
        pr.approvals = Some(overseer_proto::msg::Approvals::default());
        rec(&l, &[pr], &["demo-api"], 30);
        let row = &l.pr_seen().unwrap()[0];
        assert_eq!((row.build_failed_since, row.changes_since), (None, None));
    }

    #[test]
    fn pr_seen_rows_go_only_for_repos_that_were_read() {
        let l = Ledger::in_memory();
        let both = ["demo-api".to_string(), "demo-web".to_string()];
        let prs = [
            demo_pr("demo-api", 7, Some(1)),
            demo_pr("demo-web", 3, Some(1)),
        ];
        l.transaction(|c| record_prs_on(c, &prs, &both, Some(&both), 10))
            .unwrap();
        // demo-api read without PR 7; demo-web's read failed.
        let read = ["demo-api".to_string()];
        l.transaction(|c| record_prs_on(c, &[], &read, Some(&both), 20))
            .unwrap();
        let rows = l.pr_seen().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo, "demo-web");
        // demo-web is no longer a target at all.
        l.transaction(|c| record_prs_on(c, &[], &read, Some(&read), 30))
            .unwrap();
        assert!(l.pr_seen().unwrap().is_empty());
    }

    #[test]
    fn pr_seen_keeps_unlisted_repos_when_targets_are_unknown() {
        let l = Ledger::in_memory();
        let read = ["demo-api".to_string()];
        let prs = [demo_pr("demo-ws", 3, Some(4))];
        l.transaction(|c| record_prs_on(c, &prs, &["demo-ws".to_string()], None, 10))
            .unwrap();
        l.transaction(|c| record_prs_on(c, &[], &read, None, 20))
            .unwrap();
        assert_eq!(l.pr_seen().unwrap().len(), 1);
    }

    #[test]
    fn a_v9_file_upgrades_to_v10() {
        let path = temp_db("migrate-v10");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\nPRAGMA user_version = 9;"
            ))
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert!(l.pr_seen().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v10_ledger_upgrades_to_v11_keeping_pr_seen() {
        let path = temp_db("migrate-v11");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\nPRAGMA user_version = 10;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO pr_seen (repo, id, comments, at) VALUES ('demo-api', 7, 3, 100)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        let rows = l.pr_seen().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 7);
        assert!(l.open_stretches().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v11_ledger_upgrades_to_v12() {
        let path = temp_db("migrate-v12");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\nPRAGMA user_version = 11;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO stretches (slot, session, first, last) VALUES (2, 'demo-a', 10, 20)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.open_stretches().unwrap().len(), 1);
        assert_eq!(l.transcript(2).unwrap(), None);
        let first = Path::new("/tmp/demo/one.jsonl");
        l.put_transcript(2, "demo-a", first).unwrap();
        assert_eq!(
            l.transcript(2).unwrap(),
            Some(("demo-a".to_string(), first.to_path_buf()))
        );
        // An upsert: the next session replaces the row.
        let second = Path::new("/tmp/demo/two.jsonl");
        l.put_transcript(2, "demo-b", second).unwrap();
        assert_eq!(
            l.transcript(2).unwrap(),
            Some(("demo-b".to_string(), second.to_path_buf()))
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn slot_reports_are_one_slots_newest_first() {
        let l = Ledger::in_memory();
        l.add_report(3, ReportKind::State, "started", 10).unwrap();
        l.add_report(4, ReportKind::Report, "other slot", 11)
            .unwrap();
        l.add_report(3, ReportKind::Report, "doing a", 12).unwrap();
        let rows = l.slot_reports(3).unwrap();
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["doing a", "started"]);
        assert!(l.slot_reports(5).unwrap().is_empty());
    }

    #[test]
    fn slot_seen_round_trips_and_migrates() {
        let path = temp_db("migrate-v15");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\n{V13_SCHEMA};\n{V14_SCHEMA};\nPRAGMA user_version = 14;"
            ))
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.slot_seen(3).unwrap(), None);
        l.set_slot_seen(3, 100).unwrap();
        assert_eq!(l.slot_seen(3).unwrap(), Some(100));
        l.set_slot_seen(3, 250).unwrap();
        assert_eq!(l.slot_seen(3).unwrap(), Some(250));
        assert_eq!(l.slot_seen(4).unwrap(), None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_compaction_is_kept_with_its_trigger() {
        use crate::reentry::facts::{Fact, FactKind};
        let l = Ledger::in_memory();
        let at = |at, auto| Fact {
            at,
            kind: FactKind::Compacted { auto },
        };
        l.put_slot_fact(2, &at(100, true), 10).unwrap();
        l.put_slot_fact(2, &at(200, false), 10).unwrap();
        assert_eq!(
            l.slot_facts().unwrap(),
            [(2, at(100, true)), (2, at(200, false))]
        );
    }

    #[test]
    fn a_refused_call_is_kept_whole() {
        use crate::reentry::facts::{Fact, FactKind, Refusal};
        let l = Ledger::in_memory();
        let fact = Fact {
            at: 100,
            kind: FactKind::Refused(Refusal {
                tool: "Bash".into(),
                line: "git push --force".into(),
                by: overseer_proto::RefusedBy::AutoMode,
                reason: Some("Force push.".into()),
                id: Some("tu-1".into()),
            }),
        };
        l.put_slot_fact(2, &fact, 10).unwrap();
        assert_eq!(l.slot_facts().unwrap(), [(2, fact)]);
    }

    #[test]
    fn slot_facts_keep_the_newest_per_slot_oldest_first() {
        use crate::reentry::facts::{Fact, FactKind};
        let l = Ledger::in_memory();
        let edit = |at, p: &str| Fact {
            at,
            kind: FactKind::Edited(p.into()),
        };
        l.put_slot_fact(3, &edit(100, "a.rs"), 2).unwrap();
        l.put_slot_fact(4, &edit(101, "other.rs"), 2).unwrap();
        l.put_slot_fact(
            3,
            &Fact {
                at: 102,
                kind: FactKind::Ran("cargo test".into()),
            },
            2,
        )
        .unwrap();
        let said = Fact {
            at: 103,
            kind: FactKind::Remark {
                agent: "reviewer".into(),
                text: "Looks fine.".into(),
            },
        };
        l.put_slot_fact(3, &said, 2).unwrap();
        let facts = l.slot_facts().unwrap();
        let slot3: Vec<&Fact> = facts
            .iter()
            .filter(|(s, _)| *s == 3)
            .map(|(_, f)| f)
            .collect();
        assert_eq!(
            slot3,
            [
                &Fact {
                    at: 102,
                    kind: FactKind::Ran("cargo test".into())
                },
                &said
            ],
            "the oldest past the cap is dropped"
        );
        assert_eq!(facts.iter().filter(|(s, _)| *s == 4).count(), 1);
    }

    #[test]
    fn a_v15_ledger_keeps_its_rows_and_gains_the_card_tables() {
        let path = temp_db("migrate-v16");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\n{V13_SCHEMA};\n{V14_SCHEMA};\n{V15_SCHEMA};\nINSERT INTO slot_seen (slot, at) VALUES (3, 100);\nPRAGMA user_version = 15;"
            ))
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.slot_seen(3).unwrap(), Some(100));
        assert!(l.slot_facts().unwrap().is_empty());
        assert!(l.slot_haikus().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_v17_ledger_keeps_its_rows_and_gains_approvals() {
        let path = temp_db("migrate-v18");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\n{V13_SCHEMA};\n{V14_SCHEMA};\n{V15_SCHEMA};\n{V16_SCHEMA};\n{V17_SCHEMA};\nINSERT INTO slot_seen (slot, at) VALUES (3, 100);\nPRAGMA user_version = 17;"
            ))
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.slot_seen(3).unwrap(), Some(100));
        assert!(l.pending_approvals().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    fn ask<'a>(slot: SlotId, title: &'a str, kind: &'a str, draft: &'a str) -> NewApproval<'a> {
        NewApproval {
            slot,
            title,
            kind,
            draft,
            target: "",
            notify: "",
            commands: &[],
        }
    }

    #[test]
    fn approvals_are_listed_decided_and_dropped() {
        let l = Ledger::in_memory();
        let a = l
            .add_approval(&ask(3, "comment on DEMO-12", "comment", "Fixed."), 200)
            .unwrap();
        let b = l
            .add_approval(&ask(4, "merge demo-api", "merge", "Merge it."), 100)
            .unwrap();
        let c = l
            .add_approval(&ask(3, "deploy", "write", "Deploy."), 300)
            .unwrap();
        let ids: Vec<i64> = l
            .pending_approvals()
            .unwrap()
            .iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec![b, a, c], "oldest first");
        let decided = l.decide_approval(a, "approved", 400).unwrap().unwrap();
        assert_eq!(decided.title, "comment on DEMO-12");
        assert!(
            l.decide_approval(a, "skipped", 410).unwrap().is_none(),
            "once only"
        );
        assert!(l.decide_approval(99, "skipped", 410).unwrap().is_none());
        assert_eq!(l.drop_approvals(3, 500).unwrap(), 1);
        assert_eq!(l.drop_approvals(3, 500).unwrap(), 0);
        let ids: Vec<i64> = l
            .pending_approvals()
            .unwrap()
            .iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(ids, vec![b]);
    }

    #[test]
    fn approvals_keep_target_notify_and_commands() {
        let l = Ledger::in_memory();
        let commands = vec![
            "acli jira workitem comment create --key DEMO-12 --body-file {text_file}".to_string(),
            "acli jira workitem transition --key DEMO-12 --status Done".to_string(),
        ];
        l.add_approval(
            &NewApproval {
                target: "DEMO-12 comment",
                notify: "watchers of DEMO-12",
                commands: &commands,
                ..ask(3, "comment on DEMO-12", "comment", "Fixed.")
            },
            200,
        )
        .unwrap();
        let got = &l.pending_approvals().unwrap()[0];
        assert_eq!(got.target, "DEMO-12 comment");
        assert_eq!(got.notify, "watchers of DEMO-12");
        assert_eq!(got.commands, commands);
    }

    #[test]
    fn v21_gives_old_approvals_empty_fields() {
        let path = temp_db("migrate-v21");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\n{V13_SCHEMA};\n{V14_SCHEMA};\n{V15_SCHEMA};\n{V16_SCHEMA};\n{V17_SCHEMA};\n{V18_SCHEMA};\n{V19_SCHEMA};\n{V20_SCHEMA};\nINSERT INTO approvals (slot, title, kind, draft, at) VALUES (3, 'comment', 'write', 'Fixed.', 100);\nPRAGMA user_version = 20;"
            ))
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        let old = &l.pending_approvals().unwrap()[0];
        assert_eq!(old.title, "comment");
        assert_eq!(old.target, "");
        assert_eq!(old.notify, "");
        assert!(old.commands.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v22_keeps_old_rows() {
        let path = temp_db("migrate-v22");
        {
            let l = Ledger::open(&path).unwrap();
            approved_pass(&l, "demo-api merge");
            l.conn()
                .execute_batch("DROP TABLE asks; DROP TABLE kickoffs; PRAGMA user_version = 21;")
                .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.pending_approvals().unwrap().len(), 1);
        let passes: i64 = l
            .conn()
            .query_row("SELECT COUNT(*) FROM passes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(passes, 1);
        assert!(l.live_asks().unwrap().is_empty());
        assert!(l.kickoffs().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    fn new_ask(slot: SlotId, kind: AskKind, by_daemon: bool) -> NewAsk<'static> {
        NewAsk {
            slot,
            item: Some("DEMO-12"),
            kind,
            question: "Which retry?",
            blocking: !by_daemon,
            by_daemon,
        }
    }

    fn add(l: &Ledger, a: &NewAsk, now: i64) -> i64 {
        l.transaction(|c| add_ask_on(c, a, now)).unwrap()
    }

    #[test]
    fn an_ask_moves_once() {
        let l = Ledger::in_memory();
        let id = add(&l, &new_ask(3, AskKind::Approach, false), 10);
        let answer = |now| {
            l.transaction(|c| {
                answer_ask_on(
                    c,
                    id,
                    "Use backoff.",
                    "ticket description",
                    AnsweredBy::S0,
                    AskState::Answered,
                    None,
                    now,
                )
            })
            .unwrap()
        };
        assert!(answer(20));
        assert!(!answer(30), "once only");
        let got = &l.asks_since(0).unwrap()[0];
        assert_eq!(got.state, AskState::Answered);
        assert_eq!(got.answer.as_deref(), Some("Use backoff."));
        assert_eq!(got.source.as_deref(), Some("ticket description"));
        assert_eq!(got.answered_by, Some(AnsweredBy::S0));
        assert_eq!(got.answered_at, Some(20));
        assert!(l.live_asks().unwrap().is_empty());
        assert_eq!(l.last_decision(3).unwrap(), Some(id));
        assert!(l.asks_since(21).unwrap().is_empty());
    }

    #[test]
    fn slot_ask_ignores_daemon_asks() {
        let l = Ledger::in_memory();
        let id = add(&l, &new_ask(3, AskKind::Context, true), 10);
        let (own, any) = l
            .transaction(|c| Ok((slot_ask_on(c, 3)?, any_open_ask_on(c, 3)?)))
            .unwrap();
        assert_eq!(own, None);
        assert_eq!(any, Some(id));
        let ask = l.ask(id).unwrap().unwrap();
        assert!(ask.by_daemon && !ask.blocking);
        assert_eq!(ask.kind, AskKind::Context);
    }

    #[test]
    fn escalate_then_point_reopens() {
        let l = Ledger::in_memory();
        let id = add(&l, &new_ask(3, AskKind::Next, false), 10);
        let checked = vec!["ticket description".to_string()];
        let e = Escalation {
            need: "a retry policy",
            checked: &checked,
            default: Some("Use backoff."),
            why: EscalatedWhy::S0,
        };
        assert!(l.transaction(|c| escalate_ask_on(c, id, &e, 20)).unwrap());
        assert!(!l.transaction(|c| escalate_ask_on(c, id, &e, 25)).unwrap());
        let a = l.ask(id).unwrap().unwrap();
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.checked, checked);
        assert_eq!(a.escalated_why, Some(EscalatedWhy::S0));
        let reply = AskReply::Pointer {
            text: "the 2pm call notes".into(),
        };
        assert!(l.transaction(|c| point_ask_on(c, id, &reply, 40)).unwrap());
        let a = l.ask(id).unwrap().unwrap();
        assert_eq!(a.state, AskState::Open);
        assert!(a.pointed);
        assert_eq!(a.round_at, 40);
        assert_eq!(a.reply, Some(reply));
        assert_eq!(a.default_answer.as_deref(), Some("Use backoff."));
        // A second escalation without a default keeps the first one's.
        let again = Escalation {
            default: None,
            why: EscalatedWhy::Timeout,
            ..e
        };
        assert!(l
            .transaction(|c| escalate_ask_on(c, id, &again, 50))
            .unwrap());
        let a = l.ask(id).unwrap().unwrap();
        assert_eq!(a.default_answer.as_deref(), Some("Use backoff."));
        assert_eq!(a.escalated_why, Some(EscalatedWhy::Timeout));
    }

    #[test]
    fn delivered_at_follows_the_current_relay() {
        let l = Ledger::in_memory();
        let id = add(&l, &new_ask(3, AskKind::Next, false), 10);
        let relay = |now| {
            l.transaction(|c| {
                table::queue_kind_on(
                    c,
                    &Sender::Overseer,
                    0,
                    "S3 asks",
                    None,
                    &overseer_proto::msg::RelayKind::Note,
                    now,
                )
            })
            .unwrap()
        };
        let first = relay(10);
        l.transaction(|c| set_ask_relay_on(c, id, first, 10))
            .unwrap();
        assert_eq!(l.ask(id).unwrap().unwrap().delivered_at, None);
        l.mark_relays_delivered(&[first], 50).unwrap();
        assert_eq!(l.ask(id).unwrap().unwrap().delivered_at, Some(50));
        let second = relay(90);
        l.transaction(|c| set_ask_relay_on(c, id, second, 90))
            .unwrap();
        let a = l.ask(id).unwrap().unwrap();
        assert_eq!((a.delivered_at, a.round_at), (None, 90));
        l.mark_relays_delivered(&[second], 95).unwrap();
        assert_eq!(l.ask(id).unwrap().unwrap().delivered_at, Some(95));
    }

    #[test]
    fn default_is_kept_only_when_none() {
        let l = Ledger::in_memory();
        let id = add(&l, &new_ask(3, AskKind::Next, false), 10);
        assert!(l
            .transaction(|c| set_ask_default_on(c, id, "first"))
            .unwrap());
        assert!(!l
            .transaction(|c| set_ask_default_on(c, id, "second"))
            .unwrap());
        assert_eq!(
            l.ask(id).unwrap().unwrap().default_answer.as_deref(),
            Some("first")
        );
    }

    #[test]
    fn withdraw_and_overrule() {
        let l = Ledger::in_memory();
        let ctx = add(&l, &new_ask(3, AskKind::Context, true), 10);
        let own = add(&l, &new_ask(3, AskKind::Next, false), 11);
        let other = add(&l, &new_ask(4, AskKind::Next, false), 12);
        let w = l
            .transaction(|c| withdraw_asks_on(c, 3, Some(&[AskKind::Context]), 20))
            .unwrap();
        assert_eq!(w, vec![ctx]);
        let w = l.transaction(|c| withdraw_asks_on(c, 3, None, 20)).unwrap();
        assert_eq!(w, vec![own]);
        assert_eq!(l.live_asks().unwrap()[0].id, other);
        assert!(!l
            .transaction(|c| overrule_ask_on(c, other, "no", 30))
            .unwrap());
        l.transaction(|c| {
            answer_ask_on(
                c,
                other,
                "a",
                "s",
                AnsweredBy::S0,
                AskState::Answered,
                None,
                30,
            )
        })
        .unwrap();
        assert!(l
            .transaction(|c| overrule_ask_on(c, other, "Use jitter too.", 40))
            .unwrap());
        assert!(!l
            .transaction(|c| overrule_ask_on(c, other, "again", 41))
            .unwrap());
        let a = l.ask(other).unwrap().unwrap();
        assert_eq!(a.answer.as_deref(), Some("a"));
        assert_eq!(a.overrule.as_deref(), Some("Use jitter too."));
        assert_eq!(a.overruled_at, Some(40));
    }

    #[test]
    fn idle_pickups_are_listed_by_time() {
        let l = Ledger::in_memory();
        add(&l, &new_ask(3, AskKind::Idle, true), 100);
        add(&l, &new_ask(3, AskKind::Next, false), 150);
        add(&l, &new_ask(3, AskKind::Idle, true), 200);
        add(&l, &new_ask(4, AskKind::Idle, true), 200);
        assert_eq!(l.idle_pickups_since(3, 0).unwrap(), vec![100, 200]);
        assert_eq!(l.idle_pickups_since(3, 150).unwrap(), vec![200]);
    }

    fn kickoff_for<'a>(item: &'a str, items: &'a [String]) -> NewKickoff<'a> {
        NewKickoff {
            slot: 3,
            item,
            items,
            bead: false,
            branch: "demo-12-fix-timeout",
            repo: Some(Path::new("/r/demo-api")),
            path: Some(Path::new("/w/demo-api-demo-12-fix-timeout")),
        }
    }

    #[test]
    fn a_kickoff_is_one_row_per_slot() {
        let l = Ledger::in_memory();
        let items = vec!["DEMO-12".to_string()];
        l.transaction(|c| start_kickoff_on(c, &kickoff_for("DEMO-12", &items), 10))
            .unwrap();
        let items = vec!["DEMO-13".to_string()];
        l.transaction(|c| start_kickoff_on(c, &kickoff_for("DEMO-13", &items), 20))
            .unwrap();
        let all = l.kickoffs().unwrap();
        assert_eq!(all.len(), 1);
        let k = &all[0];
        assert_eq!(k.item, "DEMO-13");
        assert_eq!(k.items, items);
        assert_eq!((k.step, k.step_state), (1, StepState::Doing));
        assert_eq!(k.state, KickoffState::Running);
        assert_eq!((k.started_at, k.step_since), (20, 20));
        assert_eq!(
            k.path.as_deref(),
            Some(Path::new("/w/demo-api-demo-12-fix-timeout"))
        );
        assert!(l.set_kickoff_step(3, 3, StepState::Done, 70).unwrap());
        assert!(!l.set_kickoff_step(4, 3, StepState::Done, 70).unwrap());
        let k = l.kickoff(3).unwrap().unwrap();
        assert_eq!(
            (k.step, k.step_state, k.step_since),
            (3, StepState::Done, 70)
        );
        l.set_kickoff_context(3, 9).unwrap();
        assert_eq!(l.kickoff(3).unwrap().unwrap().context_ask, Some(9));
    }

    #[test]
    fn a_go_request_and_the_decision_are_kept() {
        let l = Ledger::in_memory();
        let items = vec!["DEMO-12".to_string()];
        l.transaction(|c| start_kickoff_on(c, &kickoff_for("DEMO-12", &items), 10))
            .unwrap();
        let commands = vec!["acli jira workitem view DEMO-12".to_string()];
        let approval = l
            .add_approval(
                &NewApproval {
                    commands: &commands,
                    ..ask(3, "Move DEMO-12 to In Progress", "kickoff", "Picked up.")
                },
                20,
            )
            .unwrap();
        let checks = vec![DoneCheck {
            command: "cargo test retry".into(),
            passes: "all pass".into(),
            criterion: "criterion 1".into(),
        }];
        let g = GoRequest {
            plan: "Add backoff",
            checks: &checks,
            approvals: &[],
            targets: &["repo:demo-api:main".to_string()],
            split: None,
        };
        assert!(l
            .transaction(|c| set_kickoff_go_request_on(c, 3, &g, Some(approval), 30))
            .unwrap());
        let k = l.kickoff(3).unwrap().unwrap();
        assert_eq!((k.step, k.state), (8, KickoffState::WaitingGo));
        assert_eq!(k.checks, checks);
        assert_eq!(k.move_approval.unwrap().commands, commands);
        assert!(l
            .transaction(|c| set_kickoff_state_on(c, 3, KickoffState::Steered, None, 40))
            .unwrap());
        let k = l.kickoff(3).unwrap().unwrap();
        assert_eq!(
            (k.state, k.step, k.step_state),
            (KickoffState::Steered, 8, StepState::Doing)
        );
        l.transaction(|c| {
            set_kickoff_state_on(c, 3, KickoffState::Go, Some("demo-12-fix-timeout-2"), 50)
        })
        .unwrap();
        let k = l.kickoff(3).unwrap().unwrap();
        assert_eq!(k.branch, "demo-12-fix-timeout-2");
        assert_eq!(k.decided_at, Some(50));
    }

    #[test]
    fn kickoff_approvals_stay_off_the_list() {
        let l = Ledger::in_memory();
        let id = l
            .add_approval(
                &ask(3, "Move DEMO-12 to In Progress", "kickoff", "Picked up."),
                20,
            )
            .unwrap();
        // Only the approval a kickoff card holds is left out, not every
        // approval that happens to be of kind kickoff.
        assert_eq!(l.pending_approvals().unwrap()[0].id, id);
        let items = vec!["DEMO-12".to_string()];
        let g = GoRequest {
            plan: "Add backoff",
            checks: &[],
            approvals: &[],
            targets: &[],
            split: None,
        };
        l.transaction(|c| {
            start_kickoff_on(c, &kickoff_for("DEMO-12", &items), 10)?;
            set_kickoff_go_request_on(c, 3, &g, Some(id), 30)
        })
        .unwrap();
        assert!(l.pending_approvals().unwrap().is_empty());
        assert_eq!(l.approval(id).unwrap().unwrap().kind, "kickoff");
        assert_eq!(l.approval(99).unwrap(), None);
    }

    /// Approval `id` for slot 3 with one Bash pass, waiting on a relay to
    /// slot 3; returns `(approval, relay, pass)`.
    fn approved_pass(l: &Ledger, target: &str) -> (i64, i64, i64) {
        let a = l
            .add_approval(
                &NewApproval {
                    target,
                    ..ask(3, "comment on DEMO-12", "comment", "Fixed.")
                },
                50,
            )
            .unwrap();
        let relay = l
            .transaction(|c| {
                let relay = table::queue_kind_on(
                    c,
                    &Sender::You,
                    3,
                    "Approved",
                    None,
                    &overseer_proto::msg::RelayKind::Note,
                    60,
                )?;
                add_passes_on(c, a, 3, relay, &[("Bash".into(), "bb pr merge 4".into())])?;
                Ok(relay)
            })
            .unwrap();
        let pass = l.conn().last_insert_rowid();
        (a, relay, pass)
    }

    #[test]
    fn a_pass_is_usable_only_after_delivery_and_for_15_minutes() {
        let l = Ledger::in_memory();
        let (_, relay, _) = approved_pass(&l, "demo-api merge");
        assert!(l.usable_passes(3, "Bash", 100).unwrap().is_empty());
        l.mark_relays_delivered(&[relay], 100).unwrap();
        let got = l.usable_passes(3, "Bash", 100).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].command, "bb pr merge 4");
        assert_eq!(got[0].label, "demo-api merge");
        assert_eq!(l.usable_passes(3, "Bash", 999).unwrap().len(), 1);
        assert!(l.usable_passes(3, "Bash", 1000).unwrap().is_empty());
        assert!(l.usable_passes(4, "Bash", 100).unwrap().is_empty());
        assert!(l
            .usable_passes(3, "mcp__demo_slack__slack_send_message", 100)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_dropped_relay_never_gives_a_pass() {
        let l = Ledger::in_memory();
        let (_, relay, _) = approved_pass(&l, "");
        l.transaction(|c| table::drop_relay_on(c, relay, None, "session ended", 70).map(|_| ()))
            .unwrap();
        for now in [70, 100, 500, 5000] {
            assert!(l.usable_passes(3, "Bash", now).unwrap().is_empty());
        }
    }

    #[test]
    fn arming_uses_and_freeing() {
        let l = Ledger::in_memory();
        let (_, relay, pass) = approved_pass(&l, "");
        l.mark_relays_delivered(&[relay], 100).unwrap();
        assert!(l.arm_pass(pass, Some("t1"), 200).unwrap());
        assert!(!l.arm_pass(pass, Some("t2"), 210).unwrap());
        assert!(l.usable_passes(3, "Bash", 210).unwrap().is_empty());
        assert_eq!(l.armed_passes(3, "Bash", 210).unwrap().len(), 1);
        assert_eq!(l.disarm_pass(3, "t1").unwrap(), 1);
        assert_eq!(l.usable_passes(3, "Bash", 210).unwrap().len(), 1);
        assert!(l.arm_pass(pass, Some("t1"), 215).unwrap());
        let used = l.use_pass(3, "t1", 220).unwrap();
        assert_eq!(used.len(), 1);
        assert_eq!(
            used[0].label, "comment on DEMO-12",
            "the title without a target"
        );
        for now in [230, 400] {
            assert!(l.usable_passes(3, "Bash", now).unwrap().is_empty());
            assert!(l.armed_passes(3, "Bash", now).unwrap().is_empty());
        }
        assert!(l.use_pass(3, "t1", 240).unwrap().is_empty(), "once only");
    }

    #[test]
    fn an_armed_pass_stays_armed_until_used_or_freed() {
        let l = Ledger::in_memory();
        let (_, relay, pass) = approved_pass(&l, "");
        l.mark_relays_delivered(&[relay], 100).unwrap();
        assert!(l.arm_pass(pass, Some("t1"), 200).unwrap());
        // Its call may still be running: no new call may arm it.
        for now in [260, 900] {
            assert!(l.usable_passes(3, "Bash", now).unwrap().is_empty());
            assert!(!l.arm_pass(pass, Some("t2"), now).unwrap());
        }
        // The prompt is answered only right after the guard armed it.
        assert!(l.armed_passes(3, "Bash", 260).unwrap().is_empty());
        assert_eq!(l.use_pass(3, "t1", 900).unwrap().len(), 1, "a late end");
    }

    #[test]
    fn slot_haiku_is_replaced_and_cleared() {
        let l = Ledger::in_memory();
        let at = |text: &str, at| Stamped {
            text: text.into(),
            at,
        };
        l.set_slot_haiku(3, &at("First.", 100)).unwrap();
        l.set_slot_haiku(3, &at("Second.", 120)).unwrap();
        l.set_slot_haiku(4, &at("Other.", 110)).unwrap();
        assert!(l.clear_slot_haiku(4).unwrap());
        assert!(!l.clear_slot_haiku(4).unwrap());
        assert_eq!(l.slot_haikus().unwrap(), [(3, at("Second.", 120))]);
    }

    #[test]
    fn v13_ledger_upgrades_to_v14_and_starts_pr_activity_on_the_next_poll() {
        let path = temp_db("migrate-v14");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\n{V13_SCHEMA};\nPRAGMA user_version = 13;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO pr_seen (repo, id, comments, at) VALUES ('demo-api', 1, 2, 5)",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        let rows = l.pr_seen().unwrap();
        assert_eq!((rows[0].comments, rows[0].active_since), (Some(2), None));
        rec(&l, &[demo_pr("demo-api", 1, Some(2))], &["demo-api"], 50);
        assert_eq!(l.pr_seen().unwrap()[0].active_since, Some(50));
    }

    #[test]
    fn v12_ledger_upgrades_to_v13_with_attention_dismissed() {
        let path = temp_db("migrate-v13");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\n{V9_SCHEMA};\n{V10_SCHEMA};\n{V11_SCHEMA};\n{V12_SCHEMA};\nPRAGMA user_version = 12;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO slot_transcripts (slot, session, path) VALUES (2, 'demo-a', '/tmp/demo/a.jsonl')",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert!(l.transcript(2).unwrap().is_some());
        assert!(l.attention_dismissed().unwrap().is_empty());
        l.dismiss_attention("needs_you:2", 100, "permission prompt")
            .unwrap();
        drop(l);
        // Dismissals survive a reopen.
        let l = Ledger::open(&path).unwrap();
        assert_eq!(
            l.attention_dismissed().unwrap(),
            [(
                "needs_you:2".to_string(),
                100,
                "permission prompt".to_string()
            )]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn dismissing_again_replaces_and_delete_takes_only_the_keys_given() {
        let l = Ledger::in_memory();
        l.dismiss_attention("needs_you:1", 10, "one").unwrap();
        l.dismiss_attention("notice:2", 20, "two").unwrap();
        l.dismiss_attention("needs_you:1", 30, "three").unwrap();
        assert_eq!(
            l.attention_dismissed().unwrap(),
            [
                ("needs_you:1".to_string(), 30, "three".to_string()),
                ("notice:2".to_string(), 20, "two".to_string()),
            ]
        );
        l.delete_attention_dismissed(&["needs_you:1", "log_gap:4"])
            .unwrap();
        assert_eq!(
            l.attention_dismissed().unwrap(),
            [("notice:2".to_string(), 20, "two".to_string())]
        );
        l.delete_attention_dismissed(&[]).unwrap();
        assert_eq!(l.attention_dismissed().unwrap().len(), 1);
        l.delete_attention_dismissed(&["notice:2"]).unwrap();
        assert!(l.attention_dismissed().unwrap().is_empty());
    }

    fn stretch(
        slot: SlotId,
        session: &str,
        first: i64,
        last: i64,
        ended: Option<i64>,
    ) -> StoredStretch {
        StoredStretch {
            slot,
            session: session.into(),
            first,
            last,
            ended,
        }
    }

    #[test]
    fn put_stretch_updates_last_in_place() {
        let l = Ledger::in_memory();
        l.put_stretch(1, "demo-a", 100, 200).unwrap();
        l.put_stretch(1, "demo-a", 100, 350).unwrap();
        assert_eq!(
            l.stretches_since(0).unwrap(),
            vec![stretch(1, "demo-a", 100, 350, None)]
        );
    }

    #[test]
    fn end_stretch_sets_ended() {
        let l = Ledger::in_memory();
        l.put_stretch(1, "demo-a", 100, 200).unwrap();
        l.end_stretch(1, "demo-a", 100, 300, 320).unwrap();
        assert_eq!(
            l.stretches_since(0).unwrap(),
            vec![stretch(1, "demo-a", 100, 300, Some(320))]
        );
        // A missing row is inserted already ended.
        l.end_stretch(2, "demo-b", 400, 450, 460).unwrap();
        assert_eq!(
            l.stretches_since(0).unwrap()[1],
            stretch(2, "demo-b", 400, 450, Some(460))
        );
    }

    #[test]
    fn open_stretches_lists_only_unended() {
        let l = Ledger::in_memory();
        l.put_stretch(1, "demo-a", 100, 200).unwrap();
        l.put_stretch(2, "demo-b", 150, 250).unwrap();
        l.end_stretch(1, "demo-a", 100, 200, 210).unwrap();
        assert_eq!(
            l.open_stretches().unwrap(),
            vec![stretch(2, "demo-b", 150, 250, None)]
        );
    }

    #[test]
    fn one_open_wait_per_slot() {
        let l = Ledger::in_memory();
        l.open_wait(1, "demo-a", 100).unwrap();
        l.open_wait(1, "demo-a", 120).unwrap();
        l.close_wait(1, 500).unwrap();
        assert_eq!(
            l.waits_since(0).unwrap(),
            vec![StoredWait {
                slot: 1,
                session: "demo-a".into(),
                start: 100,
                end: Some(500)
            }]
        );
    }

    #[test]
    fn stretches_since_filters_on_last() {
        let l = Ledger::in_memory();
        l.put_stretch(1, "demo-a", 100, 200).unwrap();
        l.put_stretch(1, "demo-b", 300, 400).unwrap();
        l.put_stretch(0, "demo-c", 500, 600).unwrap();
        let got = l.stretches_since(300).unwrap();
        let keys: Vec<_> = got.iter().map(|s| (s.slot, s.first)).collect();
        assert_eq!(keys, vec![(0, 500), (1, 300)]);
    }

    #[test]
    fn prune_deletes_old_rows_only() {
        let l = Ledger::in_memory();
        l.put_stretch(1, "demo-a", 100, 200).unwrap();
        l.put_stretch(1, "demo-b", 300, 900).unwrap();
        l.open_wait(1, "demo-a", 150).unwrap();
        l.close_wait(1, 180).unwrap();
        l.open_wait(2, "demo-b", 850).unwrap();
        l.close_wait(2, 880).unwrap();
        l.open_wait(3, "demo-c", 100).unwrap();
        l.prune_stretches(500).unwrap();
        let s = l.stretches_since(0).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].session, "demo-b");
        let w = l.waits_since(0).unwrap();
        let slots: Vec<_> = w.iter().map(|w| w.slot).collect();
        // The finished old wait goes; the later one and the still-open one stay.
        assert_eq!(slots, vec![2, 3]);
    }

    #[test]
    fn v8_renames_old_stage_names() {
        let path = temp_db("migrate-v8");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\nPRAGMA user_version = 7;"
            ))
            .unwrap();
            for (key, stage, since, moved) in [
                ("DEMO-1", "Waiting", 100, 1),
                ("DEMO-2", "InReview", 200, 1),
                ("DEMO-3", "Testing", 300, 0),
            ] {
                conn.execute(
                    "INSERT INTO ticket_stages (key, stage, since, moved) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![key, stage, since, moved],
                )
                .unwrap();
            }
        }
        let l = Ledger::open(&path).unwrap();
        let all = l.transaction(stages_on).unwrap();
        assert_eq!(all["DEMO-1"], (Stage::Blocked, 100, true));
        assert_eq!(all["DEMO-2"], (Stage::InProgress, 200, true));
        assert_eq!(all["DEMO-3"], (Stage::ToBeTested, 300, false));
        l.transaction(|c| record_stages_on(c, &[("DEMO-1".into(), Stage::Blocked)], 999))
            .unwrap();
        assert_eq!(
            l.transaction(stages_on).unwrap()["DEMO-1"],
            (Stage::Blocked, 100, true)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v9_gives_relays_a_kind_and_old_drops_their_reason() {
        use overseer_proto::msg::{RelayKind, RelayState};
        let path = temp_db("migrate-v9");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V6_SCHEMA};\n{V7_SCHEMA};\n{V8_SCHEMA};\nPRAGMA user_version = 8;"
            ))
            .unwrap();
            conn.execute_batch(
                "INSERT INTO relays (at, sender, to_slot, text) VALUES (10, 'you', 2, 'waiting');
                 INSERT INTO relays (at, sender, to_slot, text, dropped_at)
                 VALUES (11, 'overseer', 3, 'gone', 12);
                 INSERT INTO relays (at, sender, to_slot, text, delivered_at)
                 VALUES (13, 'you', 2, 'seen', 14);",
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        let v = l.lock_view(50, 3600).unwrap();
        let got: Vec<_> = v
            .relays
            .iter()
            .map(|r| {
                (
                    r.text.as_str(),
                    r.state,
                    r.kind.clone(),
                    r.drop_reason.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("seen", RelayState::Delivered, RelayKind::Note, None),
                (
                    "gone",
                    RelayState::Dropped,
                    RelayKind::Note,
                    Some("session ended")
                ),
                ("waiting", RelayState::Pending, RelayKind::Note, None),
            ]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v20_keeps_pending_status_requests_as_s0s() {
        let path = temp_db("migrate-v20");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V18_SCHEMA};\nPRAGMA user_version = 19;"
            ))
            .unwrap();
            conn.execute("INSERT INTO status_requests (slot, at) VALUES (2, 100)", [])
                .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        assert_eq!(l.status_round().unwrap(), None);
        assert_eq!(l.status_asked().unwrap(), vec![(2, 100)]);
        assert_eq!(l.answer_status(2).unwrap(), Some(false));
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn v19_notices_remember_their_run() {
        use crate::session_logs::Run;
        let path = temp_db("migrate-v19");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            // V5 and V18 too: a real version 18 file has the status_requests
            // V20 changes and the approvals V21 changes.
            conn.execute_batch(&format!(
                "{SESSIONS_SCHEMA};\n{V2_SCHEMA};\n{V3_SCHEMA};\n{V4_SCHEMA};\n{V5_SCHEMA};\n{V18_SCHEMA};\nPRAGMA user_version = 18;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO notices (slot, at, text) VALUES (4, 100, 'old check')",
                [],
            )
            .unwrap();
        }
        let l = Ledger::open(&path).unwrap();
        assert_eq!(user_version(&l), VERSION);
        // The old notice is kept and has no run, so it is never checked again.
        assert_eq!(l.notices().unwrap()[0].text, "old check");
        assert!(l.run_notices().unwrap().is_empty());
        let run = Run {
            slot: 4,
            started: 1000,
            ended: 2000,
            worked_until: Some(1800),
        };
        l.transaction(|c| add_run_notice_on(c, &run, 2001, "new check"))
            .unwrap();
        l.add_notice(4, 2002, "plain").unwrap();
        let runs = l.run_notices().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, run);
        // A fresh start clears the plain notices and the old one, not the run's.
        assert_eq!(l.clear_plain_notices(4).unwrap(), 2);
        let left: Vec<_> = l.notices().unwrap().into_iter().map(|n| n.text).collect();
        assert_eq!(left, ["new check"]);
        assert!(l.delete_notice(runs[0].0).unwrap());
        assert!(!l.delete_notice(runs[0].0).unwrap());
        assert!(l.notices().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_runs_keys_approvals_and_label_are_read_back() {
        let l = Ledger::in_memory();
        assert_eq!(l.session_label(3).unwrap(), None);
        l.record_start(&row(3, "a")).unwrap();
        assert_eq!(l.session_label(3).unwrap().as_deref(), Some("label 3"));
        l.log(10, "DEMO-1", Some(3), "assigned", "").unwrap();
        l.log(20, "DEMO-2", Some(3), "assigned", "").unwrap();
        l.log(30, "DEMO-1", Some(3), "released", "session ended")
            .unwrap();
        l.log(25, "DEMO-3", Some(4), "assigned", "").unwrap();
        assert_eq!(l.slot_keys_since(3, 0).unwrap(), ["DEMO-1", "DEMO-2"]);
        assert_eq!(l.slot_keys_since(3, 15).unwrap(), ["DEMO-2", "DEMO-1"]);
        let a = NewApproval {
            slot: 3,
            title: "Comment on DEMO-2",
            kind: "comment",
            draft: "d",
            target: "",
            notify: "",
            commands: &[],
        };
        l.add_approval(&a, 5).unwrap();
        l.add_approval(&a, 50).unwrap();
        let got = l.slot_approvals_since(3, 40).unwrap();
        assert_eq!(
            got,
            [(
                "Comment on DEMO-2".to_string(),
                "comment".to_string(),
                "pending".to_string()
            )]
        );
        assert!(l.slot_approvals_since(4, 0).unwrap().is_empty());
    }

    #[test]
    fn ledger_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<Ledger>();
    }
}
