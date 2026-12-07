//! Cost, token and active-time history from Claude Code's own
//! OpenTelemetry metrics (#184).
//!
//! Each Claude slot is started with telemetry on and its OTLP exporter
//! pointed at a port the daemon listens on (127.0.0.1, chosen at start), in
//! OTLP's JSON encoding over HTTP, with delta temporality, so every point is
//! what was spent since the last export (about once a minute). The daemon
//! adds the points to per slot, session and day totals in the ledger.
//!
//! A user who already sends Claude Code's telemetry somewhere keeps that: a
//! slot's environment is left alone when it, or the user's Claude settings,
//! already set any telemetry or exporter variable.

use std::ffi::OsString;
use std::sync::Arc;

use overseer_proto::SlotId;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::ledger::Ledger;

/// The largest request body read; OTLP batches from one session are small.
const MAX_BODY: usize = 4 << 20;
/// Header lines read before a request is refused.
const MAX_HEADERS: usize = 64;

/// What one metric point adds to a session's totals.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Totals {
    /// US dollars.
    pub cost: f64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Seconds Claude Code counted as active (you typing, or it working).
    pub active_secs: f64,
}

impl Totals {
    pub fn add(&mut self, o: &Totals) {
        self.cost += o.cost;
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.active_secs += o.active_secs;
    }

    pub fn is_empty(&self) -> bool {
        *self == Totals::default()
    }
}

/// One point from a slot's session: when (unix seconds) and what it adds.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub slot: SlotId,
    pub session_id: String,
    pub at: i64,
    pub adds: Totals,
}

/// `S3` as slot 3; anything else is not one of ours.
fn slot_of(name: &str) -> Option<SlotId> {
    let n: SlotId = name.strip_prefix('S')?.parse().ok()?;
    (n < 7).then_some(n)
}

/// The string value of attribute `key` in an OTLP attribute list.
fn attr<'a>(attrs: Option<&'a Value>, key: &str) -> Option<&'a str> {
    attrs?
        .as_array()?
        .iter()
        .find(|a| a.get("key").and_then(Value::as_str) == Some(key))?
        .get("value")?
        .get("stringValue")?
        .as_str()
}

/// A point's value: `asDouble`, or `asInt`, which OTLP JSON may send as a
/// string.
fn value_of(point: &Value) -> Option<f64> {
    if let Some(d) = point.get("asDouble").and_then(Value::as_f64) {
        return Some(d);
    }
    let i = point.get("asInt")?;
    i.as_f64().or_else(|| i.as_str()?.parse().ok())
}

/// The points of a JSON `ExportMetricsServiceRequest` this module keeps:
/// Claude Code's cost, token and active-time sums from resources tagged
/// `overseer.slot`, delta temporality only. A cumulative sum would count
/// the same spend again on every export, so it is skipped.
pub fn samples(body: &Value) -> Vec<Sample> {
    let mut out = Vec::new();
    let list = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    for rm in list(body, "resourceMetrics") {
        let Some(slot) = attr(
            rm.get("resource").and_then(|r| r.get("attributes")),
            "overseer.slot",
        )
        .and_then(slot_of) else {
            continue;
        };
        for sm in list(&rm, "scopeMetrics") {
            for metric in list(&sm, "metrics") {
                let name = metric.get("name").and_then(Value::as_str).unwrap_or("");
                let Some(sum) = metric.get("sum") else {
                    continue;
                };
                if sum.get("aggregationTemporality").and_then(Value::as_i64) == Some(2) {
                    continue;
                }
                for point in list(sum, "dataPoints") {
                    let attrs = point.get("attributes");
                    let Some(v) = value_of(&point).filter(|v| v.is_finite() && *v > 0.0) else {
                        continue;
                    };
                    let mut adds = Totals::default();
                    match name {
                        "claude_code.cost.usage" => adds.cost = v,
                        "claude_code.active_time.total" => adds.active_secs = v,
                        "claude_code.token.usage" => {
                            let n = v.round() as u64;
                            match attr(attrs, "type") {
                                Some("input") => adds.input = n,
                                Some("output") => adds.output = n,
                                Some("cacheRead") => adds.cache_read = n,
                                Some("cacheCreation") => adds.cache_write = n,
                                _ => continue,
                            }
                        }
                        _ => continue,
                    }
                    let at = point
                        .get("timeUnixNano")
                        .and_then(|t| {
                            t.as_str()
                                .and_then(|s| s.parse::<i64>().ok())
                                .or(t.as_i64())
                        })
                        .map_or(0, |ns| ns / 1_000_000_000);
                    out.push(Sample {
                        slot,
                        session_id: attr(attrs, "session.id").unwrap_or("").to_string(),
                        at,
                        adds,
                    });
                }
            }
        }
    }
    out
}

