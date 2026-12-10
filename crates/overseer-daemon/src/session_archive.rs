//! What Overseer keeps of a slot's session in the notes folder when it
//! ends, so its work can be checked long after: the whole transcript as
//! markdown, next to the session note, and a journal entry of its own when
//! the slot wrote none.
//!
//! Claude Code keeps a session's transcript as JSON lines. Each line is one
//! record: a user prompt or tool result, an assistant reply, thinking or
//! tool call, and bookkeeping that is left out. Subagents get transcripts
//! of their own, in `<session>/subagents/agent-*.jsonl` beside the main
//! file (older versions put `agent-*.jsonl` next to it).

use overseer_proto::SlotId;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The frontmatter `type` of a rendered transcript. The session-log check
/// skips files that carry it: a transcript is not a session log.
pub const TRANSCRIPT_TYPE: &str = "session-transcript";
/// A tool result or tool input longer than this many lines is cut.
pub const MAX_LINES: usize = 200;
/// A tool result or tool input longer than this many bytes is cut.
pub const MAX_BYTES: usize = 20_000;

/// What the transcript's header says about its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub slot: SlotId,
    pub label: String,
    pub session: String,
    /// Local start and end, already written out.
    pub started: String,
    pub ended: String,
    /// The session note, vault-relative.
    pub note: Option<String>,
    /// The JSONL file it was rendered from.
    pub source: String,
}

/// One subagent's transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    pub title: String,
    pub jsonl: String,
}

/// The markdown for a session: `main` is its JSONL transcript, `clock`
/// writes a record's unix time for its heading.
pub fn render(
    meta: &Meta,
    main: &str,
    subagents: &[Subagent],
    clock: &dyn Fn(i64) -> String,
) -> String {
    let name = overseer_proto::slot_name(meta.slot);
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("type: {TRANSCRIPT_TYPE}\n"));
    out.push_str(&format!("slot: {name}\n"));
    out.push_str(&format!("label: {}\n", Value::from(meta.label.as_str())));
    out.push_str(&format!(
        "session: {}\n",
        Value::from(meta.session.as_str())
    ));
    out.push_str(&format!(
        "started: {}\n",
        Value::from(meta.started.as_str())
    ));
    out.push_str(&format!("ended: {}\n", Value::from(meta.ended.as_str())));
    out.push_str("---\n\n");
    out.push_str(&format!("# {name} {}: transcript\n\n", meta.label));
    out.push_str(&format!(
        "The whole session from {} to {}, written by Overseer when it ended, from `{}`.\n",
        meta.started, meta.ended, meta.source
    ));
    if let Some(note) = &meta.note {
        out.push_str(&format!("Session note: {}\n", wiki_link(note)));
    }
    out.push_str(&format!(
        "Tool calls and results longer than {MAX_LINES} lines are cut, with a note of how much.\n"
    ));
    out.push_str("\n## Conversation\n");
    render_records(main, clock, &mut out);
    for s in subagents {
        out.push_str(&format!("\n## Subagent: {}\n", s.title));
        render_records(&s.jsonl, clock, &mut out);
    }
    out
}

/// Appends one `###` entry per record of `jsonl` that says something.
fn render_records(jsonl: &str, clock: &dyn Fn(i64) -> String, out: &mut String) {
    // Tool results name only the call they answer.
    let mut tools: HashMap<String, String> = HashMap::new();
    let mut unread = 0usize;
    let mut any = false;
    for line in jsonl.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            unread += 1;
            continue;
        };
        let time = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(iso_to_unix)
            .map(clock)
            .unwrap_or_default();
        let before = out.len();
        match v.get("type").and_then(Value::as_str) {
            Some("user") if v.get("isMeta").and_then(Value::as_bool) != Some(true) => {
                user(&v, &time, &tools, out)
            }
            Some("assistant") => assistant(&v, &time, &mut tools, out),
            Some("system") => {
                if let Some(text) = v.get("content").and_then(Value::as_str) {
                    entry(out, &time, "System", text.trim());
                }
            }
            Some("summary") => {
                if let Some(text) = v.get("summary").and_then(Value::as_str) {
                    entry(out, &time, "Summary", text.trim());
                }
            }
            _ => {}
        }
        any |= out.len() > before;
    }
    if !any {
        out.push_str("\nNothing was said in this transcript.\n");
    }
    if unread > 0 {
        out.push_str(&format!(
            "\n{unread} line(s) of the transcript could not be read and are left out.\n"
        ));
    }
}

