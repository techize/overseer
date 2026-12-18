//! Asks (#244): a slot asks S0 with `ask_s0`, S0 answers with
//! `answer_slot` or sends it to the user with `escalate_to_user`, and the
//! user answers an escalation or overrules an answer. Every ask is a ledger
//! row; its question and answers travel as `RelayKind::Ask` relays from
//! Overseer, so they never count toward `notify_session`'s limit.

use overseer_proto::msg::{
    slot_name, AnsweredBy, Ask, AskKind, AskReply, AskState, EscalatedWhy, RelayKind, Response,
    Sender, SlotId,
};
use rusqlite::Connection;

use super::{
    clean_line, clean_text_up_to, coordinator_only, error, AskLimits, CoordService, MAX_TEXT,
};
use crate::ledger::{
    add_ask_on, answer_ask_on, ask_on, escalate_ask_on, live_asks_on, overrule_ask_on,
    point_ask_on, set_ask_default_on, set_ask_relay_on, slot_ask_on, slot_live_asks_on,
    withdraw_asks_on, Escalation, NewAsk,
};
use crate::locks::table::{drop_ask_relays_on, queue_kind_on};
use crate::locks::LockService;
use crate::manager::valid_id;

/// The longest question, in characters.
pub const MAX_QUESTION: usize = 2000;
/// The most lines `checked` may have.
pub const MAX_CHECKED: usize = 5;

/// `checked` when S0 is not running.
pub const NO_S0: &str = "S0 is not running";
/// `checked` when S0 let the deadline pass.
pub const TIMED_OUT: &str = "S0 did not answer in time";
/// `checked` when S0 let the deadline pass after the user's pointer.
pub const POINTER_IGNORED: &str = "S0 did not follow your pointer";

/// When open ask `a` goes to the user: [`AskLimits::answer_secs`] after its
/// relay was typed into S0 (once it was), or [`AskLimits::ask_secs`] after
/// its round began, whichever is first. Both are doubled for an ask that
/// does not block. Only stored times count, so a restart changes nothing.
pub fn deadline(a: &Ask, l: AskLimits) -> i64 {
    let k = if a.blocking { 1 } else { 2 };
    let by_round = a.round_at + l.ask_secs * k;
    match a.delivered_at {
        Some(d) => (d + l.answer_secs * k).min(by_round),
        None => by_round,
    }
}

/// A slot's `ask_s0`.
#[derive(Debug, Clone)]
pub struct AskQuestion {
    pub question: String,
    pub kind: AskKind,
    pub blocking: bool,
    pub item: Option<String>,
}

/// S0's `escalate_to_user`.
#[derive(Debug, Clone, Default)]
pub struct EscalationAsk {
    pub need: String,
    pub checked: Vec<String>,
    pub default: Option<String>,
}

/// The name a kind is shown under: `approach`, `scope`.
fn kind_name(kind: AskKind) -> &'static str {
    match kind {
        AskKind::Next => "next",
        AskKind::Approach => "approach",
        AskKind::Context => "context",
        AskKind::Ownership => "ownership",
        AskKind::Scope => "scope",
        AskKind::Idle => "idle",
        AskKind::Other => "other",
    }
}

/// `text`, then `rest` after a space, with a full stop between them unless
/// `text` already ends a sentence.
fn then(text: &str, rest: &str) -> String {
    let text = text.trim_end();
    if text.contains('\n') {
        format!("{text}\n{rest}")
    } else if text.ends_with(['.', '?', '!', ':']) {
        format!("{text} {rest}")
    } else {
        format!("{text}. {rest}")
    }
}

/// The relay that puts ask `a` of `slot` to S0: `S3 asks (ask #7, DEMO-12,
/// approach, blocking): <question> Answer with answer_slot or
/// escalate_to_user.` An ask the daemon filed reads `Overseer asks for S3`,
/// and one that does not block also names notify_session.
pub fn ask_relay(slot: SlotId, a: &Ask) -> String {
    let who = if a.by_daemon {
        format!("Overseer asks for {}", slot_name(slot))
    } else {
        format!("{} asks", slot_name(slot))
    };
    let mut tags = vec![format!("ask #{}", a.id)];
    if let Some(item) = a.item.as_deref().filter(|i| !i.is_empty()) {
        tags.push(item.to_string());
    }
    tags.push(kind_name(a.kind).to_string());
    tags.push(
        if a.blocking {
            "blocking"
        } else {
            "not blocking"
        }
        .to_string(),
    );
    then(
        &format!("{who} ({}): {}", tags.join(", "), a.question),
        if a.by_daemon && !a.blocking {
            // A message answers it too (#251).
            "Answer with answer_slot, escalate_to_user or notify_session."
        } else {
            "Answer with answer_slot or escalate_to_user."
        },
    )
}

/// S0's answer, to the slot.
pub fn answer_relay(id: i64, answer: &str, source: &str) -> String {
    format!("S0 answers ask #{id}: {answer} (source: {source})")
}

/// To the slot, once its ask is with the user.
pub fn escalated_relay(id: i64) -> String {
    format!("ask #{id} is with the user. Do not expect S0 to answer it.")
}

/// The user took S0's default.
pub fn go_with_yours_relay(id: i64, default: &str) -> String {
    format!("The user says go with S0's default for ask #{id}: {default}")
}

/// The user's own answer, to the slot.
pub fn user_answer_relay(id: i64, text: &str) -> String {
    format!("The user answers ask #{id}: {text}")
}

/// To S0, after the user answered a slot directly.
pub fn fyi_relay(slot: SlotId, id: i64, text: &str) -> String {
    format!(
        "FYI: the user answered {}'s ask #{id} directly: {text}",
        slot_name(slot)
    )
}

/// The user's pointer, to S0.
pub fn pointer_relay(id: i64, text: &str) -> String {
    then(
        &format!("The user points to: {text}"),
        &format!("Follow it and answer ask #{id} with answer_slot."),
    )
}

/// The user's overrule, to the slot and to S0.
pub fn overrule_relay(id: i64, text: &str) -> String {
    format!("The user overrules S0's answer to ask #{id}: {text}")
}

/// To the slot, when its kickoff's context ask closes unanswered.
pub fn context_withdrawn_relay(id: i64) -> String {
    format!(
        "Ask #{id} (outside context) closed without an answer. Go on and note \"no outside context\"."
    )
}

/// The first line of `text`, cut to a line's length, for a `need` the
/// daemon fills in itself.
pub(crate) fn need_of(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let line = line.trim();
    let max = super::MAX_APPROVAL_LINE;
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let cut: String = line.chars().take(max - 3).collect();
        format!("{cut}...")
    }
}