/// The variables that say telemetry is already set up, by the user.
fn is_telemetry_var(name: &str) -> bool {
    name == "CLAUDE_CODE_ENABLE_TELEMETRY" || name.starts_with("OTEL_")
}

/// True when the user already set up Claude Code's telemetry: in the slot's
/// environment, or in the `env` of their Claude settings (`user_settings`,
/// the text of `settings.json`), which Claude Code applies over it.
pub fn user_has_telemetry(env: &[(OsString, OsString)], user_settings: Option<&str>) -> bool {
    let in_env = env
        .iter()
        .any(|(k, v)| !v.is_empty() && k.to_str().is_some_and(is_telemetry_var));
    let in_settings = user_settings
        .and_then(|t| serde_json::from_str::<Value>(t).ok())
        .and_then(|v| v.get("env").and_then(Value::as_object).cloned())
        .is_some_and(|env| env.keys().any(|k| is_telemetry_var(k)));
    in_env || in_settings
}

/// The variables that point a slot's telemetry at the daemon's `port`.
pub fn slot_vars(slot: SlotId, port: u16) -> Vec<(OsString, OsString)> {
    [
        ("CLAUDE_CODE_ENABLE_TELEMETRY", "1".to_string()),
        ("OTEL_METRICS_EXPORTER", "otlp".into()),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json".into()),
        (
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("http://127.0.0.1:{port}"),
        ),
        (
            "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
            "delta".into(),
        ),
        ("OTEL_RESOURCE_ATTRIBUTES", format!("overseer.slot=S{slot}")),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect()
}

/// Token counts short: 950, 12.3k, 4.1M.
fn tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// Seconds as 42m or 1h 05m.
fn minutes(secs: f64) -> String {
    let m = (secs / 60.0).round() as u64;
    if m < 60 {
        format!("{m}m")
    } else {
        format!("{}h {:02}m", m / 60, m % 60)
    }
}

fn usage_line(name: &str, t: &Totals) -> String {
    format!(
        "  {name:<24} ${:>7.2}  in {:>6}  out {:>6}  cache {:>6} read {:>6} written  active {:>7}",
        t.cost,
        tokens(t.input),
        tokens(t.output),
        tokens(t.cache_read),
        tokens(t.cache_write),
        minutes(t.active_secs),
    )
}

/// The ticket a usage row counts for: the first ticket key in the slot's
/// label (`DEMO-12`), else the whole label, else the slot.
pub fn ticket_of(r: &crate::ledger::UsageRow) -> String {
    static KEY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| regex::Regex::new(r"\b[A-Z][A-Z0-9]+-[0-9]+\b").unwrap());
    match r.label.as_deref().map(str::trim).filter(|l| !l.is_empty()) {
        Some(l) => key.find(l).map_or(l, |m| m.as_str()).to_string(),
        None => format!("S{}", r.slot),
    }
}

/// `rows` added up per ticket (see [`ticket_of`]), most costly first.
pub fn by_ticket(rows: &[crate::ledger::UsageRow]) -> Vec<(String, Totals)> {
    let mut out: Vec<(String, Totals)> = Vec::new();
    for r in rows {
        let ticket = ticket_of(r);
        match out.iter_mut().find(|(t, _)| *t == ticket) {
            Some((_, t)) => t.add(&r.totals),
            None => out.push((ticket, r.totals)),
        }
    }
    out.sort_by(|a, b| b.1.cost.total_cmp(&a.1.cost));
    out
}

/// The end-of-day draft's usage list: `rows` per ticket.
pub fn ticket_usage(rows: &[crate::ledger::UsageRow]) -> Vec<overseer_proto::TicketUsage> {
    by_ticket(rows)
        .into_iter()
        .map(|(ticket, t)| overseer_proto::TicketUsage {
            ticket,
            cost: t.cost,
            active_minutes: t.active_secs / 60.0,
            tokens: t.input + t.output,
        })
        .collect()
}

