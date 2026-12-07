//! What Claude Code's status line reports about a session (#182): its
//! model and effort, what it has cost, how full its context is and how
//! close the account is to a rate limit. `overseer statusline` reads the
//! JSON Claude Code gives a status line command and sends this on.

use serde::{Deserialize, Serialize};

/// The share of the auto-compact window at which a slot is warned and its
/// card turns amber, unless `compact_warn_pct` says otherwise (#222).
pub const DEFAULT_COMPACT_WARN_PCT: u8 = 85;
/// The share at which the card's figure turns red: compaction is close.
pub const COMPACT_RED_PCT: u64 = 95;

/// A session's usage, as its last status line update gave it. Every field
/// is optional: early in a session, or for a plan without rate limits,
/// Claude Code leaves them out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// The model's display name, such as `Opus`.
    pub model: Option<String>,
    /// The effort level: low, medium, high, xhigh or max.
    pub effort: Option<String>,
    /// The session's estimated cost so far, in US dollars.
    pub cost_usd: Option<f64>,
    /// How full the context is, 0 to 100, measured against the window at
    /// which Claude Code compacts.
    pub context_pct: Option<f64>,
    /// The context window, in tokens.
    pub context_size: Option<u64>,
    /// The tokens in the context now, as the last request sent them.
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// The account's rate-limit windows that are open.
    #[serde(default)]
    pub limits: Vec<Limit>,
}

/// One rate-limit window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    /// `five_hour`, `seven_day` or `spend_limit`, as Claude Code names it.
    pub name: String,
    /// How much of it is used, 0 to 100.
    pub used_pct: f64,
    /// When it resets, unix seconds.
    pub resets_at: Option<i64>,
}

impl Usage {
    /// The usage in a status line update's JSON. Fields that are missing or
    /// of the wrong type are left out.
    pub fn from_status_line(v: &serde_json::Value) -> Usage {
        let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
        let limits = v["rate_limits"]
            .as_object()
            .map(|windows| {
                windows
                    .iter()
                    .filter_map(|(name, w)| {
                        Some(Limit {
                            name: name.clone(),
                            used_pct: w["used_percentage"].as_f64()?,
                            resets_at: w["resets_at"].as_i64(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Usage {
            model: text(&v["model"]["display_name"]).or_else(|| text(&v["model"]["id"])),
            effort: text(&v["effort"]["level"]),
            cost_usd: v["cost"]["total_cost_usd"].as_f64(),
            context_pct: v["context_window"]["used_percentage"].as_f64(),
            context_size: v["context_window"]["context_window_size"].as_u64(),
            context_tokens: v["context_window"]["total_input_tokens"].as_u64(),
            limits,
        }
    }

    /// The rate-limit window closest to full, if any is open.
    pub fn tightest_limit(&self) -> Option<&Limit> {
        self.limits
            .iter()
            .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
    }
}

/// A limit's name as a person reads it: `5h`, `7d` or `spend`.
pub fn limit_label(name: &str) -> &str {
    match name {
        "five_hour" => "5h",
        "seven_day" => "7d",
        "spend_limit" => "spend",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_full_update() {
        let v = serde_json::json!({
            "session_id": "abc",
            "model": {"id": "claude-opus-5-5", "display_name": "Opus"},
            "effort": {"level": "high"},
            "cost": {"total_cost_usd": 1.25},
            "context_window": {
                "context_window_size": 1000000,
                "used_percentage": 42.5,
                "total_input_tokens": 143000
            },
            "rate_limits": {
                "five_hour": {"used_percentage": 23.5, "resets_at": 1738425600},
                "seven_day": {"used_percentage": 81.0, "resets_at": 1738857600}
            }
        });
        let u = Usage::from_status_line(&v);
        assert_eq!(u.model.as_deref(), Some("Opus"));
        assert_eq!(u.effort.as_deref(), Some("high"));
        assert_eq!(u.cost_usd, Some(1.25));
        assert_eq!(u.context_pct, Some(42.5));
        assert_eq!(u.context_size, Some(1_000_000));
        assert_eq!(u.context_tokens, Some(143_000));
        assert_eq!(u.limits.len(), 2);
        let tight = u.tightest_limit().unwrap();
        assert_eq!((tight.name.as_str(), tight.used_pct), ("seven_day", 81.0));
        assert_eq!(tight.resets_at, Some(1738857600));
    }

    #[test]
    fn missing_and_null_fields_are_left_out() {
        let v = serde_json::json!({
            "model": {"id": "claude-sonnet-5-5"},
            "context_window": {"used_percentage": null},
            "rate_limits": {"five_hour": {"resets_at": 1}}
        });
        let u = Usage::from_status_line(&v);
        assert_eq!(u.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(u.context_pct, None);
        assert_eq!(u.context_tokens, None);
        assert!(u.limits.is_empty());
        assert_eq!(u.tightest_limit(), None);
        assert_eq!(
            Usage::from_status_line(&serde_json::json!(null)),
            Usage::default()
        );
    }

    #[test]
    fn limit_labels() {
        assert_eq!(limit_label("five_hour"), "5h");
        assert_eq!(limit_label("seven_day"), "7d");
        assert_eq!(limit_label("spend_limit"), "spend");
        assert_eq!(limit_label("opus_week"), "opus_week");
    }
}
