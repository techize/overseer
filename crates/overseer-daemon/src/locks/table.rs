//! The lock table: claims on write targets, the queues waiting for them,
//! and the relays that tell sessions what happened.
//!
//! Every function takes the `&Connection` that `Ledger::transaction` hands
//! its closure, so a caller's checks and writes land together. Times are
//! unix seconds, passed in by the caller.

use anyhow::{bail, Result};
use overseer_proto::msg::{
    slot_name, Claim, ClaimKind, Relay, RelayKind, RelayState, Sender, SlotId, Wait,
};
use rusqlite::types::Type;
use rusqlite::{params, Connection, OptionalExtension, Row};

/// How a slot asked for a target, which decides what it gets when the
/// target is handed to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    /// A command the `PreToolUse` hook matched; a handoff gives a `Grant`.
    Hook,
    /// The `claim_target` tool; a handoff gives a `Claim`.
    Tool,
}

/// A claim being asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewClaim<'a> {
    pub target: &'a str,
    pub slot: SlotId,
    pub kind: ClaimKind,
    pub reason: Option<&'a str>,
    pub item: Option<&'a str>,
    pub tool_use_id: Option<&'a str>,
    pub pin_revision: Option<&'a str>,
    pub via: Via,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ClaimOutcome {
    Granted,
    AlreadyHeld,
    /// Held by someone else; the caller is in the queue at `position`
    /// (1 is next).
    Queued {
        holder: Claim,
        position: usize,
    },
}

/// Who is releasing a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Releaser<'a> {
    Slot(SlotId),
    /// The user (named for the notice), from the GUI or `ctl force-release`.
    /// With a slot, only while that slot still holds the target (the holder
    /// they were shown).
    Force(Option<SlotId>, &'a str),
}

/// A target leaving its holder, and the waiter it went to, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Handoff {
    pub target: String,
    pub from: SlotId,
    pub to: Option<SlotId>,
}

fn kind_str(k: ClaimKind) -> &'static str {
    match k {
        ClaimKind::Command => "command",
        ClaimKind::Grant => "grant",
        ClaimKind::Claim => "claim",
        ClaimKind::Pin => "pin",
    }
}

fn via_str(v: Via) -> &'static str {
    match v {
        Via::Hook => "hook",
        Via::Tool => "tool",
    }
}

fn bad_column(col: usize, what: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        col,
        Type::Text,
        format!("unknown {what} {value:?}").into(),
    )
}

fn kind_from(col: usize, s: &str) -> rusqlite::Result<ClaimKind> {
    Ok(match s {
        "command" => ClaimKind::Command,
        "grant" => ClaimKind::Grant,
        "claim" => ClaimKind::Claim,
        "pin" => ClaimKind::Pin,
        other => return Err(bad_column(col, "claim kind", other)),
    })
}

fn via_from(col: usize, s: &str) -> rusqlite::Result<Via> {
    Ok(match s {
        "hook" => Via::Hook,
        "tool" => Via::Tool,
        other => return Err(bad_column(col, "wait via", other)),
    })
}

/// The `sender` and `from_slot` columns for a sender.
fn sender_cols(s: &Sender) -> (&'static str, Option<SlotId>) {
    match s {
        Sender::Overseer => ("overseer", None),
        Sender::You => ("you", None),
        Sender::Slot { slot } => ("slot", Some(*slot)),
    }
}

const CLAIM_COLS: &str = "target, slot, kind, reason, item, since, last_used, pin_revision";

fn claim_row(r: &Row) -> rusqlite::Result<Claim> {
    Ok(Claim {
        target: r.get(0)?,
        slot: r.get(1)?,
        kind: kind_from(2, &r.get::<_, String>(2)?)?,
        reason: r.get(3)?,
        item: r.get(4)?,
        since: r.get(5)?,
        last_used: r.get(6)?,
        pin_revision: r.get(7)?,
    })
}

const RELAY_COLS: &str =
    "id, at, sender, from_slot, to_slot, text, delivered_at, dropped_at, kind, ref, drop_reason";

/// Why relays are dropped when their slot's session ends.
pub(crate) const SESSION_ENDED: &str = "session ended";

/// The `kind` and `ref` columns for a relay kind.
fn relay_kind_cols(k: &RelayKind) -> (&'static str, Option<String>) {
    match k {
        RelayKind::Note | RelayKind::Other => ("note", None),
        RelayKind::Kickoff { plan } => ("kickoff", Some(plan.to_string())),
        RelayKind::Lock { target } => ("lock", Some(target.clone())),
        RelayKind::Ask { ask } => ("ask", Some(ask.to_string())),
    }
}

/// A relay kind from its `kind` and `ref` columns. NULL is `note`. A row
/// whose kind is unknown or whose `ref` is missing or bad also reads as a
/// note, with a warning, so one bad row never fails every relay read.
fn relay_kind_from(id: i64, kind: Option<&str>, r: Option<String>) -> RelayKind {
    let r = r.filter(|r| !r.is_empty());
    let read = match (kind, r.as_deref()) {
        (None | Some("note"), _) => Some(RelayKind::Note),
        (Some("kickoff"), Some(plan)) => plan.parse().ok().map(|plan| RelayKind::Kickoff { plan }),
        (Some("lock"), Some(target)) => Some(RelayKind::Lock {
            target: target.into(),
        }),
        (Some("ask"), Some(ask)) => ask.parse().ok().map(|ask| RelayKind::Ask { ask }),
        _ => None,
    };
    read.unwrap_or_else(|| {
        let kind = kind.unwrap_or_default();
        // Relays are read about once a second: warn once per row.
        if first_bad_kind(id) {
            tracing::warn!("relay {id}: kind {kind:?} with ref {r:?} read as a note");
        } else {
            tracing::debug!("relay {id}: kind {kind:?} with ref {r:?} read as a note");
        }
        RelayKind::Note
    })
}

/// True the first time relay `id` is found with a bad kind in this process.
fn first_bad_kind(id: i64) -> bool {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<i64>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(id)
}

/// A relay still waiting to be typed in.
const PENDING: &str = "delivered_at IS NULL AND dropped_at IS NULL";

fn relay_row(r: &Row) -> rusqlite::Result<Relay> {
    let sender: String = r.get(2)?;
    let from_slot: Option<SlotId> = r.get(3)?;
    let from = match (sender.as_str(), from_slot) {
        ("overseer", _) => Sender::Overseer,
        ("you", _) => Sender::You,
        ("slot", Some(slot)) => Sender::Slot { slot },
        (other, _) => return Err(bad_column(2, "relay sender", other)),
    };
    let delivered_at: Option<i64> = r.get(6)?;
    let dropped_at: Option<i64> = r.get(7)?;
    let state = match (delivered_at, dropped_at) {
        (Some(_), _) => RelayState::Delivered,
        (None, Some(_)) => RelayState::Dropped,
        (None, None) => RelayState::Pending,
    };
    let kind: Option<String> = r.get(8)?;
    Ok(Relay {
        id: r.get(0)?,
        at: r.get(1)?,
        from,
        to: r.get(4)?,
        text: r.get(5)?,
        state,
        delivered_at,
        dropped_at,
        kind: relay_kind_from(r.get(0)?, kind.as_deref(), r.get(9)?),
        drop_reason: r.get(10)?,
        held: None,
        held_since: None,
    })
}