/// `overseer ctl usage`: each day's rows (`rows` in day order, as
/// `Ledger::usage_since` gives them), then the totals per ticket.
pub fn usage_report(rows: &[crate::ledger::UsageRow], days: u32) -> String {
    let name = |r: &crate::ledger::UsageRow| {
        let slot = format!("S{}", r.slot);
        match r.label.as_deref().filter(|l| !l.is_empty()) {
            Some(l) => format!("{l} ({slot})"),
            None => slot,
        }
    };
    let mut out = format!(
        "Usage over the last {days} day{}, from the slots' telemetry\n",
        if days == 1 { "" } else { "s" }
    );
    if rows.is_empty() {
        out.push_str("\nNothing recorded yet.\n");
        return out;
    }
    let mut all = Totals::default();
    for (i, r) in rows.iter().enumerate() {
        if i == 0 || rows[i - 1].day != r.day {
            let d = crate::brain::paths::local_date(r.day);
            out.push_str(&format!(
                "\n{} {}\n",
                d.weekday_name,
                crate::session_logs::ymd(&d)
            ));
        }
        out.push_str(&usage_line(&name(r), &r.totals));
        out.push('\n');
        all.add(&r.totals);
    }
    out.push_str("\nBy ticket\n");
    for (ticket, t) in &by_ticket(rows) {
        out.push_str(&usage_line(ticket, t));
        out.push('\n');
    }
    out.push_str(&usage_line("Total", &all));
    out.push('\n');
    out
}

/// One HTTP request read from `reader`: its method, path and body. `None`
/// at the end of the connection or on a request this server does not take.
async fn read_request<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Option<(String, String, Vec<u8>)> {
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
    let mut length = 0usize;
    for _ in 0..MAX_HEADERS {
        let mut h = String::new();
        if reader.read_line(&mut h).await.ok()? == 0 {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.ok()?;
            return Some((method, path, body));
        }
        if let Some((k, v)) = h.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            // Chunked or compressed bodies are not set up by Overseer.
            if k == "transfer-encoding" || (k == "content-encoding" && v.trim() != "identity") {
                return None;
            }
            if k == "content-length" {
                length = v.trim().parse().ok().filter(|n| *n <= MAX_BODY)?;
            }
        }
    }
    None
}

async fn answer(stream: &mut (impl AsyncWriteExt + Unpin), status: &str) -> bool {
    let body = if status.starts_with("200") { "{}" } else { "" };
    let text = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(text.as_bytes()).await.is_ok()
}

/// Serves one exporter connection: each `POST /v1/metrics` is added to the
/// ledger; any other path gets 404 and a bad body 400, so the exporter
/// drops it rather than retrying.
async fn serve(stream: TcpStream, ledger: Arc<Ledger>) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    while let Some((method, path, body)) = read_request(&mut reader).await {
        let status = if method != "POST" || path != "/v1/metrics" {
            "404 Not Found"
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(v) => {
                    for s in samples(&v) {
                        let day = crate::session_logs::local_day_start(s.at);
                        if let Err(e) = ledger.add_usage(s.slot, &s.session_id, day, &s.adds) {
                            tracing::warn!("cannot keep S{} usage: {e:#}", s.slot);
                        }
                    }
                    "200 OK"
                }
                Err(_) => "400 Bad Request",
            }
        };
        if !answer(&mut write, status).await {
            return;
        }
    }
}