fn user(v: &Value, time: &str, tools: &HashMap<String, String>, out: &mut String) {
    let Some(content) = v.pointer("/message/content") else {
        return;
    };
    if let Some(text) = content.as_str() {
        entry(out, time, "User", text.trim());
        return;
    }
    for block in content.as_array().into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                entry(out, time, "User", text.trim());
            }
            Some("image") => entry(out, time, "User", "[an image]"),
            Some("tool_result") => {
                let id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = tools.get(id).map_or("a tool", String::as_str);
                let error = block.get("is_error").and_then(Value::as_bool) == Some(true);
                let title = format!("Tool result: {name}{}", if error { " (error)" } else { "" });
                let text = result_text(block.get("content"));
                let body = if text.trim().is_empty() {
                    "(empty)".to_string()
                } else {
                    fenced(&cut(&text, MAX_LINES, MAX_BYTES), "")
                };
                entry(out, time, &title, &body);
            }
            _ => {}
        }
    }
}

fn assistant(v: &Value, time: &str, tools: &mut HashMap<String, String>, out: &mut String) {
    let Some(content) = v.pointer("/message/content") else {
        return;
    };
    if let Some(text) = content.as_str() {
        entry(out, time, "Assistant", text.trim());
        return;
    }
    for block in content.as_array().into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                entry(out, time, "Assistant", text.trim());
            }
            Some("thinking") => {
                let text = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                let quoted: Vec<String> = text.trim().lines().map(|l| format!("> {l}")).collect();
                entry(out, time, "Thinking", &quoted.join("\n"));
            }
            Some("tool_use") => {
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("a tool");
                if let Some(id) = block.get("id").and_then(Value::as_str) {
                    tools.insert(id.to_string(), name.to_string());
                }
                let input = block.get("input").cloned().unwrap_or(Value::Null);
                let json = serde_json::to_string_pretty(&input).unwrap_or_default();
                let body = fenced(&cut(&json, MAX_LINES, MAX_BYTES), "json");
                entry(out, time, &format!("Tool call: {name}"), &body);
            }
            _ => {}
        }
    }
}

/// A tool result's text: a string, or the text of its blocks.
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                Some("image") => "[an image]".to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// One `###` entry; nothing for an empty body.
fn entry(out: &mut String, time: &str, title: &str, body: &str) {
    if body.is_empty() {
        return;
    }
    if time.is_empty() {
        out.push_str(&format!("\n### {title}\n\n{body}\n"));
    } else {
        out.push_str(&format!("\n### {time} {title}\n\n{body}\n"));
    }
}

/// `text` in a code fence longer than any run of backticks inside it.
fn fenced(text: &str, lang: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{lang}\n{}\n{fence}", text.trim_end_matches('\n'))
}

/// `text` kept to its first `max_lines` lines and `max_bytes` bytes, with a
/// line saying how much was cut.
pub fn cut(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let text = text.trim_end_matches('\n');
    let mut end = text.len();
    if let Some((i, _)) = text.match_indices('\n').nth(max_lines.saturating_sub(1)) {
        end = i;
    }
    if end > max_bytes {
        end = max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    if end >= text.len() {
        return text.to_string();
    }
    let kept = &text[..end];
    let lines = text.lines().count() - kept.lines().count();
    let partial = !text[end..].starts_with('\n');
    let what = match (lines, partial) {
        (0, _) => format!("{} more characters", text[end..].chars().count()),
        (n, true) => format!(
            "the rest of a line and {n} more line{}",
            if n == 1 { "" } else { "s" }
        ),
        (n, false) => format!("{n} more line{}", if n == 1 { "" } else { "s" }),
    };
    format!(
        "{kept}\n[Overseer cut {what} here ({} bytes)]",
        text.len() - end
    )
}

/// Unix seconds of an RFC 3339 time such as `2026-12-10T09:15:03.120Z`.
pub fn iso_to_unix(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        rest = &frac[digits..];
    }
    let offset = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let oh = rest.get(1..3)?.parse::<i64>().ok()?;
            let om = rest.get(4..6)?.parse::<i64>().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

/// An Obsidian link to the vault-relative `rel`.
pub fn wiki_link(rel: &str) -> String {
    format!("[[{}]]", rel.strip_suffix(".md").unwrap_or(rel))
}

/// The vault-relative file for a session's transcript: `template` filled
/// for the run's start, slot and label, or its next free `-partN` name
/// when that is taken. `None` when the template is empty (off).
pub fn transcript_rel(
    template: &str,
    started: i64,
    slot: SlotId,
    label: &str,
    exists: impl Fn(&str) -> bool,
) -> Option<String> {
    if template.trim().is_empty() {
        return None;
    }
    let base = crate::brain::paths::fill_template(template.trim(), started, slot, label);
    if exists(&base) {
        Some(crate::manager::next_part(&base, exists))
    } else {
        Some(base)
    }
}

/// True when `head`, the start of a file, is a transcript Overseer wrote.
pub fn is_transcript_text(head: &str) -> bool {
    let Some(rest) = head.strip_prefix("---\n") else {
        return false;
    };
    let fm = rest.split("\n---").next().unwrap_or("");
    let want = format!("type: {TRANSCRIPT_TYPE}");
    fm.lines().any(|l| l.trim_end() == want)
}

/// True when the file at `path` is a transcript Overseer wrote.
pub fn is_transcript_file(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 512];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    is_transcript_text(&String::from_utf8_lossy(&head[..n]))
}

