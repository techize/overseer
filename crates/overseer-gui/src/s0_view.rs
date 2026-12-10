//! S0 on the board (#244): the asks S0 sent on to you, the kickoff cards
//! waiting for your go, and the log of S0's decisions with Overrule.
//! They are drawn in the approval list area by `approval_view`; the rows,
//! the lines and the requests are pure functions here, tested without a
//! window.

use std::collections::HashSet;

use gpui::{div, prelude::*, px, rgb, Context, FontWeight, Window};
use overseer_proto::{
    age_text, slot_name, AnsweredBy, AskKind, AskReply, AskState, CoordView, Kickoff,
    KickoffDecision, KickoffState, LockView, Request, SlotId, SlotInfo, SlotState, StepState,
    STEP_NAMES,
};

use crate::app::{colors, OverseerApp};
use crate::approval_view::{button, preview};
use crate::start_dialog::{edit_key, DialogKey, TextField};

/// One ask waiting on you.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationRow {
    pub id: i64,
    /// When it came to you, for the order of the needs-you list.
    pub at: i64,
    /// `S3`.
    pub who: String,
    pub item: Option<String>,
    /// `ask #7`.
    pub number: String,
    /// `5m`, `2h`.
    pub age: String,
    /// What the slot needs.
    pub need: String,
    /// What S0 looked at and found.
    pub checked: Vec<String>,
    /// `S0's default: <text>` or `S0's default: none`.
    pub default: String,
    pub can_go_with_yours: bool,
    /// Not for a scope change: S0 cannot answer one, so a pointer to S0
    /// has nowhere to go.
    pub can_point: bool,
    /// An idle pickup: "Leave idle" answers it with nothing typed in.
    pub can_leave_idle: bool,
}

/// The escalated asks oldest first, leaving out those answered here
/// (`sent`) that the daemon has not taken off yet.
pub fn escalation_rows(view: &CoordView, sent: &HashSet<i64>, now: i64) -> Vec<EscalationRow> {
    let mut list: Vec<_> = view
        .asks
        .iter()
        .filter(|a| a.state == AskState::Escalated && !sent.contains(&a.id))
        .collect();
    list.sort_by_key(|a| (a.escalated_at.unwrap_or(a.at), a.id));
    list.into_iter()
        .map(|a| {
            let default = a
                .default_answer
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty());
            EscalationRow {
                id: a.id,
                at: a.escalated_at.unwrap_or(a.at),
                who: slot_name(a.slot),
                item: a.item.clone(),
                number: format!("ask #{}", a.id),
                age: age_text(now - a.escalated_at.unwrap_or(a.at)),
                need: a.need.clone().unwrap_or_else(|| a.question.clone()),
                checked: a.checked.clone(),
                default: format!("S0's default: {}", default.unwrap_or("none")),
                can_go_with_yours: default.is_some(),
                can_point: a.kind != AskKind::Scope,
                can_leave_idle: a.kind == AskKind::Idle,
            }
        })
        .collect()
}

/// One line of the decisions log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub id: i64,
    /// `14:05`.
    pub time: String,
    pub who: String,
    pub item: Option<String>,
    /// The whole question on one line; the row wraps it.
    pub question: String,
    pub answer: String,
    pub source: String,
    /// `S0`, `you` or `S0's default`.
    pub by: String,
    /// The user's correction, once overruled.
    pub overrule: Option<String>,
    pub can_overrule: bool,
    /// `S3 has ended` when the slot can no longer be told.
    pub ended: Option<String>,
}

/// The first line of `text`, cut to `width` characters with `...`.
fn one_line(text: &str, width: usize) -> String {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let first = first.trim();
    if first.chars().count() > width {
        let cut: String = first.chars().take(width - 3).collect();
        format!("{cut}...")
    } else {
        first.to_string()
    }
}

/// `text` on one line: its lines joined by spaces, nothing cut.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The answered and settled asks newest first: the log S0 keeps for the
/// day. `live` holds the slots whose session can still be told; `clock`
/// gives a time of day.
pub fn log_lines(view: &CoordView, live: &[SlotId], clock: impl Fn(i64) -> String) -> Vec<LogLine> {
    let mut list: Vec<_> = view
        .asks
        .iter()
        .filter(|a| matches!(a.state, AskState::Answered | AskState::Settled))
        .collect();
    list.sort_by_key(|a| std::cmp::Reverse((a.answered_at.unwrap_or(a.at), a.id)));
    list.into_iter()
        .map(|a| {
            let alive = live.contains(&a.slot);
            let answer = a.answer.clone().unwrap_or_default();
            LogLine {
                id: a.id,
                time: clock(a.answered_at.unwrap_or(a.at)),
                who: slot_name(a.slot),
                item: a.item.clone(),
                question: flat(&a.question),
                answer: if answer.trim().is_empty() {
                    "left idle on purpose".into()
                } else {
                    answer
                },
                source: a.source.clone().unwrap_or_default(),
                by: match a.answered_by {
                    Some(AnsweredBy::User) => "you",
                    Some(AnsweredBy::Default) => "S0's default",
                    _ => "S0",
                }
                .into(),
                overrule: a.overrule.clone(),
                can_overrule: alive && a.overrule.is_none(),
                ended: (!alive).then(|| format!("{} has ended", slot_name(a.slot))),
            }
        })
        .collect()
}

