//! The approval list on the board: drafts slots are waiting for you to
//! approve (a ticket comment, a chat message, a merge), oldest first, with
//! Approve, Edit and Skip. The daemon relays the answer to the slot.
//!
//! The rows, the draft preview and the Edit box's keys are pure functions,
//! tested without a window.

use std::collections::HashSet;

use gpui::{div, prelude::*, px, rgb, Context, FontWeight, Keystroke, Window};
use overseer_proto::{
    age_text, slot_name, Approval, ApprovalDecision, CoordView, KickoffDecision, LockView,
    RelayState, Request, SlotId,
};

use crate::app::{colors, OverseerApp};
use crate::start_dialog::{edit_key, DialogKey, TextField};

/// The approval kind of a kickoff's In Progress move.
pub const KICKOFF_KIND: &str = "kickoff";

/// Lines of a draft shown before it is opened.
pub const PREVIEW_LINES: usize = 3;
/// Characters of a preview line before it is cut.
const PREVIEW_WIDTH: usize = 160;

/// One row of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    /// When it was asked, for the order of the needs-you list.
    pub at: i64,
    /// `S3`.
    pub who: String,
    /// `#7`, the number the slot and the queued answer name it by.
    pub number: String,
    /// `5m`, `2h`, `1d`.
    pub age: String,
    /// `Comment on DEMO-12`, with the kind when it is not `write`.
    pub title: String,
    /// The first lines of the draft, or all of it when `open`.
    pub draft: String,
    /// More of the draft than `draft` shows; a click shows it all.
    pub more: bool,
    /// `To: DEMO-12 comment`, where it goes (#242).
    pub to: Option<String>,
    /// `Notifies: watchers of DEMO-12`.
    pub notifies: Option<String>,
    /// The exact commands the slot will run, `{text_file}` shown as
    /// `{text}`: what actually runs, so a wrong key or an extra reviewer
    /// shows.
    pub commands: Vec<String>,
}

/// `prefix` and the trimmed `text`, or `None` when it is empty.
fn labelled(prefix: &str, text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| format!("{prefix}{text}"))
}

/// The first `PREVIEW_LINES` lines of `draft`, each cut to
/// `PREVIEW_WIDTH` characters, and whether anything was left out.
pub fn preview(draft: &str) -> (String, bool) {
    let lines: Vec<&str> = draft.lines().collect();
    let mut more = lines.len() > PREVIEW_LINES;
    let shown: Vec<String> = lines
        .iter()
        .take(PREVIEW_LINES)
        .map(|l| {
            if l.chars().count() > PREVIEW_WIDTH {
                more = true;
                let cut: String = l.chars().take(PREVIEW_WIDTH - 3).collect();
                format!("{cut}...")
            } else {
                l.to_string()
            }
        })
        .collect();
    (shown.join("\n"), more)
}

/// One entry of the needs-you list: an index into the escalations, the
/// kickoff cards or the approvals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedsYou {
    Escalation(usize),
    Kickoff(usize),
    Approval(usize),
}

/// Escalations, kickoff cards and approvals as one list, oldest first, from
/// when each came to you; a tie keeps that order (#244).
pub fn needs_you(escalations: &[i64], cards: &[i64], approvals: &[i64]) -> Vec<NeedsYou> {
    let mut all: Vec<(i64, u8, NeedsYou)> = Vec::new();
    all.extend((escalations.iter().enumerate()).map(|(n, at)| (*at, 0, NeedsYou::Escalation(n))));
    all.extend((cards.iter().enumerate()).map(|(n, at)| (*at, 1, NeedsYou::Kickoff(n))));
    all.extend((approvals.iter().enumerate()).map(|(n, at)| (*at, 2, NeedsYou::Approval(n))));
    all.sort_by_key(|(at, rank, _)| (*at, *rank));
    all.into_iter().map(|(_, _, n)| n).collect()
}