/// The subagent transcripts Claude Code kept beside the session's main
/// transcript, oldest first.
pub fn subagents(transcript: &Path, session: &str) -> Vec<Subagent> {
    let Some(dir) = transcript.parent() else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    let jsonl = |p: &Path| p.extension().is_some_and(|e| e == "jsonl");
    if let Ok(rd) = std::fs::read_dir(dir.join(session).join("subagents")) {
        files.extend(rd.flatten().map(|e| e.path()).filter(|p| jsonl(p)));
    }
    // The older layout: agent files beside the main one, any session's.
    if let Ok(rd) = std::fs::read_dir(dir) {
        for p in rd.flatten().map(|e| e.path()) {
            let agent = p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("agent-"));
            if agent && jsonl(&p) && first_session(&p).as_deref() == Some(session) {
                files.push(p);
            }
        }
    }
    let mut found: Vec<(String, Subagent)> = files
        .iter()
        .filter_map(|p| {
            let text = std::fs::read_to_string(p).ok()?;
            let first = first_field(&text, "timestamp").unwrap_or_default();
            Some((
                first,
                Subagent {
                    title: subagent_title(p),
                    jsonl: text,
                },
            ))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.title.cmp(&b.1.title)));
    found.into_iter().map(|(_, s)| s).collect()
}

/// The first `field` string in any record of `jsonl`.
fn first_field(jsonl: &str, field: &str) -> Option<String> {
    jsonl.lines().find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        v.get(field)?.as_str().map(str::to_string)
    })
}

/// The session id of a subagent file in the older layout.
fn first_session(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let f = std::fs::File::open(path).ok()?;
    BufReader::new(f).lines().take(20).find_map(|l| {
        let v: Value = serde_json::from_str(&l.ok()?).ok()?;
        v.get("sessionId")?.as_str().map(str::to_string)
    })
}