/// Listens on 127.0.0.1 at a port the system picks. The port to give
/// slots, or `None` when nothing could be bound (telemetry stays off).
pub async fn start(ledger: Arc<Ledger>) -> Option<u16> {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("no port for slot telemetry: {e}");
            return None;
        }
    };
    let port = listener.local_addr().ok()?.port();
    tokio::spawn(async move {
        loop {
            if let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, ledger.clone()));
            }
        }
    });
    tracing::info!("slot telemetry on 127.0.0.1:{port}");
    Some(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(value: Value, attrs: Value) -> Value {
        let mut p =
            serde_json::json!({ "timeUnixNano": "1765000000000000000", "attributes": attrs });
        let (k, v) = match value {
            Value::String(s) => ("asInt", Value::String(s)),
            v => ("asDouble", v),
        };
        p[k] = v;
        p
    }

    fn kv(key: &str, val: &str) -> Value {
        serde_json::json!({ "key": key, "value": { "stringValue": val } })
    }

    fn body(slot: &str, metrics: Value) -> Value {
        serde_json::json!({ "resourceMetrics": [{
            "resource": { "attributes": [kv("overseer.slot", slot), kv("service.name", "claude-code")] },
            "scopeMetrics": [{ "metrics": metrics }]
        }]})
    }

    fn sum(name: &str, points: Vec<Value>, temporality: i64) -> Value {
        serde_json::json!({ "name": name, "sum": { "dataPoints": points, "aggregationTemporality": temporality } })
    }

    #[test]
    fn reads_cost_tokens_and_active_time() {
        let s = serde_json::json!([kv("session.id", "sid-1")]);
        let tok = |t: &str| {
            let mut a = s.as_array().unwrap().clone();
            a.push(kv("type", t));
            Value::Array(a)
        };
        let metrics = serde_json::json!([
            sum(
                "claude_code.cost.usage",
                vec![point(0.25.into(), s.clone())],
                1
            ),
            sum(
                "claude_code.token.usage",
                vec![
                    point("1200".into(), tok("input")),
                    point(Value::from(300.0), tok("output")),
                    point("5000".into(), tok("cacheRead")),
                    point("40".into(), tok("cacheCreation")),
                    point("7".into(), tok("someNewKind")),
                ],
                1
            ),
            sum(
                "claude_code.active_time.total",
                vec![point(42.5.into(), s.clone())],
                1
            ),
            sum(
                "claude_code.lines_of_code.count",
                vec![point("9".into(), s.clone())],
                1
            ),
        ]);
        let got = samples(&body("S3", metrics));
        let mut total = Totals::default();
        for x in &got {
            assert_eq!(
                (x.slot, x.session_id.as_str(), x.at),
                (3, "sid-1", 1_765_000_000)
            );
            total.add(&x.adds);
        }
        assert_eq!(
            total,
            Totals {
                cost: 0.25,
                input: 1200,
                output: 300,
                cache_read: 5000,
                cache_write: 40,
                active_secs: 42.5
            }
        );
        assert_eq!(got.len(), 6);
    }

    #[test]
    fn skips_other_resources_cumulative_sums_and_empty_points() {
        let s = serde_json::json!([kv("session.id", "sid-1")]);
        let cost = |v: f64, t| {
            sum(
                "claude_code.cost.usage",
                vec![point(v.into(), s.clone())],
                t,
            )
        };
        assert!(
            samples(&body("S3", serde_json::json!([cost(0.5, 2)]))).is_empty(),
            "cumulative"
        );
        assert!(
            samples(&body("S3", serde_json::json!([cost(0.0, 1)]))).is_empty(),
            "zero"
        );
        assert!(
            samples(&body("S9", serde_json::json!([cost(0.5, 1)]))).is_empty(),
            "not a slot"
        );
        assert!(samples(&body("other", serde_json::json!([cost(0.5, 1)]))).is_empty());
        assert!(samples(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn telemetry_already_set_up_is_left_alone() {
        let os = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
        assert!(!user_has_telemetry(&[os("HOME", "/h")], None));
        assert!(user_has_telemetry(
            &[os("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4318")],
            None
        ));
        assert!(user_has_telemetry(
            &[os("CLAUDE_CODE_ENABLE_TELEMETRY", "1")],
            None
        ));
        assert!(
            !user_has_telemetry(&[os("OTEL_EXPORTER_OTLP_ENDPOINT", "")], None),
            "empty"
        );
        assert!(user_has_telemetry(
            &[],
            Some(r#"{"env":{"OTEL_METRICS_EXPORTER":"console"}}"#)
        ));
        assert!(!user_has_telemetry(
            &[],
            Some(r#"{"env":{"FOO":"1"},"model":"x"}"#)
        ));
        assert!(!user_has_telemetry(&[], Some("not json")));
    }

    #[test]
    fn usage_report_lists_days_then_tickets() {
        use crate::ledger::UsageRow;
        let day = crate::session_logs::local_day_start(1_765_000_000);
        let row = |slot, label: Option<&str>, day, cost, active| UsageRow {
            slot,
            session_id: format!("s{slot}"),
            day,
            label: label.map(String::from),
            totals: Totals {
                cost,
                input: 12_345,
                output: 950,
                cache_read: 4_100_000,
                cache_write: 0,
                active_secs: active,
            },
        };
        let rows = [
            row(2, Some("DEMO-1"), day, 1.5, 2520.0),
            row(3, None, day, 0.25, 60.0),
            row(2, Some("DEMO-1"), day + 86_400, 2.0, 3900.0),
        ];
        let text = usage_report(&rows, 7);
        assert!(text.starts_with("Usage over the last 7 days"), "{text}");
        assert!(text.contains("DEMO-1 (S2)"), "{text}");
        assert!(
            text.contains("in  12.3k  out    950  cache   4.1M read"),
            "{text}"
        );
        assert!(text.contains("active     42m"), "{text}");
        assert!(text.contains("active  1h 05m"), "{text}");
        let tickets = text.split("By ticket\n").nth(1).unwrap();
        let first = tickets.lines().next().unwrap();
        assert!(first.trim_start().starts_with("DEMO-1 "), "{first}");
        assert!(first.contains("$   3.50"), "{first}");
        assert!(tickets.contains("S3 "), "{tickets}");
        assert!(
            tickets.lines().last().unwrap().contains("$   3.75"),
            "{tickets}"
        );
        assert_eq!(
            text.matches(&crate::session_logs::ymd(&crate::brain::paths::local_date(
                day
            )))
            .count(),
            1
        );
        assert!(usage_report(&[], 1).contains("last 1 day,"));
        assert!(usage_report(&[], 1).contains("Nothing recorded yet."));
    }

    #[test]
    fn usage_counts_for_the_ticket_in_the_label() {
        use crate::ledger::UsageRow;
        let row = |slot, label: Option<&str>, cost| UsageRow {
            slot,
            session_id: format!("s{slot}"),
            day: 0,
            label: label.map(String::from),
            totals: Totals {
                cost,
                input: 100,
                output: 20,
                cache_read: 5_000,
                active_secs: 90.0,
                ..Default::default()
            },
        };
        assert_eq!(
            ticket_of(&row(1, Some("DEMO-12 fix the login"), 0.0)),
            "DEMO-12"
        );
        assert_eq!(
            ticket_of(&row(1, Some("review demo-api"), 0.0)),
            "review demo-api"
        );
        assert_eq!(ticket_of(&row(4, Some("  "), 0.0)), "S4");
        assert_eq!(ticket_of(&row(4, None, 0.0)), "S4");
        let u = ticket_usage(&[
            row(1, Some("DEMO-12"), 0.5),
            row(2, Some("Lead"), 2.0),
            row(3, Some("DEMO-12 follow-up"), 1.0),
        ]);
        assert_eq!(
            u.iter().map(|u| u.ticket.as_str()).collect::<Vec<_>>(),
            ["Lead", "DEMO-12"]
        );
        assert_eq!(u[1].cost, 1.5);
        assert_eq!(u[1].tokens, 240, "cache tokens are not counted");
        assert_eq!(u[1].active_minutes, 3.0);
    }

    #[test]
    fn slot_vars_point_at_the_daemon() {
        let vars = slot_vars(4, 51234);
        let get = |k: &str| {
            vars.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_str().unwrap().to_string())
        };
        assert_eq!(
            get("OTEL_EXPORTER_OTLP_ENDPOINT").as_deref(),
            Some("http://127.0.0.1:51234")
        );
        assert_eq!(
            get("OTEL_RESOURCE_ATTRIBUTES").as_deref(),
            Some("overseer.slot=S4")
        );
        assert_eq!(
            get("OTEL_EXPORTER_OTLP_PROTOCOL").as_deref(),
            Some("http/json")
        );
        assert_eq!(
            get("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE").as_deref(),
            Some("delta")
        );
        assert!(get("OTEL_LOGS_EXPORTER").is_none());
    }

    #[tokio::test]
    async fn the_receiver_keeps_what_an_exporter_posts() {
        let ledger = Arc::new(Ledger::in_memory());
        let port = start(ledger.clone()).await.unwrap();
        let s = serde_json::json!([kv("session.id", "sid-9")]);
        let payload = body(
            "S2",
            serde_json::json!([sum(
                "claude_code.cost.usage",
                vec![point(0.5.into(), s.clone())],
                1
            )]),
        )
        .to_string();
        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        for path in ["/v1/metrics", "/v1/metrics", "/v1/logs"] {
            let req = format!(
                "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
        }
        let mut reader = BufReader::new(conn);
        let mut statuses = Vec::new();
        for _ in 0..3 {
            let mut status = String::new();
            reader.read_line(&mut status).await.unwrap();
            statuses.push(status.trim().to_string());
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).await.unwrap();
                if h.trim().is_empty() {
                    break;
                }
            }
            if statuses.last().unwrap().contains("200") {
                let mut b = [0u8; 2];
                reader.read_exact(&mut b).await.unwrap();
            }
        }
        assert_eq!(
            statuses,
            [
                "HTTP/1.1 200 OK",
                "HTTP/1.1 200 OK",
                "HTTP/1.1 404 Not Found"
            ]
        );
        let rows = ledger.usage_since(0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].slot, rows[0].session_id.as_str()), (2, "sid-9"));
        assert_eq!(rows[0].totals.cost, 1.0, "both posts added");
    }
}