fn claims_where(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<Claim>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CLAIM_COLS} FROM claims {filter} ORDER BY target"
    ))?;
    let rows = stmt.query_map(args, claim_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The claim on `target`, if any.
pub(crate) fn holder_on(conn: &Connection, target: &str) -> Result<Option<Claim>> {
    Ok(conn
        .query_row(
            &format!("SELECT {CLAIM_COLS} FROM claims WHERE target = ?1"),
            params![target],
            claim_row,
        )
        .optional()?)
}

/// Every claim, by target.
pub(crate) fn claims_on(conn: &Connection) -> Result<Vec<Claim>> {
    claims_where(conn, "", [])
}

/// Every wait, in the order they joined, so each target's waits are in
/// queue order.
pub(crate) fn waits_on(conn: &Connection) -> Result<Vec<Wait>> {
    let mut stmt = conn.prepare("SELECT target, slot, at, reason FROM waits ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok(Wait {
            target: r.get(0)?,
            slot: r.get(1)?,
            at: r.get(2)?,
            reason: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Every pending relay plus the `recent` most recently delivered or
/// dropped, newest first.
pub(crate) fn relays_on(conn: &Connection, recent: usize) -> Result<Vec<Relay>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RELAY_COLS} FROM relays
         WHERE ({PENDING})
            OR id IN (SELECT id FROM relays WHERE NOT ({PENDING})
                      ORDER BY COALESCE(delivered_at, dropped_at) DESC, id DESC
                      LIMIT ?1)
         ORDER BY id DESC"
    ))?;
    let recent = i64::try_from(recent).unwrap_or(i64::MAX);
    let rows = stmt.query_map(params![recent], relay_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Asks for `c.target`. A free target is granted; one the slot already
/// holds is touched; one held by another slot puts the caller in its
/// queue. Asking again while queued keeps the caller's place. Asking with
/// the tool turns the caller's grant, or its wait from a denied command,
/// into a tool claim.
pub(crate) fn claim_on(conn: &Connection, c: &NewClaim, now: i64) -> Result<ClaimOutcome> {
    match holder_on(conn, c.target)? {
        None => {
            conn.execute(
                "INSERT INTO claims (target, slot, kind, reason, item, tool_use_id,
                                     pin_revision, relay_id, since, last_used)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?8)",
                params![
                    c.target,
                    c.slot,
                    kind_str(c.kind),
                    c.reason,
                    c.item,
                    c.tool_use_id,
                    c.pin_revision,
                    now
                ],
            )?;
            // A free target has no queue worth keeping a place in.
            conn.execute(
                "DELETE FROM waits WHERE target = ?1 AND slot = ?2",
                params![c.target, c.slot],
            )?;
            Ok(ClaimOutcome::Granted)
        }
        Some(held) if held.slot == c.slot => {
            touch_on(conn, c.target, c.slot, now)?;
            // `claim_target` on a grant the slot has not used yet: it is
            // told it holds the target, so it keeps it past the next Stop.
            if c.via == Via::Tool && held.kind == ClaimKind::Grant {
                conn.execute(
                    "UPDATE claims SET kind = 'claim', reason = COALESCE(reason, ?3),
                            item = COALESCE(item, ?4), relay_id = NULL
                     WHERE target = ?1 AND slot = ?2",
                    params![c.target, c.slot, c.reason, c.item],
                )?;
            }
            Ok(ClaimOutcome::AlreadyHeld)
        }
        Some(holder) => {
            conn.execute(
                "INSERT OR IGNORE INTO waits (target, slot, via, reason, item, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![c.target, c.slot, via_str(c.via), c.reason, c.item, now],
            )?;
            // A slot queued by a denied command that now asks with the
            // tool keeps its place but gets a claim, not a grant.
            if c.via == Via::Tool {
                conn.execute(
                    "UPDATE waits SET via = 'tool', reason = COALESCE(?3, reason),
                            item = COALESCE(?4, item)
                     WHERE target = ?1 AND slot = ?2",
                    params![c.target, c.slot, c.reason, c.item],
                )?;
            }
            let position: i64 = conn.query_row(
                "SELECT COUNT(*) FROM waits WHERE target = ?1
                   AND id <= (SELECT id FROM waits WHERE target = ?1 AND slot = ?2)",
                params![c.target, c.slot],
                |r| r.get(0),
            )?;
            Ok(ClaimOutcome::Queued {
                holder,
                position: position as usize,
            })
        }
    }
}

/// Takes `target` from `holder` and gives it to the first waiter, queueing
/// the relays that say so. `back_on` is the revision a pin went back to;
/// `forced` holds the name of the user who released it.
fn hand_on(
    conn: &Connection,
    target: &str,
    holder: SlotId,
    forced: Option<&str>,
    back_on: Option<&str>,
    now: i64,
) -> Result<Handoff> {
    conn.execute("DELETE FROM claims WHERE target = ?1", params![target])?;
    let back = back_on
        .map(|r| format!(" (back on {r})"))
        .unwrap_or_default();
    if let Some(user) = forced {
        let text = format!("{user} released {target}{back}, which you held.");
        queue_relay_on(conn, &Sender::Overseer, holder, &text, None, now)?;
    }
    let next = conn
        .query_row(
            "SELECT id, slot, via, reason, item FROM waits
             WHERE target = ?1 ORDER BY id LIMIT 1",
            params![target],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, SlotId>(1)?,
                    via_from(2, &r.get::<_, String>(2)?)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((wait_id, slot, via, reason, item)) = next else {
        return Ok(Handoff {
            target: target.into(),
            from: holder,
            to: None,
        });
    };
    conn.execute("DELETE FROM waits WHERE id = ?1", params![wait_id])?;
    let text = if let Some(user) = forced {
        format!("{user} released {target}{back}. You now hold it.")
    } else {
        format!(
            "{} has released {target}{back}. You now hold it.",
            slot_name(holder)
        )
    };
    let notice = RelayKind::Lock {
        target: target.into(),
    };
    let relay = queue_kind_on(conn, &Sender::Overseer, slot, &text, None, &notice, now)?;
    let kind = match via {
        Via::Hook => ClaimKind::Grant,
        Via::Tool => ClaimKind::Claim,
    };
    conn.execute(
        "INSERT INTO claims (target, slot, kind, reason, item, tool_use_id,
                             pin_revision, relay_id, since, last_used)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?7)",
        params![target, slot, kind_str(kind), reason, item, relay, now],
    )?;
    Ok(Handoff {
        target: target.into(),
        from: holder,
        to: Some(slot),
    })
}

/// Releases `target`. Its holder (or `Releaser::Force`) hands it to the
/// first waiter; a slot that only waits on it leaves the queue and gets
/// `Ok(None)`. Anyone else, or a force release naming a holder that no
/// longer holds it, is an error.
pub(crate) fn release_on(
    conn: &Connection,
    target: &str,
    by: Releaser<'_>,
    back_on: Option<&str>,
    now: i64,
) -> Result<Option<Handoff>> {
    let holder = holder_on(conn, target)?.map(|h| h.slot);
    match (by, holder) {
        (Releaser::Force(Some(seen), _), Some(h)) if seen != h => {
            bail!(
                "{target} is now held by {}; nothing released.",
                slot_name(h)
            )
        }
        (Releaser::Force(_, user), Some(h)) => {
            Ok(Some(hand_on(conn, target, h, Some(user), back_on, now)?))
        }
        (Releaser::Force(..), None) => bail!("{target} is not held"),
        (Releaser::Slot(s), Some(h)) if h == s => {
            Ok(Some(hand_on(conn, target, h, None, back_on, now)?))
        }
        (Releaser::Slot(s), _) => {
            let left = conn.execute(
                "DELETE FROM waits WHERE target = ?1 AND slot = ?2",
                params![target, s],
            )?;
            if left == 0 {
                bail!("{target} is not held by {}", slot_name(s));
            }
            Ok(None)
        }
    }
}

/// Records that `slot` used `target` now, if it holds it. A claim (not a
/// grant, which `release_on_stop_on` still ties to its notice) forgets the
/// notice that announced it, so dropping that notice later leaves the
/// claim alone even when it was used in its first second.
pub(crate) fn touch_on(conn: &Connection, target: &str, slot: SlotId, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE claims SET last_used = ?3,
                relay_id = CASE WHEN kind = 'grant' THEN relay_id END
         WHERE target = ?1 AND slot = ?2",
        params![target, slot, now],
    )?;
    Ok(())
}

/// Turns the slot's `Grant` (or its own `Pin`, when a command unpins it) on
/// `target` into a `Command` claim for `tool_use_id`, so that command's
/// `PostToolUse` releases it. For a pin, `unpin_to` is the revision the
/// command sets back, named in the handoff relay. True if a claim changed.
pub(crate) fn bind_grant_on(
    conn: &Connection,
    target: &str,
    slot: SlotId,
    tool_use_id: &str,
    unpin_to: Option<&str>,
) -> Result<bool> {
    // The right-hand sides see the row before the update, so `kind` here is
    // still the old kind.
    let changed = conn.execute(
        "UPDATE claims SET kind = 'command', tool_use_id = ?3,
                back_on = CASE WHEN kind = 'pin' THEN ?4 ELSE NULL END
         WHERE target = ?1 AND slot = ?2 AND kind IN ('grant', 'pin')",
        params![target, slot, tool_use_id, unpin_to],
    )?;
    Ok(changed > 0)
}

/// Records that `slot` pinned `target` to `revision`: its `Grant` becomes
/// a `Pin` (kept until an unpin or a release), while a `Claim` or `Pin`
/// keeps its kind and only records the revision. True if a claim changed.
pub(crate) fn pin_on(
    conn: &Connection,
    target: &str,
    slot: SlotId,
    revision: &str,
) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE claims SET pin_revision = ?3,
                kind = CASE WHEN kind = 'grant' THEN 'pin' ELSE kind END
         WHERE target = ?1 AND slot = ?2 AND kind IN ('grant', 'claim', 'pin')",
        params![target, slot, revision],
    )?;
    Ok(changed > 0)
}

/// Releases each of `slot`'s claims on `targets`, in order. Each comes
/// with the revision an unpin set it back to, if any.
fn release_all(
    conn: &Connection,
    slot: SlotId,
    targets: Vec<(String, Option<String>)>,
    now: i64,
) -> Result<Vec<Handoff>> {
    targets
        .iter()
        .map(|(t, back_on)| hand_on(conn, t, slot, None, back_on.as_deref(), now))
        .collect()
}

fn targets_where(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT c.target, c.back_on FROM claims c {filter} ORDER BY c.target"
    ))?;
    let rows = stmt.query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// After a command: with an id, the slot's command claims for that id;
/// without one, all its command claims.
pub(crate) fn release_commands_on(
    conn: &Connection,
    slot: SlotId,
    tool_use_id: Option<&str>,
    now: i64,
) -> Result<Vec<Handoff>> {
    let targets = match tool_use_id {
        Some(id) => targets_where(
            conn,
            "WHERE c.slot = ?1 AND c.kind = 'command' AND c.tool_use_id = ?2",
            params![slot, id],
        )?,
        None => targets_where(
            conn,
            "WHERE c.slot = ?1 AND c.kind = 'command'",
            params![slot],
        )?,
    };
    release_all(conn, slot, targets, now)
}