/// Queues `text` from Overseer to `to` as a relay about ask `ask`.
fn relay_on(conn: &Connection, to: SlotId, ask: i64, text: &str, now: i64) -> anyhow::Result<i64> {
    queue_kind_on(
        conn,
        &Sender::Overseer,
        to,
        text,
        None,
        &RelayKind::Ask { ask },
        now,
    )
}

/// Escalates open ask `a` from the daemon (S0 not running, a timeout, a
/// slot off track) and tells the slot. False when it was no longer open.
pub(crate) fn escalate_by_daemon_on(
    conn: &Connection,
    a: &Ask,
    checked: &str,
    why: EscalatedWhy,
    now: i64,
) -> anyhow::Result<bool> {
    let need = need_of(&a.question);
    let checked = [checked.to_string()];
    let e = Escalation {
        need: &need,
        checked: &checked,
        default: None,
        why,
    };
    if !escalate_ask_on(conn, a.id, &e, now)? {
        return Ok(false);
    }
    relay_on(conn, a.slot, a.id, &escalated_relay(a.id), now)?;
    Ok(true)
}

/// Withdraws open context ask `a` and tells the slot to go on without it.
pub(crate) fn withdraw_context_on(conn: &Connection, a: &Ask, now: i64) -> anyhow::Result<()> {
    let ids = withdraw_asks_on(conn, a.slot, Some(&[AskKind::Context]), now)?;
    for id in ids {
        drop_ask_relays_on(conn, id, "withdrawn", now)?;
        relay_on(conn, a.slot, id, &context_withdrawn_relay(id), now)?;
    }
    Ok(())
}

/// Files `new` and sends it on: to S0 when `s0_live`, else straight to the
/// user. Returns the ask's id and whether it was escalated.
fn file_on(
    conn: &Connection,
    new: &NewAsk,
    s0_live: bool,
    now: i64,
) -> anyhow::Result<(i64, bool)> {
    let id = add_ask_on(conn, new, now)?;
    let a = ask_on(conn, id)?.ok_or_else(|| anyhow::anyhow!("ask #{id} not found"))?;
    if s0_live {
        let relay = relay_on(conn, 0, id, &ask_relay(new.slot, &a), now)?;
        set_ask_relay_on(conn, id, relay, now)?;
        return Ok((id, false));
    }
    escalate_by_daemon_on(conn, &a, NO_S0, EscalatedWhy::NoS0, now)?;
    Ok((id, true))
}

