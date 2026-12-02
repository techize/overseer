//! The pane beside the board that draws a slot's conversation: entries, the
//! open prompt's buttons and the reply box (`OverseerApp::render_conversation`).
//! The model it draws lives in `conversation_view`.

use overseer_proto::msg::{Answer, ConvEntry, ConvKind, PromptInfo, PromptShown, QuestionAnswer};
use overseer_proto::SlotId;

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, Div, ElementId, FontWeight, KeyDownEvent,
    SharedString, Stateful, Window,
};

use crate::app::{colors, now_secs, OverseerApp};
use crate::conversation_view::{
    activity_of, choice_buttons, entry_text, insert_text, interrupt_note, is_working,
    reply_enabled, reply_key, reply_placeholder, slot_label, tab_target, text_blocks,
    unseen_prompt, Block as Piece, Conv, ReplyKey, TAB_MESSAGES,
};
use crate::markdown::{self, Block, Rich, Style};
use crate::sprint_view::TextTooltip;

/// A button; `on` marks a picked option.
fn pane_button(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    enabled: bool,
    on: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded(px(5.))
        .text_sm()
        .bg(rgb(if on {
            colors::ACCENT_BG
        } else {
            colors::BUTTON
        }))
        .border_1()
        .border_color(rgb(if on {
            colors::ACCENT
        } else {
            colors::BUTTON_BORDER
        }))
        .text_color(rgb(if !enabled {
            colors::MUTED
        } else if on {
            colors::ACCENT
        } else {
            colors::TEXT
        }))
        .when(enabled, |b| {
            b.cursor_pointer().hover(|s| s.bg(rgb(colors::CARD_HOVER)))
        })
        .child(text.into())
}

/// A block of fixed-width text: fenced code, or a table.
fn code_element(text: String, font: &str) -> Div {
    div()
        .px_1()
        .rounded(px(3.))
        .bg(rgb(colors::FIELD))
        .font_family(SharedString::from(font.to_string()))
        .text_xs()
        .child(if text.is_empty() {
            " ".to_string()
        } else {
            text
        })
}

/// How a run of Markdown is drawn over the text around it.
fn highlight(style: Style) -> gpui::HighlightStyle {
    gpui::HighlightStyle {
        font_weight: style.bold.then_some(FontWeight::BOLD),
        font_style: style.italic.then_some(gpui::FontStyle::Italic),
        strikethrough: style.strike.then(|| gpui::StrikethroughStyle {
            thickness: px(1.),
            color: None,
        }),
        background_color: style.code.then(|| rgb(colors::BUTTON_BORDER).into()),
        color: if style.link {
            Some(rgb(colors::ACCENT).into())
        } else {
            style.code.then(|| rgb(colors::PURPLE).into())
        },
        underline: style.link.then(|| gpui::UnderlineStyle {
            thickness: px(1.),
            color: None,
            wavy: false,
        }),
        ..Default::default()
    }
}

/// `rich` as wrapped text with its styles; a link opens on a click and
/// shows its URL on hover.
fn rich_element(id: SharedString, rich: Rich) -> AnyElement {
    let spans: Vec<_> = rich
        .spans
        .iter()
        .filter(|(_, s)| *s != Style::default())
        .map(|(range, s)| (range.clone(), highlight(*s)))
        .collect();
    let styled = gpui::StyledText::new(rich.text).with_highlights(spans);
    if rich.links.is_empty() {
        return styled.into_any_element();
    }
    let ranges: Vec<_> = rich.links.iter().map(|(r, _)| r.clone()).collect();
    let urls: std::rc::Rc<Vec<_>> = std::rc::Rc::new(rich.links);
    let open = urls.clone();
    gpui::InteractiveText::new(ElementId::Name(id), styled)
        .on_click(ranges, move |ix, _, _| {
            crate::app::open_external(open[ix].1.clone(), "a link")
        })
        .tooltip(move |at, _, cx| {
            let (_, url) = urls.iter().find(|(r, _)| r.contains(&at))?;
            Some(cx.new(|_| TextTooltip(url.clone().into())).into())
        })
        .into_any_element()
}