/// At a `Stop`: the slot's command claims, and the grants it was told
/// about but did not use.
pub(crate) fn release_on_stop_on(
    conn: &Connection,
    slot: SlotId,
    now: i64,
) -> Result<Vec<Handoff>> {
    let targets = targets_where(
        conn,
        "LEFT JOIN relays r ON r.id = c.relay_id
         WHERE c.slot = ?1 AND (c.kind = 'command'
            OR (c.kind = 'grant' AND r.delivered_at IS NOT NULL))",
        params![slot],
    )?;
    release_all(conn, slot, targets, now)
}

/// Releases a slot's command claims and every grant and takes it out of
/// every queue. Tool claims and pins stay.
pub(crate) fn drop_slot_on(conn: &Connection, slot: SlotId, now: i64) -> Result<Vec<Handoff>> {
    conn.execute("DELETE FROM waits WHERE slot = ?1", params![slot])?;
    let targets = targets_where(
        conn,
        "WHERE c.slot = ?1 AND c.kind IN ('command', 'grant')",
        params![slot],
    )?;
    release_all(conn, slot, targets, now)
}

/// When a slot's session ends: `drop_slot_on`, and every relay still
/// pending for it is dropped, so a later session in the slot never gets
/// it.
pub(crate) fn end_session_on(conn: &Connection, slot: SlotId, now: i64) -> Result<Vec<Handoff>> {
    let handoffs = drop_slot_on(conn, slot, now)?;
    drop_relays_to_on(conn, slot, SESSION_ENDED, now)?;
    Ok(handoffs)
}

/// Drops every relay still pending for `to`, saying `reason`. Returns how
/// many.
pub(crate) fn drop_relays_to_on(
    conn: &Connection,
    to: SlotId,
    reason: &str,
    now: i64,
) -> Result<usize> {
    Ok(conn.execute(
        &format!(
            "UPDATE relays SET dropped_at = ?2, drop_reason = ?3
             WHERE to_slot = ?1 AND {PENDING}"
        ),
        params![to, now, reason],
    )?)
}

/// Drops by hand every relay still pending for `to`, or with `sent_by`
/// only the ones that slot sent, saying `reason`. Each lock notice among
/// them gives up its hold (see `give_up_notice_hold_on`). Returns how many.
pub(crate) fn drop_relays_from_to_on(
    conn: &Connection,
    sent_by: Option<SlotId>,
    to: SlotId,
    reason: &str,
    now: i64,
) -> Result<usize> {
    let mut stmt = conn.prepare(&format!(
        "SELECT id FROM relays
         WHERE to_slot = ?1 AND {PENDING}
           AND (?2 IS NULL OR (sender = 'slot' AND from_slot = ?2))
         ORDER BY id"
    ))?;
    let ids = stmt
        .query_map(params![to, sent_by], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &ids {
        conn.execute(
            "UPDATE relays SET dropped_at = ?2, drop_reason = ?3 WHERE id = ?1",
            params![id, now, reason],
        )?;
        give_up_notice_hold_on(conn, *id, now)?;
    }
    Ok(ids.len())
}

/// After lock notice `relay` was dropped by hand: the slot it was for was
/// never told it holds the target. If it still holds it through the claim
/// that notice announced and has not used it since (still an unpinned
/// grant or claim, never touched, see `touch_on`), the target goes to the
/// next waiter as on a release. A slot that has used or pinned it keeps
/// it, so a hand drop never takes a target from a slot acting on it.
fn give_up_notice_hold_on(conn: &Connection, relay: i64, now: i64) -> Result<Option<Handoff>> {
    let held = conn
        .query_row(
            "SELECT c.target, c.slot FROM claims c JOIN relays r ON r.id = c.relay_id
             WHERE c.relay_id = ?1 AND c.slot = r.to_slot
               AND c.kind IN ('grant', 'claim') AND c.pin_revision IS NULL
               AND c.last_used = c.since",
            params![relay],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, SlotId>(1)?)),
        )
        .optional()?;
    held.map(|(target, slot)| hand_on(conn, &target, slot, None, None, now))
        .transpose()
}

/// Drops every relay about ask `ask` still waiting to be typed in, saying
/// `reason`. Returns how many.
pub(crate) fn drop_ask_relays_on(
    conn: &Connection,
    ask: i64,
    reason: &str,
    now: i64,
) -> Result<usize> {
    Ok(conn.execute(
        &format!(
            "UPDATE relays SET dropped_at = ?2, drop_reason = ?3
             WHERE kind = 'ask' AND ref = ?1 AND {PENDING}"
        ),
        params![ask.to_string(), now, reason],
    )?)
}

/// The relay with `id`, whatever its state.
pub(crate) fn relay_on(conn: &Connection, id: i64) -> Result<Option<Relay>> {
    Ok(conn
        .query_row(
            &format!("SELECT {RELAY_COLS} FROM relays WHERE id = ?1"),
            params![id],
            relay_row,
        )
        .optional()?)
}

/// Drops pending relay `id`, saying `reason`. With `sent_by`, only a relay
/// that slot sent. The inner `Err` is the refusal: no such relay, another
/// sender's, or one already delivered or dropped.
pub(crate) fn drop_relay_on(
    conn: &Connection,
    id: i64,
    sent_by: Option<SlotId>,
    reason: &str,
    now: i64,
) -> Result<Result<(), String>> {
    let Some(r) = relay_on(conn, id)? else {
        return Ok(Err(format!("there is no relay {id}")));
    };
    if let Some(s) = sent_by.filter(|s| r.from != Sender::Slot { slot: *s }) {
        return Ok(Err(format!(
            "relay {id} was not sent by {}; a session can only drop relays it sent",
            slot_name(s)
        )));
    }
    match r.state {
        RelayState::Delivered => {
            return Ok(Err(format!(
                "relay {id} was already delivered, so it cannot be dropped"
            )))
        }
        RelayState::Dropped => {
            let why = r.drop_reason.map(|w| format!(" ({w})")).unwrap_or_default();
            return Ok(Err(format!("relay {id} was already dropped{why}")));
        }
        RelayState::Pending => {}
    }
    conn.execute(
        &format!("UPDATE relays SET dropped_at = ?2, drop_reason = ?3 WHERE id = ?1 AND {PENDING}"),
        params![id, now, reason],
    )?;
    give_up_notice_hold_on(conn, id, now)?;
    Ok(Ok(()))
}

/// Releases every claim made for work item `item`, whoever holds it.
pub(crate) fn release_item_on(conn: &Connection, item: &str, now: i64) -> Result<Vec<Handoff>> {
    claims_where(conn, "WHERE item = ?1", params![item])?
        .iter()
        .map(|c| hand_on(conn, &c.target, c.slot, None, None, now))
        .collect()
}

/// Queues a relay for `to`, returning its id.
pub(crate) fn queue_relay_on(
    conn: &Connection,
    from: &Sender,
    to: SlotId,
    text: &str,
    reply_to: Option<i64>,
    now: i64,
) -> Result<i64> {
    queue_kind_on(conn, from, to, text, reply_to, &RelayKind::Note, now)
}

/// `queue_relay_on` for a relay of `kind`. A plan's kickoff first drops any
/// kickoff from another plan still pending for `to`: only the newest plan's
/// stands.
pub(crate) fn queue_kind_on(
    conn: &Connection,
    from: &Sender,
    to: SlotId,
    text: &str,
    reply_to: Option<i64>,
    kind: &RelayKind,
    now: i64,
) -> Result<i64> {
    if let RelayKind::Kickoff { plan } = kind {
        conn.execute(
            &format!(
                "UPDATE relays SET dropped_at = ?3, drop_reason = ?4
                 WHERE to_slot = ?1 AND kind = 'kickoff' AND ref IS NOT ?2 AND {PENDING}"
            ),
            params![
                to,
                plan.to_string(),
                now,
                format!("replaced by plan {plan}'s kickoff")
            ],
        )?;
    }
    let (sender, from_slot) = sender_cols(from);
    let (kind, r) = relay_kind_cols(kind);
    conn.execute(
        "INSERT INTO relays (at, sender, from_slot, to_slot, text, reply_to, delivered_at,
                             kind, ref)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8)",
        params![now, sender, from_slot, to, text, reply_to, kind, r],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The relays waiting for `to`, oldest first.