/// The log's heading: `S0 DECISIONS · 9 today`.
pub fn log_title(n: usize) -> String {
    format!("S0 DECISIONS \u{b7} {n} today")
}

/// One kickoff card waiting for go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KickoffCard {
    pub slot: SlotId,
    /// When it went on the board, for the order of the needs-you list.
    pub at: i64,
    pub who: String,
    pub item: String,
    pub age: String,
    /// The plan's first lines, or all of it when opened.
    pub plan: String,
    pub more: bool,
    pub checks: Vec<String>,
    pub approvals: Vec<String>,
    /// Each target, ` (held)` or ` (queued)` when so.
    pub targets: Vec<String>,
    pub split: Option<String>,
    /// The In Progress move: `To: ...`, `Notifies: ...`, its commands with
    /// `{text_file}` shown as `{text}`, and the comment.
    pub to: Option<String>,
    pub notifies: Option<String>,
    pub commands: Vec<String>,
    pub comment: String,
    /// The approval the move is, for Edit comment.
    pub move_id: Option<i64>,
}

/// The kickoffs waiting for go, oldest first, leaving out those answered
/// here (`sent`); those in `open` show their whole plan.
pub fn kickoff_cards(
    view: &CoordView,
    locks: &LockView,
    open: &HashSet<SlotId>,
    sent: &HashSet<SlotId>,
    now: i64,
) -> Vec<KickoffCard> {
    let mut list: Vec<&Kickoff> = view
        .kickoffs
        .iter()
        .filter(|k| k.state == KickoffState::WaitingGo && !sent.contains(&k.slot))
        .collect();
    list.sort_by_key(|k| (k.step_since, k.slot));
    list.into_iter()
        .map(|k| {
            let plan = k.plan.clone().unwrap_or_default();
            let (plan, more) = if open.contains(&k.slot) {
                (plan, false)
            } else {
                preview(&plan)
            };
            let targets = k
                .targets
                .iter()
                .map(|t| {
                    let held = locks
                        .claims
                        .iter()
                        .any(|c| c.slot == k.slot && c.target == *t);
                    let queued = locks
                        .waits
                        .iter()
                        .any(|w| w.slot == k.slot && w.target == *t);
                    match (held, queued) {
                        (true, _) => format!("{t} (held)"),
                        (_, true) => format!("{t} (queued)"),
                        _ => t.clone(),
                    }
                })
                .collect();
            let m = k.move_approval.as_ref();
            let labelled = |prefix: &str, text: &str| {
                let text = text.trim();
                (!text.is_empty()).then(|| format!("{prefix}{text}"))
            };
            KickoffCard {
                slot: k.slot,
                at: k.step_since,
                who: slot_name(k.slot),
                item: k.item.clone(),
                age: age_text(now - k.step_since),
                plan,
                more,
                checks: k.checks.iter().map(check_text).collect(),
                approvals: k
                    .approvals
                    .iter()
                    .map(|a| match a.notify.trim() {
                        "" => format!("{}, {}", a.what.trim(), a.target.trim()),
                        n => format!("{}, {}, notifies {n}", a.what.trim(), a.target.trim()),
                    })
                    .collect(),
                targets,
                split: k.split.clone().filter(|s| !s.trim().is_empty()),
                to: m.and_then(|a| labelled("To: ", &a.target)),
                notifies: m.and_then(|a| labelled("Notifies: ", &a.notify)),
                commands: m
                    .map(|a| {
                        a.commands
                            .iter()
                            .map(|c| c.replace("{text_file}", "{text}"))
                            .collect()
                    })
                    .unwrap_or_default(),
                comment: m.map(|a| a.draft.clone()).unwrap_or_default(),
                move_id: m.map(|a| a.id),
            }
        })
        .collect()
}

/// A done check: `cargo test retry: all pass, criterion: 1`; the
/// criterion is left out when there is none.
pub fn check_text(c: &overseer_proto::DoneCheck) -> String {
    let head = format!("{}: {}", c.command.trim(), c.passes.trim());
    match c.criterion.trim() {
        "" => head,
        crit => format!("{head}, criterion: {crit}"),
    }
}

/// The slot header's kickoff text, `kickoff 3/10 prep`, while it runs.
pub fn step_text(k: &Kickoff) -> Option<String> {
    if k.state == KickoffState::Done {
        return None;
    }
    let name = STEP_NAMES
        .get(usize::from(k.step).saturating_sub(1))
        .copied()
        .unwrap_or("step");
    let state = match k.step_state {
        StepState::Blocked => " (blocked)",
        _ => "",
    };
    Some(format!("kickoff {}/10 {name}{state}", k.step))
}

/// The request that answers ask `id`.
pub fn answer_ask(id: i64, reply: AskReply) -> Request {
    Request::AnswerAsk { id, reply }
}