/// One Markdown block of an entry's text.
fn markdown_element(id: SharedString, block: Block, font: &str) -> AnyElement {
    match block {
        Block::Para(r) => rich_element(id, r),
        Block::Heading(level, r) => div()
            .font_weight(FontWeight::BOLD)
            .when(level == 1, |d| d.text_base())
            .when(level > 2, |d| d.text_color(rgb(colors::MUTED)))
            .child(rich_element(id, r))
            .into_any_element(),
        Block::Item {
            depth,
            marker,
            body,
        } => div()
            .flex()
            .gap_1()
            .pl(px(12. * depth as f32))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(colors::MUTED))
                    .child(marker),
            )
            .child(div().flex_1().min_w_0().child(rich_element(id, body)))
            .into_any_element(),
        Block::Quote(r) => div()
            .border_l_2()
            .border_color(rgb(colors::BORDER))
            .pl_2()
            .text_color(rgb(colors::MUTED))
            .child(rich_element(id, r))
            .into_any_element(),
        Block::Rule => div()
            .my_1()
            .h(px(1.))
            .bg(rgb(colors::BORDER))
            .into_any_element(),
        Block::Table(t) => code_element(t, font).into_any_element(),
    }
}

/// `text` as Markdown, with fenced code in `font`. `id` tells its links
/// apart from other entries'.
fn text_element(id: &str, text: &str, font: &str) -> Div {
    let mut n = 0;
    let mut out = Vec::new();
    for piece in text_blocks(text) {
        match piece {
            Piece::Text(t) => {
                for block in markdown::blocks(&t) {
                    n += 1;
                    out.push(markdown_element(format!("{id}-{n}").into(), block, font));
                }
            }
            Piece::Code(t) => out.push(code_element(t, font).into_any_element()),
        }
    }
    div().flex().flex_col().gap_1().children(out)
}

fn entry_element(i: usize, e: &ConvEntry, font: &str) -> Option<AnyElement> {
    let id = format!("conv-entry-{i}");
    Some(match &e.kind {
        ConvKind::User { text } if interrupt_note(text) => div()
            .text_xs()
            .text_color(rgb(colors::MUTED))
            .child("interrupted")
            .into_any_element(),
        ConvKind::User { text } => div()
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::ACCENT_BG))
            .child(text_element(&id, text, font))
            .into_any_element(),
        ConvKind::Assistant { text } => text_element(&id, text, font).into_any_element(),
        ConvKind::Tool { .. } => div()
            .text_xs()
            .text_color(rgb(colors::MUTED))
            .truncate()
            .child(entry_text(e)?)
            .into_any_element(),
        ConvKind::Answer { .. } => div()
            .text_xs()
            .text_color(rgb(colors::MUTED))
            .child(entry_text(e)?)
            .into_any_element(),
        ConvKind::Other => return None,
    })
}