pub(crate) fn pending_relays_on(conn: &Connection, to: SlotId) -> Result<Vec<Relay>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {RELAY_COLS} FROM relays
         WHERE to_slot = ?1 AND {PENDING} ORDER BY id"
    ))?;
    let rows = stmt.query_map(params![to], relay_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// `relays` less the lock notices that no longer hold: a "You now hold
/// it." notice whose receiver does not hold its target any more is dropped
/// at `now`, and the rest are returned in order.
pub(crate) fn recheck_lock_notices_on(
    conn: &Connection,
    relays: &[Relay],
    now: i64,
) -> Result<Vec<Relay>> {
    let mut kept = Vec::with_capacity(relays.len());
    for r in relays {
        if let RelayKind::Lock { target } = &r.kind {
            if holder_on(conn, target)?.map(|h| h.slot) != Some(r.to) {
                conn.execute(
                    &format!(
                        "UPDATE relays SET dropped_at = ?2, drop_reason = ?3
                         WHERE id = ?1 AND {PENDING}"
                    ),
                    params![r.id, now, format!("no longer holds {target}")],
                )?;
                continue;
            }
        }
        kept.push(r.clone());
    }
    Ok(kept)
}

/// Claims a batch the courier read earlier, just before its paste: of
/// `snapshot`, the relays still pending, less stale lock notices (which are
/// dropped), are marked delivered at `now` and returned. One dropped since
/// the snapshot is left out, so it is never typed in.
pub(crate) fn claim_batch_on(
    conn: &Connection,
    snapshot: &[Relay],
    now: i64,
) -> Result<Vec<Relay>> {
    let mut still = Vec::with_capacity(snapshot.len());
    for r in snapshot {
        if let Some(cur) = relay_on(conn, r.id)? {
            if cur.state == RelayState::Pending {
                still.push(cur);
            }
        }
    }
    let kept = recheck_lock_notices_on(conn, &still, now)?;
    let ids: Vec<i64> = kept.iter().map(|r| r.id).collect();
    mark_delivered_on(conn, &ids, now)?;
    Ok(kept)
}

/// Claims every pending relay to `to`, as `claim_batch_on` does, if the
/// oldest was queued at `stale_by` or before; else claims nothing. For
/// relays shown in a tool reply instead of typed in.
pub(crate) fn claim_stale_on(
    conn: &Connection,
    to: SlotId,
    stale_by: i64,
    now: i64,
) -> Result<Vec<Relay>> {
    let pending = pending_relays_on(conn, to)?;
    if !pending.iter().any(|r| r.at <= stale_by) {
        return Ok(Vec::new());
    }
    claim_batch_on(conn, &pending, now)
}

/// Puts claimed relays back to pending after their paste failed.
pub(crate) fn unclaim_on(conn: &Connection, ids: &[i64]) -> Result<()> {
    let mut stmt =
        conn.prepare("UPDATE relays SET delivered_at = NULL WHERE id = ?1 AND dropped_at IS NULL")?;
    for id in ids {
        stmt.execute(params![id])?;
    }
    Ok(())
}

/// Marks pending relays delivered at `now`. Ones already delivered keep
/// their time; dropped ones stay dropped.
pub(crate) fn mark_delivered_on(conn: &Connection, ids: &[i64], now: i64) -> Result<()> {
    let mut stmt = conn.prepare(&format!(
        "UPDATE relays SET delivered_at = ?2 WHERE id = ?1 AND {PENDING}"
    ))?;
    for id in ids {
        stmt.execute(params![id, now])?;
    }
    Ok(())
}

/// The oldest relay from slot `from` delivered to `worker` that `worker`
/// has not answered (no relay from `worker` names it in `reply_to`).
// Also used by the relay courier and `notify_session` (later tasks).
pub(crate) fn unanswered_from_on(
    conn: &Connection,
    worker: SlotId,
    from: SlotId,
) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT r.id FROM relays r
             WHERE r.sender = 'slot' AND r.from_slot = ?2 AND r.to_slot = ?1
               AND r.delivered_at IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM relays a
                               WHERE a.sender = 'slot' AND a.from_slot = ?1
                                 AND a.reply_to = r.id)
             ORDER BY r.id LIMIT 1",
            params![worker, from],
            |r| r.get(0),
        )
        .optional()?)
}