/// The request that overrules S0's answer to ask `id`, or why not.
pub fn overrule(id: i64, text: &str) -> Result<Request, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("the overrule is empty".into());
    }
    Ok(Request::OverruleAsk {
        id,
        text: text.to_string(),
    })
}

/// Leave idle: the empty answer to an idle pickup, so nothing is typed
/// into the slot and it is not picked up again until it next stops.
pub fn leave_idle(id: i64) -> Request {
    answer_ask(
        id,
        AskReply::Answer {
            text: String::new(),
        },
    )
}

/// The request that answers `slot`'s kickoff card.
pub fn decide_kickoff(slot: SlotId, d: KickoffDecision) -> Request {
    Request::DecideKickoff { slot, decision: d }
}

/// The user's Cancel kickoff on `slot`'s card.
pub fn cancel_kickoff(slot: SlotId) -> Request {
    Request::CancelKickoff { from: None, slot }
}

/// What a one-line S0 box is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxFor {
    /// A reply to an escalated ask; with `pointer` it goes to S0 instead.
    Reply(i64),
    /// An overrule of a log line.
    Overrule(i64),
    /// A steer on a kickoff card.
    Steer(SlotId),
}

/// The open one-line box of the S0 area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S0Box {
    pub to: BoxFor,
    pub field: TextField,
    /// A reply that is a pointer: "S0 should look here".
    pub pointer: bool,
    /// Whether the pointer toggle is offered (not for a scope ask).
    pub can_point: bool,
    pub error: Option<String>,
}

/// What a key in the box does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoxKey {
    Redraw,
    Send,
    Cancel,
    Paste,
    Ignored,
}

impl S0Box {
    pub fn new(to: BoxFor) -> Self {
        S0Box {
            to,
            field: TextField::new(""),
            pointer: false,
            can_point: true,
            error: None,
        }
    }

    pub fn key(&mut self, ks: &gpui::Keystroke) -> BoxKey {
        match edit_key(&mut self.field, ks) {
            DialogKey::Edited => {
                self.error = None;
                BoxKey::Redraw
            }
            DialogKey::Submit => BoxKey::Send,
            DialogKey::Cancel => BoxKey::Cancel,
            DialogKey::Paste => BoxKey::Paste,
            DialogKey::NextField | DialogKey::PrevField | DialogKey::Ignored => BoxKey::Ignored,
        }
    }

    /// Inserts pasted text as one line.
    pub fn insert(&mut self, s: &str) {
        let s = s.replace(['\r', '\n'], " ");
        if std::mem::take(&mut self.field.selected) {
            self.field.text.clear();
            self.field.cursor = 0;
        }
        self.field.text.insert_str(self.field.cursor, &s);
        self.field.cursor += s.len();
    }

    /// The request the box sends, or why not.
    pub fn request(&self) -> Result<Request, String> {
        let text = self.field.text.trim().to_string();
        match self.to {
            BoxFor::Overrule(id) => overrule(id, &text),
            _ if text.is_empty() => Err("the text is empty".into()),
            BoxFor::Reply(id) if self.pointer && self.can_point => {
                Ok(answer_ask(id, AskReply::Pointer { text }))
            }
            BoxFor::Reply(id) => Ok(answer_ask(id, AskReply::Answer { text })),
            BoxFor::Steer(slot) => Ok(decide_kickoff(slot, KickoffDecision::Steer { text })),
        }
    }

    /// Whether what the box is for is still there to answer.
    pub fn still_open(&self, view: &CoordView) -> bool {
        match self.to {
            BoxFor::Reply(id) => view
                .asks
                .iter()
                .any(|a| a.id == id && a.state == AskState::Escalated),
            BoxFor::Overrule(id) => view.asks.iter().any(|a| {
                a.id == id
                    && matches!(a.state, AskState::Answered | AskState::Settled)
                    && a.overrule.is_none()
            }),
            BoxFor::Steer(slot) => view
                .kickoffs
                .iter()
                .any(|k| k.slot == slot && k.state == KickoffState::WaitingGo),
        }
    }
}

/// The slots whose session can still be told: running or resumable.
pub fn live_slots(slots: &[SlotInfo]) -> Vec<SlotId> {
    slots
        .iter()
        .filter(|s| {
            matches!(
                s.state,
                SlotState::Running { .. } | SlotState::Resumable { .. }
            )
        })
        .map(|s| s.id)
        .collect()
}

fn line(text: impl Into<gpui::SharedString>, tone: u32) -> gpui::Div {
    div()
        .text_xs()
        .text_color(rgb(tone))
        .whitespace_normal()
        .child(text.into())
}

fn heading(who: String, number: String, age: String, title: String) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(colors::ACCENT))
                .child(who),
        )
        .child(
            div()
                .flex_none()
                .text_color(rgb(colors::TEXT_DIM))
                .child(number),
        )
        .child(div().flex_none().text_color(rgb(colors::MUTED)).child(age))
        .child(title_cell(title))
}

