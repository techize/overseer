//! The re-entry card: what a slot did since you last looked, from the
//! daemon's facts and the two labelled summaries. The model is plain data
//! (`card_lines`); the pane and the waiting list draw it.

use std::collections::HashMap;

use gpui::{div, prelude::*, px, rgb, Context, FontWeight};
use overseer_proto::{local_hhmm, EnvName, ReentryCard, Request, Response, SlotId};

use crate::app::{colors, OverseerApp};

/// One line of the card, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardLine {
    /// The independent summary and its `HH:MM`.
    Haiku {
        text: String,
        at: String,
    },
    /// The session's own report, its `HH:MM`, and how many edits and
    /// commands came after it.
    Session {
        text: String,
        at: String,
        stale: u32,
    },
    /// `Since you looked (HH:MM)`.
    Since(String),
    Edited(String),
    Ran(String),
    Touched(String),
}

fn env_label(e: EnvName) -> &'static str {
    match e {
        EnvName::Test => "TEST",
        EnvName::Uat => "UAT",
        EnvName::Prod => "PROD",
    }
}

/// The card as lines. Empty when there is nothing to say; the `Since`
/// header only appears with something to introduce.
pub fn card_lines(card: &ReentryCard, _now: i64) -> Vec<CardLine> {
    let mut lines = Vec::new();
    if let Some(h) = &card.haiku {
        lines.push(CardLine::Haiku {
            text: h.text.clone(),
            at: local_hhmm(h.at),
        });
    }
    if let Some(s) = &card.self_report {
        lines.push(CardLine::Session {
            text: s.text.clone(),
            at: local_hhmm(s.at),
            stale: s.stale,
        });
    }
    if !card.edited.is_empty() {
        lines.push(CardLine::Edited(card.edited.join(", ")));
    }
    if !card.ran.is_empty() {
        let ran: Vec<&str> = card.ran.iter().map(|r| r.line.as_str()).collect();
        lines.push(CardLine::Ran(ran.join(", ")));
    }
    let mut envs: Vec<EnvName> = card.ran.iter().flat_map(|r| r.envs.clone()).collect();
    envs.sort();
    envs.dedup();
    if !envs.is_empty() {
        let names: Vec<&str> = envs.into_iter().map(env_label).collect();
        let applied = if card.ran.iter().any(|r| r.write) {
            "applied"
        } else {
            "nothing applied"
        };
        lines.push(CardLine::Touched(format!(
            "{}, {applied}",
            names.join(", ")
        )));
    }
    if !lines.is_empty() {
        let at = lines
            .iter()
            .position(|l| {
                matches!(
                    l,
                    CardLine::Edited(_) | CardLine::Ran(_) | CardLine::Touched(_)
                )
            })
            .unwrap_or(lines.len());
        lines.insert(
            at,
            CardLine::Since(format!("Since you looked ({})", local_hhmm(card.since))),
        );
    }
    lines
}

/// The one line a waiting row shows under its text: the Haiku summary,
/// else the session's report, first line only, with its source and time.
pub fn row_hint(card: &ReentryCard) -> Option<CardLine> {
    let first = |t: &str| {
        t.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(str::to_string)
    };
    if let Some(h) = &card.haiku {
        if let Some(text) = first(&h.text) {
            return Some(CardLine::Haiku {
                text,
                at: local_hhmm(h.at),
            });
        }
    }
    let s = card.self_report.as_ref()?;
    Some(CardLine::Session {
        text: first(&s.text)?,
        at: local_hhmm(s.at),
        stale: s.stale,
    })
}

/// `stale: 2 edits since`, `stale: 1 edit since`.
fn stale_text(n: u32) -> String {
    format!("stale: {n} {} since", if n == 1 { "edit" } else { "edits" })
}