/// The oldest relay from slot `from` to `to` that is still waiting to be
/// typed in, if any. A worker may have only one waiting for S0 at a time.
pub(crate) fn waiting_from_on(conn: &Connection, from: SlotId, to: SlotId) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT id FROM relays
                 WHERE sender = 'slot' AND from_slot = ?1 AND to_slot = ?2 AND {PENDING}
                 ORDER BY id LIMIT 1"
            ),
            params![from, to],
            |r| r.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;

    const T: &str = "argo:uat/root";

    fn claim(target: &str, slot: SlotId, kind: ClaimKind, via: Via) -> NewClaim<'_> {
        NewClaim {
            target,
            slot,
            kind,
            reason: None,
            item: None,
            tool_use_id: None,
            pin_revision: None,
            via,
        }
    }

    fn take(c: &Connection, target: &str, slot: SlotId, kind: ClaimKind, now: i64) {
        let out = claim_on(c, &claim(target, slot, kind, Via::Tool), now).unwrap();
        assert_eq!(out, ClaimOutcome::Granted);
    }

    fn queue(c: &Connection, target: &str, slot: SlotId, via: Via, now: i64) -> usize {
        match claim_on(c, &claim(target, slot, ClaimKind::Command, via), now).unwrap() {
            ClaimOutcome::Queued { position, .. } => position,
            other => panic!("expected a queue, got {other:?}"),
        }
    }

    fn holders(c: &Connection) -> Vec<(String, SlotId, ClaimKind)> {
        claims_on(c)
            .unwrap()
            .into_iter()
            .map(|c| (c.target, c.slot, c.kind))
            .collect()
    }

    fn texts(c: &Connection, to: SlotId) -> Vec<String> {
        pending_relays_on(c, to)
            .unwrap()
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    fn with<T>(f: impl FnOnce(&Connection) -> Result<T>) -> T {
        Ledger::in_memory().transaction(f).unwrap()
    }

    #[test]
    fn claim_free_target() {
        with(|c| {
            let new = NewClaim {
                reason: Some("pushing"),
                item: Some("DEMO-12"),
                tool_use_id: Some("tu-1"),
                ..claim(T, 1, ClaimKind::Command, Via::Hook)
            };
            assert_eq!(claim_on(c, &new, 100)?, ClaimOutcome::Granted);
            assert_eq!(
                claims_on(c)?,
                vec![Claim {
                    target: T.into(),
                    slot: 1,
                    kind: ClaimKind::Command,
                    reason: Some("pushing".into()),
                    item: Some("DEMO-12".into()),
                    since: 100,
                    last_used: 100,
                    pin_revision: None,
                }]
            );
            assert!(waits_on(c)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn claim_own_target_is_already_held() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            let again = claim_on(c, &claim(T, 1, ClaimKind::Command, Via::Hook), 20)?;
            assert_eq!(again, ClaimOutcome::AlreadyHeld);
            let held = &claims_on(c)?[0];
            assert_eq!(
                (held.kind, held.since, held.last_used),
                (ClaimKind::Claim, 10, 20)
            );
            assert!(waits_on(c)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn claim_held_target_queues_fifo() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            match claim_on(c, &claim(T, 2, ClaimKind::Command, Via::Hook), 11)? {
                ClaimOutcome::Queued { holder, position } => {
                    assert_eq!((holder.slot, holder.target.as_str()), (1, T));
                    assert_eq!(position, 1);
                }
                other => panic!("expected a queue, got {other:?}"),
            }
            assert_eq!(queue(c, T, 3, Via::Tool, 12), 2);
            assert_eq!(queue(c, T, 2, Via::Hook, 13), 1);
            let waits = waits_on(c)?;
            let order: Vec<_> = waits.iter().map(|w| (w.slot, w.at)).collect();
            assert_eq!(order, vec![(2, 11), (3, 12)]);
            Ok(())
        })
    }

    #[test]
    fn release_hands_to_first_waiter_with_relay() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Hook, 12);
            let h = release_on(c, T, Releaser::Slot(1), None, 20)?;
            assert_eq!(
                h,
                Some(Handoff {
                    target: T.into(),
                    from: 1,
                    to: Some(2)
                })
            );
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Grant)]);
            let held = &claims_on(c)?[0];
            assert_eq!((held.since, held.last_used), (20, 20));
            assert_eq!(waits_on(c)?.len(), 1);
            let relays = pending_relays_on(c, 2)?;
            assert_eq!(relays.len(), 1);
            assert_eq!(
                relays[0].text,
                "S1 has released argo:uat/root. You now hold it."
            );
            assert_eq!(relays[0].from, Sender::Overseer);
            assert_eq!(relays[0].state, RelayState::Pending);
            assert!(texts(c, 1).is_empty());
            Ok(())
        })
    }

    #[test]
    fn release_with_back_on() {
        with(|c| {
            take(c, T, 1, ClaimKind::Pin, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), Some("main"), 20)?;
            assert_eq!(
                texts(c, 2),
                vec!["S1 has released argo:uat/root (back on main). You now hold it."]
            );
            Ok(())
        })
    }

    #[test]
    fn release_with_no_waiter_frees_the_target() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            let h = release_on(c, T, Releaser::Slot(1), None, 20)?;
            assert_eq!(
                h,
                Some(Handoff {
                    target: T.into(),
                    from: 1,
                    to: None
                })
            );
            assert!(claims_on(c)?.is_empty());
            assert!(relays_on(c, 10)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn force_release_tells_both() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Tool, 11);
            let h = release_on(c, T, Releaser::Force(None, "Demo"), None, 20)?;
            assert_eq!(h.map(|h| (h.from, h.to)), Some((1, Some(2))));
            assert_eq!(
                texts(c, 2),
                vec!["Demo released argo:uat/root. You now hold it."]
            );
            assert_eq!(
                texts(c, 1),
                vec!["Demo released argo:uat/root, which you held."]
            );
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Claim)]);
            Ok(())
        })
    }

    #[test]
    fn force_release_of_a_named_holder_refuses_another() {
        let l = Ledger::in_memory();
        l.transaction(|c| {
            take(c, "repo:demo-api:main", 1, ClaimKind::Claim, 10);
            Ok(())
        })
        .unwrap();
        let mine = |c: &Connection, slot| {
            release_on(
                c,
                "repo:demo-api:main",
                Releaser::Force(Some(slot), "Demo"),
                None,
                20,
            )
        };
        // The user saw S2 hold it, but it is S1's now.
        let err = l.transaction(|c| mine(c, 2)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "repo:demo-api:main is now held by S1; nothing released."
        );
        l.transaction(|c| {
            assert_eq!(
                holders(c),
                vec![("repo:demo-api:main".into(), 1, ClaimKind::Claim)]
            );
            assert!(relays_on(c, 10)?.is_empty());
            let h = mine(c, 1)?;
            assert_eq!(h.map(|h| (h.from, h.to)), Some((1, None)));
            assert!(claims_on(c)?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn release_by_a_waiter_leaves_the_queue() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Hook, 12);
            assert_eq!(release_on(c, T, Releaser::Slot(2), None, 20)?, None);
            let left: Vec<_> = waits_on(c)?.iter().map(|w| w.slot).collect();
            assert_eq!(left, vec![3]);
            assert_eq!(holders(c), vec![(T.into(), 1, ClaimKind::Claim)]);
            assert!(relays_on(c, 10)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn release_not_held_is_an_error() {
        let l = Ledger::in_memory();
        l.transaction(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            Ok(())
        })
        .unwrap();
        let err = l
            .transaction(|c| release_on(c, T, Releaser::Slot(2), None, 20))
            .unwrap_err();
        assert_eq!(err.to_string(), "argo:uat/root is not held by S2");
        let err = l
            .transaction(|c| release_on(c, "repo:demo-api:main", Releaser::Slot(2), None, 20))
            .unwrap_err();
        assert_eq!(err.to_string(), "repo:demo-api:main is not held by S2");
        let err = l
            .transaction(|c| {
                release_on(
                    c,
                    "repo:demo-api:main",
                    Releaser::Force(None, "Demo"),
                    None,
                    20,
                )
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "repo:demo-api:main is not held");
    }

    #[test]
    fn hook_waiter_gets_a_grant_tool_waiter_a_claim() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Tool, 12);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Grant)]);
            let relay_2 = pending_relays_on(c, 2)?[0].id;
            let relay_id: Option<i64> =
                c.query_row("SELECT relay_id FROM claims", [], |r| r.get(0))?;
            assert_eq!(relay_id, Some(relay_2));
            release_on(c, T, Releaser::Slot(2), None, 30)?;
            assert_eq!(holders(c), vec![(T.into(), 3, ClaimKind::Claim)]);
            let relay_3 = pending_relays_on(c, 3)?[0].id;
            let relay_id: Option<i64> =
                c.query_row("SELECT relay_id FROM claims", [], |r| r.get(0))?;
            assert_eq!(relay_id, Some(relay_3));
            assert_eq!(
                texts(c, 3),
                vec!["S2 has released argo:uat/root. You now hold it."]
            );
            Ok(())
        })
    }

    #[test]
    fn touch_and_bind_grant() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            touch_on(c, T, 2, 25)?;
            assert_eq!(claims_on(c)?[0].last_used, 25);
            touch_on(c, T, 3, 30)?;
            assert_eq!(claims_on(c)?[0].last_used, 25);

            assert!(!bind_grant_on(c, T, 3, "tu-9", None)?);
            assert!(bind_grant_on(c, T, 2, "tu-9", None)?);
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Command)]);
            let id: Option<String> =
                c.query_row("SELECT tool_use_id FROM claims", [], |r| r.get(0))?;
            assert_eq!(id.as_deref(), Some("tu-9"));

            let pin = NewClaim {
                pin_revision: Some("feature-x"),
                ..claim("argo:uat/demo-api", 4, ClaimKind::Pin, Via::Hook)
            };
            claim_on(c, &pin, 40)?;
            take(c, "repo:demo-api:main", 4, ClaimKind::Claim, 40);
            assert!(bind_grant_on(
                c,
                "argo:uat/demo-api",
                4,
                "tu-10",
                Some("main")
            )?);
            assert!(!bind_grant_on(c, "repo:demo-api:main", 4, "tu-11", None)?);
            let kinds: Vec<_> = holders(c).into_iter().filter(|h| h.1 == 4).collect();
            assert_eq!(
                kinds,
                vec![
                    ("argo:uat/demo-api".into(), 4, ClaimKind::Command),
                    ("repo:demo-api:main".into(), 4, ClaimKind::Claim),
                ]
            );
            Ok(())
        })
    }

    #[test]
    fn unpin_hands_on_back_on_the_revision() {
        with(|c| {
            let pin = NewClaim {
                pin_revision: Some("feature-x"),
                ..claim(T, 1, ClaimKind::Pin, Via::Hook)
            };
            claim_on(c, &pin, 10)?;
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Hook, 12);
            assert!(bind_grant_on(c, T, 1, "tu-1", Some("main"))?);
            let h = release_commands_on(c, 1, Some("tu-1"), 20)?;
            assert_eq!(h.len(), 1);
            assert_eq!(
                texts(c, 2),
                vec!["S1 has released argo:uat/root (back on main). You now hold it."]
            );
            // A grant has no pin to go back from, so it never says so.
            assert!(bind_grant_on(c, T, 2, "tu-2", Some("main"))?);
            release_commands_on(c, 2, Some("tu-2"), 30)?;
            assert_eq!(
                texts(c, 3),
                vec!["S2 has released argo:uat/root. You now hold it."]
            );
            Ok(())
        })
    }

    #[test]
    fn release_item_releases_a_handed_on_claim() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            let for_item = NewClaim {
                item: Some("DEMO-12"),
                ..claim(T, 2, ClaimKind::Claim, Via::Tool)
            };
            assert!(matches!(
                claim_on(c, &for_item, 11)?,
                ClaimOutcome::Queued { position: 1, .. }
            ));
            queue(c, T, 3, Via::Tool, 12);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let held = &claims_on(c)?[0];
            assert_eq!((held.slot, held.item.as_deref()), (2, Some("DEMO-12")));
            let h = release_item_on(c, "DEMO-12", 30)?;
            assert_eq!(
                h,
                vec![Handoff {
                    target: T.into(),
                    from: 2,
                    to: Some(3)
                }]
            );
            let held = &claims_on(c)?[0];
            assert_eq!(
                (held.slot, held.kind, held.item.as_deref()),
                (3, ClaimKind::Claim, None)
            );
            Ok(())
        })
    }

    #[test]
    fn post_tool_use_releases_by_id_or_all_commands() {
        with(|c| {
            let cmd = |target, id| NewClaim {
                tool_use_id: Some(id),
                ..claim(target, 1, ClaimKind::Command, Via::Hook)
            };
            claim_on(c, &cmd("a", "tu-1"), 10)?;
            claim_on(c, &cmd("b", "tu-2"), 10)?;
            claim_on(c, &cmd("e", "tu-2"), 10)?;
            take(c, "c", 1, ClaimKind::Pin, 10);
            take(c, "d", 1, ClaimKind::Claim, 10);
            take(c, "f", 2, ClaimKind::Command, 10);
            queue(c, "a", 3, Via::Hook, 11);

            let h = release_commands_on(c, 1, Some("tu-1"), 20)?;
            assert_eq!(
                h,
                vec![Handoff {
                    target: "a".into(),
                    from: 1,
                    to: Some(3)
                }]
            );
            let h = release_commands_on(c, 1, None, 21)?;
            let released: Vec<_> = h.iter().map(|h| h.target.as_str()).collect();
            assert_eq!(released, vec!["b", "e"]);
            assert_eq!(
                holders(c),
                vec![
                    ("a".into(), 3, ClaimKind::Grant),
                    ("c".into(), 1, ClaimKind::Pin),
                    ("d".into(), 1, ClaimKind::Claim),
                    ("f".into(), 2, ClaimKind::Command),
                ]
            );
            Ok(())
        })
    }

    /// S2 ends up with a delivered grant on `a`, an undelivered grant on
    /// `b`, a command claim on `c`, a tool claim on `d` and a wait on `e`.
    fn slot_2_with_one_of_each(c: &Connection) {
        take(c, "a", 1, ClaimKind::Claim, 10);
        take(c, "b", 1, ClaimKind::Claim, 10);
        take(c, "e", 1, ClaimKind::Claim, 10);
        queue(c, "a", 2, Via::Hook, 11);
        queue(c, "b", 2, Via::Hook, 11);
        release_on(c, "a", Releaser::Slot(1), None, 12).unwrap();
        let delivered = pending_relays_on(c, 2).unwrap()[0].id;
        mark_delivered_on(c, &[delivered], 13).unwrap();
        release_on(c, "b", Releaser::Slot(1), None, 14).unwrap();
        take(c, "c", 2, ClaimKind::Command, 15);
        take(c, "d", 2, ClaimKind::Claim, 15);
        queue(c, "e", 2, Via::Tool, 16);
    }

    #[test]
    fn stop_releases_delivered_grants_only() {
        with(|c| {
            slot_2_with_one_of_each(c);
            let h = release_on_stop_on(c, 2, 20)?;
            let released: Vec<_> = h.iter().map(|h| h.target.as_str()).collect();
            assert_eq!(released, vec!["a", "c"]);
            let left: Vec<_> = holders(c).into_iter().filter(|h| h.1 == 2).collect();
            assert_eq!(
                left,
                vec![
                    ("b".into(), 2, ClaimKind::Grant),
                    ("d".into(), 2, ClaimKind::Claim)
                ]
            );
            assert_eq!(waits_on(c)?.len(), 1);
            Ok(())
        })
    }

    #[test]
    fn session_end_retires_the_slots_pending_relays() {
        let (l, path) = file_ledger("session-end");
        l.transaction(|c| {
            slot_2_with_one_of_each(c);
            queue(c, "b", 3, Via::Hook, 17);
            queue_relay_on(c, &Sender::You, 2, "check DEMO-12", None, 18)?;
            let to_3 = queue_relay_on(c, &Sender::You, 3, "hello", None, 18)?;
            let h = end_session_on(c, 2, 20)?;
            let released: Vec<_> = h.iter().map(|h| h.target.as_str()).collect();
            assert_eq!(released, vec!["a", "b", "c"]);
            assert!(pending_relays_on(c, 2)?.is_empty());
            // A relay already dropped is never marked delivered.
            let dropped: Vec<i64> = relays_on(c, 50)?
                .iter()
                .filter(|r| r.state == RelayState::Dropped)
                .map(|r| r.id)
                .collect();
            assert_eq!(dropped.len(), 2, "the grant relay for b and the message");
            mark_delivered_on(c, &dropped, 21)?;
            assert_eq!(
                texts(c, 3),
                vec!["hello", "S2 has released b. You now hold it."]
            );
            assert!(pending_relays_on(c, 3)?.iter().any(|r| r.id == to_3));
            Ok(())
        })
        .unwrap();
        drop(l);
        let l = Ledger::open(&path).unwrap();
        l.transaction(|c| {
            let dropped: Vec<_> = relays_on(c, 50)?
                .into_iter()
                .filter(|r| r.to == 2 && r.delivered_at.is_none())
                .map(|r| (r.text, r.state, r.dropped_at, r.drop_reason))
                .collect();
            let ended = Some(t("session ended"));
            assert_eq!(
                dropped,
                vec![
                    (
                        t("check DEMO-12"),
                        RelayState::Dropped,
                        Some(20),
                        ended.clone()
                    ),
                    (
                        t("S1 has released b. You now hold it."),
                        RelayState::Dropped,
                        Some(20),
                        ended
                    ),
                ]
            );
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn t(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn drop_slot_hands_on_and_leaves_queues() {
        with(|c| {
            slot_2_with_one_of_each(c);
            queue(c, "b", 3, Via::Hook, 17);
            let h = drop_slot_on(c, 2, 20)?;
            assert_eq!(
                h,
                vec![
                    Handoff {
                        target: "a".into(),
                        from: 2,
                        to: None
                    },
                    Handoff {
                        target: "b".into(),
                        from: 2,
                        to: Some(3)
                    },
                    Handoff {
                        target: "c".into(),
                        from: 2,
                        to: None
                    },
                ]
            );
            assert_eq!(
                holders(c),
                vec![
                    ("b".into(), 3, ClaimKind::Grant),
                    ("d".into(), 2, ClaimKind::Claim),
                    ("e".into(), 1, ClaimKind::Claim),
                ]
            );
            assert!(waits_on(c)?.is_empty());
            assert_eq!(texts(c, 3), vec!["S2 has released b. You now hold it."]);
            Ok(())
        })
    }

    #[test]
    fn release_item_releases_its_claims() {
        with(|c| {
            let for_item = |target, slot, kind, item| NewClaim {
                item: Some(item),
                ..claim(target, slot, kind, Via::Tool)
            };
            claim_on(c, &for_item("a", 1, ClaimKind::Claim, "DEMO-12"), 10)?;
            claim_on(c, &for_item("b", 1, ClaimKind::Command, "DEMO-12"), 10)?;
            claim_on(c, &for_item("c", 1, ClaimKind::Claim, "DEMO-13"), 10)?;
            take(c, "d", 2, ClaimKind::Claim, 10);
            queue(c, "b", 2, Via::Tool, 11);
            let h = release_item_on(c, "DEMO-12", 20)?;
            assert_eq!(
                h,
                vec![
                    Handoff {
                        target: "a".into(),
                        from: 1,
                        to: None
                    },
                    Handoff {
                        target: "b".into(),
                        from: 1,
                        to: Some(2)
                    },
                ]
            );
            assert_eq!(
                holders(c),
                vec![
                    ("b".into(), 2, ClaimKind::Claim),
                    ("c".into(), 1, ClaimKind::Claim),
                    ("d".into(), 2, ClaimKind::Claim),
                ]
            );
            Ok(())
        })
    }

    #[test]
    fn relays_keep_pending_and_recent_delivered_newest_first() {
        with(|c| {
            let ids: Vec<i64> = (0..4)
                .map(|n| queue_relay_on(c, &Sender::You, 2, &format!("m{n}"), None, 10 + n))
                .collect::<Result<_>>()?;
            mark_delivered_on(c, &ids[..3], 20)?;
            let s = queue_relay_on(c, &Sender::Slot { slot: 0 }, 1, "from s0", None, 30)?;
            let got: Vec<_> = relays_on(c, 2)?
                .into_iter()
                .map(|r| (r.id, r.state))
                .collect();
            assert_eq!(
                got,
                vec![
                    (s, RelayState::Pending),
                    (ids[3], RelayState::Pending),
                    (ids[2], RelayState::Delivered),
                    (ids[1], RelayState::Delivered),
                ]
            );
            let r = &relays_on(c, 0)?[0];
            assert_eq!(r.from, Sender::Slot { slot: 0 });
            assert_eq!((r.to, r.at, r.delivered_at), (1, 30, None));
            assert_eq!(r.held, None);
            assert_eq!(pending_relays_on(c, 2)?.len(), 1);
            let d = relays_on(c, 1)?;
            assert_eq!(d[2].delivered_at, Some(20));
            Ok(())
        })
    }

    #[test]
    fn relay_kinds_are_stored_and_read_back() {
        with(|c| {
            let kinds = [
                RelayKind::Note,
                RelayKind::Kickoff { plan: 19 },
                RelayKind::Lock { target: T.into() },
                RelayKind::Ask { ask: 7 },
            ];
            for (n, k) in kinds.iter().enumerate() {
                queue_kind_on(c, &Sender::Overseer, 2, &format!("m{n}"), None, k, 10)?;
            }
            let got: Vec<_> = pending_relays_on(c, 2)?
                .into_iter()
                .map(|r| (r.kind, r.drop_reason))
                .collect();
            assert_eq!(
                got,
                kinds.into_iter().map(|k| (k, None)).collect::<Vec<_>>()
            );
            Ok(())
        })
    }

    fn state_and_reason(c: &Connection, id: i64) -> (RelayState, Option<String>) {
        let r = relay_on(c, id).unwrap().unwrap();
        (r.state, r.drop_reason)
    }

    #[test]
    fn drop_one_relay_by_id_leaves_the_rest_pending() {
        with(|c| {
            let a = queue_relay_on(c, &Sender::You, 2, "first", None, 10)?;
            let b = queue_relay_on(c, &Sender::You, 2, "second", None, 11)?;
            assert_eq!(drop_relay_on(c, a, None, "dropped by you", 20)?, Ok(()));
            assert_eq!(
                state_and_reason(c, a),
                (RelayState::Dropped, Some(t("dropped by you")))
            );
            assert_eq!(texts(c, 2), vec!["second"]);
            assert_eq!(state_and_reason(c, b), (RelayState::Pending, None));
            Ok(())
        })
    }

    #[test]
    fn a_delivered_or_dropped_relay_cannot_be_dropped() {
        with(|c| {
            let done = queue_relay_on(c, &Sender::You, 2, "seen", None, 10)?;
            mark_delivered_on(c, &[done], 11)?;
            assert_eq!(
                drop_relay_on(c, done, None, "dropped by you", 20)?,
                Err(format!(
                    "relay {done} was already delivered, so it cannot be dropped"
                ))
            );
            assert_eq!(state_and_reason(c, done).0, RelayState::Delivered);
            let gone = queue_relay_on(c, &Sender::You, 3, "bye", None, 12)?;
            end_session_on(c, 3, 13)?;
            assert_eq!(
                drop_relay_on(c, gone, None, "dropped by you", 20)?,
                Err(format!("relay {gone} was already dropped (session ended)"))
            );
            assert_eq!(
                drop_relay_on(c, 999, None, "dropped by you", 20)?,
                Err("there is no relay 999".into())
            );
            Ok(())
        })
    }

    #[test]
    fn a_slot_may_drop_only_the_relays_it_sent() {
        with(|c| {
            let mine = queue_relay_on(c, &Sender::Slot { slot: 0 }, 2, "status?", None, 10)?;
            let yours = queue_relay_on(c, &Sender::You, 2, "hello", None, 11)?;
            assert_eq!(
                drop_relay_on(c, yours, Some(0), "dropped by S0", 20)?,
                Err(format!(
                    "relay {yours} was not sent by S0; a session can only drop relays it sent"
                ))
            );
            assert_eq!(
                drop_relay_on(c, mine, Some(0), "dropped by S0", 20)?,
                Ok(())
            );
            assert_eq!(texts(c, 2), vec!["hello"]);
            Ok(())
        })
    }

    #[test]
    fn drop_to_a_slot_counts_and_can_keep_to_one_sender() {
        with(|c| {
            queue_relay_on(c, &Sender::Slot { slot: 0 }, 2, "a", None, 10)?;
            queue_relay_on(c, &Sender::Slot { slot: 0 }, 2, "b", None, 11)?;
            queue_relay_on(c, &Sender::You, 2, "c", None, 12)?;
            queue_relay_on(c, &Sender::Slot { slot: 0 }, 3, "d", None, 13)?;
            assert_eq!(
                drop_relays_from_to_on(c, Some(0), 2, "dropped by S0", 20)?,
                2
            );
            assert_eq!(texts(c, 2), vec!["c"]);
            assert_eq!(drop_relays_to_on(c, 2, "dropped by you", 21)?, 1);
            assert!(texts(c, 2).is_empty());
            assert_eq!(texts(c, 3), vec!["d"]);
            assert_eq!(drop_relays_to_on(c, 2, "dropped by you", 22)?, 0);
            Ok(())
        })
    }

    fn kickoff(c: &Connection, to: SlotId, plan: i64, now: i64) -> i64 {
        let text = format!("plan {plan} for S{to}");
        queue_kind_on(
            c,
            &Sender::Overseer,
            to,
            &text,
            None,
            &RelayKind::Kickoff { plan },
            now,
        )
        .unwrap()
    }

    #[test]
    fn a_newer_plans_kickoff_replaces_a_pending_one() {
        with(|c| {
            let old = kickoff(c, 2, 19, 10);
            let note = queue_relay_on(c, &Sender::You, 2, "hello", None, 11)?;
            let lock = queue_kind_on(
                c,
                &Sender::Overseer,
                2,
                "S1 has released custom:a. You now hold it.",
                None,
                &RelayKind::Lock {
                    target: "custom:a".into(),
                },
                12,
            )?;
            let other_slot = kickoff(c, 3, 19, 13);
            let new = kickoff(c, 2, 20, 20);
            assert_eq!(
                state_and_reason(c, old),
                (
                    RelayState::Dropped,
                    Some(t("replaced by plan 20's kickoff"))
                )
            );
            for id in [note, lock, other_slot, new] {
                assert_eq!(state_and_reason(c, id), (RelayState::Pending, None), "{id}");
            }
            assert_eq!(relay_on(c, old)?.unwrap().dropped_at, Some(20));
            Ok(())
        })
    }

    #[test]
    fn a_delivered_kickoff_and_the_same_plans_kickoff_stay() {
        with(|c| {
            let seen = kickoff(c, 2, 18, 10);
            mark_delivered_on(c, &[seen], 11)?;
            let first = kickoff(c, 2, 20, 12);
            let again = kickoff(c, 2, 20, 13);
            assert_eq!(state_and_reason(c, seen).0, RelayState::Delivered);
            assert_eq!(state_and_reason(c, first).0, RelayState::Pending);
            assert_eq!(state_and_reason(c, again).0, RelayState::Pending);
            Ok(())
        })
    }

    #[test]
    fn a_hand_over_notice_has_kind_lock_and_its_target() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let r = &pending_relays_on(c, 2)?[0];
            assert_eq!(r.kind, RelayKind::Lock { target: T.into() });
            Ok(())
        })
    }

    #[test]
    fn recheck_keeps_a_notice_for_a_target_still_held() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let note = queue_relay_on(c, &Sender::You, 2, "hello", None, 21)?;
            let pending = pending_relays_on(c, 2)?;
            let kept = recheck_lock_notices_on(c, &pending, 30)?;
            assert_eq!(kept, pending);
            assert_eq!(state_and_reason(c, note), (RelayState::Pending, None));
            Ok(())
        })
    }

    #[test]
    fn recheck_drops_a_notice_for_a_target_since_released() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let note = queue_relay_on(c, &Sender::You, 2, "hello", None, 21)?;
            release_on(c, T, Releaser::Slot(2), None, 22)?;
            let pending = pending_relays_on(c, 2)?;
            let notice = pending[0].id;
            let kept = recheck_lock_notices_on(c, &pending, 30)?;
            assert_eq!(kept.iter().map(|r| r.id).collect::<Vec<_>>(), vec![note]);
            assert_eq!(
                state_and_reason(c, notice),
                (RelayState::Dropped, Some(format!("no longer holds {T}")))
            );
            assert_eq!(relay_on(c, notice)?.unwrap().dropped_at, Some(30));
            Ok(())
        })
    }

    #[test]
    fn recheck_drops_a_notice_for_a_target_now_held_by_another() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Hook, 12);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            release_on(c, T, Releaser::Slot(2), None, 21)?;
            assert_eq!(holders(c), vec![(T.into(), 3, ClaimKind::Grant)]);
            let to_2 = pending_relays_on(c, 2)?;
            assert!(recheck_lock_notices_on(c, &to_2, 30)?.is_empty());
            assert_eq!(state_and_reason(c, to_2[0].id).0, RelayState::Dropped);
            let to_3 = pending_relays_on(c, 3)?;
            assert_eq!(recheck_lock_notices_on(c, &to_3, 30)?, to_3);
            Ok(())
        })
    }

    #[test]
    fn claim_stale_takes_all_pending_once_the_oldest_is_old_enough() {
        with(|c| {
            let old = queue_relay_on(c, &Sender::You, 2, "kickoff", None, 10)?;
            let new = queue_relay_on(c, &Sender::You, 2, "and this", None, 100)?;
            let other = queue_relay_on(c, &Sender::You, 3, "not yours", None, 10)?;
            // Nothing queued by 9: nothing taken, all still pending.
            assert!(claim_stale_on(c, 2, 9, 200)?.is_empty());
            assert_eq!(relay_on(c, old)?.unwrap().state, RelayState::Pending);
            let got = claim_stale_on(c, 2, 10, 200)?;
            assert_eq!(got.iter().map(|r| r.id).collect::<Vec<_>>(), vec![old, new]);
            for id in [old, new] {
                assert_eq!(relay_on(c, id)?.unwrap().state, RelayState::Delivered);
            }
            assert_eq!(relay_on(c, other)?.unwrap().state, RelayState::Pending);
            // Taken once only.
            assert!(claim_stale_on(c, 2, 10, 300)?.is_empty());
            Ok(())
        });
    }

    #[test]
    fn claim_batch_leaves_out_a_relay_dropped_since_the_snapshot() {
        with(|c| {
            let a = queue_relay_on(c, &Sender::You, 2, "stale news", None, 10)?;
            let b = queue_relay_on(c, &Sender::You, 2, "hello", None, 11)?;
            let snapshot = pending_relays_on(c, 2)?;
            drop_relay_on(c, a, None, "dropped by you", 20)?.unwrap();
            let kept = claim_batch_on(c, &snapshot, 30)?;
            assert_eq!(kept.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b]);
            assert_eq!(
                state_and_reason(c, a),
                (RelayState::Dropped, Some(t("dropped by you")))
            );
            let got = relay_on(c, b)?.unwrap();
            assert_eq!(
                (got.state, got.delivered_at),
                (RelayState::Delivered, Some(30))
            );
            Ok(())
        })
    }

    #[test]
    fn claim_batch_drops_a_stale_lock_notice() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let note = queue_relay_on(c, &Sender::You, 2, "hello", None, 21)?;
            release_on(c, T, Releaser::Slot(2), None, 22)?;
            let snapshot = pending_relays_on(c, 2)?;
            let kept = claim_batch_on(c, &snapshot, 30)?;
            assert_eq!(kept.iter().map(|r| r.id).collect::<Vec<_>>(), vec![note]);
            assert_eq!(
                state_and_reason(c, snapshot[0].id),
                (RelayState::Dropped, Some(format!("no longer holds {T}")))
            );
            Ok(())
        })
    }

    #[test]
    fn unclaim_puts_a_batch_whose_paste_failed_back_to_pending() {
        with(|c| {
            let a = queue_relay_on(c, &Sender::You, 2, "hello", None, 10)?;
            let snapshot = pending_relays_on(c, 2)?;
            claim_batch_on(c, &snapshot, 30)?;
            assert!(pending_relays_on(c, 2)?.is_empty());
            unclaim_on(c, &[a])?;
            assert_eq!(state_and_reason(c, a), (RelayState::Pending, None));
            assert_eq!(relay_on(c, a)?.unwrap().delivered_at, None);
            Ok(())
        })
    }

    #[test]
    fn hand_dropping_a_lock_notice_hands_the_target_to_the_next_waiter() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            queue(c, T, 3, Via::Hook, 12);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            let notice = pending_relays_on(c, 2)?[0].id;
            assert_eq!(
                drop_relay_on(c, notice, None, "dropped by you", 30)?,
                Ok(())
            );
            assert_eq!(
                state_and_reason(c, notice),
                (RelayState::Dropped, Some(t("dropped by you")))
            );
            assert_eq!(holders(c), vec![(T.into(), 3, ClaimKind::Grant)]);
            assert!(waits_on(c)?.is_empty());
            assert_eq!(
                texts(c, 3),
                vec![format!("S2 has released {T}. You now hold it.")]
            );
            assert!(texts(c, 2).is_empty());
            Ok(())
        })
    }

    #[test]
    fn hand_dropping_a_lock_notice_with_no_waiter_frees_the_target() {
        with(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Tool, 11);
            take(c, "custom:b", 2, ClaimKind::Claim, 12);
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            queue_relay_on(c, &Sender::You, 2, "hello", None, 21)?;
            assert_eq!(drop_relays_from_to_on(c, None, 2, "dropped by you", 30)?, 2);
            // The tool claim made with no notice stays.
            assert_eq!(holders(c), vec![(t("custom:b"), 2, ClaimKind::Claim)]);
            assert!(pending_relays_on(c, 2)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn a_relay_with_a_bad_kind_or_ref_reads_as_a_note() {
        with(|c| {
            let good = queue_relay_on(c, &Sender::You, 2, "fine", None, 10)?;
            for (kind, r) in [
                ("kickoff", None),
                ("kickoff", Some("plan nine")),
                ("lock", None),
                ("lock", Some("")),
                ("bogus", Some("x")),
            ] {
                let id = queue_relay_on(c, &Sender::You, 2, kind, None, 11)?;
                c.execute(
                    "UPDATE relays SET kind = ?2, ref = ?3 WHERE id = ?1",
                    params![id, kind, r],
                )?;
            }
            let all = pending_relays_on(c, 2)?;
            assert_eq!(all.len(), 6);
            assert!(all.iter().all(|r| r.kind == RelayKind::Note), "{all:?}");
            assert_eq!(relay_on(c, good)?.unwrap().kind, RelayKind::Note);
            Ok(())
        })
    }

    /// S1 hands `T` to S2 (queued by `via`) with S3 queued behind it, and
    /// returns S2's notice.
    fn hand_t_to_2(c: &Connection, via: Via) -> i64 {
        take(c, T, 1, ClaimKind::Claim, 10);
        queue(c, T, 2, via, 11);
        queue(c, T, 3, Via::Hook, 12);
        release_on(c, T, Releaser::Slot(1), None, 20).unwrap();
        pending_relays_on(c, 2).unwrap()[0].id
    }

    /// After a hand drop of `notice`, S2 still holds `T` as `kind` and S3
    /// still waits, with nothing new for it.
    fn kept_by_2(c: &Connection, notice: i64, kind: ClaimKind) {
        assert_eq!(
            state_and_reason(c, notice),
            (RelayState::Dropped, Some(t("dropped by you")))
        );
        assert_eq!(holders(c), vec![(T.into(), 2, kind)]);
        let waits: Vec<_> = waits_on(c).unwrap().iter().map(|w| w.slot).collect();
        assert_eq!(waits, vec![3]);
        assert!(texts(c, 3).is_empty());
    }

    #[test]
    fn hand_dropping_the_notice_of_a_grant_in_use_keeps_the_hold() {
        with(|c| {
            let notice = hand_t_to_2(c, Via::Hook);
            assert!(bind_grant_on(c, T, 2, "tu-2", None)?);
            touch_on(c, T, 2, 20)?;
            assert_eq!(
                drop_relay_on(c, notice, None, "dropped by you", 30)?,
                Ok(())
            );
            kept_by_2(c, notice, ClaimKind::Command);
            Ok(())
        })
    }

    #[test]
    fn hand_dropping_the_notice_of_a_pinned_grant_keeps_the_pin() {
        with(|c| {
            let notice = hand_t_to_2(c, Via::Hook);
            assert!(pin_on(c, T, 2, "abc123")?);
            assert_eq!(drop_relays_from_to_on(c, None, 2, "dropped by you", 30)?, 1);
            kept_by_2(c, notice, ClaimKind::Pin);
            assert_eq!(claims_on(c)?[0].pin_revision.as_deref(), Some("abc123"));
            Ok(())
        })
    }

    #[test]
    fn hand_dropping_the_notice_of_a_claim_used_in_its_first_second_keeps_it() {
        with(|c| {
            let notice = hand_t_to_2(c, Via::Tool);
            // Used in the very second it was handed over.
            touch_on(c, T, 2, 20)?;
            assert_eq!(
                drop_relay_on(c, notice, None, "dropped by you", 30)?,
                Ok(())
            );
            kept_by_2(c, notice, ClaimKind::Claim);
            Ok(())
        })
    }

    #[test]
    fn hand_dropping_the_notice_of_a_grant_claimed_again_keeps_it() {
        with(|c| {
            let notice = hand_t_to_2(c, Via::Hook);
            assert_eq!(
                claim_on(c, &claim(T, 2, ClaimKind::Claim, Via::Tool), 20)?,
                ClaimOutcome::AlreadyHeld
            );
            assert_eq!(
                drop_relay_on(c, notice, None, "dropped by you", 30)?,
                Ok(())
            );
            kept_by_2(c, notice, ClaimKind::Claim);
            Ok(())
        })
    }

    #[test]
    fn a_bad_kind_is_warned_about_once_per_relay() {
        // Ids no real row in these tests has: the set is process-wide.
        assert!(first_bad_kind(-41));
        assert!(!first_bad_kind(-41));
        assert!(!first_bad_kind(-41));
        assert!(first_bad_kind(-42));
    }

    /// A ledger in a fresh file, so a test can reopen it.
    fn file_ledger(name: &str) -> (Ledger, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("overseer-table-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ledger.db");
        (Ledger::open(&path).unwrap(), path)
    }

    #[test]
    fn tool_claim_while_hook_queued_makes_the_wait_a_tool_wait() {
        let (l, path) = file_ledger("tool-wait");
        l.transaction(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            queue(c, T, 2, Via::Hook, 11);
            let ask = NewClaim {
                reason: Some("syncing uat"),
                ..claim(T, 2, ClaimKind::Claim, Via::Tool)
            };
            assert!(matches!(
                claim_on(c, &ask, 12)?,
                ClaimOutcome::Queued { position: 1, .. }
            ));
            Ok(())
        })
        .unwrap();
        drop(l);
        let l = Ledger::open(&path).unwrap();
        l.transaction(|c| {
            let (via, reason, at): (String, Option<String>, i64) = c.query_row(
                "SELECT via, reason, at FROM waits WHERE slot = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(
                (via.as_str(), reason.as_deref(), at),
                ("tool", Some("syncing uat"), 11)
            );
            release_on(c, T, Releaser::Slot(1), None, 20)?;
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Claim)]);
            assert_eq!(claims_on(c)?[0].reason.as_deref(), Some("syncing uat"));
            // A delivered handoff relay and a Stop leave a tool claim alone.
            let ids: Vec<i64> = pending_relays_on(c, 2)?.iter().map(|r| r.id).collect();
            mark_delivered_on(c, &ids, 21)?;
            assert!(release_on_stop_on(c, 2, 22)?.is_empty());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn tool_claim_on_a_held_grant_makes_it_a_claim() {
        let (l, path) = file_ledger("grant-claim");
        l.transaction(|c| {
            take(c, T, 1, ClaimKind::Claim, 10);
            let wait = NewClaim {
                reason: Some("deploy"),
                item: Some("DEMO-12"),
                ..claim(T, 2, ClaimKind::Command, Via::Hook)
            };
            claim_on(c, &wait, 11)?;
            release_on(c, T, Releaser::Slot(1), None, 12)?;
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Grant)]);
            let again = NewClaim {
                reason: Some("other"),
                ..claim(T, 2, ClaimKind::Claim, Via::Tool)
            };
            assert_eq!(claim_on(c, &again, 13)?, ClaimOutcome::AlreadyHeld);
            Ok(())
        })
        .unwrap();
        drop(l);
        let l = Ledger::open(&path).unwrap();
        l.transaction(|c| {
            let held = &claims_on(c)?[0];
            assert_eq!(
                (
                    held.kind,
                    held.reason.as_deref(),
                    held.item.as_deref(),
                    held.last_used
                ),
                (ClaimKind::Claim, Some("deploy"), Some("DEMO-12"), 13)
            );
            // The grant relay was delivered, but a claim outlives the Stop.
            let ids: Vec<i64> = pending_relays_on(c, 2)?.iter().map(|r| r.id).collect();
            mark_delivered_on(c, &ids, 14)?;
            assert!(release_on_stop_on(c, 2, 15)?.is_empty());
            assert_eq!(holders(c), vec![(T.into(), 2, ClaimKind::Claim)]);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn waiting_from_sees_only_pending_relays_from_that_slot() {
        with(|c| {
            let s2 = Sender::Slot { slot: 2 };
            assert_eq!(waiting_from_on(c, 2, 0)?, None);
            queue_relay_on(c, &Sender::You, 0, "hi", None, 10)?;
            queue_relay_on(c, &Sender::Slot { slot: 3 }, 0, "hi", None, 10)?;
            assert_eq!(waiting_from_on(c, 2, 0)?, None);
            let first = queue_relay_on(c, &s2, 0, "can you resend #191?", None, 11)?;
            assert_eq!(waiting_from_on(c, 2, 0)?, Some(first));
            assert_eq!(waiting_from_on(c, 2, 1)?, None);
            mark_delivered_on(c, &[first], 12)?;
            assert_eq!(waiting_from_on(c, 2, 0)?, None);
            Ok(())
        })
    }

    #[test]
    fn unanswered_from_counts_one_reply() {
        with(|c| {
            let s0 = Sender::Slot { slot: 0 };
            let s2 = Sender::Slot { slot: 2 };
            assert_eq!(unanswered_from_on(c, 2, 0)?, None);
            let first = queue_relay_on(c, &s0, 2, "check uat/root", None, 10)?;
            assert_eq!(unanswered_from_on(c, 2, 0)?, None);
            mark_delivered_on(c, &[first], 11)?;
            let second = queue_relay_on(c, &s0, 2, "and staging-eu", None, 12)?;
            queue_relay_on(c, &Sender::You, 2, "hi", None, 12)?;
            assert_eq!(unanswered_from_on(c, 2, 0)?, Some(first));
            assert_eq!(unanswered_from_on(c, 2, 1)?, None);
            queue_relay_on(c, &s2, 0, "done", Some(first), 13)?;
            assert_eq!(unanswered_from_on(c, 2, 0)?, None);
            mark_delivered_on(c, &[second], 14)?;
            assert_eq!(unanswered_from_on(c, 2, 0)?, Some(second));
            Ok(())
        })
    }
}