/// One line that ends in an ellipsis when it does not fit, measured again
/// whenever its width changes (see [`title_cell`]).
pub(crate) trait OneLine: Styled + Sized {
    fn one_line_ellipsis(self) -> Self {
        self.overflow_hidden()
            .whitespace_normal()
            .line_clamp(1)
            .text_ellipsis()
    }
}

impl<T: Styled> OneLine for T {}

/// A row's bold title that takes the room the row has left and ends in an
/// ellipsis when it does not fit. The text sits in an absolute child, so
/// it is measured at the cell's final width. It is a wrapping line clamped
/// to one: GPUI keeps the first measurement of a line that does not wrap
/// (in a flex row, the whole row) and then clips it with no ellipsis,
/// while a wrapping line is measured again at each new width. An
/// invisible line gives the cell its height.
pub(crate) fn title_cell(title: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .relative()
        .font_weight(FontWeight::SEMIBOLD)
        .child(div().invisible().child("Xg"))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .one_line_ellipsis()
                .text_color(rgb(colors::TEXT))
                .child(title.into()),
        )
}

impl OverseerApp {
    /// Sends an answer to escalated ask `id` and hides its row.
    pub(crate) fn s0_answer(&mut self, id: i64, reply: AskReply, cx: &mut Context<Self>) {
        self.s0_send_reply(id, answer_ask(id, reply), cx);
    }

    /// Sends `req`, an answer to escalated ask `id`, and hides its row.
    fn s0_send_reply(&mut self, id: i64, req: Request, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        self.status = None;
        self.asks_sent.insert(id);
        self.send(req, cx);
        cx.notify();
    }

    /// Sends a decision on `slot`'s kickoff card and hides it.
    pub(crate) fn s0_decide(&mut self, slot: SlotId, d: KickoffDecision, cx: &mut Context<Self>) {
        self.s0_kickoff_request(slot, decide_kickoff(slot, d), cx);
    }

    /// Sends `req` about `slot`'s kickoff card and hides it.
    fn s0_kickoff_request(&mut self, slot: SlotId, req: Request, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        self.status = None;
        self.kickoffs_sent.insert(slot);
        self.send(req, cx);
        cx.notify();
    }

    pub(crate) fn open_s0_box(&mut self, to: BoxFor, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        self.s0_box = Some(S0Box::new(to));
        window.focus(&self.s0_focus);
        cx.notify();
    }

    fn close_s0_box(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.s0_box = None;
        self.restore_focus(window, cx);
        cx.notify();
    }

    fn send_s0_box(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = self.s0_box.as_mut() else {
            return;
        };
        match b.request() {
            Ok(req) => {
                match b.to {
                    BoxFor::Reply(id) => {
                        self.asks_sent.insert(id);
                    }
                    BoxFor::Steer(slot) => {
                        self.kickoffs_sent.insert(slot);
                    }
                    BoxFor::Overrule(_) => {}
                }
                self.close_s0_box(window, cx);
                self.status = None;
                self.send(req, cx);
            }
            Err(why) => b.error = Some(why),
        }
        cx.notify();
    }

