//! `overseer statusline`: Claude Code's status line command in a slot
//! (#182). It sends the session's usage to the daemon, for the card, and
//! prints a short line so the terminal still shows one.
//!
//! Like a hook it must be quick and never fail: every problem is silent,
//! and the line is printed before the daemon is tried.

use std::io::Write;
use std::time::Duration;

use overseer_proto::usage::limit_label;
use overseer_proto::{paths, Client, Request, Usage};

use crate::hook::{read_stdin, runtime, slot};

/// As for a hook: a missed update is cheaper than a slow status line, and
/// the next one comes soon.
const DELIVER_WITHIN: Duration = Duration::from_millis(50);
/// A rate-limit window is shown on the line from this full.
const LIMIT_SHOWN_FROM: f64 = 50.0;

pub fn run() {
    let stdin = read_stdin();
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&stdin) else {
        return;
    };
    let usage = Usage::from_status_line(&json);
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", line(&usage));
    let _ = out.flush();
    let Some(slot) = std::env::var("OVERSEER_SLOT").ok().and_then(|s| slot(&s)) else {
        return;
    };
    let run = std::env::var("OVERSEER_RUN").ok().filter(|r| !r.is_empty());
    let Some(rt) = runtime() else {
        return;
    };
    let req = Request::StatusLine {
        slot,
        run,
        usage: Box::new(usage),
    };
    // Plain connect: a status line must never start a daemon.
    rt.block_on(async {
        let _ = tokio::time::timeout(DELIVER_WITHIN, async {
            if let Ok(client) = Client::connect(paths::socket_path()).await {
                let _ = client.request(req).await;
            }
        })
        .await;
    });
}

/// The line the terminal shows: model and effort, context, cost, and the
/// fullest rate-limit window once it is half used. Parts Claude Code did
/// not give are left out.
pub fn line(u: &Usage) -> String {
    let mut parts = Vec::new();
    let model = [u.model.as_deref(), u.effort.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !model.is_empty() {
        parts.push(model);
    }
    if let Some(pct) = u.context_pct {
        parts.push(format!("ctx {}%", pct.round() as u64));
    }
    if let Some(cost) = u.cost_usd {
        parts.push(format!("${cost:.2}"));
    }
    if let Some(l) = u
        .tightest_limit()
        .filter(|l| l.used_pct >= LIMIT_SHOWN_FROM)
    {
        parts.push(format!(
            "{} limit {}%",
            limit_label(&l.name),
            l.used_pct.round() as u64
        ));
    }
    parts.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::Limit;

    #[test]
    fn the_line_shows_what_it_was_given() {
        let mut u = Usage {
            model: Some("Opus".into()),
            effort: Some("high".into()),
            cost_usd: Some(1.234),
            context_pct: Some(41.6),
            context_size: Some(1_000_000),
            context_tokens: None,
            limits: vec![Limit {
                name: "five_hour".into(),
                used_pct: 30.0,
                resets_at: None,
            }],
        };
        assert_eq!(line(&u), "Opus high | ctx 42% | $1.23");
        u.limits.push(Limit {
            name: "seven_day".into(),
            used_pct: 81.2,
            resets_at: Some(1),
        });
        assert_eq!(line(&u), "Opus high | ctx 42% | $1.23 | 7d limit 81%");
        assert_eq!(line(&Usage::default()), "");
    }
}
