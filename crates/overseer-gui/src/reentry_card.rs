//! The re-entry card: what a slot did since you last looked, from the
//! daemon's facts and the two labelled summaries. The model is plain data
//! (`card_lines`); the pane and the waiting list draw it.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::{div, prelude::*, px, rgb, Context, FontWeight};
use overseer_proto::{
    local_hhmm, EnvName, ReentryCard, RefusedBy, RefusedCall, Request, Response, SlotId,
};

use crate::app::{colors, OverseerApp};

/// One line of the card, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardLine {
    /// The slot's Claude Code is far from the version Overseer was tested
    /// with.
    Version(String),
    /// The independent summary and its `HH:MM`.
    Haiku {
        text: String,
        at: String,
    },
    /// The session's own report, its `HH:MM`, and how many edits and
    /// commands came after it (`stale`, of which `stale_commands` were
    /// commands).
    Session {
        text: String,
        at: String,
        stale: u32,
        stale_commands: u32,
    },
    /// `Since you looked (HH:MM)`.
    Since(String),
    Edited(String),
    Ran(String),
    /// The environments named since the look, e.g. `UAT, PROD`.
    Touched(String),
    /// The commands since the look that write to a shared target.
    Applied(String),
    /// The calls refused since the look, each with who refused it.
    Refused(String),
    /// When the conversation was compacted since the look, and how. The
    /// session holds only a summary of what came before.
    Compacted(String),
    /// A side agent's last words: its kind and what it said, quoted.
    SideAgent {
        agent: String,
        text: String,
    },
}

fn env_label(e: EnvName) -> &'static str {
    match e {
        EnvName::Test => "TEST",
        EnvName::Uat => "UAT",
        EnvName::Prod => "PROD",
    }
}

/// A refused call as the card says it: the call, then who refused it and
/// why when they said, e.g. `git push --force (auto mode: force push)`.
fn refused_text(r: &RefusedCall) -> String {
    let by = match r.by {
        RefusedBy::AutoMode => "auto mode",
        RefusedBy::You => "you",
        RefusedBy::Overseer => "Overseer",
        RefusedBy::Other => "refused",
    };
    match &r.reason {
        Some(why) => format!("{} ({by}: {why})", r.line),
        None => format!("{} ({by})", r.line),
    }
}

/// The card as lines. Empty when there is nothing to say; the `Since`
/// header only appears with something to introduce.
pub fn card_lines(card: &ReentryCard, _now: i64) -> Vec<CardLine> {
    let mut lines = Vec::new();
    if let Some(note) = &card.version_note {
        lines.push(CardLine::Version(note.clone()));
    }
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
            stale_commands: s.stale_commands,
        });
    }
    if !card.edited.is_empty() {
        lines.push(CardLine::Edited(card.edited.join(", ")));
    }
    if !card.ran.is_empty() {
        let ran: Vec<&str> = card.ran.iter().map(|r| r.line.as_str()).collect();
        lines.push(CardLine::Ran(ran.join(", ")));
    }
    // Both come from every command since the look, not only those shown,
    // and say only what was seen: no line means nothing was.
    if !card.touched.is_empty() {
        let names: Vec<&str> = card.touched.iter().copied().map(env_label).collect();
        lines.push(CardLine::Touched(names.join(", ")));
    }
    if !card.applied.is_empty() {
        lines.push(CardLine::Applied(card.applied.join(", ")));
    }
    if !card.refused.is_empty() {
        let refused: Vec<String> = card.refused.iter().map(refused_text).collect();
        lines.push(CardLine::Refused(refused.join(", ")));
    }
    if !card.compacted.is_empty() {
        lines.push(CardLine::Compacted(overseer_proto::Compaction::list_text(
            &card.compacted,
        )));
    }
    for r in &card.remarks {
        lines.push(CardLine::SideAgent {
            agent: r.agent.clone(),
            text: r.text.clone(),
        });
    }
    if !lines.is_empty() {
        let at = lines
            .iter()
            .position(|l| {
                matches!(
                    l,
                    CardLine::Edited(_)
                        | CardLine::Ran(_)
                        | CardLine::Touched(_)
                        | CardLine::Applied(_)
                        | CardLine::Refused(_)
                        | CardLine::Compacted(_)
                        | CardLine::SideAgent { .. }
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
        stale_commands: s.stale_commands,
    })
}

/// `stale: 2 edits since`, `stale: 1 command since`,
/// `stale: 2 edits, 1 command since`: `stale` facts after the report, of
/// which `commands` were commands and the rest edits.
fn stale_text(stale: u32, commands: u32) -> String {
    let count = |n: u32, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let commands = commands.min(stale);
    let edits = stale - commands;
    let parts: Vec<String> = [(edits, "edit"), (commands, "command")]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, one)| count(n, one))
        .collect();
    format!("stale: {} since", parts.join(", "))
}