    fn on_s0_key(&mut self, ev: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = self.s0_box.as_mut() else {
            return;
        };
        match b.key(&ev.keystroke) {
            BoxKey::Ignored => return,
            BoxKey::Redraw => {}
            BoxKey::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    b.insert(&text);
                }
            }
            BoxKey::Cancel => self.close_s0_box(window, cx),
            BoxKey::Send => self.send_s0_box(window, cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The open box when it is for `to`.
    fn render_s0_box(&self, to: BoxFor, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let b = self.s0_box.as_ref().filter(|b| b.to == to)?;
        let focused = self.s0_focus.clone();
        let pointer = b.pointer;
        let can_point = b.can_point;
        let hint = match to {
            BoxFor::Reply(_) => "Your answer. Enter sends, Esc cancels",
            BoxFor::Overrule(_) => "What S0 should have said. Enter sends, Esc cancels",
            BoxFor::Steer(_) => "What to change in the plan. Enter sends, Esc cancels",
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pl_3()
                .child(
                    div()
                        .id("s0-box")
                        .key_context("S0Box")
                        .track_focus(&self.s0_focus)
                        .on_key_down(cx.listener(Self::on_s0_key))
                        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                            window.focus(&focused);
                            cx.stop_propagation();
                        })
                        .p_1()
                        .rounded(px(4.))
                        .bg(rgb(colors::FIELD))
                        .border_1()
                        .border_color(rgb(colors::ACCENT))
                        .text_sm()
                        .child(b.field.display(true)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(button(("s0-send", 0), "Send", colors::ACCENT).on_click(
                            cx.listener(|this, _, window, cx| this.send_s0_box(window, cx)),
                        ))
                        .child(button(("s0-cancel", 0), "Cancel", colors::MUTED).on_click(
                            cx.listener(|this, _, window, cx| this.close_s0_box(window, cx)),
                        ))
                        .children((matches!(to, BoxFor::Reply(_)) && can_point).then(|| {
                            button(
                                ("s0-pointer", 0),
                                if pointer {
                                    "[x] S0 should look here"
                                } else {
                                    "[ ] S0 should look here"
                                },
                                colors::TEXT_DIM,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(b) = this.s0_box.as_mut() {
                                    b.pointer = !b.pointer;
                                }
                                cx.notify();
                            }))
                        }))
                        .child(div().text_xs().text_color(rgb(colors::MUTED)).child(hint)),
                )
                .children(
                    b.error
                        .clone()
                        .map(|e| div().text_xs().text_color(rgb(colors::ORANGE)).child(e)),
                ),
        )
    }

    /// The asks S0 sent on to you, each with Reply and Go with yours.
    pub(crate) fn render_escalations(
        &self,
        rows: Vec<EscalationRow>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Div> {
        rows.into_iter()
            .enumerate()
            .map(|(n, r)| {
                let id = r.id;
                let can_point = r.can_point;
                let title = match &r.item {
                    Some(item) => format!("{item}: {}", one_line(&r.need, 160)),
                    None => one_line(&r.need, 160),
                };
                let mut buttons = div().flex().gap_1().child(
                    button(("s0-reply", n), "Reply", colors::ACCENT).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.open_s0_box(BoxFor::Reply(id), window, cx);
                            if let Some(b) = this.s0_box.as_mut() {
                                b.can_point = can_point;
                            }
                        },
                    )),
                );
                if r.can_leave_idle {
                    buttons = buttons.child(
                        button(("s0-leave-idle", n), "Leave idle", colors::TEXT_DIM).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.s0_send_reply(id, leave_idle(id), cx)
                            }),
                        ),
                    );
                }
                buttons = if r.can_go_with_yours {
                    buttons.child(
                        button(("s0-yours", n), "Go with yours", colors::TEXT_DIM).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.s0_answer(id, AskReply::GoWithYours, cx)
                            }),
                        ),
                    )
                } else {
                    buttons.child(
                        div()
                            .px_2()
                            .text_color(rgb(colors::MUTED))
                            .child("Go with yours"),
                    )
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .child(heading(r.who, r.number, r.age, title).child(buttons))
                    .children(
                        (r.need.lines().count() > 1)
                            .then(|| line(r.need.clone(), colors::TEXT_DIM).pl_3()),
                    )
                    .children(
                        r.checked
                            .into_iter()
                            .map(|c| line(format!("Checked: {c}"), colors::MUTED).pl_3()),
                    )
                    .child(line(r.default, colors::TEXT_DIM).pl_3())
                    .children(self.render_s0_box(BoxFor::Reply(id), cx))
            })
            .collect()
    }

    /// The kickoff cards waiting for go.
    pub(crate) fn render_kickoff_cards(
        &self,
        cards: Vec<KickoffCard>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::Div> {
        let mono = self.theme.font_family.clone();
        cards
            .into_iter()
            .enumerate()
            .map(|(n, c)| {
                let slot = c.slot;
                let move_id = c.move_id;
                let editing = self
                    .approval_edit
                    .as_ref()
                    .filter(|e| Some(e.id) == move_id);
                let buttons =
                    div()
                        .flex_none()
                        .flex()
                        .gap_1()
                        .child(button(("kickoff-go", n), "Go", colors::ACCENT).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.s0_decide(slot, KickoffDecision::Go, cx)
                            }),
                        ))
                        .children(move_id.map(|id| {
                            button(("kickoff-edit", n), "Edit comment", colors::TEXT_DIM).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.open_approval_edit(id, window, cx)
                                }),
                            )
                        }))
                        .child(
                            button(("kickoff-steer", n), "Steer", colors::TEXT_DIM).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.open_s0_box(BoxFor::Steer(slot), window, cx)
                                }),
                            ),
                        )
                        .children(move_id.map(|_| {
                            button(("kickoff-keep", n), "Go, keep in To Do", colors::MUTED)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.s0_decide(slot, KickoffDecision::GoKeepStage, cx)
                                }))
                        }))
                        .child(
                            button(("kickoff-cancel", n), "Cancel kickoff", colors::MUTED)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.s0_kickoff_request(slot, cancel_kickoff(slot), cx)
                                })),
                        );
                let open = self.kickoff_open.contains(&slot);
                let plan = div()
                    .id(("kickoff-plan", n))
                    .pl_3()
                    .text_color(rgb(colors::TEXT_DIM))
                    .whitespace_normal()
                    .child(c.plan)
                    .children(
                        c.more
                            .then(|| div().text_color(rgb(colors::MUTED)).child("Show all")),
                    )
                    .when(c.more || open, |d| {
                        d.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.kickoff_open.remove(&slot) {
                                    this.kickoff_open.insert(slot);
                                }
                                cx.notify();
                            }))
                    });
                let list = |label: &str, items: Vec<String>| {
                    (!items.is_empty()).then(|| {
                        line(format!("{label}: {}", items.join("; ")), colors::MUTED).pl_3()
                    })
                };
                let mono = mono.clone();
                let card =
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_xs()
                        .child(
                            heading(
                                c.who,
                                c.item.clone(),
                                c.age,
                                format!("Kickoff for {}: waiting for go", c.item),
                            )
                            .child(buttons),
                        )
                        .child(plan)
                        .children(list("Done when", c.checks))
                        .children(list("Will ask approval for", c.approvals))
                        .children(list("Targets", c.targets))
                        .children(
                            c.split
                                .map(|s| line(format!("Split: {s}"), colors::MUTED).pl_3()),
                        )
                        .children(c.to.map(|t| line(t, colors::MUTED).pl_3()))
                        .children(c.notifies.map(|t| line(t, colors::MUTED).pl_3()))
                        .children(c.commands.into_iter().map(move |cmd| {
                            line(cmd, colors::MUTED).pl_3().font_family(mono.clone())
                        }));
                let card =
                    match editing {
                        Some(edit) => card.child(self.render_approval_edit(edit, cx)),
                        None => card.children((!c.comment.trim().is_empty()).then(|| {
                            line(format!("Comment: {}", c.comment), colors::TEXT_DIM).pl_3()
                        })),
                    };
                card.children(self.render_s0_box(BoxFor::Steer(slot), cx))
            })
            .collect()
    }

    /// The S0 decisions log, a section of its own: its title, then the
    /// lines when open.
    pub(crate) fn render_s0_log(
        &self,
        lines: Vec<LogLine>,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if lines.is_empty() {
            return None;
        }
        let open = self.s0_log_open;
        let title = format!(
            "{} {}",
            if open { "v" } else { ">" },
            log_title(lines.len())
        );
        let toggle = div()
            .id("s0-log-toggle")
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(colors::TEXT_DIM))
            .cursor_pointer()
            .child(title)
            .on_click(cx.listener(|this, _, _, cx| {
                this.s0_log_open = !this.s0_log_open;
                cx.notify();
            }));
        let rows: Vec<gpui::Div> = if open {
            lines
                .into_iter()
                .enumerate()
                .map(|(n, l)| {
                    let id = l.id;
                    let who = match &l.item {
                        Some(item) => format!("{} {item}", l.who),
                        None => l.who.clone(),
                    };
                    let source = if l.source.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" (from {})", l.source.trim())
                    };
                    let text = format!(
                        "{} {who}: {} -> {}{source}, by {}",
                        l.time, l.question, l.answer, l.by
                    );
                    let action = if l.can_overrule {
                        Some(
                            button(("s0-overrule", n), "Overrule", colors::TEXT_DIM).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.open_s0_box(BoxFor::Overrule(id), window, cx)
                                }),
                            ),
                        )
                    } else {
                        None
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(line(text, colors::TEXT_DIM).flex_1().min_w(px(0.)))
                                .children(action)
                                .children(l.ended.map(|e| line(e, colors::MUTED).flex_none())),
                        )
                        .children(
                            l.overrule
                                .map(|o| line(format!("Overruled: {o}"), colors::ORANGE).pl_3()),
                        )
                        .children(self.render_s0_box(BoxFor::Overrule(id), cx))
                })
                .collect()
        } else {
            Vec::new()
        };
        // Its own neutral section below the needs-you box: these are
        // decided, not waiting.
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(6.))
                .bg(rgb(colors::CARD))
                .border_1()
                .border_color(rgb(colors::BORDER))
                .text_xs()
                .child(toggle)
                .children(rows),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::{
        Approval, Ask, AskKind, Claim, ClaimKind, DoneCheck, EscalatedWhy, ExpectedApproval, Wait,
    };

    fn ask(id: i64, slot: SlotId, state: AskState) -> Ask {
        Ask {
            id,
            slot,
            item: Some("DEMO-12".into()),
            kind: AskKind::Approach,
            question: "Which retry?".into(),
            blocking: true,
            by_daemon: false,
            state,
            at: 100,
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
            round_at: 100,
        }
    }

    fn view() -> CoordView {
        crate::app::empty_coord()
    }

    #[test]
    fn escalation_rows_show_need_checked_and_default() {
        let mut v = view();
        v.asks = vec![
            Ask {
                need: Some("A retry policy for demo-api".into()),
                checked: vec!["ticket description".into(), "#platform thread".into()],
                default_answer: Some("Use backoff.".into()),
                escalated_at: Some(400),
                escalated_why: Some(EscalatedWhy::S0),
                ..ask(1, 3, AskState::Escalated)
            },
            Ask {
                kind: AskKind::Scope,
                need: Some("Split DEMO-12?".into()),
                escalated_at: Some(300),
                ..ask(2, 4, AskState::Escalated)
            },
            ask(3, 5, AskState::Open),
        ];
        let rows = escalation_rows(&v, &HashSet::new(), 400 + 120);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, 2, "oldest first");
        assert_eq!(rows[0].default, "S0's default: none");
        assert!(!rows[0].can_go_with_yours);
        // A scope change is the user's alone: no pointer to S0.
        assert!(!rows[0].can_point && !rows[0].can_leave_idle);
        assert!(rows[1].can_point && !rows[1].can_leave_idle);
        let r = &rows[1];
        assert_eq!(r.who, "S3");
        assert_eq!(r.number, "ask #1");
        assert_eq!(r.age, "2m");
        assert_eq!(r.need, "A retry policy for demo-api");
        assert_eq!(r.checked.len(), 2);
        assert_eq!(r.default, "S0's default: Use backoff.");
        assert!(r.can_go_with_yours);
        let sent: HashSet<i64> = [2].into();
        assert_eq!(escalation_rows(&v, &sent, 600).len(), 1);
        v.asks = vec![Ask {
            kind: AskKind::Idle,
            blocking: false,
            by_daemon: true,
            ..ask(4, 3, AskState::Escalated)
        }];
        let rows = escalation_rows(&v, &HashSet::new(), 600);
        assert!(rows[0].can_leave_idle && rows[0].can_point);
    }

    #[test]
    fn cancel_kickoff_is_from_the_user() {
        assert_eq!(
            cancel_kickoff(3),
            Request::CancelKickoff {
                from: None,
                slot: 3
            }
        );
    }

    #[test]
    fn leave_idle_sends_an_empty_answer() {
        assert_eq!(
            leave_idle(4),
            Request::AnswerAsk {
                id: 4,
                reply: AskReply::Answer {
                    text: String::new()
                }
            }
        );
    }

    #[test]
    fn log_lines_are_newest_first_with_overrule_state() {
        let mut v = view();
        let answered = |id, slot, at, by| Ask {
            answer: Some("Use backoff.".into()),
            source: Some("ticket description".into()),
            answered_at: Some(at),
            answered_by: Some(by),
            ..ask(id, slot, AskState::Answered)
        };
        v.asks = vec![
            answered(1, 3, 500, AnsweredBy::S0),
            Ask {
                overrule: Some("Use jitter too.".into()),
                overruled_at: Some(700),
                ..answered(2, 4, 600, AnsweredBy::S0)
            },
            Ask {
                state: AskState::Settled,
                question: format!("{}\nmore", "q".repeat(100)),
                ..answered(3, 4, 650, AnsweredBy::Default)
            },
            ask(4, 4, AskState::Escalated),
        ];
        let lines = log_lines(&v, &[4], |t| format!("t{t}"));
        assert_eq!(
            lines.iter().map(|l| l.id).collect::<Vec<_>>(),
            [3, 2, 1],
            "newest first, answered and settled only"
        );
        assert_eq!(lines[0].by, "S0's default");
        assert_eq!(
            lines[0].question,
            format!("{} more", "q".repeat(100)),
            "the whole question on one line, for the row to wrap"
        );
        assert_eq!(lines[0].time, "t650");
        assert_eq!(lines[1].overrule.as_deref(), Some("Use jitter too."));
        assert!(!lines[1].can_overrule);
        assert_eq!(lines[2].ended.as_deref(), Some("S3 has ended"));
        assert!(!lines[2].can_overrule);
        assert_eq!(lines[2].source, "ticket description");
        assert_eq!(lines[2].by, "S0");
        // An idle pickup left idle on purpose says so.
        v.asks = vec![Ask {
            answer: Some(String::new()),
            kind: AskKind::Idle,
            ..answered(5, 3, 500, AnsweredBy::S0)
        }];
        assert_eq!(
            log_lines(&v, &[3], |_| String::new())[0].answer,
            "left idle on purpose"
        );
    }

    #[test]
    fn log_title_counts_today() {
        assert_eq!(log_title(9), "S0 DECISIONS \u{b7} 9 today");
    }

    fn kickoff(slot: SlotId) -> Kickoff {
        Kickoff {
            slot,
            item: "DEMO-12".into(),
            items: vec!["DEMO-12".into()],
            bead: false,
            step: 8,
            step_state: StepState::Doing,
            step_since: 100,
            state: KickoffState::WaitingGo,
            plan: Some("Add backoff.\nThen jitter.\nThen docs.\nThen tests.".into()),
            checks: vec![DoneCheck {
                command: "cargo test retry".into(),
                passes: "all pass".into(),
                criterion: "1".into(),
            }],
            approvals: vec![ExpectedApproval {
                what: "PR into main".into(),
                target: "demo-api".into(),
                notify: "team default".into(),
            }],
            targets: vec!["repo:demo-api:main".into(), "argo:uat/demo-api".into()],
            split: Some("DEMO-13 for the docs".into()),
            move_approval: Some(Approval {
                id: 9,
                slot,
                title: "Move DEMO-12 to In Progress".into(),
                kind: "kickoff".into(),
                draft: "Picked up.".into(),
                at: 100,
                target: "DEMO-12 (assign, In Progress, comment)".into(),
                notify: "watchers of DEMO-12".into(),
                commands: vec![
                    "acli jira workitem comment create --key DEMO-12 --body-file {text_file}"
                        .into(),
                ],
            }),
            context_ask: None,
            branch: "demo-12-fix-timeout".into(),
            repo: None,
            path: None,
            started_at: 50,
            decided_at: None,
        }
    }

    #[test]
    fn kickoff_card_lines() {
        let mut v = view();
        v.kickoffs = vec![kickoff(3)];
        let locks = LockView {
            claims: vec![Claim {
                target: "repo:demo-api:main".into(),
                slot: 3,
                kind: ClaimKind::Claim,
                reason: None,
                item: None,
                since: 0,
                last_used: 0,
                pin_revision: None,
            }],
            waits: vec![Wait {
                target: "argo:uat/demo-api".into(),
                slot: 3,
                at: 0,
                reason: None,
            }],
            relays: vec![],
            flag_after_secs: 0,
            compact_warn_pct: 85,
        };
        let cards = kickoff_cards(&v, &locks, &HashSet::new(), &HashSet::new(), 220);
        let c = &cards[0];
        assert_eq!(
            (c.who.as_str(), c.item.as_str(), c.age.as_str()),
            ("S3", "DEMO-12", "2m")
        );
        assert_eq!(c.plan, "Add backoff.\nThen jitter.\nThen docs.");
        assert!(c.more);
        assert_eq!(c.checks, ["cargo test retry: all pass, criterion: 1"]);
        let bare = DoneCheck {
            criterion: " ".into(),
            ..kickoff(3).checks[0].clone()
        };
        assert_eq!(check_text(&bare), "cargo test retry: all pass");
        assert_eq!(
            c.approvals,
            ["PR into main, demo-api, notifies team default"]
        );
        assert_eq!(
            c.targets,
            ["repo:demo-api:main (held)", "argo:uat/demo-api (queued)"]
        );
        assert_eq!(c.split.as_deref(), Some("DEMO-13 for the docs"));
        assert_eq!(
            c.to.as_deref(),
            Some("To: DEMO-12 (assign, In Progress, comment)")
        );
        assert_eq!(c.notifies.as_deref(), Some("Notifies: watchers of DEMO-12"));
        assert_eq!(
            c.commands,
            ["acli jira workitem comment create --key DEMO-12 --body-file {text}"]
        );
        assert_eq!(c.comment, "Picked up.");
        assert_eq!(c.move_id, Some(9));
        let open: HashSet<SlotId> = [3].into();
        let opened = kickoff_cards(&v, &locks, &open, &HashSet::new(), 220);
        assert!(!opened[0].more);
        assert!(opened[0].plan.ends_with("Then tests."));
        let sent: HashSet<SlotId> = [3].into();
        assert!(kickoff_cards(&v, &locks, &HashSet::new(), &sent, 220).is_empty());
        v.kickoffs[0].state = KickoffState::Running;
        assert!(kickoff_cards(&v, &locks, &HashSet::new(), &HashSet::new(), 220).is_empty());
    }

    #[test]
    fn step_text_names_the_step() {
        let mut k = kickoff(3);
        k.step = 3;
        assert_eq!(step_text(&k).as_deref(), Some("kickoff 3/10 prep"));
        k.step_state = StepState::Blocked;
        assert_eq!(
            step_text(&k).as_deref(),
            Some("kickoff 3/10 prep (blocked)")
        );
        k.state = KickoffState::Done;
        assert_eq!(step_text(&k), None);
    }

    #[test]
    fn overrule_needs_text() {
        assert_eq!(overrule(7, "  "), Err("the overrule is empty".into()));
        assert_eq!(
            overrule(7, "Use jitter too."),
            Ok(Request::OverruleAsk {
                id: 7,
                text: "Use jitter too.".into()
            })
        );
        assert_eq!(
            answer_ask(7, AskReply::GoWithYours),
            Request::AnswerAsk {
                id: 7,
                reply: AskReply::GoWithYours
            }
        );
        assert_eq!(
            decide_kickoff(3, KickoffDecision::Go),
            Request::DecideKickoff {
                slot: 3,
                decision: KickoffDecision::Go
            }
        );
    }

    #[test]
    fn the_box_sends_a_reply_a_pointer_an_overrule_or_a_steer() {
        let mut b = S0Box::new(BoxFor::Reply(7));
        assert_eq!(b.request(), Err("the text is empty".into()));
        b.insert("Use\nbackoff.");
        assert_eq!(b.field.text, "Use backoff.");
        assert_eq!(
            b.request(),
            Ok(answer_ask(
                7,
                AskReply::Answer {
                    text: "Use backoff.".into()
                }
            ))
        );
        b.pointer = true;
        assert_eq!(
            b.request(),
            Ok(answer_ask(
                7,
                AskReply::Pointer {
                    text: "Use backoff.".into()
                }
            ))
        );
        // A box for a scope ask has no pointer; its text is an answer.
        b.can_point = false;
        assert_eq!(
            b.request(),
            Ok(answer_ask(
                7,
                AskReply::Answer {
                    text: "Use backoff.".into()
                }
            ))
        );
        b.can_point = true;
        let mut s = S0Box::new(BoxFor::Steer(3));
        s.insert("Smaller.");
        assert_eq!(
            s.request(),
            Ok(decide_kickoff(
                3,
                KickoffDecision::Steer {
                    text: "Smaller.".into()
                }
            ))
        );
        let o = S0Box::new(BoxFor::Overrule(7));
        assert_eq!(o.request(), Err("the overrule is empty".into()));
        let mut v = view();
        assert!(!b.still_open(&v));
        v.asks = vec![ask(7, 3, AskState::Escalated)];
        assert!(b.still_open(&v));
    }
}