fn label(text: &'static str, colour: u32) -> gpui::Div {
    div()
        .flex_none()
        .w(px(56.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(colour))
        .child(text)
}

/// The card for `pane`, nothing when it has no lines.
pub(crate) fn render_card(card: &ReentryCard, now: i64) -> Option<gpui::Div> {
    let lines = card_lines(card, now);
    if lines.is_empty() {
        return None;
    }
    let rows: Vec<gpui::Div> = lines
        .into_iter()
        .map(|l| match l {
            l @ (CardLine::Haiku { .. } | CardLine::Session { .. }) => summary_row(l, false),
            CardLine::Since(t) => div().text_color(rgb(colors::MUTED)).child(t),
            CardLine::Edited(t) => fact("edited", t),
            CardLine::Ran(t) => fact("ran", t),
            CardLine::Touched(t) => fact("touched", t),
        })
        .collect();
    Some(
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .rounded(px(6.))
            .bg(rgb(colors::CARD))
            .border_1()
            .border_color(rgb(colors::BORDER))
            .text_xs()
            .children(rows),
    )
}

/// A Haiku or Session line, labelled and timestamped; `one_line` cuts the
/// text to the width like other single-line text.
pub(crate) fn summary_row(l: CardLine, one_line: bool) -> gpui::Div {
    match l {
        CardLine::Haiku { text, at } => div()
            .flex()
            .gap_2()
            .child(label("Haiku", colors::PURPLE))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_color(rgb(colors::TEXT))
                    .when(one_line, |d| d.truncate())
                    .child(text),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(colors::MUTED))
                    .child(format!("({at})")),
            ),
        CardLine::Session { text, at, stale } => {
            let when = if stale > 0 {
                format!("({at}, {})", stale_text(stale))
            } else {
                format!("({at})")
            };
            div()
                .flex()
                .gap_2()
                .child(label("Session", colors::ACCENT))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_color(rgb(colors::TEXT_DIM))
                        .when(one_line, |d| d.truncate())
                        .child(format!("\"{text}\"")),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(rgb(if stale > 0 {
                            colors::ORANGE
                        } else {
                            colors::MUTED
                        }))
                        .child(when),
                )
        }
        _ => div(),
    }
}

/// A fact line, cut to the pane's width like the pane's other one-line text.
fn fact(name: &'static str, text: String) -> gpui::Div {
    div()
        .flex()
        .gap_2()
        .pl_2()
        .child(
            div()
                .flex_none()
                .w(px(48.))
                .text_color(rgb(colors::MUTED))
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_color(rgb(colors::TEXT_DIM))
                .child(text),
        )
}

impl OverseerApp {
    /// Asks the daemon for `slot`'s card. `None` removes the cached one.
    pub(crate) fn request_card(&mut self, slot: SlotId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let reply = client.request(Request::Reentry { slot }).await;
            let _ = this.update(cx, |this, cx| match reply {
                Ok(Response::Reentry(Some(card))) => {
                    this.cards.insert(slot, card);
                    cx.notify();
                }
                Ok(Response::Reentry(None)) => {
                    this.cards.remove(&slot);
                    cx.notify();
                }
                // A failed ask leaves the cache as it was.
                _ => {}
            });
        })
        .detach();
    }

    /// Asks for the card of each slot in the waiting list.
    pub(crate) fn request_waiting_cards(&mut self, cx: &mut Context<Self>) {
        let slots: Vec<SlotId> = crate::attention_view::oldest_first(&self.attention)
            .into_iter()
            .filter_map(|i| i.slot)
            .collect();
        for slot in slots {
            self.request_card(slot, cx);
        }
    }

    /// Tells the daemon you looked at `slot`; the next card counts from now.
    /// The daemon does not broadcast after this, so the cached card is
    /// dropped and asked for again.
    pub(crate) fn mark_seen(&mut self, slot: SlotId, cx: &mut Context<Self>) {
        self.cards.remove(&slot);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let seen = client.request(Request::MarkSeen { slot }).await;
            let _ = this.update(cx, |this, cx| {
                match seen {
                    Ok(Response::Error { message }) => this.status = Some(message),
                    Err(e) => {
                        this.status = Some(format!("{} ({e:#})", crate::terminal_view::LOST_DAEMON))
                    }
                    Ok(_) => {}
                }
                this.request_card(slot, cx);
            });
        })
        .detach();
    }
}