/// A subagent's heading: its description and type from the `.meta.json`
/// beside it, and its file name.
fn subagent_title(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let meta: Option<Value> = std::fs::read_to_string(path.with_extension("meta.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    let field = |k: &str| {
        meta.as_ref()
            .and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match (field("description"), field("agentType")) {
        (Some(d), Some(t)) => format!("{d} ({t}, {stem})"),
        (Some(d), None) => format!("{d} ({stem})"),
        (None, Some(t)) => format!("{t} ({stem})"),
        (None, None) => stem,
    }
}

/// True when the slot added a journal entry during a run that started at
/// `started`: `last` is when it last added one. A minute's slack allows
/// for clock rounding.
pub fn journal_written(last: Option<i64>, started: i64) -> bool {
    last.is_some_and(|at| at >= started - 60)
}

/// What Overseer knows of a run, for the journal entry it writes when the
/// slot wrote none.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fallback {
    pub slot: SlotId,
    pub label: String,
    /// The run's local times, like `10:02-11:40`.
    pub span: String,
    pub tickets: Vec<String>,
    /// The slot's reports during the run, each with its time.
    pub reports: Vec<String>,
    /// The approvals it asked for and what came of them.
    pub approvals: Vec<String>,
    /// Vault-relative.
    pub note: Option<String>,
    pub transcripts: Vec<String>,
}

/// The journal entry Overseer writes for a run whose slot wrote none.
pub fn fallback_entry(f: &Fallback) -> String {
    let name = overseer_proto::slot_name(f.slot);
    let mut out = format!(
        "### {name} {}, {} (written by Overseer)\n\n\
         {name} wrote no journal entry during this session, so Overseer wrote this one \
         from what it recorded. It says what happened, not why: see the transcript.\n\n",
        f.label, f.span
    );
    let list = |items: &[String]| {
        if items.is_empty() {
            "none recorded".to_string()
        } else {
            items.join(", ")
        }
    };
    out.push_str(&format!("- Slot: {name}, label {}\n", f.label));
    out.push_str(&format!("- Ran: {}\n", f.span));
    out.push_str(&format!("- Tickets: {}\n", list(&f.tickets)));
    let block = |out: &mut String, title: &str, items: &[String]| {
        if items.is_empty() {
            out.push_str(&format!("- {title}: none recorded\n"));
        } else {
            out.push_str(&format!("- {title}:\n"));
            for i in items {
                out.push_str(&format!("  - {i}\n"));
            }
        }
    };
    block(&mut out, "Reports", &f.reports);
    block(&mut out, "Approvals asked for", &f.approvals);
    match &f.note {
        Some(n) => out.push_str(&format!("- Session note: {}\n", wiki_link(n))),
        None => out.push_str("- Session note: none recorded\n"),
    }
    let links: Vec<String> = f.transcripts.iter().map(|t| wiki_link(t)).collect();
    out.push_str(&format!("- Transcript: {}\n", list(&links)));
    out
}

/// The notice for the slot's card and S0 when Overseer wrote the entry.
pub fn journal_notice(slot: SlotId, span: &str) -> String {
    let name = overseer_proto::slot_name(slot);
    format!(
        "Journal check for {name} ({span}): {name} wrote no journal entry during its session. \
         Overseer added a factual one to today's journal, marked as its own; it does not say \
         why the work was done, so add the reasons if they matter."
    )
}

/// One line of text cut to `max` characters, for a list item.
pub fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let kept: String = line.chars().take(max).collect();
        format!("{}...", kept.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small invented session: a prompt, thinking, a tool call and its
    /// result, a reply, bookkeeping to skip and a line that is not JSON.
    const SAMPLE: &str = r#"{"type":"file-history-snapshot","messageId":"m0"}
{"type":"user","isMeta":true,"timestamp":"2026-12-10T09:00:00.000Z","message":{"role":"user","content":"<local-command-caveat>skip me</local-command-caveat>"}}
{"type":"user","timestamp":"2026-12-10T09:00:05.000Z","message":{"role":"user","content":"Fix DEMO-7 in demo-api"}}
{"type":"assistant","timestamp":"2026-12-10T09:00:09.500Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"The handler drops the header.","signature":"x"}]}}
{"type":"assistant","timestamp":"2026-12-10T09:00:10.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"grep -n header src/api.rs"}}]}}
{"type":"user","timestamp":"2026-12-10T09:00:11.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"12: let header = ```x```;"}]}}
{"type":"assistant","timestamp":"2026-12-10T09:01:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Fixed, PR opened at https://example.test/pr/3."}]}}
not json
{"type":"attachment","timestamp":"2026-12-10T09:01:01.000Z"}
"#;

    fn utc(t: i64) -> String {
        let s = t.rem_euclid(86_400);
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }

    fn meta() -> Meta {
        Meta {
            slot: 3,
            label: "demo-api".into(),
            session: "demo-session".into(),
            started: "2026-12-10 09:00".into(),
            ended: "2026-12-10 09:20".into(),
            note: Some("Sessions/2026/12-December/2026-12-10-s3-demo-api.md".into()),
            source: "/tmp/demo/demo-session.jsonl".into(),
        }
    }

    #[test]
    fn a_transcript_renders_every_prompt_reply_call_and_result() {
        let sub = Subagent {
            title: "Look around (Explore, agent-a1)".into(),
            jsonl: r#"{"type":"user","timestamp":"2026-12-10T09:00:20Z","message":{"content":"Find the handler"}}"#.into(),
        };
        let md = render(&meta(), SAMPLE, &[sub], &utc);
        assert!(
            md.starts_with("---\ntype: session-transcript\nslot: S3\n"),
            "{md}"
        );
        assert!(is_transcript_text(&md));
        assert!(md.contains("label: \"demo-api\"\n"));
        assert!(md.contains("Session note: [[Sessions/2026/12-December/2026-12-10-s3-demo-api]]"));
        assert!(
            md.contains("### 09:00:05 User\n\nFix DEMO-7 in demo-api\n"),
            "{md}"
        );
        assert!(md.contains("### 09:00:09 Thinking\n\n> The handler drops the header.\n"));
        assert!(md.contains("### 09:00:10 Tool call: Bash\n\n```json\n{\n  \"command\": \"grep -n header src/api.rs\"\n}\n```\n"), "{md}");
        // The result holds a triple backtick, so its fence is longer.
        assert!(
            md.contains(
                "### 09:00:11 Tool result: Bash\n\n````\n12: let header = ```x```;\n````\n"
            ),
            "{md}"
        );
        assert!(md.contains(
            "### 09:01:00 Assistant\n\nFixed, PR opened at https://example.test/pr/3.\n"
        ));
        assert!(!md.contains("skip me"), "meta records are left out");
        assert!(md.contains("1 line(s) of the transcript could not be read"));
        assert!(md.contains("\n## Subagent: Look around (Explore, agent-a1)\n\n### 09:00:20 User\n\nFind the handler\n"), "{md}");
        // The conversation comes before the subagent.
        assert!(md.find("## Conversation").unwrap() < md.find("## Subagent").unwrap());
    }

    #[test]
    fn errors_and_block_results_are_rendered() {
        let jsonl = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t9","name":"Read","input":{}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t9","is_error":true,"content":[{"type":"text","text":"no such file"},{"type":"image"}]}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"gone","content":""}]}}"#;
        let md = render(&meta(), jsonl, &[], &utc);
        assert!(
            md.contains("### Tool result: Read (error)\n\n```\nno such file\n[an image]\n```\n"),
            "{md}"
        );
        assert!(md.contains("### Tool result: a tool\n\n(empty)\n"), "{md}");
        let empty = render(&meta(), "", &[], &utc);
        assert!(empty.contains("Nothing was said in this transcript."));
    }

    #[test]
    fn a_long_result_is_cut_with_a_note() {
        let long: String = (1..=250).map(|i| format!("line {i}\n")).collect();
        let c = cut(&long, 200, 1_000_000);
        assert!(c.contains("line 200\n["), "{c}");
        assert!(!c.contains("line 201"));
        assert!(
            c.ends_with("[Overseer cut 50 more lines here (450 bytes)]"),
            "{c}"
        );
        assert_eq!(cut("short\n", 200, 100), "short");
        let wide = "é".repeat(30);
        let c = cut(&wide, 200, 11);
        assert!(c.starts_with(&"é".repeat(5)), "{c}");
        assert!(
            c.ends_with("[Overseer cut 25 more characters here (50 bytes)]"),
            "{c}"
        );
        let c = cut("aaaa\nbbbb\ncccc", 200, 7);
        assert!(
            c.ends_with("[Overseer cut the rest of a line and 1 more line here (7 bytes)]"),
            "{c}"
        );
    }

    #[test]
    fn times_are_read_from_rfc3339() {
        assert_eq!(iso_to_unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_to_unix("2026-12-10T09:00:05.123Z"), Some(1_796_893_205));
        assert_eq!(
            iso_to_unix("2026-12-10T10:00:05+01:00"),
            Some(1_796_893_205)
        );
        assert_eq!(iso_to_unix("2000-02-29T12:00:00Z"), Some(951_825_600));
        assert_eq!(iso_to_unix("yesterday"), None);
        assert_eq!(iso_to_unix("2026-13-10T09:00:05Z"), None);
    }

    #[test]
    fn the_transcript_path_takes_the_next_part_when_taken() {
        let t = "Sessions/{yyyy}/{slot}-{label}-transcript.md";
        let at = 1_796_893_205;
        let year = crate::brain::paths::local_date(at).year;
        let base = format!("Sessions/{year}/s4-demo-lane-transcript.md");
        let none = |_: &str| false;
        assert_eq!(
            transcript_rel(t, at, 4, "Demo lane", none),
            Some(base.clone())
        );
        let taken = |n: &str| n == base;
        assert_eq!(
            transcript_rel(t, at, 4, "Demo lane", taken),
            Some(format!("Sessions/{year}/s4-demo-lane-transcript-part2.md"))
        );
        let two = |n: &str| n == base || n.ends_with("-part2.md");
        assert_eq!(
            transcript_rel(t, at, 4, "Demo lane", two),
            Some(format!("Sessions/{year}/s4-demo-lane-transcript-part3.md"))
        );
        assert_eq!(transcript_rel("  ", at, 4, "x", none), None);
    }

    #[test]
    fn only_overseers_transcripts_are_marked() {
        assert!(is_transcript_text(
            "---\ntype: session-transcript\nslot: S1\n---\n"
        ));
        assert!(!is_transcript_text(
            "---\noutcome: done\n---\ntype: session-transcript\n"
        ));
        assert!(!is_transcript_text("type: session-transcript\n"));
    }

    #[test]
    fn a_journal_entry_counts_only_inside_the_run() {
        assert!(!journal_written(None, 1000));
        assert!(!journal_written(Some(500), 1000), "an earlier run's entry");
        assert!(journal_written(Some(950), 1000), "a minute's slack");
        assert!(journal_written(Some(2000), 1000));
    }

    #[test]
    fn overseers_entry_says_what_it_knows_and_who_wrote_it() {
        let f = Fallback {
            slot: 2,
            label: "demo-api".into(),
            span: "09:00-10:30".into(),
            tickets: vec!["DEMO-7".into(), "DEMO-9".into()],
            reports: vec!["09:40 PR opened: https://example.test/pr/3".into()],
            approvals: vec![],
            note: Some("Sessions/2026/12-December/2026-12-10-s2-demo-api.md".into()),
            transcripts: vec![
                "Sessions/2026/12-December/2026-12-10-s2-demo-api-transcript.md".into(),
            ],
        };
        let e = fallback_entry(&f);
        assert!(
            e.starts_with("### S2 demo-api, 09:00-10:30 (written by Overseer)\n\n"),
            "{e}"
        );
        assert!(e.contains("S2 wrote no journal entry during this session"));
        assert!(e.contains("- Tickets: DEMO-7, DEMO-9\n"));
        assert!(e.contains("- Reports:\n  - 09:40 PR opened: https://example.test/pr/3\n"));
        assert!(e.contains("- Approvals asked for: none recorded\n"));
        assert!(
            e.contains("- Session note: [[Sessions/2026/12-December/2026-12-10-s2-demo-api]]\n")
        );
        assert!(e.contains(
            "- Transcript: [[Sessions/2026/12-December/2026-12-10-s2-demo-api-transcript]]\n"
        ));
        assert!(!e.contains('\u{2014}'));
        let bare = fallback_entry(&Fallback {
            slot: 5,
            label: "x".into(),
            span: "01:00-02:00".into(),
            ..Fallback::default()
        });
        assert!(bare.contains("- Tickets: none recorded\n"));
        assert!(bare.contains("- Session note: none recorded\n"));
        assert!(bare.contains("- Transcript: none recorded\n"));
        assert!(journal_notice(5, "01:00-02:00").starts_with("Journal check for S5 (01:00-02:00)"));
    }

    #[test]
    fn subagents_are_found_in_both_layouts() {
        let dir = std::env::temp_dir().join(format!("ovl-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let subs = dir.join("demo-session").join("subagents");
        std::fs::create_dir_all(&subs).unwrap();
        let main = dir.join("demo-session.jsonl");
        std::fs::write(&main, "").unwrap();
        std::fs::write(
            subs.join("agent-b.jsonl"),
            r#"{"type":"user","timestamp":"2026-12-10T09:05:00Z","message":{"content":"second"}}"#,
        )
        .unwrap();
        std::fs::write(
            subs.join("agent-b.meta.json"),
            r#"{"agentType":"Explore","description":"Look around"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("agent-a.jsonl"),
            r#"{"sessionId":"demo-session","type":"user","timestamp":"2026-12-10T09:01:00Z","message":{"content":"first"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("agent-c.jsonl"),
            r#"{"sessionId":"another","type":"user","timestamp":"2026-12-10T09:00:00Z","message":{"content":"not ours"}}"#,
        )
        .unwrap();
        let found = subagents(&main, "demo-session");
        let titles: Vec<&str> = found.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["agent-a", "Look around (Explore, agent-b)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_line_keeps_the_first_line_short() {
        assert_eq!(one_line("\n  done: PR merged\nmore", 50), "done: PR merged");
        assert_eq!(one_line("abcdef", 3), "abc...");
    }
}