fn label(text: &'static str, colour: u32) -> gpui::Div {
    div()
        .flex_none()
        .w(px(56.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(colour))
        .child(text)
}

/// Whether `line` shows in full, wrapping, rather than cut at the edge. A
/// side agent's remark always does: it is short (`REMARK_MAX` chars) and
/// often the line that matters. The other facts do when the card is shown
/// in `full`, so the card stays compact until asked.
pub(crate) fn wraps(line: &CardLine, full: bool) -> bool {
    match line {
        CardLine::Edited(_)
        | CardLine::Ran(_)
        | CardLine::Touched(_)
        | CardLine::Applied(_)
        | CardLine::Refused(_) => full,
        _ => true,
    }
}

/// True when some line is cut unless the card is shown in full, so a click
/// on the card has something to show.
pub(crate) fn has_full_lines(lines: &[CardLine]) -> bool {
    lines.iter().any(|l| !wraps(l, false))
}

/// The one line a collapsed card shows: the summary a waiting row shows,
/// else the `Since` header. `None` when the card has nothing to say.
pub fn collapsed_line(card: &ReentryCard, now: i64) -> Option<CardLine> {
    let lines = card_lines(card, now);
    if lines.is_empty() {
        return None;
    }
    row_hint(card).or_else(|| lines.into_iter().find(|l| matches!(l, CardLine::Since(_))))
}

/// The card for `pane`, nothing when it has no lines. `full` shows every
/// line in full; see [`wraps`]. `collapsed` shows only [`collapsed_line`],
/// cut to the width, to give the conversation room (#147). `toggle` goes at
/// the right of the first row: what collapses or expands the card.
pub(crate) fn render_card(
    card: &ReentryCard,
    now: i64,
    full: bool,
    collapsed: bool,
    toggle: gpui::AnyElement,
) -> Option<gpui::Div> {
    let lines = if collapsed {
        collapsed_line(card, now).into_iter().collect()
    } else {
        card_lines(card, now)
    };
    if lines.is_empty() {
        return None;
    }
    let more = has_full_lines(&lines).then_some(if full { "show less" } else { "show all" });
    let mut rows: Vec<gpui::Div> = lines
        .into_iter()
        .map(|l| {
            let wrap = wraps(&l, full);
            match l {
                l @ (CardLine::Haiku { .. } | CardLine::Session { .. }) => {
                    summary_row(l, collapsed)
                }
                CardLine::Since(t) => div()
                    .flex()
                    .gap_2()
                    .text_color(rgb(colors::MUTED))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(t))
                    .children(
                        (!collapsed)
                            .then_some(more)
                            .flatten()
                            .map(|t| div().flex_none().child(t)),
                    ),
                CardLine::Version(t) => div()
                    .flex()
                    .gap_2()
                    .child(label("Version", colors::ORANGE))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_color(rgb(colors::TEXT_DIM))
                            .child(t),
                    ),
                CardLine::Edited(t) => fact("edited", t, wrap),
                CardLine::Ran(t) => fact("ran", t, wrap),
                CardLine::Touched(t) => fact("touched", t, wrap),
                CardLine::Applied(t) => fact("applied", t, wrap),
                CardLine::Refused(t) => fact("refused", t, wrap),
                CardLine::Compacted(t) => fact("compacted", t, wrap),
                CardLine::SideAgent { agent, text } => {
                    fact("side agent", format!("{agent}: \"{text}\""), wrap)
                }
            }
        })
        .collect();
    let first = rows.remove(0);
    rows.insert(
        0,
        div()
            .flex()
            .gap_2()
            .child(first.flex_1().min_w(px(0.)))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(colors::MUTED))
                    .child(toggle),
            ),
    );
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
        CardLine::Session {
            text,
            at,
            stale,
            stale_commands,
        } => {
            let when = if stale > 0 {
                format!("({at}, {})", stale_text(stale, stale_commands))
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

/// A fact line: wrapped when `wrap`, else cut to the pane's width like the
/// pane's other one-line text.
fn fact(name: &'static str, text: String, wrap: bool) -> gpui::Div {
    div()
        .flex()
        .gap_2()
        .pl_2()
        .child(
            div()
                .flex_none()
                .w(px(64.))
                .text_color(rgb(colors::MUTED))
                .child(name),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .when(!wrap, |d| d.truncate())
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
        self.cards_full.remove(&slot);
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

impl OverseerApp {
    /// Quitting leaves the open slot, so it counts as seen the same way
    /// leaving it would. gpui gives this `SHUTDOWN_TIMEOUT` (100 ms) before
    /// the app exits; the daemon is on a local socket, so that is plenty,
    /// and a reply that comes later is lost with nothing to show it on.
    pub(crate) fn seen_on_quit(&mut self) -> impl std::future::Future<Output = ()> + 'static {
        let slot = slot_seen_on_quit(self.looked_since, self.selected, Instant::now());
        let client = self.client.clone();
        async move {
            if let Some(slot) = slot {
                let _ = client.request(Request::MarkSeen { slot }).await;
            }
        }
    }
}

/// The slot to mark seen when the app quits: the selected one, if it was
/// looked at long enough.
pub fn slot_seen_on_quit(
    looked_since: Option<Instant>,
    selected: SlotId,
    now: Instant,
) -> Option<SlotId> {
    looked_long_enough(looked_since, now).then_some(selected)
}

/// How long a slot has to stay selected, with the pane showing, before
/// leaving it marks it seen. Arrowing or clicking across slots passes over
/// them faster than that and leaves their cards alone.
pub const SEEN_AFTER: Duration = Duration::from_secs(3);

/// Whether the selected slot was looked at long enough to count as seen.
/// `looked_since` is when it became selected with the pane showing, `None`
/// while the pane is hidden.
pub fn looked_long_enough(looked_since: Option<Instant>, now: Instant) -> bool {
    looked_since.is_some_and(|t| now.saturating_duration_since(t) >= SEEN_AFTER)
}

/// The per-slot cache the app keeps.
pub(crate) type Cards = HashMap<SlotId, ReentryCard>;

/// The slots whose card is shown in full, until it is next marked seen.
pub(crate) type FullCards = HashSet<SlotId>;

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::{RanCommand, SelfReport, SideRemark, Stamped};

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
            touched: vec![EnvName::Uat],
            applied: vec![],
            remarks: vec![],
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
            self_report: Some(SelfReport {
                text: "UAT values done, syncing to verify".into(),
                at: 1_000_100,
                stale: 2,
                stale_commands: 0,
            }),
            haiku: Some(Stamped {
                text: "Lowered UAT CPU requests.".into(),
                at: 1_000_200,
            }),
        }
    }

    #[test]
    fn a_collapsed_card_shows_its_summary_or_the_since_line() {
        let c = demo();
        assert_eq!(
            collapsed_line(&c, 1_000_300),
            Some(CardLine::Haiku {
                text: "Lowered UAT CPU requests.".into(),
                at: local_hhmm(1_000_200),
            })
        );
        let bare = ReentryCard {
            haiku: None,
            self_report: None,
            ..demo()
        };
        assert_eq!(
            collapsed_line(&bare, 1_000_300),
            Some(CardLine::Since(format!(
                "Since you looked ({})",
                local_hhmm(1_000_000)
            )))
        );
        let empty = ReentryCard {
            edited: vec![],
            ran: vec![],
            touched: vec![],
            ..bare
        };
        assert_eq!(collapsed_line(&empty, 1_000_300), None);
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
                    stale: 2,
                    stale_commands: 0
                },
                CardLine::Since(format!("Since you looked ({})", local_hhmm(1_000_000))),
                CardLine::Edited("charts/demo-api/values-uat.yaml, values-prod.yaml".into()),
                CardLine::Ran("kubectl top (uat), argocd app diff demo-api-uat".into()),
                CardLine::Touched("UAT".into()),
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
    fn no_touched_or_applied_line_without_them() {
        let mut c = demo();
        c.touched.clear();
        let lines = card_lines(&c, 0);
        assert!(!lines
            .iter()
            .any(|l| matches!(l, CardLine::Touched(_) | CardLine::Applied(_))));
        // No wording claims that nothing was applied.
        let text = format!("{lines:?}");
        assert!(!text.contains("nothing applied"), "{text}");
    }

    #[test]
    fn touched_is_env_names_and_applied_lists_the_writes() {
        let mut c = demo();
        // From the card's own lists, not the commands shown.
        c.touched = vec![EnvName::Test, EnvName::Uat, EnvName::Prod];
        c.applied = vec![
            "argocd app sync demo-api-uat".into(),
            "git push origin demo-1".into(),
        ];
        let lines = card_lines(&c, 0);
        let tail = &lines[lines.len() - 2..];
        assert_eq!(
            tail,
            [
                CardLine::Touched("TEST, UAT, PROD".into()),
                CardLine::Applied("argocd app sync demo-api-uat, git push origin demo-1".into()),
            ]
        );
    }

    #[test]
    fn applied_alone_still_gets_the_since_header() {
        let c = ReentryCard {
            slot: 1,
            since: 5,
            edited: vec![],
            ran: vec![],
            touched: vec![],
            applied: vec!["git push origin demo-1".into()],
            remarks: vec![],
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
            self_report: None,
            haiku: None,
        };
        let lines = card_lines(&c, 0);
        assert!(matches!(lines[0], CardLine::Since(_)));
        assert_eq!(lines[1], CardLine::Applied("git push origin demo-1".into()));
    }

    #[test]
    fn compactions_show_after_refusals_and_before_the_side_agents() {
        use overseer_proto::Compaction;
        let mut c = demo();
        c.compacted = vec![
            Compaction {
                at: 100,
                auto: true,
            },
            Compaction {
                at: 200,
                auto: false,
            },
        ];
        c.remarks = vec![SideRemark {
            agent: "reviewer".into(),
            text: "ok".into(),
            at: 3,
        }];
        let lines = card_lines(&c, 0);
        let i = lines
            .iter()
            .position(|l| matches!(l, CardLine::Compacted(_)))
            .unwrap();
        assert_eq!(
            lines[i],
            CardLine::Compacted(format!(
                "{} automatically, {} on /compact",
                local_hhmm(100),
                local_hhmm(200)
            ))
        );
        assert!(matches!(lines[i + 1], CardLine::SideAgent { .. }));
        // A compaction alone still gets the since header.
        let mut alone = demo();
        alone.edited.clear();
        alone.ran.clear();
        alone.haiku = None;
        alone.self_report = None;
        alone.compacted = c.compacted.clone();
        let lines = card_lines(&alone, 0);
        assert!(matches!(lines[0], CardLine::Since(_)), "{lines:?}");
    }

    #[test]
    fn refused_calls_say_who_refused_them_before_the_side_agents() {
        let mut c = demo();
        c.refused = vec![
            RefusedCall {
                tool: "Bash".into(),
                line: "git push --force".into(),
                by: RefusedBy::AutoMode,
                reason: Some("force push to main".into()),
                at: 1,
            },
            RefusedCall {
                tool: "Edit".into(),
                line: "src/deep/main.rs".into(),
                by: RefusedBy::You,
                reason: None,
                at: 2,
            },
        ];
        c.remarks = vec![SideRemark {
            agent: "reviewer".into(),
            text: "ok".into(),
            at: 3,
        }];
        let lines = card_lines(&c, 0);
        let i = lines
            .iter()
            .position(|l| matches!(l, CardLine::Refused(_)))
            .unwrap();
        assert_eq!(
            lines[i],
            CardLine::Refused(
                "git push --force (auto mode: force push to main), src/deep/main.rs (you)".into()
            )
        );
        assert!(matches!(lines[i + 1], CardLine::SideAgent { .. }));
        assert!(wraps(&lines[i], true) && !wraps(&lines[i], false));
        // A refusal alone still gets the since header.
        let mut alone = demo();
        alone.edited.clear();
        alone.ran.clear();
        alone.haiku = None;
        alone.self_report = None;
        alone.refused = c.refused.clone();
        let lines = card_lines(&alone, 0);
        assert!(matches!(lines[0], CardLine::Since(_)), "{lines:?}");
    }

    #[test]
    fn a_version_warning_comes_first_and_always_wraps() {
        let mut c = demo();
        c.version_note = Some("Claude Code 2.1.300 is older than 2.1.335.".into());
        let lines = card_lines(&c, 0);
        assert_eq!(
            lines[0],
            CardLine::Version("Claude Code 2.1.300 is older than 2.1.335.".into())
        );
        assert!(wraps(&lines[0], false));
        // It is not a fact since the look, so it does not start that list.
        assert!(!matches!(lines[1], CardLine::Since(_)), "{lines:?}");
    }

    #[test]
    fn side_agents_come_last_one_line_each() {
        let mut c = demo();
        c.remarks = vec![
            SideRemark {
                agent: "Explore".into(),
                text: "found the values files".into(),
                at: 1_000_150,
            },
            SideRemark {
                agent: "reviewer".into(),
                text: "prod limit below p99 on Mondays".into(),
                at: 1_000_250,
            },
        ];
        let lines = card_lines(&c, 0);
        let tail = &lines[lines.len() - 3..];
        assert_eq!(
            tail,
            [
                CardLine::Touched("UAT".into()),
                CardLine::SideAgent {
                    agent: "Explore".into(),
                    text: "found the values files".into()
                },
                CardLine::SideAgent {
                    agent: "reviewer".into(),
                    text: "prod limit below p99 on Mondays".into()
                },
            ]
        );
        // A remark alone still gets the header above it.
        let alone = ReentryCard {
            slot: 1,
            since: 5,
            edited: vec![],
            ran: vec![],
            touched: vec![],
            applied: vec![],
            remarks: c.remarks.clone(),
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
            self_report: None,
            haiku: None,
        };
        let lines = card_lines(&alone, 0);
        assert!(matches!(lines[0], CardLine::Since(_)));
        assert!(matches!(lines[1], CardLine::SideAgent { .. }));
    }

    #[test]
    fn a_slot_counts_as_seen_only_after_three_seconds_in_the_pane() {
        let t = Instant::now();
        // Passed over while arrowing: not seen.
        assert!(!looked_long_enough(Some(t), t));
        assert!(!looked_long_enough(
            Some(t),
            t + Duration::from_millis(2_999)
        ));
        assert!(looked_long_enough(Some(t), t + SEEN_AFTER));
        assert!(looked_long_enough(Some(t), t + Duration::from_secs(60)));
        // With the pane hidden it was never looked at.
        assert!(!looked_long_enough(None, t + Duration::from_secs(60)));
    }

    #[test]
    fn quitting_marks_the_open_slot_seen_only_after_three_seconds() {
        let t = Instant::now();
        assert_eq!(slot_seen_on_quit(Some(t), 4, t + SEEN_AFTER), Some(4));
        // Quit right after selecting it: it was passed over, not read.
        assert_eq!(
            slot_seen_on_quit(Some(t), 4, t + Duration::from_millis(500)),
            None
        );
        // With the pane hidden nothing was looked at.
        assert_eq!(
            slot_seen_on_quit(None, 4, t + Duration::from_secs(60)),
            None
        );
    }

    #[test]
    fn remarks_always_wrap_and_facts_wrap_when_full() {
        let remark = CardLine::SideAgent {
            agent: "reviewer".into(),
            text: "the cache is stale".into(),
        };
        let edited = CardLine::Edited("charts/demo-api/values-uat.yaml".into());
        assert!(wraps(&remark, false));
        assert!(!wraps(&edited, false));
        assert!(wraps(&edited, true));
        assert!(!wraps(&CardLine::Ran("ls".into()), false));
        // Only a card with cut facts can be shown in full.
        let c = demo();
        assert!(has_full_lines(&card_lines(&c, 0)));
        let mut quiet = demo();
        quiet.edited.clear();
        quiet.ran.clear();
        quiet.touched.clear();
        assert!(!has_full_lines(&card_lines(&quiet, 0)));
    }

    #[test]
    fn one_edit_since_is_singular() {
        assert_eq!(stale_text(1, 0), "stale: 1 edit since");
        assert_eq!(stale_text(2, 0), "stale: 2 edits since");
    }

    #[test]
    fn stale_names_commands_apart_from_edits() {
        assert_eq!(stale_text(1, 1), "stale: 1 command since");
        assert_eq!(stale_text(3, 2), "stale: 1 edit, 2 commands since");
        assert_eq!(stale_text(3, 1), "stale: 2 edits, 1 command since");
        // A miscount never underflows: all commands.
        assert_eq!(stale_text(1, 5), "stale: 1 command since");
    }

    #[test]
    fn an_empty_card_has_no_lines() {
        let c = ReentryCard {
            slot: 1,
            since: 5,
            edited: vec![],
            ran: vec![],
            touched: vec![],
            applied: vec![],
            remarks: vec![],
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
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
                stale: 2,
                stale_commands: 0
            })
        );
    }
}