/// The pending approvals oldest first, leaving out those answered here
/// (`sent`) that the daemon has not taken off yet; those in `open` show
/// their whole draft.
pub fn rows(view: &CoordView, open: &HashSet<i64>, sent: &HashSet<i64>, now: i64) -> Vec<Row> {
    // A kickoff's In Progress move shows on its kickoff card (#244).
    let mut list: Vec<&Approval> = view
        .approvals
        .iter()
        .filter(|a| !sent.contains(&a.id) && a.kind != KICKOFF_KIND)
        .collect();
    list.sort_by_key(|a| (a.at, a.id));
    list.into_iter()
        .map(|a| {
            let (draft, more) = if open.contains(&a.id) {
                (a.draft.clone(), false)
            } else {
                preview(&a.draft)
            };
            let title = row_title(&a.title, &a.kind);
            Row {
                id: a.id,
                at: a.at,
                who: slot_name(a.slot),
                number: format!("#{}", a.id),
                age: age_text(now - a.at),
                title,
                draft,
                more,
                to: labelled("To: ", &a.target),
                notifies: labelled("Notifies: ", &a.notify),
                commands: a
                    .commands
                    .iter()
                    .map(|c| c.replace("{text_file}", "{text}"))
                    .collect(),
            }
        })
        .collect()
}

/// One line per answer still waiting to be typed into its slot, oldest
/// first: `S4: Approved: Merge demo-api #12 (#7). Go ahead. Queued 1m:
/// session is working` (#235). Gone once the slot has it.
pub fn queued(locks: &LockView, now: i64) -> Vec<String> {
    let mut list: Vec<_> = locks
        .relays
        .iter()
        .filter(|r| r.state == RelayState::Pending && r.is_approval_answer())
        .collect();
    list.sort_by_key(|r| (r.at, r.id));
    list.into_iter()
        .map(|r| {
            let first = r.text.lines().next().unwrap_or_default();
            let why = match r.held.as_deref() {
                Some(held) => format!(": {held}"),
                None => String::new(),
            };
            format!(
                "{}: {first} Queued {}{why}",
                slot_name(r.to),
                age_text(now - r.at)
            )
        })
        .collect()
}

/// The request that answers approval `id`.
pub fn decide(id: i64, decision: ApprovalDecision) -> Request {
    Request::DecideApproval { id, decision }
}

/// The open Edit box: the draft as you change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalEdit {
    pub id: i64,
    /// The slot whose kickoff comment this is: Send says go with it.
    pub kickoff: Option<SlotId>,
    pub field: TextField,
    /// Why Send was refused, shown under the box.
    pub error: Option<String>,
}

/// What a key in the Edit box does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditAction {
    Redraw,
    Send,
    Cancel,
    Paste,
    Ignored,
}

impl ApprovalEdit {
    /// The box for `a`, prefilled with its draft.
    pub fn new(a: &Approval) -> Self {
        ApprovalEdit {
            id: a.id,
            kickoff: (a.kind == KICKOFF_KIND).then_some(a.slot),
            field: TextField::new(&a.draft),
            error: None,
        }
    }

    /// Inserts `s` at the cursor, newlines kept (a draft is often several
    /// lines).
    pub fn insert(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        if std::mem::take(&mut self.field.selected) {
            self.field.text.clear();
            self.field.cursor = 0;
        }
        self.field.text.insert_str(self.field.cursor, &s);
        self.field.cursor += s.len();
    }

    /// Shift+Enter starts a new line; Enter and Cmd+Enter send; Esc closes.
    pub fn key(&mut self, ks: &Keystroke) -> EditAction {
        if ks.key == "enter" && ks.modifiers.shift {
            self.insert("\n");
            self.error = None;
            return EditAction::Redraw;
        }
        if ks.key == "enter" && ks.modifiers.platform {
            return EditAction::Send;
        }
        match edit_key(&mut self.field, ks) {
            DialogKey::Edited => {
                self.error = None;
                EditAction::Redraw
            }
            DialogKey::Submit => EditAction::Send,
            DialogKey::Cancel => EditAction::Cancel,
            DialogKey::Paste => EditAction::Paste,
            DialogKey::NextField | DialogKey::PrevField | DialogKey::Ignored => EditAction::Ignored,
        }
    }

