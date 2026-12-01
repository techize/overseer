//! A side agent's last words: the `SubagentHandback` it answers with, read
//! from its transcript, as one short line for the re-entry card.
//!
//! The hook reads it when the transcript is already there (`claude -p`);
//! an interactive session writes the transcript just after `SubagentStop`,
//! so the daemon reads it again when it builds the card.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// A side agent's last words are cut to this many chars.
pub const REMARK_MAX: usize = 200;

/// How much of the end of a side agent's transcript is read for its
/// handback. The handback is its last turn, so a tail this size holds it
/// without reading a long transcript whole.
const TAIL: u64 = 256 * 1024;

/// Text as one line: whitespace runs become one space, cut to `REMARK_MAX`
/// chars (never mid-character) with "...". `None` when there is no text.
pub fn remark(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= REMARK_MAX {
        return Some(line);
    }
    let cut: String = line.chars().take(REMARK_MAX).collect();
    Some(format!("{}...", cut.trim_end()))
}

/// The `message` of the last `SubagentHandback` call in a transcript.
/// `None` when the file cannot be read or holds no handback yet.
pub fn last_handback(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    // A line cut by the tail's start fails to parse and is skipped.
    tail.split(|b| *b == b'\n').rev().find_map(|line| {
        let entry: serde_json::Value = serde_json::from_slice(line).ok()?;
        entry
            .pointer("/message/content")?
            .as_array()?
            .iter()
            .rev()
            .find(|c| {
                c.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                    && c.get("name").and_then(|n| n.as_str()) == Some("SubagentHandback")
            })?
            .pointer("/input/message")?
            .as_str()
            .map(String::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One transcript line: an assistant turn that calls `tool` with `input`.
    fn tool_line(tool: &str, input: serde_json::Value) -> String {
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu", "name": tool, "input": input}
            ]}
        })
        .to_string()
    }

    #[test]
    fn the_last_handback_wins_and_other_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent-demo.jsonl");
        assert_eq!(last_handback(&path), None, "no file yet");
        let lines = [
            tool_line("SubagentHandback", serde_json::json!({"message": "first try"})),
            tool_line("Bash", serde_json::json!({"command": "ls"})),
            "not json".to_string(),
            tool_line("SubagentHandback", serde_json::json!({"message": "the cache is stale"})),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu","content":"ok"}]}}"#.to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert_eq!(last_handback(&path).as_deref(), Some("the cache is stale"));
        std::fs::write(&path, tool_line("Bash", serde_json::json!({})) + "\n").unwrap();
        assert_eq!(last_handback(&path), None, "no handback");
    }

    #[test]
    fn a_remark_is_one_line_cut_on_a_char() {
        assert_eq!(remark("a\n\n  b   c").as_deref(), Some("a b c"));
        assert_eq!(remark("  \n "), None);
        let text = remark(&"\u{e9}".repeat(REMARK_MAX + 10)).unwrap();
        assert!(text.ends_with("..."));
        assert_eq!(text.chars().count(), REMARK_MAX + 3);
    }
}