impl CoordService {
    /// `ask_s0`: `slot` asks S0. One of its own asks may be open or with
    /// the user at a time; asks the daemon files for it do not count.
    pub fn ask_s0(
        &self,
        slot: SlotId,
        q: &AskQuestion,
        s0_live: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if !valid_id(slot) {
            return error(format!("invalid slot id {slot}"));
        }
        if slot == 0 {
            return error("S0 cannot ask itself");
        }
        match q.kind {
            AskKind::Idle => return error("only Overseer files idle asks"),
            AskKind::Other => {
                return error("kind must be next, approach, context, ownership or scope")
            }
            _ => {}
        }
        let question = match clean_text_up_to(&q.question, "question", MAX_QUESTION) {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        let item = q.item.as_deref().map(str::trim).filter(|i| !i.is_empty());
        let new = NewAsk {
            slot,
            item,
            kind: q.kind,
            question: &question,
            blocking: q.blocking,
            by_daemon: false,
        };
        let done = locks.change("ask", |conn| {
            if let Some(open) = slot_ask_on(conn, slot)? {
                return Ok(Err(format!("ask #{open} is still open; wait for it")));
            }
            file_on(conn, &new, s0_live, now).map(Ok)
        });
        let reply = match done {
            Ok(Ok((id, false))) => {
                format!("ask #{id} is with S0; the answer will be typed in here")
            }
            Ok(Ok((id, true))) => format!(
                "S0 is not running, so ask #{id} is with the user; the answer will be typed in here"
            ),
            Ok(Err(refusal)) => return error(refusal),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        self.announce();
        Response::Text { text: reply }
    }

    /// Files an ask for a slot from the daemon (a kickoff's context ask, an
    /// idle pickup), sent on as `ask_s0` does. A context ask is never sent
    /// to the user: with S0 not running it is not filed.
    pub(crate) fn file_ask(
        &self,
        new: &NewAsk,
        s0_live: bool,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<i64> {
        if !s0_live && new.kind == AskKind::Context {
            anyhow::bail!("S0 is not running");
        }
        let (id, _) = locks.change("daemon ask", |conn| file_on(conn, new, s0_live, now))?;
        self.announce();
        Ok(id)
    }

    /// `answer_slot`: S0 answers ask `ask`. An empty answer is allowed only
    /// for an idle pickup, to leave the slot idle on purpose: it is logged
    /// and nothing is typed in.
    pub fn answer_slot(
        &self,
        from: Option<SlotId>,
        ask: i64,
        answer: &str,
        source: &str,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if let Err(message) = coordinator_only(from, "answer asks") {
            return error(message);
        }
        let a = match self.ledger.ask(ask) {
            Ok(Some(a)) => a,
            Ok(None) => return error(format!("there is no ask #{ask}")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        if a.kind == AskKind::Scope {
            return error("scope changes go to the user; use escalate_to_user");
        }
        let answer = answer.replace('\u{2014}', "-");
        let answer = answer.trim();
        let quiet = answer.is_empty();
        if quiet && a.kind != AskKind::Idle {
            return error("the answer is empty");
        }
        if answer.chars().count() > MAX_TEXT {
            return error(format!("the answer is longer than {MAX_TEXT} characters"));
        }
        let source = match clean_line(source, "source", quiet) {
            Ok(s) => s,
            Err(message) => return error(message),
        };
        let done = locks.change("answer ask", |conn| {
            let Some(a) = ask_on(conn, ask)? else {
                return Ok(Err(format!("there is no ask #{ask}")));
            };
            match a.state {
                AskState::Open => {}
                AskState::Escalated if quiet => {
                    return Ok(Err(format!("ask #{ask} is with the user")))
                }
                AskState::Escalated => {
                    return Ok(if set_ask_default_on(conn, ask, answer)? {
                        Ok(Some(format!(
                            "ask #{ask} is with the user; your answer is now its default"
                        )))
                    } else {
                        Err(format!(
                            "ask #{ask} is with the user and already has a default"
                        ))
                    });
                }
                _ => return Ok(Err(format!("ask #{ask} is not waiting"))),
            }
            // After the user's pointer, S0's answer settles the user's item.
            let state = if a.pointed {
                AskState::Settled
            } else {
                AskState::Answered
            };
            if !answer_ask_on(conn, ask, answer, &source, AnsweredBy::S0, state, None, now)? {
                return Ok(Err(format!("ask #{ask} is not waiting")));
            }
            if !quiet {
                relay_on(conn, a.slot, ask, &answer_relay(ask, answer, &source), now)?;
            }
            Ok(Ok(None))
        });
        let resp = match done {
            Ok(Ok(None)) => Response::Ok,
            Ok(Ok(Some(text))) => Response::Text { text },
            Ok(Err(refusal)) => return error(refusal),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        self.announce();
        resp
    }

    /// `escalate_to_user`: S0 turns ask `ask` into one item for the user.
    /// Once per ask: after a pointer, S0 must answer.
    pub fn escalate(
        &self,
        from: Option<SlotId>,
        ask: i64,
        e: &EscalationAsk,
        locks: &LockService,
        now: i64,
    ) -> Response {
        if let Err(message) = coordinator_only(from, "escalate asks") {
            return error(message);
        }
        let a = match self.ledger.ask(ask) {
            Ok(Some(a)) => a,
            Ok(None) => return error(format!("there is no ask #{ask}")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        match a.state {
            AskState::Open if a.escalated_at.is_some() || a.pointed => {
                return error(format!(
                    "ask #{ask} was escalated once; answer it with answer_slot"
                ))
            }
            AskState::Open => {}
            AskState::Escalated => return error(format!("ask #{ask} is already with the user")),
            _ => return error(format!("ask #{ask} is not waiting")),
        }
        let need = match clean_line(&e.need, "need", false) {
            Ok(n) => n,
            Err(message) => return error(message),
        };
        let mut checked = Vec::new();
        for line in &e.checked {
            match clean_line(line, "checked line", true) {
                Ok(l) if l.is_empty() => {}
                Ok(l) => checked.push(l),
                Err(message) => return error(message),
            }
        }
        if checked.len() > MAX_CHECKED {
            return error(format!("give at most {MAX_CHECKED} checked lines"));
        }
        let default = match e
            .default
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            Some(d) => match clean_text_up_to(d, "default", MAX_TEXT) {
                Ok(d) => Some(d),
                Err(message) => return error(message),
            },
            None if a.kind == AskKind::Scope => None,
            None => return error("give a default: what you would do"),
        };
        let why = if a.kind == AskKind::Scope {
            EscalatedWhy::Scope
        } else {
            EscalatedWhy::S0
        };
        let esc = Escalation {
            need: &need,
            checked: &checked,
            default: default.as_deref(),
            why,
        };
        let done = locks.change("escalate ask", |conn| {
            if !escalate_ask_on(conn, ask, &esc, now)? {
                return Ok(false);
            }
            relay_on(conn, a.slot, ask, &escalated_relay(ask), now)?;
            Ok(true)
        });
        match done {
            Ok(true) => {}
            Ok(false) => return error(format!("ask #{ask} is not waiting")),
            Err(e) => return error(format!("ledger: {e:#}")),
        }
        self.announce();
        Response::Text {
            text: format!("ask #{ask} is with the user"),
        }
    }

    /// `AnswerAsk`: the user answers escalated ask `id`, or with an answer
    /// one still with S0. The first answer settles it; a second finds
    /// nothing waiting.
    pub fn answer_ask(
        &self,
        id: i64,
        reply: &AskReply,
        s0_live: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        let reply = match reply {
            // Empty is "leave it idle", for an idle pickup only (checked
            // below, once the ask is read).
            AskReply::Answer { text } if text.trim().is_empty() => AskReply::Answer {
                text: String::new(),
            },
            AskReply::Answer { text } => match clean_text_up_to(text, "answer", MAX_TEXT) {
                Ok(text) => AskReply::Answer { text },
                Err(message) => return error(message),
            },
            AskReply::Pointer { text } => match clean_text_up_to(text, "pointer", MAX_TEXT) {
                Ok(text) => AskReply::Pointer { text },
                Err(message) => return error(message),
            },
            AskReply::GoWithYours => AskReply::GoWithYours,
        };
        let done = locks.change("answer escalation", |conn| {
            // An answer may also take an ask still with S0 (#251); a
            // pointer or S0's default needs it with the user.
            let a = match ask_on(conn, id)? {
                Some(a) if a.state == AskState::Escalated => a,
                Some(a) if a.state == AskState::Open && matches!(reply, AskReply::Answer { .. }) => {
                    a
                }
                _ => return Ok(Err(format!("ask #{id} is not waiting"))),
            };
            let with_s0 = a.state == AskState::Open;
            // Nothing typed in suits only an ask Overseer filed that does
            // not block: an idle pickup or a context ask.
            let may_close = a.kind == AskKind::Idle || (a.by_daemon && !a.blocking);
            match &reply {
                AskReply::GoWithYours => {
                    let Some(default) = a.default_answer.as_deref() else {
                        return Ok(Err(format!("ask #{id} has no default")));
                    };
                    let source = a.source.as_deref().unwrap_or("S0's default");
                    if !answer_ask_on(
                        conn,
                        id,
                        default,
                        source,
                        AnsweredBy::Default,
                        AskState::Settled,
                        Some(&reply),
                        now,
                    )? {
                        return Ok(Err(format!("ask #{id} is not waiting")));
                    }
                    relay_on(conn, a.slot, id, &go_with_yours_relay(id, default), now)?;
                }
                AskReply::Answer { text } if text.is_empty() && !may_close => {
                    return Ok(Err("the answer is empty".into()));
                }
                // Leave idle: settled, nothing typed in, so the slot starts
                // no turn and is not picked up again until it next stops.
                AskReply::Answer { text } if text.is_empty() => {
                    if !answer_ask_on(
                        conn,
                        id,
                        "",
                        "the user",
                        AnsweredBy::User,
                        AskState::Settled,
                        Some(&reply),
                        now,
                    )? {
                        return Ok(Err(format!("ask #{id} is not waiting")));
                    }
                    if with_s0 {
                        drop_ask_relays_on(conn, id, "answered by the user", now)?;
                    }
                }
                AskReply::Answer { text } => {
                    if !answer_ask_on(
                        conn,
                        id,
                        text,
                        "the user",
                        AnsweredBy::User,
                        AskState::Settled,
                        Some(&reply),
                        now,
                    )? {
                        return Ok(Err(format!("ask #{id} is not waiting")));
                    }
                    if with_s0 {
                        drop_ask_relays_on(conn, id, "answered by the user", now)?;
                    }
                    relay_on(conn, a.slot, id, &user_answer_relay(id, text), now)?;
                    if s0_live {
                        relay_on(conn, 0, id, &fyi_relay(a.slot, id, text), now)?;
                    }
                }
                AskReply::Pointer { .. } if a.kind == AskKind::Scope => {
                    return Ok(Err(format!(
                        "ask #{id} is a scope change, which S0 cannot answer; answer it yourself"
                    )));
                }
                AskReply::Pointer { text } => {
                    if !s0_live {
                        return Ok(Err(format!(
                            "S0 is not running, so it cannot follow a pointer; answer ask #{id} yourself"
                        )));
                    }
                    if !point_ask_on(conn, id, &reply, now)? {
                        return Ok(Err(format!("ask #{id} is not waiting")));
                    }
                    let relay = relay_on(conn, 0, id, &pointer_relay(id, text), now)?;
                    set_ask_relay_on(conn, id, relay, now)?;
                }
            }
            Ok(Ok(()))
        });
        match done {
            Ok(Ok(())) => {}
            Ok(Err(refusal)) => return error(refusal),
            Err(e) => return error(format!("ledger: {e:#}")),
        }
        self.announce();
        Response::Ok
    }

    /// `OverruleAsk`: the user corrects an answered or settled ask. The
    /// slot and S0 are both told; the row keeps the original answer.
    pub fn overrule_ask(
        &self,
        id: i64,
        text: &str,
        slot_live: bool,
        locks: &LockService,
        now: i64,
    ) -> Response {
        let a = match self.ledger.ask(id) {
            Ok(Some(a)) => a,
            Ok(None) => return error(format!("there is no ask #{id}")),
            Err(e) => return error(format!("ledger: {e:#}")),
        };
        if !slot_live {
            return error(format!("{} has ended", slot_name(a.slot)));
        }
        let text = match clean_text_up_to(text, "overrule", MAX_TEXT) {
            Ok(t) => t,
            Err(message) => return error(message),
        };
        let done = locks.change("overrule ask", |conn| {
            if !overrule_ask_on(conn, id, &text, now)? {
                return Ok(false);
            }
            let line = overrule_relay(id, &text);
            relay_on(conn, a.slot, id, &line, now)?;
            relay_on(conn, 0, id, &line, now)?;
            Ok(true)
        });
        match done {
            Ok(true) => {}
            Ok(false) if a.overruled_at.is_some() => {
                return error(format!("ask #{id} was already overruled"))
            }
            Ok(false) => return error(format!("ask #{id} has no answer to overrule")),
            Err(e) => return error(format!("ledger: {e:#}")),
        }
        self.announce();
        Response::Ok
    }

    /// Sends every open ask past its [`deadline`] on: a context ask closes
    /// with a go-on note to the slot, any other goes to the user, saying S0
    /// did not answer in time (or did not follow the user's pointer).
    /// Returns how many moved.
    pub fn expire_asks(&self, locks: &LockService, now: i64) -> usize {
        let limits = self.limits;
        let due: Vec<Ask> = match self.ledger.live_asks() {
            Ok(all) => all
                .into_iter()
                .filter(|a| a.state == AskState::Open && now >= deadline(a, limits))
                .collect(),
            Err(e) => {
                tracing::warn!("reading asks: {e:#}");
                return 0;
            }
        };
        if due.is_empty() {
            return 0;
        }
        let done = locks.change("ask deadlines", |conn| {
            let mut n = 0;
            for a in &due {
                if a.kind == AskKind::Context {
                    withdraw_context_on(conn, a, now)?;
                    n += 1;
                    continue;
                }
                let checked = if a.pointed {
                    POINTER_IGNORED
                } else {
                    TIMED_OUT
                };
                if escalate_by_daemon_on(conn, a, checked, EscalatedWhy::Timeout, now)? {
                    n += 1;
                }
            }
            Ok(n)
        });
        match done {
            Ok(n) => {
                if n > 0 {
                    self.announce();
                }
                n
            }
            Err(_) => 0,
        }
    }

    /// Files an idle pickup for `new.slot` that goes straight to the user
    /// as off track (the loop guard).
    pub(crate) fn file_off_track(
        &self,
        new: &NewAsk,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<i64> {
        let checked = format!(
            "{} was picked up idle {} times in {} minutes with no progress report",
            slot_name(new.slot),
            super::idle::LOOP_PICKUPS,
            super::idle::LOOP_WINDOW / 60
        );
        let id = locks.change("off-track ask", |conn| {
            let id = add_ask_on(conn, new, now)?;
            let a = ask_on(conn, id)?.ok_or_else(|| anyhow::anyhow!("ask #{id} not found"))?;
            escalate_by_daemon_on(conn, &a, &checked, EscalatedWhy::OffTrack, now)?;
            Ok(id)
        })?;
        self.announce();
        Ok(id)
    }

    /// A slot's session ended: a worker's asks are withdrawn with their
    /// relays; S0's end sends every open ask to the user, except context
    /// asks, which close with a go-on note to the slot. True when any
    /// changed.
    pub(crate) fn asks_on_session_end(
        &self,
        slot: SlotId,
        locks: &LockService,
        now: i64,
    ) -> anyhow::Result<bool> {
        if slot != 0 {
            let ids = locks.change("withdraw asks", |conn| {
                let ids = withdraw_asks_on(conn, slot, None, now)?;
                for id in &ids {
                    drop_ask_relays_on(conn, *id, "session ended", now)?;
                }
                Ok(ids)
            })?;
            return Ok(!ids.is_empty());
        }
        locks.change("asks without S0", |conn| {
            let mut changed = false;
            for a in live_asks_on(conn)? {
                if a.state != AskState::Open {
                    continue;
                }
                if a.kind == AskKind::Context {
                    withdraw_context_on(conn, &a, now)?;
                } else {
                    escalate_by_daemon_on(conn, &a, NO_S0, EscalatedWhy::NoS0, now)?;
                }
                changed = true;
            }
            Ok(changed)
        })
    }
}

/// What S0's `notify_session` to a slot does about the slot's open asks.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NotifyAsks {
    /// No ask in the way.
    Pass,
    /// Every open ask was filed by Overseer and does not block (an idle
    /// pickup, a context ask): the message answers them.
    Answers(Vec<Ask>),
    /// A slot's own or blocking ask, or one with the user: S0 must use
    /// answer_slot.
    Refuse(String),
}

/// How S0 proceeds when it cannot use answer_slot (a session started
/// before the tool existed, #251).
fn refusal_text(to: SlotId, id: i64) -> String {
    format!(
        "{} has ask #{id} open; answer it with answer_slot. If answer_slot is not in \
         your tool list, ask the user to restart S0, or to answer it on the board or \
         with `overseer ctl ask answer {id} <text>`.",
        slot_name(to)
    )
}

/// Whether S0 may message `to` while `to` has asks open or escalated, and
/// which asks the message answers. Only S0 to a worker is checked.
pub(crate) fn notify_asks_on(
    conn: &Connection,
    from: Option<SlotId>,
    to: SlotId,
) -> anyhow::Result<NotifyAsks> {
    if from != Some(0) || to == 0 {
        return Ok(NotifyAsks::Pass);
    }
    let live = slot_live_asks_on(conn, to)?;
    if live.is_empty() {
        return Ok(NotifyAsks::Pass);
    }
    if let Some(a) = live
        .iter()
        .find(|a| !a.by_daemon || a.blocking || a.state != AskState::Open)
    {
        return Ok(NotifyAsks::Refuse(refusal_text(to, a.id)));
    }
    Ok(NotifyAsks::Answers(live))
}

/// Closes `asks` as answered by S0 with its message `text`, as answer_slot
/// would, without typing anything more in: the message is the answer.
pub(crate) fn answer_by_notify_on(
    conn: &Connection,
    asks: &[Ask],
    text: &str,
    now: i64,
) -> anyhow::Result<()> {
    let text = text.replace('\u{2014}', "-");
    for a in asks {
        let state = if a.pointed {
            AskState::Settled
        } else {
            AskState::Answered
        };
        answer_ask_on(
            conn,
            a.id,
            text.trim(),
            "notify_session",
            AnsweredBy::S0,
            state,
            None,
            now,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coord::tests::{rig, Rig};
    use overseer_proto::msg::Relay;

    fn q(kind: AskKind, blocking: bool) -> AskQuestion {
        AskQuestion {
            question: "Which retry?".into(),
            kind,
            blocking,
            item: Some("DEMO-12".into()),
        }
    }

    fn refusal(r: Response) -> String {
        match r {
            Response::Error { message } => message,
            other => panic!("not refused: {other:?}"),
        }
    }

    fn pending(r: &Rig, to: SlotId) -> Vec<Relay> {
        let mut v: Vec<Relay> = r
            .ledger
            .lock_view(10, 3600)
            .unwrap()
            .relays
            .into_iter()
            .filter(|x| x.to == to && x.state == overseer_proto::RelayState::Pending)
            .collect();
        v.sort_by_key(|x| x.id);
        v
    }

    fn texts(r: &Rig, to: SlotId) -> Vec<String> {
        pending(r, to).into_iter().map(|x| x.text).collect()
    }

    fn ask(r: &Rig, kind: AskKind, blocking: bool, s0_live: bool) -> Response {
        r.coord.ask_s0(3, &q(kind, blocking), s0_live, &r.locks, 10)
    }

    fn context(r: &Rig) -> i64 {
        let new = NewAsk {
            slot: 3,
            item: Some("DEMO-12"),
            kind: AskKind::Context,
            question: "Gather outside context for DEMO-12.",
            blocking: false,
            by_daemon: true,
        };
        r.coord.file_ask(&new, true, &r.locks, 5).unwrap()
    }

    fn escalation(default: Option<&str>) -> EscalationAsk {
        EscalationAsk {
            need: "A retry policy for demo-api".into(),
            checked: vec!["ticket description".into(), "#platform thread".into()],
            default: default.map(String::from),
        }
    }

    #[test]
    fn one_open_ask_per_slot() {
        let r = rig();
        context(&r);
        assert!(matches!(
            ask(&r, AskKind::Approach, true, true),
            Response::Text { .. }
        ));
        assert_eq!(
            refusal(ask(&r, AskKind::Next, false, true)),
            "ask #2 is still open; wait for it"
        );
        // The context ask is #1; the slot's own is #2.
        let r = rig();
        ask(&r, AskKind::Approach, true, true);
        assert_eq!(
            refusal(ask(&r, AskKind::Next, false, true)),
            "ask #1 is still open; wait for it"
        );
    }

    #[test]
    fn s0_cannot_ask_and_slots_cannot_file_idle() {
        let r = rig();
        assert_eq!(
            refusal(
                r.coord
                    .ask_s0(0, &q(AskKind::Next, true), true, &r.locks, 10)
            ),
            "S0 cannot ask itself"
        );
        assert_eq!(
            refusal(ask(&r, AskKind::Idle, false, true)),
            "only Overseer files idle asks"
        );
        assert!(r.ledger.live_asks().unwrap().is_empty());
    }

    #[test]
    fn the_question_is_relayed_to_s0() {
        let r = rig();
        assert_eq!(
            ask(&r, AskKind::Approach, true, true),
            Response::Text {
                text: "ask #1 is with S0; the answer will be typed in here".into()
            }
        );
        let to_s0 = pending(&r, 0);
        assert_eq!(to_s0.len(), 1);
        assert_eq!(
            to_s0[0].text,
            "S3 asks (ask #1, DEMO-12, approach, blocking): Which retry? Answer with answer_slot or escalate_to_user."
        );
        assert_eq!(to_s0[0].kind, RelayKind::Ask { ask: 1 });
        assert_eq!(to_s0[0].from, Sender::Overseer);
        let waiting = r
            .ledger
            .transaction(|c| crate::locks::table::waiting_from_on(c, 3, 0))
            .unwrap();
        assert_eq!(waiting, None);
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!((a.state, a.round_at), (AskState::Open, 10));
    }

    #[test]
    fn s0_not_running_escalates_at_once() {
        let r = rig();
        assert!(matches!(
            ask(&r, AskKind::Next, true, false),
            Response::Text { .. }
        ));
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.escalated_why, Some(EscalatedWhy::NoS0));
        assert_eq!(a.checked, vec!["S0 is not running".to_string()]);
        assert_eq!(a.default_answer, None);
        assert_eq!(a.need.as_deref(), Some("Which retry?"));
        assert_eq!(
            texts(&r, 3),
            vec!["ask #1 is with the user. Do not expect S0 to answer it.".to_string()]
        );
        assert!(pending(&r, 0).is_empty());
    }

    #[test]
    fn answer_slot_logs_and_relays() {
        let r = rig();
        ask(&r, AskKind::Approach, true, true);
        assert_eq!(
            r.coord.answer_slot(
                Some(0),
                1,
                "Use backoff.",
                "ticket description",
                &r.locks,
                20
            ),
            Response::Ok
        );
        assert_eq!(
            texts(&r, 3),
            vec!["S0 answers ask #1: Use backoff. (source: ticket description)".to_string()]
        );
        let all = r.ledger.asks_since(0).unwrap();
        assert_eq!(all[0].answered_by, Some(AnsweredBy::S0));
        assert_eq!(all[0].state, AskState::Answered);
        let v = r.coord.view();
        let s3 = v.slots.iter().find(|s| s.slot == 3).unwrap();
        assert_eq!(s3.last_decision, Some(1));
        // Answered at 20, long before today: not in the view's log.
        assert!(v.asks.is_empty());
        assert_eq!(
            refusal(r.coord.answer_slot(Some(0), 1, "again", "s", &r.locks, 30)),
            "ask #1 is not waiting"
        );
    }

    #[test]
    fn only_s0_answers() {
        let r = rig();
        ask(&r, AskKind::Approach, true, true);
        assert_eq!(
            refusal(r.coord.answer_slot(Some(2), 1, "x", "y", &r.locks, 20)),
            "only the coordinator (S0) can answer asks"
        );
        assert_eq!(
            refusal(
                r.coord
                    .escalate(Some(2), 1, &escalation(Some("x")), &r.locks, 20)
            ),
            "only the coordinator (S0) can escalate asks"
        );
    }

    #[test]
    fn a_scope_ask_cannot_be_answered() {
        let r = rig();
        ask(&r, AskKind::Scope, true, true);
        assert_eq!(
            refusal(
                r.coord
                    .answer_slot(Some(0), 1, "Split it.", "my judgement", &r.locks, 20)
            ),
            "scope changes go to the user; use escalate_to_user"
        );
        // A scope escalation needs no default.
        assert_eq!(
            r.coord
                .escalate(Some(0), 1, &escalation(None), &r.locks, 30),
            Response::Text {
                text: "ask #1 is with the user".into()
            }
        );
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.escalated_why, Some(EscalatedWhy::Scope));
    }

    #[test]
    fn escalation_checks_its_fields() {
        let r = rig();
        ask(&r, AskKind::Next, true, true);
        assert_eq!(
            refusal(
                r.coord
                    .escalate(Some(0), 1, &escalation(None), &r.locks, 20)
            ),
            "give a default: what you would do"
        );
        let six = EscalationAsk {
            checked: (1..=6).map(|n| format!("line {n}")).collect(),
            ..escalation(Some("x"))
        };
        assert_eq!(
            refusal(r.coord.escalate(Some(0), 1, &six, &r.locks, 20)),
            "give at most 5 checked lines"
        );
        let two = EscalationAsk {
            need: "a\nb".into(),
            ..escalation(Some("x"))
        };
        assert_eq!(
            refusal(r.coord.escalate(Some(0), 1, &two, &r.locks, 20)),
            "the need must be one line"
        );
        assert_eq!(r.ledger.ask(1).unwrap().unwrap().state, AskState::Open);
    }

    #[test]
    fn escalate_once_and_a_pointer_blocks_a_second() {
        let r = rig();
        ask(&r, AskKind::Next, true, true);
        let resp = r
            .coord
            .escalate(Some(0), 1, &escalation(Some("Use backoff.")), &r.locks, 20);
        assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
        assert_eq!(
            texts(&r, 3),
            vec!["ask #1 is with the user. Do not expect S0 to answer it.".to_string()]
        );
        let pointer = AskReply::Pointer {
            text: "the 2pm call notes".into(),
        };
        assert_eq!(
            r.coord.answer_ask(1, &pointer, true, &r.locks, 40),
            Response::Ok
        );
        let to_s0 = texts(&r, 0);
        assert_eq!(
            to_s0.last().unwrap(),
            "The user points to: the 2pm call notes. Follow it and answer ask #1 with answer_slot."
        );
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!((a.state, a.pointed, a.round_at), (AskState::Open, true, 40));
        assert_eq!(
            refusal(
                r.coord
                    .escalate(Some(0), 1, &escalation(Some("x")), &r.locks, 50)
            ),
            "ask #1 was escalated once; answer it with answer_slot"
        );
        assert_eq!(
            r.coord
                .answer_slot(Some(0), 1, "Use backoff.", "2pm call notes", &r.locks, 60),
            Response::Ok
        );
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Settled);
        assert_eq!(a.answered_by, Some(AnsweredBy::S0));
    }

    #[test]
    fn go_with_yours_needs_a_default() {
        let r = rig();
        ask(&r, AskKind::Scope, true, true);
        r.coord
            .escalate(Some(0), 1, &escalation(None), &r.locks, 20);
        assert_eq!(
            refusal(
                r.coord
                    .answer_ask(1, &AskReply::GoWithYours, true, &r.locks, 30)
            ),
            "ask #1 has no default"
        );
        r.coord.session_ended(3, &r.locks);
        let r = rig();
        ask(&r, AskKind::Next, true, true);
        r.coord
            .escalate(Some(0), 1, &escalation(Some("Use backoff.")), &r.locks, 20);
        assert_eq!(
            r.coord
                .answer_ask(1, &AskReply::GoWithYours, true, &r.locks, 30),
            Response::Ok
        );
        assert_eq!(
            texts(&r, 3).last().unwrap(),
            "The user says go with S0's default for ask #1: Use backoff."
        );
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Settled);
        assert_eq!(a.answered_by, Some(AnsweredBy::Default));
        assert_eq!(a.reply, Some(AskReply::GoWithYours));
    }

    #[test]
    fn the_second_answer_finds_nothing_waiting() {
        let r = rig();
        ask(&r, AskKind::Next, true, false);
        let reply = AskReply::Answer {
            text: "Use backoff.".into(),
        };
        assert_eq!(
            r.coord.answer_ask(1, &reply, true, &r.locks, 30),
            Response::Ok
        );
        assert_eq!(
            refusal(r.coord.answer_ask(1, &reply, true, &r.locks, 31)),
            "ask #1 is not waiting"
        );
        let to_slot: Vec<String> = texts(&r, 3)
            .into_iter()
            .filter(|t| t.starts_with("The user answers"))
            .collect();
        assert_eq!(
            to_slot,
            vec!["The user answers ask #1: Use backoff.".to_string()]
        );
        assert_eq!(
            texts(&r, 0),
            vec!["FYI: the user answered S3's ask #1 directly: Use backoff.".to_string()]
        );
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(
            (a.state, a.answered_by),
            (AskState::Settled, Some(AnsweredBy::User))
        );
    }

    #[test]
    fn an_overrule_relays_to_the_slot_and_to_s0() {
        let r = rig();
        ask(&r, AskKind::Approach, true, true);
        r.coord.answer_slot(
            Some(0),
            1,
            "Use backoff.",
            "ticket description",
            &r.locks,
            20,
        );
        assert_eq!(
            refusal(
                r.coord
                    .overrule_ask(1, "Use jitter too.", false, &r.locks, 30)
            ),
            "S3 has ended"
        );
        assert_eq!(
            r.coord
                .overrule_ask(1, "Use jitter too.", true, &r.locks, 30),
            Response::Ok
        );
        let line = "The user overrules S0's answer to ask #1: Use jitter too.".to_string();
        assert_eq!(texts(&r, 3).last(), Some(&line));
        assert_eq!(texts(&r, 0).last(), Some(&line));
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.answer.as_deref(), Some("Use backoff."));
        assert_eq!(a.overrule.as_deref(), Some("Use jitter too."));
        assert_eq!(
            refusal(r.coord.overrule_ask(1, "again", true, &r.locks, 40)),
            "ask #1 was already overruled"
        );
    }

    #[test]
    fn session_end_withdraws_or_escalates() {
        let r = rig();
        ask(&r, AskKind::Next, true, true);
        assert_eq!(pending(&r, 0).len(), 1);
        r.coord.session_ended(3, &r.locks);
        assert_eq!(r.ledger.ask(1).unwrap().unwrap().state, AskState::Withdrawn);
        assert!(pending(&r, 0).is_empty(), "the relay to S0 was dropped");

        let r = rig();
        context(&r);
        r.coord
            .ask_s0(3, &q(AskKind::Next, true), true, &r.locks, 10);
        r.coord.session_ended(0, &r.locks);
        let ctx = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(ctx.state, AskState::Withdrawn);
        let own = r.ledger.ask(2).unwrap().unwrap();
        assert_eq!(own.state, AskState::Escalated);
        assert_eq!(own.escalated_why, Some(EscalatedWhy::NoS0));
        assert_eq!(own.checked, vec!["S0 is not running".to_string()]);
        let to_slot = texts(&r, 3);
        assert!(to_slot.contains(
            &"Ask #1 (outside context) closed without an answer. Go on and note \"no outside context\"."
                .to_string()
        ));
        assert!(to_slot
            .contains(&"ask #2 is with the user. Do not expect S0 to answer it.".to_string()));
    }

    #[test]
    fn idle_on_purpose_sends_nothing() {
        let r = rig();
        let new = NewAsk {
            slot: 3,
            item: None,
            kind: AskKind::Idle,
            question: "S3 ended its turn and has been idle 1m.",
            blocking: false,
            by_daemon: true,
        };
        r.coord.file_ask(&new, true, &r.locks, 5).unwrap();
        assert_eq!(
            r.coord.answer_slot(Some(0), 1, "", "", &r.locks, 20),
            Response::Ok
        );
        assert!(pending(&r, 3).is_empty());
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Answered);
        r.coord
            .ask_s0(3, &q(AskKind::Next, true), true, &r.locks, 30);
        assert_eq!(
            refusal(r.coord.answer_slot(Some(0), 2, " ", "", &r.locks, 40)),
            "the answer is empty"
        );
    }

    #[test]
    fn the_user_can_leave_an_idle_slot_idle() {
        let r = rig();
        let new = NewAsk {
            slot: 3,
            item: None,
            kind: AskKind::Idle,
            question: "S3 ended its turn and has been idle 1m.",
            blocking: false,
            by_daemon: true,
        };
        // S0 is down: the pickup goes straight to the user.
        let id = r.coord.file_ask(&new, false, &r.locks, 5).unwrap();
        assert_eq!(
            r.ledger.ask(id).unwrap().unwrap().state,
            AskState::Escalated
        );
        let before = pending(&r, 3).len();
        let leave = AskReply::Answer { text: " ".into() };
        assert_eq!(
            r.coord.answer_ask(id, &leave, false, &r.locks, 20),
            Response::Ok
        );
        // Nothing is typed into the slot, so it starts no turn.
        assert_eq!(pending(&r, 3).len(), before);
        let a = r.ledger.ask(id).unwrap().unwrap();
        assert_eq!(
            (a.state, a.answered_by, a.answer.as_deref()),
            (AskState::Settled, Some(AnsweredBy::User), Some(""))
        );
        // Any other escalated ask still needs words.
        ask(&r, AskKind::Next, true, false);
        assert_eq!(
            refusal(r.coord.answer_ask(2, &leave, false, &r.locks, 30)),
            "the answer is empty"
        );
    }

    #[test]
    fn the_user_can_answer_an_ask_still_with_s0() {
        let r = rig();
        let new = NewAsk {
            slot: 3,
            item: None,
            kind: AskKind::Idle,
            question: "S3 ended its turn and has been idle 1m.",
            blocking: false,
            by_daemon: true,
        };
        let id = r.coord.file_ask(&new, true, &r.locks, 5).unwrap();
        assert_eq!(pending(&r, 0).len(), 1);
        let reply = AskReply::Answer {
            text: "Take DEMO-13 next.".into(),
        };
        assert_eq!(
            r.coord.answer_ask(id, &reply, true, &r.locks, 20),
            Response::Ok
        );
        let a = r.ledger.ask(id).unwrap().unwrap();
        assert_eq!(
            (a.state, a.answered_by, a.answer.as_deref()),
            (
                AskState::Settled,
                Some(AnsweredBy::User),
                Some("Take DEMO-13 next.")
            )
        );
        assert_eq!(
            texts(&r, 3),
            ["The user answers ask #1: Take DEMO-13 next."]
        );
        // The question to S0 is dropped untyped; S0 hears the answer.
        assert_eq!(
            texts(&r, 0),
            ["FYI: the user answered S3's ask #1 directly: Take DEMO-13 next."]
        );
        // A pointer still needs the ask to be with the user.
        ask(&r, AskKind::Next, true, true);
        let pointer = AskReply::Pointer {
            text: "the wiki".into(),
        };
        assert_eq!(
            refusal(r.coord.answer_ask(2, &pointer, true, &r.locks, 30)),
            "ask #2 is not waiting"
        );
    }

    #[test]
    fn the_user_can_dismiss_a_context_ask() {
        let r = rig();
        let id = context(&r);
        let before = pending(&r, 3).len();
        let leave = AskReply::Answer {
            text: String::new(),
        };
        assert_eq!(
            r.coord.answer_ask(id, &leave, true, &r.locks, 20),
            Response::Ok
        );
        assert_eq!(pending(&r, 3).len(), before);
        assert!(pending(&r, 0).is_empty());
        let a = r.ledger.ask(id).unwrap().unwrap();
        assert_eq!(
            (a.state, a.answered_by),
            (AskState::Settled, Some(AnsweredBy::User))
        );
        // The slot's own ask still needs words.
        ask(&r, AskKind::Next, true, true);
        assert_eq!(
            refusal(r.coord.answer_ask(2, &leave, true, &r.locks, 30)),
            "the answer is empty"
        );
    }

    #[test]
    fn a_scope_ask_takes_no_pointer() {
        let r = rig();
        ask(&r, AskKind::Scope, true, true);
        r.coord
            .escalate(Some(0), 1, &escalation(None), &r.locks, 20);
        let pointer = AskReply::Pointer {
            text: "the 2pm call notes".into(),
        };
        assert_eq!(
            refusal(r.coord.answer_ask(1, &pointer, true, &r.locks, 30)),
            "ask #1 is a scope change, which S0 cannot answer; answer it yourself"
        );
        assert_eq!(r.ledger.ask(1).unwrap().unwrap().state, AskState::Escalated);
    }

    /// Marks every pending relay to `to` delivered at `at`.
    fn deliver(r: &Rig, to: SlotId, at: i64) {
        let ids: Vec<i64> = pending(r, to).iter().map(|x| x.id).collect();
        r.ledger.mark_relays_delivered(&ids, at).unwrap();
    }

    #[test]
    fn a_timeout_escalates_and_a_late_answer_becomes_the_default() {
        let r = rig();
        r.coord
            .ask_s0(3, &q(AskKind::Next, true), true, &r.locks, 0);
        deliver(&r, 0, 10);
        assert_eq!(r.coord.expire_asks(&r.locks, 609), 0);
        assert_eq!(r.coord.expire_asks(&r.locks, 610), 1);
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.escalated_why, Some(EscalatedWhy::Timeout));
        assert_eq!(a.checked, vec![TIMED_OUT.to_string()]);
        assert_eq!(
            texts(&r, 3),
            vec!["ask #1 is with the user. Do not expect S0 to answer it.".to_string()]
        );
        assert_eq!(r.coord.expire_asks(&r.locks, 5000), 0, "once only");
        assert_eq!(
            r.coord.answer_slot(
                Some(0),
                1,
                "Use backoff.",
                "ticket description",
                &r.locks,
                700
            ),
            Response::Text {
                text: "ask #1 is with the user; your answer is now its default".into()
            }
        );
        assert_eq!(
            r.ledger.ask(1).unwrap().unwrap().default_answer.as_deref(),
            Some("Use backoff.")
        );
        assert_eq!(
            refusal(
                r.coord
                    .answer_slot(Some(0), 1, "Other.", "x", &r.locks, 710)
            ),
            "ask #1 is with the user and already has a default"
        );
    }

    #[test]
    fn a_timeout_after_a_pointer_says_so() {
        let r = rig();
        r.coord
            .ask_s0(3, &q(AskKind::Next, true), true, &r.locks, 0);
        r.coord
            .escalate(Some(0), 1, &escalation(Some("Use backoff.")), &r.locks, 20);
        let pointer = AskReply::Pointer {
            text: "the 2pm call notes".into(),
        };
        r.coord.answer_ask(1, &pointer, true, &r.locks, 40);
        // Never typed in: 20 minutes from the pointer.
        assert_eq!(r.coord.expire_asks(&r.locks, 1239), 0);
        assert_eq!(r.coord.expire_asks(&r.locks, 1240), 1);
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, AskState::Escalated);
        assert_eq!(a.checked, vec![POINTER_IGNORED.to_string()]);
        assert_eq!(a.default_answer.as_deref(), Some("Use backoff."));
    }

    #[test]
    fn a_late_context_ask_is_withdrawn_not_escalated() {
        let r = rig();
        context(&r);
        // Not blocking and never typed in: twice 20 minutes.
        assert_eq!(r.coord.expire_asks(&r.locks, 2404), 0);
        assert_eq!(r.coord.expire_asks(&r.locks, 2405), 1);
        assert_eq!(r.ledger.ask(1).unwrap().unwrap().state, AskState::Withdrawn);
        assert_eq!(texts(&r, 3), vec![context_withdrawn_relay(1)]);
        assert!(pending(&r, 0).is_empty(), "the question to S0 was dropped");
    }

    #[test]
    fn deadlines_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overseer.db");
        {
            let r = crate::coord::tests::rig_on(&path);
            r.coord
                .ask_s0(3, &q(AskKind::Next, true), true, &r.locks, 0);
            deliver(&r, 0, 50);
        }
        let r = crate::coord::tests::rig_on(&path);
        assert_eq!(r.coord.expire_asks(&r.locks, 649), 0);
        assert_eq!(r.coord.expire_asks(&r.locks, 650), 1);
        assert_eq!(
            r.ledger.ask(1).unwrap().unwrap().escalated_why,
            Some(EscalatedWhy::Timeout)
        );
    }

    #[test]
    fn relay_texts() {
        let a = Ask {
            by_daemon: true,
            blocking: false,
            item: None,
            kind: AskKind::Idle,
            question: "S3 ended its turn".into(),
            ..r_ask()
        };
        assert_eq!(
            ask_relay(3, &a),
            "Overseer asks for S3 (ask #7, idle, not blocking): S3 ended its turn. Answer with answer_slot, escalate_to_user or notify_session."
        );
    }

    fn r_ask() -> Ask {
        Ask {
            id: 7,
            slot: 3,
            item: Some("DEMO-12".into()),
            kind: AskKind::Next,
            question: "q".into(),
            blocking: true,
            by_daemon: false,
            state: AskState::Open,
            at: 0,
            delivered_at: None,
            answer: None,
            source: None,
            answered_at: None,
            answered_by: None,
            need: None,
            checked: vec![],
            default_answer: None,
            escalated_at: None,
            escalated_why: None,
            pointed: false,
            reply: None,
            overruled_at: None,
            overrule: None,
            round_at: 0,
        }
    }
}