    /// The Edit decision to send, or why not.
    pub fn request(&self) -> Result<Request, String> {
        let text = self.field.text.trim();
        if text.is_empty() {
            return Err("The text is empty; use Skip to say no".into());
        }
        let text = text.to_string();
        Ok(match self.kickoff {
            Some(slot) => {
                crate::s0_view::decide_kickoff(slot, KickoffDecision::EditComment { text })
            }
            None => decide(self.id, ApprovalDecision::Edit { text }),
        })
    }
}

/// A row's title with its kind after it, `Merge DEMO-3 (merge)`, unless
/// the kind is a plain write or the title already starts with it.
pub fn row_title(title: &str, kind: &str) -> String {
    let first = title.split_whitespace().next().unwrap_or("");
    match kind {
        "" | "write" => title.to_string(),
        k if first.eq_ignore_ascii_case(k) => title.to_string(),
        k => format!("{title} ({k})"),
    }
}

/// The Edit box stays open only while its approval is still waiting.
pub fn edit_still_pending(edit: &ApprovalEdit, view: &CoordView) -> bool {
    view.approvals.iter().any(|a| a.id == edit.id)
}

pub(crate) fn button(
    id: (&'static str, usize),
    label: &'static str,
    tone: u32,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .px_2()
        .rounded(px(4.))
        .border_1()
        .border_color(rgb(tone))
        .text_color(rgb(tone))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(colors::CARD_HOVER)))
        .child(label)
}

impl OverseerApp {
    /// Approve or Skip on a row: the answer goes to the daemon, which
    /// relays it to the slot and takes the row off the board.
    pub(crate) fn answer_approval(
        &mut self,
        id: i64,
        decision: ApprovalDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_open() {
            return;
        }
        if self.approval_edit.as_ref().is_some_and(|e| e.id == id) {
            self.close_approval_edit(window, cx);
        }
        self.status = None;
        // Off the list at once; the daemon's view follows (#235).
        self.approvals_sent.insert(id);
        self.send(decide(id, decision), cx);
        cx.notify();
    }

    /// Edit on a row: an inline box with the draft to change.
    pub(crate) fn open_approval_edit(
        &mut self,
        id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_open() {
            return;
        }
        let Some(a) = self.coord.approvals.iter().find(|a| a.id == id) else {
            return;
        };
        self.approval_edit = Some(ApprovalEdit::new(a));
        window.focus(&self.approval_focus);
        cx.notify();
    }