/// The per-slot cache the app keeps.
pub(crate) type Cards = HashMap<SlotId, ReentryCard>;

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::{RanCommand, SelfReport, Stamped};

    fn demo() -> ReentryCard {
        ReentryCard {
            slot: 3,
            since: 1_000_000,
            edited: vec![
                "charts/demo-api/values-uat.yaml".into(),
                "values-prod.yaml".into(),
            ],
            ran: vec![
                RanCommand {
                    line: "kubectl top (uat)".into(),
                    envs: vec![EnvName::Uat],
                    write: false,
                },
                RanCommand {
                    line: "argocd app diff demo-api-uat".into(),
                    envs: vec![EnvName::Uat],
                    write: false,
                },
            ],
            self_report: Some(SelfReport {
                text: "UAT values done, syncing to verify".into(),
                at: 1_000_100,
                stale: 2,
            }),
            haiku: Some(Stamped {
                text: "Lowered UAT CPU requests.".into(),
                at: 1_000_200,
            }),
        }
    }

    #[test]
    fn lines_follow_the_spec_order() {
        let c = demo();
        let lines = card_lines(&c, 1_000_300);
        assert_eq!(
            lines,
            vec![
                CardLine::Haiku {
                    text: "Lowered UAT CPU requests.".into(),
                    at: local_hhmm(1_000_200)
                },
                CardLine::Session {
                    text: "UAT values done, syncing to verify".into(),
                    at: local_hhmm(1_000_100),
                    stale: 2
                },
                CardLine::Since(format!("Since you looked ({})", local_hhmm(1_000_000))),
                CardLine::Edited("charts/demo-api/values-uat.yaml, values-prod.yaml".into()),
                CardLine::Ran("kubectl top (uat), argocd app diff demo-api-uat".into()),
                CardLine::Touched("UAT, nothing applied".into()),
            ]
        );
    }

    #[test]
    fn no_haiku_line_without_summary() {
        let mut c = demo();
        c.haiku = None;
        let lines = card_lines(&c, 0);
        assert!(!lines.iter().any(|l| matches!(l, CardLine::Haiku { .. })));
        assert!(matches!(lines[0], CardLine::Session { .. }));
    }

    #[test]
    fn no_touched_line_without_envs() {
        let mut c = demo();
        for r in &mut c.ran {
            r.envs.clear();
        }
        let lines = card_lines(&c, 0);
        assert!(!lines.iter().any(|l| matches!(l, CardLine::Touched(_))));
    }

    #[test]
    fn a_write_says_applied_and_envs_are_sorted() {
        let mut c = demo();
        c.ran[0].envs = vec![EnvName::Prod, EnvName::Test];
        c.ran[1].write = true;
        let lines = card_lines(&c, 0);
        assert!(lines.contains(&CardLine::Touched("TEST, UAT, PROD, applied".into())));
    }

    #[test]
    fn one_edit_since_is_singular() {
        assert_eq!(stale_text(1), "stale: 1 edit since");
        assert_eq!(stale_text(2), "stale: 2 edits since");
    }

    #[test]
    fn an_empty_card_has_no_lines() {
        let c = ReentryCard {
            slot: 1,
            since: 5,
            edited: vec![],
            ran: vec![],
            self_report: None,
            haiku: None,
        };
        assert!(card_lines(&c, 0).is_empty());
        assert_eq!(row_hint(&c), None);
    }

    #[test]
    fn row_hint_prefers_haiku() {
        let c = demo();
        assert_eq!(
            row_hint(&c),
            Some(CardLine::Haiku {
                text: "Lowered UAT CPU requests.".into(),
                at: local_hhmm(1_000_200)
            })
        );
    }

    #[test]
    fn row_hint_falls_back_to_the_session_with_stale() {
        let mut c = demo();
        c.haiku = None;
        c.self_report.as_mut().unwrap().text = "First line\nsecond line".into();
        assert_eq!(
            row_hint(&c),
            Some(CardLine::Session {
                text: "First line".into(),
                at: local_hhmm(1_000_100),
                stale: 2
            })
        );
    }
}
