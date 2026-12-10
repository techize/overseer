//! Relays: messages queued for a session, from the user, S0, a worker
//! answering one, or Overseer itself. This module decides who may send and
//! queues the relay in the ledger; the courier types it into the terminal.

pub mod courier;
pub mod screen;

use overseer_proto::msg::{slot_name, Sender};
use overseer_proto::{Response, SlotId};

use crate::coord::asks::{answer_by_notify_on, notify_asks_on, NotifyAsks};
use crate::locks::table::{queue_relay_on, unanswered_from_on, waiting_from_on};
use crate::locks::LockService;
use crate::manager::valid_id;

/// The longest relay text, in characters.
pub const MAX_TEXT: usize = 4000;

fn error(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

/// Whether `from` may message `to`. The user (`None`) and S0 always may.
/// A worker may answer a delivered relay from `to` that it has not answered
/// yet (`unanswered`), and the answer carries that relay as its `reply_to`.
/// A worker may also start a message to S0, but only while none of its
/// messages to S0 is still waiting to be typed in (`waiting`), so it cannot
/// flood the coordinator. Workers never start a conversation with each
/// other.
pub fn may_send(
    from: Option<SlotId>,
    to: SlotId,
    unanswered: Option<i64>,
    waiting: Option<i64>,
) -> Result<Option<i64>, String> {
    match from {
        None => Ok(None),
        Some(f) if f == to => Err("you cannot message yourself".into()),
        Some(0) => Ok(None),
        Some(_) if unanswered.is_some() => Ok(unanswered),
        Some(f) if to == 0 => match waiting {
            None => Ok(None),
            Some(id) => Err(format!(
                "{} already has a message waiting for S0 (relay {id}). Wait until it \
                 is typed in, or drop it with drop_relay and send one message.",
                slot_name(f)
            )),
        },
        Some(f) => Err(format!(
            "{} can message {} only to answer a message from {}. Workers may \
             message S0 at any time.",
            slot_name(f),
            slot_name(to),
            slot_name(to)
        )),
    }
}

/// `SendRelay`: validates, applies the reply rule and queues the relay.
/// `live` says whether `to` has a session (running or resumable); a relay
/// for a slot without one would only wait for the next session, which is
/// not who it was for, so it is refused.
pub fn send(
    locks: &LockService,
    from: Option<SlotId>,
    to: SlotId,
    text: &str,
    live: bool,
    now: i64,
) -> Response {
    if !valid_id(to) {
        return error(format!("invalid slot id {to}"));
    }
    if let Some(f) = from.filter(|f| !valid_id(*f)) {
        return error(format!("invalid slot id {f}"));
    }
    if text.trim().is_empty() {
        return error("the message is empty");
    }
    if text.chars().count() > MAX_TEXT {
        return error(format!("the message is over {MAX_TEXT} characters"));
    }
    let sender = from.map_or(Sender::You, |slot| Sender::Slot { slot });
    let done = locks.change("relay", |conn| {
        let (unanswered, waiting) = match from {
            Some(f) if f != 0 && f != to => (
                unanswered_from_on(conn, f, to)?,
                if to == 0 {
                    waiting_from_on(conn, f, 0)?
                } else {
                    None
                },
            ),
            _ => (None, None),
        };
        // S0 answers a slot's own or blocking ask with answer_slot, so the
        // answer is logged (#244); a message answers an ask Overseer filed
        // that does not block, and is logged the same way (#251).
        let answers = match notify_asks_on(conn, from, to)? {
            NotifyAsks::Refuse(refusal) => return Ok(Err(refusal)),
            NotifyAsks::Answers(asks) => asks,
            NotifyAsks::Pass => Vec::new(),
        };
        match may_send(from, to, unanswered, waiting) {
            Ok(_) if !live => Ok(Err(format!("{} has no session to message.", slot_name(to)))),
            Ok(reply_to) => {
                queue_relay_on(conn, &sender, to, text, reply_to, now)?;
                answer_by_notify_on(conn, &answers, text, now)?;
                Ok(Ok(()))
            }
            Err(refusal) => Ok(Err(refusal)),
        }
    });
    match done {
        Ok(Ok(())) => Response::Text {
            text: format!(
                "Queued for {0}. It will be typed in when {0} is idle.",
                slot_name(to)
            ),
        },
        Ok(Err(refusal)) => error(refusal),
        Err(e) => error(format!("ledger: {e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s0_notify_to_a_slot_with_an_open_ask_is_refused() {
        let r = crate::coord::tests::rig();
        let q = crate::coord::asks::AskQuestion {
            question: "Which retry?".into(),
            kind: overseer_proto::msg::AskKind::Next,
            blocking: true,
            item: None,
        };
        r.coord.ask_s0(3, &q, true, &r.locks, 10);
        assert_eq!(
            send(&r.locks, Some(0), 3, "Use backoff.", true, 20),
            error(
                "S3 has ask #1 open; answer it with answer_slot. If answer_slot is not \
                 in your tool list, ask the user to restart S0, or to answer it on the \
                 board or with `overseer ctl ask answer 1 <text>`."
            )
        );
        assert!(matches!(
            send(&r.locks, None, 3, "Use backoff.", true, 20),
            Response::Text { .. }
        ));
        assert!(matches!(
            send(&r.locks, Some(0), 4, "Take DEMO-13 next.", true, 20),
            Response::Text { .. }
        ));
    }

    fn daemon_ask(r: &crate::coord::tests::Rig, kind: overseer_proto::msg::AskKind) -> i64 {
        let new = crate::ledger::NewAsk {
            slot: 3,
            item: Some("DEMO-12"),
            kind,
            question: "S3 ended its turn and has been idle 1m.",
            blocking: false,
            by_daemon: true,
        };
        r.coord.file_ask(&new, true, &r.locks, 5).unwrap()
    }

    fn pending_to(r: &crate::coord::tests::Rig, to: SlotId) -> Vec<String> {
        r.ledger
            .lock_view(10, 3600)
            .unwrap()
            .relays
            .into_iter()
            .filter(|x| x.to == to && x.state == overseer_proto::RelayState::Pending)
            .map(|x| x.text)
            .collect()
    }

    #[test]
    fn s0_notify_answers_a_daemon_filed_ask() {
        use overseer_proto::msg::{AnsweredBy, AskKind, AskState};
        for kind in [AskKind::Idle, AskKind::Context] {
            let r = crate::coord::tests::rig();
            let id = daemon_ask(&r, kind);
            assert!(matches!(
                send(&r.locks, Some(0), 3, "Take DEMO-13 next.", true, 20),
                Response::Text { .. }
            ));
            assert_eq!(pending_to(&r, 3), vec!["Take DEMO-13 next.".to_string()]);
            let a = r.ledger.ask(id).unwrap().unwrap();
            assert_eq!(a.state, AskState::Answered);
            assert_eq!(a.answered_by, Some(AnsweredBy::S0));
            assert_eq!(a.answer.as_deref(), Some("Take DEMO-13 next."));
            assert_eq!(a.source.as_deref(), Some("notify_session"));
            assert_eq!(a.answered_at, Some(20));
        }
    }

    #[test]
    fn s0_notify_is_refused_while_a_slot_ask_is_open_too() {
        let r = crate::coord::tests::rig();
        daemon_ask(&r, overseer_proto::msg::AskKind::Context);
        let q = crate::coord::asks::AskQuestion {
            question: "Which retry?".into(),
            kind: overseer_proto::msg::AskKind::Next,
            blocking: true,
            item: None,
        };
        r.coord.ask_s0(3, &q, true, &r.locks, 10);
        assert!(matches!(
            send(&r.locks, Some(0), 3, "Use backoff.", true, 20),
            Response::Error { .. }
        ));
        assert!(pending_to(&r, 3).is_empty());
        let a = r.ledger.ask(1).unwrap().unwrap();
        assert_eq!(a.state, overseer_proto::msg::AskState::Open);
    }

    #[test]
    fn jonathan_and_s0_always_pass_without_a_reply_to() {
        assert_eq!(may_send(None, 3, None, None), Ok(None));
        assert_eq!(may_send(Some(0), 3, None, None), Ok(None));
        assert_eq!(may_send(Some(0), 3, Some(9), Some(4)), Ok(None));
    }

    #[test]
    fn a_slot_cannot_message_itself() {
        assert_eq!(
            may_send(Some(2), 2, Some(1), None),
            Err("you cannot message yourself".into())
        );
        assert_eq!(
            may_send(Some(0), 0, None, None),
            Err("you cannot message yourself".into())
        );
    }

    #[test]
    fn a_worker_answers_with_the_relay_it_replies_to() {
        assert_eq!(may_send(Some(2), 0, Some(7), None), Ok(Some(7)));
        assert_eq!(may_send(Some(2), 0, Some(7), Some(8)), Ok(Some(7)));
        assert_eq!(may_send(Some(2), 1, Some(5), None), Ok(Some(5)));
    }

    #[test]
    fn a_worker_may_start_a_message_to_s0() {
        assert_eq!(may_send(Some(2), 0, None, None), Ok(None));
    }

    #[test]
    fn a_worker_has_one_message_waiting_for_s0_at_a_time() {
        assert_eq!(
            may_send(Some(2), 0, None, Some(8)),
            Err(
                "S2 already has a message waiting for S0 (relay 8). Wait until it is \
                 typed in, or drop it with drop_relay and send one message."
                    .into()
            )
        );
    }

    #[test]
    fn a_worker_cannot_start_a_message_to_another_worker() {
        assert_eq!(
            may_send(Some(2), 1, None, None),
            Err(
                "S2 can message S1 only to answer a message from S1. Workers may \
                 message S0 at any time."
                    .into()
            )
        );
    }
}