    pub(crate) fn close_approval_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.approval_edit = None;
        self.restore_focus(window, cx);
        cx.notify();
    }

    fn send_approval_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.approval_edit.as_mut() else {
            return;
        };
        match edit.request() {
            Ok(req) => {
                let id = edit.id;
                let kickoff = edit.kickoff;
                self.close_approval_edit(window, cx);
                self.status = None;
                match kickoff {
                    Some(slot) => {
                        self.kickoffs_sent.insert(slot);
                    }
                    None => {
                        self.approvals_sent.insert(id);
                    }
                }
                self.send(req, cx);
            }
            Err(why) => edit.error = Some(why),
        }
        cx.notify();
    }

    fn on_approval_key(
        &mut self,
        ev: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.approval_edit.as_mut() else {
            return;
        };
        match edit.key(&ev.keystroke) {
            EditAction::Ignored => return,
            EditAction::Redraw => {}
            EditAction::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    edit.insert(&text);
                }
            }
            EditAction::Cancel => self.close_approval_edit(window, cx),
            EditAction::Send => self.send_approval_edit(window, cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The list, or nothing when no draft is waiting.
    pub(crate) fn render_approvals(
        &self,
        now: i64,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let rows = rows(&self.coord, &self.approval_open, &self.approvals_sent, now);
        let queued = queued(&self.locks, now);
        // S0's part (#244): asks sent on to you, kickoff cards, the log.
        let escalations = crate::s0_view::escalation_rows(&self.coord, &self.asks_sent, now);
        let cards = crate::s0_view::kickoff_cards(
            &self.coord,
            &self.locks,
            &self.kickoff_open,
            &self.kickoffs_sent,
            now,
        );
        let log = crate::s0_view::log_lines(
            &self.coord,
            &crate::s0_view::live_slots(&self.slots),
            overseer_proto::build::local_hhmm,
        );
        let log = self.render_s0_log(log, cx);
        if rows.is_empty() && queued.is_empty() && escalations.is_empty() && cards.is_empty() {
            return log;
        }
        let waiting = rows.len() + escalations.len() + cards.len();
        let header = div()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(colors::ORANGE))
            .child(format!("NEEDS YOU \u{b7} {waiting}"));
        let rows_left = waiting > 0;
        let order = needs_you(
            &escalations.iter().map(|e| e.at).collect::<Vec<_>>(),
            &cards.iter().map(|c| c.at).collect::<Vec<_>>(),
            &rows.iter().map(|r| r.at).collect::<Vec<_>>(),
        );
        let mut escalations: Vec<Option<gpui::Div>> = self
            .render_escalations(escalations, cx)
            .into_iter()
            .map(Some)
            .collect();
        let mut cards: Vec<Option<gpui::Div>> = self
            .render_kickoff_cards(cards, cx)
            .into_iter()
            .map(Some)
            .collect();
        let mut lines: Vec<Option<gpui::Div>> = rows
            .into_iter()
            .enumerate()
            .map(|(n, r)| {
                let id = r.id;
                let editing = self.approval_edit.as_ref().filter(|e| e.id == id);
                let draft = div()
                    .id(("approval-draft", n))
                    .pl_3()
                    .text_color(rgb(colors::TEXT_DIM))
                    .whitespace_normal()
                    .child(r.draft)
                    .children(
                        r.more
                            .then(|| div().text_color(rgb(colors::MUTED)).child("Show all")),
                    )
                    .when(r.more || self.approval_open.contains(&id), |d| {
                        d.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.approval_open.remove(&id) {
                                    this.approval_open.insert(id);
                                }
                                cx.notify();
                            }))
                    });
                let buttons = div()
                    .flex()
                    .gap_1()
                    .child(
                        button(("approval-approve", n), "Approve", colors::ACCENT).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.answer_approval(id, ApprovalDecision::Approve, window, cx)
                            }),
                        ),
                    )
                    .child(
                        button(("approval-edit", n), "Edit", colors::TEXT_DIM).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.open_approval_edit(id, window, cx)
                            }),
                        ),
                    )
                    .child(
                        button(("approval-skip", n), "Skip", colors::MUTED).on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.answer_approval(id, ApprovalDecision::Skip, window, cx)
                            },
                        )),
                    );
                let mono = self.theme.font_family.clone();
                let scope = div()
                    .pl_3()
                    .flex()
                    .flex_col()
                    .text_color(rgb(colors::MUTED))
                    .children(r.to.map(|t| div().whitespace_normal().child(t)))
                    .children(r.notifies.map(|t| div().whitespace_normal().child(t)))
                    .children(r.commands.into_iter().map(move |c| {
                        div().font_family(mono.clone()).whitespace_normal().child(c)
                    }));
                let row = div().flex().flex_col().gap_1().text_xs().child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(colors::ACCENT))
                                .child(r.who),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(rgb(colors::TEXT_DIM))
                                .child(r.number),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(rgb(colors::MUTED))
                                .child(r.age),
                        )
                        .child(crate::s0_view::title_cell(r.title))
                        .child(buttons),
                );
                let row = row.child(scope);
                Some(match editing {
                    Some(edit) => row.child(self.render_approval_edit(edit, cx)),
                    None => row.child(draft),
                })
            })
            .collect();
        // One list, oldest first, whatever each item is.
        let needs: Vec<gpui::Div> = order
            .into_iter()
            .filter_map(|n| match n {
                NeedsYou::Escalation(i) => escalations.get_mut(i)?.take(),
                NeedsYou::Kickoff(i) => cards.get_mut(i)?.take(),
                NeedsYou::Approval(i) => lines.get_mut(i)?.take(),
            })
            .collect();
        let needs_box = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::CARD))
            .border_1()
            .border_color(rgb(if rows_left {
                colors::ORANGE
            } else {
                colors::BORDER
            }))
            .child(header)
            .children(needs)
            .children(queued.into_iter().map(|q| {
                div()
                    .text_xs()
                    .text_color(rgb(colors::TEXT_DIM))
                    .whitespace_normal()
                    .child(q)
            }));
        Some(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(needs_box)
                .children(log),
        )
    }

    pub(crate) fn render_approval_edit(
        &self,
        edit: &ApprovalEdit,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let focused = self.approval_focus.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id("approval-edit-box")
                    .key_context("ApprovalEdit")
                    .track_focus(&self.approval_focus)
                    .on_key_down(cx.listener(Self::on_approval_key))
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
                    .whitespace_normal()
                    .child(edit.field.display(true)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        button(("approval-send", 0), "Send", colors::ACCENT).on_click(
                            cx.listener(|this, _, window, cx| this.send_approval_edit(window, cx)),
                        ),
                    )
                    .child(
                        button(("approval-cancel", 0), "Cancel", colors::MUTED).on_click(
                            cx.listener(|this, _, window, cx| this.close_approval_edit(window, cx)),
                        ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(colors::MUTED))
                            .child("Enter sends, Shift+Enter starts a line, Esc cancels"),
                    ),
            )
            .children(
                edit.error
                    .clone()
                    .map(|e| div().text_xs().text_color(rgb(colors::ORANGE)).child(e)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Keystroke;

    fn approval(id: i64, slot: u8, at: i64, kind: &str, draft: &str) -> Approval {
        Approval {
            id,
            slot,
            title: format!("Comment on DEMO-{id}"),
            kind: kind.into(),
            draft: draft.into(),
            at,
            target: String::new(),
            notify: String::new(),
            commands: vec![],
        }
    }

    fn view(approvals: Vec<Approval>) -> CoordView {
        let mut v = crate::app::empty_coord();
        v.approvals = approvals;
        v
    }

    #[test]
    fn needs_you_is_one_list_oldest_first() {
        use NeedsYou::{Approval as A, Escalation as E, Kickoff as K};
        // Escalations at 300 and 100, cards at 200, approvals at 50 and 300.
        assert_eq!(
            needs_you(&[100, 300], &[200], &[50, 300]),
            [A(0), E(0), K(0), E(1), A(1)],
            "a tie keeps escalation, card, approval order"
        );
        assert!(needs_you(&[], &[], &[]).is_empty());
    }

    #[test]
    fn rows_are_oldest_first_with_slot_age_and_kind() {
        let v = view(vec![
            approval(2, 4, 1000, "merge", "Merge demo-api."),
            approval(1, 3, 400, "write", "Fixed."),
        ]);
        let rows = rows(&v, &HashSet::new(), &HashSet::new(), 1000 + 300);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, 1);
        assert_eq!(rows[0].who, "S3");
        assert_eq!(rows[0].number, "#1");
        assert_eq!(rows[1].number, "#2");
        assert_eq!(rows[0].title, "Comment on DEMO-1");
        assert_eq!(rows[1].title, "Comment on DEMO-2 (merge)");
        assert_eq!(rows[1].age, age_text(300));
        assert!(rows.iter().all(|r| !r.more));
    }

    #[test]
    fn row_title_leaves_out_a_kind_the_title_already_says() {
        assert_eq!(
            row_title("Comment on DEMO-12", "comment"),
            "Comment on DEMO-12"
        );
        assert_eq!(row_title("MERGE demo-api #4", "merge"), "MERGE demo-api #4");
        assert_eq!(
            row_title("Comment on DEMO-12", "merge"),
            "Comment on DEMO-12 (merge)"
        );
        assert_eq!(
            row_title("Commentary for DEMO-3", "comment"),
            "Commentary for DEMO-3 (comment)"
        );
        assert_eq!(row_title("Fix the loop", "write"), "Fix the loop");
        assert_eq!(row_title("Fix the loop", ""), "Fix the loop");
    }

    #[test]
    fn rows_show_where_it_goes_and_who_it_notifies() {
        let a = Approval {
            target: "DEMO-12 comment".into(),
            notify: "watchers of DEMO-12".into(),
            commands: vec![
                "acli jira workitem comment create --key DEMO-12 --body-file {text_file}".into(),
            ],
            ..approval(1, 3, 0, "comment", "Fixed.")
        };
        let row = &rows(&view(vec![a]), &HashSet::new(), &HashSet::new(), 0)[0];
        assert_eq!(row.to.as_deref(), Some("To: DEMO-12 comment"));
        assert_eq!(
            row.notifies.as_deref(),
            Some("Notifies: watchers of DEMO-12")
        );
        assert_eq!(
            row.commands,
            ["acli jira workitem comment create --key DEMO-12 --body-file {text}"]
        );
        assert_eq!(row.draft, "Fixed.");
    }

    #[test]
    fn an_old_approval_has_no_extra_lines() {
        let row = &rows(
            &view(vec![approval(1, 3, 0, "", "Fixed.\nThanks.")]),
            &HashSet::new(),
            &HashSet::new(),
            0,
        )[0];
        assert_eq!(row.to, None);
        assert_eq!(row.notifies, None);
        assert!(row.commands.is_empty());
        assert_eq!(row.draft, "Fixed.\nThanks.");
        assert!(!row.more);
    }

    #[test]
    fn a_long_draft_shows_its_first_lines_until_opened() {
        let long = "one\ntwo\nthree\nfour";
        assert_eq!(preview(long), ("one\ntwo\nthree".to_string(), true));
        assert_eq!(preview("short"), ("short".to_string(), false));
        let wide = "x".repeat(200);
        let (shown, more) = preview(&wide);
        assert!(more);
        assert_eq!(shown.chars().count(), PREVIEW_WIDTH);
        assert!(shown.ends_with("..."));
        let v = view(vec![approval(1, 3, 0, "", long)]);
        let open: HashSet<i64> = [1].into();
        let row = &rows(&v, &open, &HashSet::new(), 0)[0];
        assert_eq!(row.draft, long);
        assert!(!row.more);
    }

    #[test]
    fn an_answered_approval_leaves_the_list_at_once() {
        let v = view(vec![
            approval(1, 3, 400, "write", "Fixed."),
            approval(2, 4, 500, "merge", "Merge demo-api."),
        ]);
        let sent: HashSet<i64> = [1].into();
        let rows = rows(&v, &HashSet::new(), &sent, 1000);
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [2]);
    }

    fn relay(
        id: i64,
        to: u8,
        at: i64,
        from: overseer_proto::Sender,
        text: &str,
    ) -> overseer_proto::Relay {
        overseer_proto::Relay {
            id,
            at,
            from,
            to,
            text: text.into(),
            state: RelayState::Pending,
            delivered_at: None,
            dropped_at: None,
            kind: overseer_proto::RelayKind::Note,
            drop_reason: None,
            held: None,
            held_since: None,
        }
    }

    #[test]
    fn queued_answers_show_until_their_slot_has_them() {
        use overseer_proto::Sender;
        let mut working = relay(
            2,
            4,
            900,
            Sender::Overseer,
            "Approved: Merge demo-api #12 (#7). Go ahead.",
        );
        working.held = Some("session is working".into());
        let mut delivered = relay(
            3,
            1,
            800,
            Sender::Overseer,
            "Skipped: Comment on DEMO-3 (#8). Do not do it.",
        );
        delivered.state = RelayState::Delivered;
        let locks = LockView {
            claims: vec![],
            waits: vec![],
            relays: vec![
                working,
                relay(
                    1,
                    6,
                    880,
                    Sender::Overseer,
                    "Approved with changes: Merge demo-web #3 (#6). Use this text instead:\nnew",
                ),
                delivered,
                relay(
                    4,
                    2,
                    870,
                    Sender::Slot { slot: 0 },
                    "Approved: not an answer (#1).",
                ),
                relay(5, 2, 860, Sender::Overseer, "S3 now holds the lock."),
            ],
            flag_after_secs: 0,
            compact_warn_pct: 80,
        };
        assert_eq!(
            queued(&locks, 960),
            [
                format!(
                    "S6: Approved with changes: Merge demo-web #3 (#6). Use this text instead: Queued {}",
                    age_text(80)
                ),
                format!(
                    "S4: Approved: Merge demo-api #12 (#7). Go ahead. Queued {}: session is working",
                    age_text(60)
                ),
            ]
        );
    }

    #[test]
    fn decide_names_the_approval() {
        assert_eq!(
            decide(7, ApprovalDecision::Skip),
            Request::DecideApproval {
                id: 7,
                decision: ApprovalDecision::Skip
            }
        );
    }

    fn key(s: &str) -> Keystroke {
        Keystroke::parse(s).unwrap()
    }

    #[test]
    fn the_edit_box_starts_with_the_draft_and_sends_an_edit() {
        let a = approval(7, 3, 0, "", "Fixed.");
        let mut e = ApprovalEdit::new(&a);
        assert_eq!(e.field.text, "Fixed.");
        assert_eq!(e.key(&key("shift-enter")), EditAction::Redraw);
        e.insert("Thanks.");
        assert_eq!(e.field.text, "Fixed.\nThanks.");
        assert_eq!(e.key(&key("enter")), EditAction::Send);
        assert_eq!(e.key(&key("cmd-enter")), EditAction::Send);
        assert_eq!(e.key(&key("escape")), EditAction::Cancel);
        assert_eq!(e.key(&key("cmd-v")), EditAction::Paste);
        assert_eq!(
            e.request(),
            Ok(Request::DecideApproval {
                id: 7,
                decision: ApprovalDecision::Edit {
                    text: "Fixed.\nThanks.".into()
                }
            })
        );
    }

    #[test]
    fn an_empty_edit_is_refused_and_a_paste_keeps_its_lines() {
        let mut e = ApprovalEdit::new(&approval(7, 3, 0, "", "Fixed."));
        e.key(&key("cmd-a"));
        e.insert("a\r\nb");
        assert_eq!(e.field.text, "a\nb");
        e.key(&key("cmd-a"));
        e.key(&key("backspace"));
        assert!(e.request().is_err());
    }

    #[test]
    fn the_edit_box_closes_when_its_approval_is_gone() {
        let a = approval(7, 3, 0, "", "Fixed.");
        let e = ApprovalEdit::new(&a);
        assert!(edit_still_pending(&e, &view(vec![a])));
        assert!(!edit_still_pending(&e, &view(vec![])));
    }

    #[test]
    fn a_kickoff_move_shows_on_its_card_and_its_edit_says_go() {
        let a = approval(9, 3, 0, KICKOFF_KIND, "Picked up.");
        let v = view(vec![a.clone(), approval(2, 4, 0, "", "Fixed.")]);
        let ids: Vec<_> = rows(&v, &HashSet::new(), &HashSet::new(), 0)
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, [2]);
        let mut e = ApprovalEdit::new(&a);
        assert_eq!(e.kickoff, Some(3));
        e.insert(" Thanks.");
        assert_eq!(
            e.request(),
            Ok(Request::DecideKickoff {
                slot: 3,
                decision: KickoffDecision::EditComment {
                    text: "Picked up. Thanks.".into()
                }
            })
        );
    }
}