impl OverseerApp {
    /// Hides or shows the pane and remembers it. A failed save only costs
    /// the choice on the next start, so it goes to the status line.
    pub(crate) fn toggle_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pane_hidden = !self.pane_hidden;
        let now = std::time::Instant::now();
        if self.pane_hidden {
            if crate::reentry_card::looked_long_enough(self.looked_since, now) {
                self.mark_seen(self.selected, cx);
            }
            self.looked_since = None;
        } else {
            self.looked_since = Some(now);
            self.request_card(self.selected, cx);
        }
        if self.pane_hidden && self.reply_focus.is_focused(window) {
            window.focus(&self.board_focus);
        }
        let path = crate::kanban_size::path();
        if let Err(e) = crate::kanban_size::save_pane_hidden(&path, self.pane_hidden) {
            self.status = Some(format!("cannot save whether the pane shows: {e}"));
        }
        cx.notify();
    }

    /// Sets the pane's width and saves it; a failed save only costs the
    /// width on the next start, so it goes to the status line.
    pub(crate) fn set_pane_width(&mut self, width: f32) {
        self.pane_width = width;
        let path = crate::kanban_size::path();
        if let Err(e) = crate::kanban_size::save_pane_width(&path, width) {
            self.status = Some(format!("cannot save the pane width: {e}"));
        }
    }

    /// The pane's width as drawn in `window`: the board keeps its room.
    fn pane_drawn_width(&self, window: &Window) -> f32 {
        let window_w: f32 = window.viewport_size().width.into();
        self.pane_width.min(crate::kanban_size::pane_max(window_w))
    }

    /// The pointer moved while the pane's edge is held: resize it. A move
    /// with the button already up (released outside the window) ends the drag.
    pub(crate) fn drag_pane(
        &mut self,
        ev: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((start_x, start_w)) = self.pane_drag else {
            return;
        };
        if !ev.dragging() {
            self.end_pane_drag(window, cx);
            return;
        }
        let window_w: f32 = window.viewport_size().width.into();
        let x: f32 = ev.position.x.into();
        self.pane_width = crate::kanban_size::pane_dragged(
            start_w,
            start_x,
            x,
            crate::kanban_size::pane_max(window_w),
        );
        cx.notify();
    }

    /// The edge was let go: keep the width the pane was drawn at.
    pub(crate) fn end_pane_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane_drag.take().is_some() {
            let w = self.pane_drawn_width(window);
            self.set_pane_width(w);
            cx.notify();
        }
    }

    /// Tab: selects the next waiting slot, or says why not.
    pub(crate) fn next_waiting_slot(&mut self, cx: &mut Context<Self>) {
        match tab_target(&self.attention, &self.slots, &self.convs, self.selected) {
            Ok(slot) => {
                if self
                    .status
                    .as_deref()
                    .is_some_and(|s| TAB_MESSAGES.contains(&s))
                {
                    self.status = None;
                }
                self.select(slot, cx);
            }
            Err(why) => self.status = Some(why.into()),
        }
        cx.notify();
    }

    fn on_reply_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let slot = self.selected;
        let info = self.slots.get(slot as usize);
        let working = is_working(info);
        let enabled = self
            .convs
            .get(slot as usize)
            .is_some_and(|c| reply_enabled(c, activity_of(info)));
        let Some(conv) = self.convs.get_mut(slot as usize) else {
            return;
        };
        let ks = &ev.keystroke;
        let key = if enabled {
            reply_key(&mut conv.draft, ks)
        } else if ks.key == "escape" {
            ReplyKey::Escape
        } else {
            ReplyKey::Ignored
        };
        match key {
            ReplyKey::Ignored => return,
            ReplyKey::Edited => {}
            ReplyKey::Paste => {
                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                    insert_text(&mut conv.draft, &text);
                }
            }
            ReplyKey::Send => self.send_reply(slot, cx),
            ReplyKey::Escape if conv.can_stop(working) => self.interrupt(slot, cx),
            ReplyKey::Escape => window.focus(&self.board_focus),
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The open prompt's buttons, above the reply box.
    fn render_prompt(
        &self,
        slot: SlotId,
        conv: &Conv,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let activity = activity_of(self.slots.get(slot as usize));
        let Some(prompt) = conv.view.prompt.as_ref() else {
            return unseen_prompt(conv, activity).then(|| self.cant_show(slot, cx));
        };
        let font = self.theme.font_family.as_str();
        let sending = conv.sending;
        // Kept to a height, so many questions cannot push the reply box away.
        let area = div()
            .id("conv-prompt")
            .flex_none()
            .max_h(px(320.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::CARD))
            .border_1()
            .border_color(rgb(colors::ORANGE))
            .when(prompt.subagent, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors::PURPLE))
                        .child("subagent"),
                )
            });
        Some(match &prompt.info {
            PromptShown::Known(PromptInfo::Question { questions }) => {
                let rows = questions.iter().enumerate().map(|(qi, q)| {
                    let picked: &[usize] = match conv.picks.get(qi) {
                        Some(QuestionAnswer::Options { picked }) => picked,
                        _ => &[],
                    };
                    // Picking is local, so it works while a send is on its
                    // way; only Submit waits for it.
                    let options = q.options.iter().enumerate().map(|(oi, text)| {
                        pane_button(
                            ("conv-option", qi * 1000 + oi),
                            text.clone(),
                            true,
                            picked.contains(&oi),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let picked = this
                                .convs
                                .get_mut(slot as usize)
                                .is_some_and(|c| c.toggle(qi, oi));
                            if !picked {
                                tracing::warn!(
                                    "S{slot}: option {oi} of question {qi} clicked but not picked"
                                );
                            }
                            cx.notify();
                        }))
                    });
                    let header = if q.multi {
                        format!("{} (pick any)", q.header)
                    } else {
                        q.header.clone()
                    };
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_xs().text_color(rgb(colors::MUTED)).child(header))
                        .child(div().text_sm().child(q.question.clone()))
                        .child(div().flex().flex_wrap().gap_1().children(options))
                        .into_any_element()
                });
                let ready = conv.submit_answer().filter(|_| !sending);
                let label = if sending { "Sending\u{2026}" } else { "Submit" };
                let submit = pane_button("conv-submit", label, ready.is_some(), false).when_some(
                    ready,
                    |b, answer| {
                        b.on_click(cx.listener(move |this, _, _, cx| {
                            this.send_answer(slot, answer.clone(), cx)
                        }))
                    },
                );
                area.children(rows).child(div().flex().child(submit))
            }
            PromptShown::Known(PromptInfo::Permission {
                tool,
                summary,
                plan,
            }) => {
                let line = if summary.is_empty() {
                    tool.clone()
                } else {
                    format!("{tool}: {summary}")
                };
                let choices = choice_buttons(plan.is_some())
                    .iter()
                    .enumerate()
                    .map(|(i, text)| {
                        pane_button(("conv-choice", i), *text, !sending, false).when(
                            !sending,
                            |b| {
                                b.on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_answer(slot, Answer::Permission { choice: i }, cx)
                                }))
                            },
                        )
                    });
                area.children(plan.as_ref().map(|plan| {
                    div()
                        .id("conv-plan")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .text_sm()
                        .child(text_element("conv-plan", plan, font))
                }))
                .child(
                    div()
                        .text_sm()
                        .font_family(SharedString::from(font.to_string()))
                        .child(line),
                )
                .child(div().flex().flex_wrap().gap_1().children(choices))
                .when(plan.is_some(), |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(rgb(colors::ORANGE))
                                    .child("Approve the plan in the session"),
                            )
                            .child(
                                pane_button("conv-plan-open", "Open session", true, false)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_card(slot, window, cx)
                                    })),
                            ),
                    )
                })
            }
            PromptShown::Known(PromptInfo::Other) | PromptShown::Unknown => {
                return Some(self.cant_show(slot, cx));
            }
        })
    }

    /// Says the slot waits on a prompt the pane cannot show, with a button
    /// to open its session.
    fn cant_show(&self, slot: SlotId, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("conv-prompt")
            .flex_none()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::CARD))
            .border_1()
            .border_color(rgb(colors::ORANGE))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(colors::ORANGE))
                    .child("waiting on a prompt Overseer can't show"),
            )
            .child(div().flex().child(
                pane_button("conv-prompt-open", "Open session", true, false).on_click(
                    cx.listener(move |this, _, window, cx| this.open_card(slot, window, cx)),
                ),
            ))
    }

    /// The selected slot's conversation: header, entries, the open prompt,
    /// the reply box and its status.
    pub(crate) fn render_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let slot = self.selected;
        let Some(conv) = self.convs.get(slot as usize) else {
            return div().into_any_element();
        };
        // Follow new entries, unless the user has scrolled up from the end.
        let seen = (slot, conv.view.session.clone(), conv.view.entries.len());
        if self.pane_seen != seen {
            let moved = self.pane_seen.0 != slot || self.pane_seen.1 != seen.1;
            let h = &self.pane_scroll;
            let from_end = f32::from(h.max_offset().height) + f32::from(h.offset().y);
            if moved || from_end < 24. {
                h.scroll_to_bottom();
            }
            self.pane_seen = seen;
        }
        let conv = &self.convs[slot as usize];
        let info = self.slots.get(slot as usize);
        let working = is_working(info);
        let font = self.theme.font_family.as_str();
        let focused = self.reply_focus.is_focused(window);
        let title = info.map_or_else(|| slot_label(slot), crate::board::slot_title);
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(colors::MUTED))
                    .child("Tab next waiting"),
            )
            .child(
                pane_button("conv-open", "Open session", true, false).on_click(
                    cx.listener(move |this, _, window, cx| this.open_card(slot, window, cx)),
                ),
            )
            .child(
                pane_button("conv-hide", "Hide", true, false)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_pane(window, cx))),
            );
        let full = self.cards_full.contains(&slot);
        let collapsed = self.cards_collapsed.contains(&slot);
        let card = self.cards.get(&slot).and_then(|c| {
            let expandable = crate::reentry_card::has_full_lines(&crate::reentry_card::card_lines(
                c,
                now_secs(),
            ));
            // Collapses the card to one line, or opens it again (#147).
            let toggle = div()
                .id("reentry-collapse")
                .cursor_pointer()
                .hover(|s| s.text_color(rgb(colors::TEXT)))
                .child(if collapsed { "expand" } else { "collapse" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if !this.cards_collapsed.remove(&slot) {
                        this.cards_collapsed.insert(slot);
                    }
                    cx.notify();
                }))
                .into_any_element();
            crate::reentry_card::render_card(c, now_secs(), full, collapsed, toggle).map(|d| {
                let d = d.id("reentry-card");
                if collapsed {
                    // A click on the collapsed line opens the card again.
                    d.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cards_collapsed.remove(&slot);
                            cx.notify();
                        }))
                } else {
                    // A click shows every line in full, or cuts them again.
                    d.when(expandable, |d| {
                        d.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.cards_full.remove(&slot) {
                                    this.cards_full.insert(slot);
                                }
                                cx.notify();
                            }))
                    })
                }
            })
        });
        let entries: Vec<_> = conv
            .view
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| entry_element(i, e, font))
            .collect();
        let unseen = unseen_prompt(conv, activity_of(info));
        let empty = (entries.is_empty() && !unseen).then(|| {
            div()
                .text_sm()
                .text_color(rgb(colors::MUTED))
                .child(if conv.view.session.is_empty() {
                    format!("{} has no conversation to show", slot_label(slot))
                } else {
                    "Nothing said yet".to_string()
                })
        });
        let body = div()
            .id("conv-body")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.pane_scroll)
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .children(empty)
            .children(entries);
        let prompt = self.render_prompt(slot, conv, cx);
        let enabled = !unseen;
        let draft = &conv.draft;
        let shown: AnyElement = if draft.text.is_empty() {
            let placeholder = reply_placeholder(conv);
            div()
                .text_color(rgb(colors::MUTED))
                .child(if focused && enabled {
                    format!("|{placeholder}")
                } else {
                    placeholder
                })
                .into_any_element()
        } else {
            div().child(draft.display(focused)).into_any_element()
        };
        let reply = div()
            .key_context("ConvReply")
            .track_focus(&self.reply_focus)
            .on_key_down(cx.listener(Self::on_reply_key))
            .min_h(px(56.))
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::FIELD))
            .border_1()
            .border_color(rgb(if focused && enabled {
                colors::ACCENT
            } else {
                colors::BORDER
            }))
            .text_sm()
            .when(!enabled, |d| d.text_color(rgb(colors::MUTED)))
            .cursor_text()
            .child(shown);
        let can_send = enabled && !conv.sending && !draft.text.trim().is_empty();
        let actions = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_xs()
                    .text_color(rgb(colors::MUTED))
                    .truncate()
                    .child("Enter sends · Shift+Enter new line · Cmd+\\ hides"),
            )
            .children(conv.can_stop(working).then(|| {
                pane_button("conv-stop", "Stop", true, false)
                    .on_click(cx.listener(move |this, _, _, cx| this.interrupt(slot, cx)))
            }))
            .child(
                pane_button(
                    "conv-send",
                    if conv.sending {
                        "Sending\u{2026}"
                    } else {
                        "Send"
                    },
                    can_send,
                    false,
                )
                .when(can_send, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| this.send_reply(slot, cx)))
                }),
            );
        let status = conv
            .status
            .clone()
            .map(|s| div().text_xs().text_color(rgb(colors::ORANGE)).child(s));
        // The left edge: drag to resize, double click for the default width.
        let handle = div()
            .id("pane-resize")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(-3.))
            .w(px(6.))
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .when(self.pane_drag.is_some(), |d| d.bg(rgb(colors::ACCENT)))
            .hover(|s| s.bg(rgb(colors::BORDER)))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                    let x: f32 = ev.position.x.into();
                    this.pane_drag = Some((x, this.pane_drawn_width(window)));
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(cx.listener(|this, ev: &gpui::ClickEvent, _, cx| {
                if ev.click_count() == 2 {
                    this.pane_drag = None;
                    this.set_pane_width(crate::kanban_size::PANE_WIDTH);
                    cx.notify();
                }
            }));
        let width = self.pane_drawn_width(window);
        div()
            .key_context("Conversation")
            .relative()
            .flex_none()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_l_1()
            .border_color(rgb(colors::BORDER))
            .bg(rgb(colors::BG))
            .child(header)
            .children(card)
            .child(body)
            .children(prompt)
            .child(reply)
            .child(actions)
            .children(status)
            .child(handle)
            .into_any_element()
    }
}
