//! Outward actions (#242): tool calls that send something out of this Mac,
//! such as a Jira comment, a pull request or a Slack message. In worker
//! slots they run only after the user approved them on the board.
//!
//! Patterns use Claude Code's own rule syntax: `Bash(prefix*)` (or
//! `Bash(prefix:*)`) is a prefix match of one command of a Bash line,
//! `Bash(command)` with no star is equality, and anything else is a glob
//! over an MCP tool's name, where `*` matches any run of characters.

use std::io;
use std::path::{Path, PathBuf};

use overseer_proto::msg::{slot_name, SlotId};
use serde_json::Value;

use crate::locks::targets::{segments, write_segments, Segment};

/// The outward actions a fresh config lists.
pub const DEFAULT_OUTWARD: [&str; 14] = [
    "Bash(acli jira workitem comment create*)",
    "Bash(acli jira workitem comment update*)",
    "Bash(acli jira workitem comment delete*)",
    "Bash(acli jira workitem transition*)",
    "Bash(acli jira workitem create*)",
    "Bash(acli jira workitem edit*)",
    "Bash(acli jira workitem assign*)",
    "Bash(bb pr create*)",
    "Bash(bb pr update*)",
    "Bash(bb pr merge*)",
    "Bash(bb pr approve*)",
    "Bash(bb pr decline*)",
    "mcp__*slack*__slack_send_message",
    "mcp__*slack*__slack_schedule_message",
];

/// Where an approved command takes the approved text: replaced by the
/// text file's path in a Bash command, by the text itself in a tool input.
pub const TEXT_FILE: &str = "{text_file}";

/// One `outward_actions` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    /// `Bash(prefix*)` or `Bash(prefix:*)`, or `Bash(command)` when `exact`.
    Bash { prefix: String, exact: bool },
    /// An MCP tool name glob.
    Tool { glob: String },
}

impl Pattern {
    /// `None` for an entry this matcher does not understand: an empty
    /// `Bash()` or `Bash(*)` (which would hold back every command), another
    /// tool's rule such as `Edit(path)`, or a name that is not an MCP tool.
    pub fn parse(s: &str) -> Option<Pattern> {
        let s = s.trim();
        if let Some(inner) = s.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')) {
            let inner = inner.trim();
            let (prefix, exact) = match inner.strip_suffix(":*").or_else(|| inner.strip_suffix('*'))
            {
                Some(p) => (p.trim_end(), false),
                None => (inner, true),
            };
            if prefix.is_empty() {
                return None;
            }
            let words: Vec<String> = prefix.split_whitespace().map(String::from).collect();
            let prefix = bb_parse(&words).map_or_else(|| prefix.to_string(), |c| c.canonical());
            return Some(Pattern::Bash { prefix, exact });
        }
        let name_chars = s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*'));
        (s.starts_with("mcp__") && name_chars).then(|| Pattern::Tool {
            glob: s.to_string(),
        })
    }

    /// True when one command of a Bash line matches, by its source `text`
    /// or its unquoted `words` joined by spaces.
    fn bash_matches(&self, text: &str, words: &str) -> bool {
        match self {
            Pattern::Bash {
                prefix,
                exact: false,
            } => text.starts_with(prefix.as_str()) || words.starts_with(prefix.as_str()),
            Pattern::Bash {
                prefix,
                exact: true,
            } => text == prefix || words == prefix,
            Pattern::Tool { .. } => false,
        }
    }
}

/// True when `glob` matches all of `name`; `*` matches any run of characters.
fn glob_matches(glob: &str, name: &str) -> bool {
    let g: Vec<char> = glob.chars().collect();
    let n: Vec<char> = name.chars().collect();
    // Classic wildcard match with backtracking to the last star.
    let (mut gi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if gi < g.len() && g[gi] == '*' {
            star = Some((gi, ni));
            gi += 1;
        } else if gi < g.len() && g[gi] == n[ni] {
            gi += 1;
            ni += 1;
        } else if let Some((sg, sn)) = star {
            gi = sg + 1;
            ni = sn + 1;
            star = Some((sg, sn + 1));
        } else {
            return false;
        }
    }
    g[gi..].iter().all(|&c| c == '*')
}

/// bb's flags that take no value. Any other flag given without `=` takes
/// the next word: an unknown flag before the subcommand makes bb fail, so
/// reading it that way never hides a write.
const BB_SWITCHES: [&str; 15] = [
    "--close-source-branch",
    "--debug",
    "--draft",
    "--dry-run",
    "--help",
    "--ignore-errors",
    "--noop",
    "--stop-on-error",
    "--verbose",
    "--version",
    "--warn-on-error",
    "--whatif",
    "-h",
    "-v",
    "--",
];

/// bb's global flags, which say where a command goes but not what it does.
const BB_GLOBALS: [&str; 9] = [
    "--config",
    "--log",
    "-l",
    "--output",
    "-o",
    "--profile",
    "-p",
    "--repository",
    "--workspace",
];

/// A `bb` command read the way bb's own parser reads it.
#[derive(Debug, PartialEq)]
struct BbCall {
    /// The words that are not flags, `pullrequest` given as `pr`.
    positionals: Vec<String>,
    /// Each flag as `name` or `name=value`, `--repo` given as
    /// `--repository`, in the order given.
    flags: Vec<String>,
}

impl BbCall {
    /// `bb <subcommand words> <flags other than the global ones>`: the form
    /// outward patterns are matched against.
    fn canonical(&self) -> String {
        let local = self.flags.iter().filter(|f| {
            let name = f.split('=').next().unwrap_or(f);
            !BB_GLOBALS.contains(&name)
        });
        std::iter::once("bb")
            .chain(self.positionals.iter().map(String::as_str))
            .chain(local.map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// True for help on a subcommand: only `-h` or `--help` beside at most
    /// two subcommand words, so a `--help` that could be another flag's
    /// value never counts.
    fn is_help(&self) -> bool {
        !self.flags.is_empty()
            && self.flags.iter().all(|f| f == "--help" || f == "-h")
            && self.positionals.len() <= 2
    }
}

/// `words` read as a `bb` command, or `None` when it is another command.
fn bb_parse(words: &[String]) -> Option<BbCall> {
    let (first, rest) = words.split_first()?;
    if first.rsplit('/').next() != Some("bb") {
        return None;
    }
    let mut call = BbCall {
        positionals: Vec::new(),
        flags: Vec::new(),
    };
    let mut it = rest.iter();
    while let Some(w) = it.next() {
        if w.len() > 1 && w.starts_with('-') {
            let (name, value) = match w.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None if BB_SWITCHES.contains(&w.as_str()) => (w.as_str(), None),
                None => (w.as_str(), it.next().cloned()),
            };
            let name = if name == "--repo" {
                "--repository"
            } else {
                name
            };
            call.flags.push(match value {
                Some(v) => format!("{name}={v}"),
                None => name.to_string(),
            });
        } else if call.positionals.is_empty() && w == "pullrequest" {
            call.positionals.push("pr".into());
        } else {
            call.positionals.push(w.clone());
        }
    }
    Some(call)
}

/// True when the `bb` commands `a` and `b` are the same action: the same
/// subcommand and arguments, and the same flags with the same values in
/// any order (#258). Any other command is the same only as itself.
pub fn same_bb_action(a: &str, b: &str) -> bool {
    let parse = |c: &str| {
        let segs = segments(c, Path::new("/"));
        match segs.as_slice() {
            [one] => bb_parse(&one.words),
            _ => None,
        }
    };
    match (parse(a), parse(b)) {
        (Some(mut x), Some(mut y)) => {
            x.flags.sort();
            y.flags.sort();
            x == y
        }
        _ => false,
    }
}

/// True for `cd <dir>` with a literal folder: no expansion that could run
/// something.
pub fn plain_cd(words: &[String]) -> bool {
    matches!(words, [cd, dir] if cd == "cd" && !dir.contains(['$', '`']))
}

/// The configured outward actions, parsed.
#[derive(Debug, Clone, Default)]
pub struct Outward {
    patterns: Vec<Pattern>,
}

impl Outward {
    /// Unparsable entries are skipped with a warning.
    pub fn new(list: &[String]) -> Outward {
        let patterns = list
            .iter()
            .filter_map(|s| {
                let p = Pattern::parse(s);
                if p.is_none() {
                    tracing::warn!("outward_actions: {s:?} is not a Bash(...) rule or an MCP tool name; skipped");
                }
                p
            })
            .collect();
        Outward { patterns }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// The trimmed text of each command of the Bash line `command` that is
    /// an outward action, in order. A chained line (`cd x && bb pr create`)
    /// gives the matching command alone.
    pub fn bash_hits(&self, command: &str, cwd: &Path) -> Vec<String> {
        if self.patterns.is_empty() {
            return Vec::new();
        }
        segments(command, cwd)
            .into_iter()
            .filter(|seg| self.segment_hits(seg))
            .map(|seg| seg.text.trim().to_string())
            .collect()
    }

    /// True when the segment `seg` of a Bash line is an outward action. A
    /// `bb` command is read in its canonical form (#257, #258), and `bb`
    /// help sends nothing.
    fn segment_hits(&self, seg: &Segment) -> bool {
        let text = seg.text.trim();
        if let Some(bb) = bb_parse(&seg.words) {
            if bb.is_help() {
                return false;
            }
            let canonical = bb.canonical();
            return self
                .patterns
                .iter()
                .any(|p| p.bash_matches(&canonical, &canonical));
        }
        let words = seg.words.join(" ");
        self.patterns.iter().any(|p| p.bash_matches(text, &words))
    }

    /// True when the Bash line `command` has an outward action and every
    /// command in it is one or a plain `cd <dir>`, none with a redirection. Only such a
    /// line may skip the user's own permission prompt: anything else in it
    /// would ride along unasked.
    pub fn only_outward_and_cd(&self, command: &str, cwd: &Path) -> bool {
        let segs = write_segments(command, cwd);
        segs.iter().any(|seg| self.segment_hits(seg))
            && segs.iter().all(|seg| {
                seg.redirects.is_empty() && (plain_cd(&seg.words) || self.segment_hits(seg))
            })
    }

    /// True when the tool `tool` (an MCP tool name) is an outward action.
    pub fn tool_matches(&self, tool: &str) -> bool {
        self.patterns.iter().any(|p| match p {
            Pattern::Tool { glob } => glob_matches(glob, tool),
            Pattern::Bash { .. } => false,
        })
    }

    /// A Claude Code hook matcher (a regex) for the tool globs, or `None`
    /// when there are none.
    pub fn hook_matcher(&self) -> Option<String> {
        let globs: Vec<String> = self
            .patterns
            .iter()
            .filter_map(|p| match p {
                Pattern::Tool { glob } => Some(
                    glob.split('*')
                        .map(regex::escape)
                        .collect::<Vec<_>>()
                        .join(".*"),
                ),
                Pattern::Bash { .. } => None,
            })
            .collect();
        (!globs.is_empty()).then(|| globs.join("|"))
    }
}

/// A command a slot says it will run once its approval is given.
#[derive(Debug, Clone, PartialEq)]
pub enum Planned {
    Bash { command: String },
    Tool { tool: String, input: Value },
}

/// A command as the slot wrote it: `mcp__<server>__<tool> {json}` is a
/// tool call, anything else a Bash command.
pub fn parse_command(s: &str) -> Result<Planned, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("the command is empty".into());
    }
    if let Some((first, rest)) = s.split_once(char::is_whitespace) {
        if first.starts_with("mcp__") {
            if let Ok(input @ Value::Object(_)) = serde_json::from_str::<Value>(rest.trim()) {
                return Ok(Planned::Tool {
                    tool: first.to_string(),
                    input,
                });
            }
        }
    }
    Ok(Planned::Bash {
        command: s.to_string(),
    })
}

/// Quotes `s` for a POSIX shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn fill_value(v: &Value, text: &str) -> Value {
    match v {
        Value::String(s) if s == TEXT_FILE => Value::String(text.to_string()),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill_value(x, text)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), fill_value(x, text)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn value_uses_text(v: &Value) -> bool {
    match v {
        Value::String(s) => s == TEXT_FILE,
        Value::Array(a) => a.iter().any(value_uses_text),
        Value::Object(o) => o.values().any(value_uses_text),
        _ => false,
    }
}

impl Planned {
    /// With `{text_file}` filled in: the quoted `path` in a Bash command,
    /// `text` in a tool input.
    pub fn fill(&self, path: &Path, text: &str) -> Planned {
        match self {
            Planned::Bash { command } => Planned::Bash {
                command: command.replace(TEXT_FILE, &shell_quote(&path.to_string_lossy())),
            },
            Planned::Tool { tool, input } => Planned::Tool {
                tool: tool.clone(),
                input: fill_value(input, text),
            },
        }
    }

    /// True when it takes the approved text.
    pub fn uses_text(&self) -> bool {
        match self {
            Planned::Bash { command } => command.contains(TEXT_FILE),
            Planned::Tool { input, .. } => value_uses_text(input),
        }
    }
}

/// `<state>/slots/S3/outward.json`: the patterns the slot's hook reads, so
/// it can tell an outward call apart while the daemon is down.
pub fn slot_file(state_dir: &Path, slot: SlotId) -> PathBuf {
    state_dir
        .join("slots")
        .join(slot_name(slot))
        .join("outward.json")
}

pub fn write_slot_file(state_dir: &Path, slot: SlotId, list: &[String]) -> io::Result<()> {
    let path = slot_file(state_dir, slot);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(list).map_err(io::Error::other)?;
    std::fs::write(path, text)
}

/// A missing or unreadable file gives an empty `Outward`: a slot started
/// before outward actions existed behaves as it did.
pub fn read_slot_file(state_dir: &Path, slot: SlotId) -> Outward {
    std::fs::read_to_string(slot_file(state_dir, slot))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        .map(|list| Outward::new(&list))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults() -> Outward {
        Outward::new(&DEFAULT_OUTWARD.map(String::from))
    }

    fn cwd() -> PathBuf {
        PathBuf::from("/w/demo-api")
    }

    #[test]
    fn defaults_match_the_writes_and_not_the_reads() {
        let o = defaults();
        assert_eq!(
            o.bash_hits(
                "acli jira workitem comment create --key DEMO-12 --body-file x",
                &cwd()
            )
            .len(),
            1
        );
        for write in [
            "acli jira workitem edit --key DEMO-12 --summary s",
            "acli jira workitem assign --key DEMO-12 --assignee alex",
            "acli jira workitem comment update --key DEMO-12 --id 5 --body-file x",
            "acli jira workitem comment delete --key DEMO-12 --id 5",
            "bb pr approve 4",
            "bb pr decline 4",
        ] {
            assert_eq!(o.bash_hits(write, &cwd()).len(), 1, "{write}");
        }
        for read in [
            "acli jira workitem view DEMO-12",
            "acli jira workitem search --jql 'project = DEMO'",
            "bb pr list",
        ] {
            assert!(o.bash_hits(read, &cwd()).is_empty(), "{read}");
        }
    }

    #[test]
    fn bb_spellings_and_global_flags_still_hit() {
        // #257, #258: the long subcommand, --repo or --repository, and
        // global flags before the subcommand are the same action.
        let o = defaults();
        for write in [
            "bb pullrequest create --title t",
            "bb pr create --repo ws/demo-api --source b",
            "bb pr create --repository ws/demo-api --source b",
            "bb --workspace ws --repository demo-api pr create --source b",
            "bb --workspace=ws pullrequest create --source b",
            "bb pr update 7 --draft=false --add-reviewer alex",
            "bb pullrequest update 7 --title t",
            "bb -p work pr merge 7",
        ] {
            assert_eq!(o.bash_hits(write, &cwd()).len(), 1, "{write}");
        }
        for read in [
            "bb pullrequest list",
            "bb --workspace ws pr list",
            "bb pr view 7",
        ] {
            assert!(o.bash_hits(read, &cwd()).is_empty(), "{read}");
        }
    }

    #[test]
    fn bb_help_is_a_read() {
        // #257: help on a write subcommand sends nothing.
        let o = defaults();
        for read in [
            "bb pr create --help",
            "bb pullrequest update -h",
            "bb --help pr merge",
        ] {
            assert!(o.bash_hits(read, &cwd()).is_empty(), "{read}");
        }
        // A --help that could be another flag's value still counts.
        for write in [
            "bb pr create --title --help",
            "bb pr create --title t --help",
        ] {
            assert_eq!(o.bash_hits(write, &cwd()).len(), 1, "{write}");
        }
    }

    #[test]
    fn a_pattern_in_the_long_spelling_matches_the_short_one() {
        let o = Outward::new(&["Bash(bb pullrequest merge*)".to_string()]);
        assert_eq!(o.bash_hits("bb pr merge 7", &cwd()).len(), 1);
        assert_eq!(
            o.bash_hits("bb --repo r pullrequest merge 7", &cwd()).len(),
            1
        );
    }

    #[test]
    fn same_bb_action_ignores_flag_order_only() {
        let approved = "bb pr create --source b --workspace ws --repository demo-api --title t";
        for same in [
            "bb --workspace ws --repository demo-api pr create --source b --title t",
            "bb pullrequest create --repository=demo-api --workspace ws --title t --source b",
        ] {
            assert!(same_bb_action(approved, same), "{same}");
        }
        for other in [
            "bb pr create --source b --workspace ws --repository other --title t",
            "bb pr create --source b --workspace ws --repository demo-api --title t --draft",
            "bb pr create --source b --workspace ws --title t",
            "bb pr merge --source b --workspace ws --repository demo-api --title t",
            "acli pr create --source b --workspace ws --repository demo-api --title t",
        ] {
            assert!(!same_bb_action(approved, other), "{other}");
        }
        assert!(!same_bb_action("bb pr merge 7", "bb pr merge 8"));
        assert!(!same_bb_action("bb pr merge 7 8", "bb pr merge 8 7"));
    }

    #[test]
    fn a_chained_command_hits_its_segment() {
        assert_eq!(
            defaults().bash_hits("cd demo-api && bb pr create --title t", &cwd()),
            ["bb pr create --title t"]
        );
    }

    #[test]
    fn only_outward_and_cd_allows_nothing_else() {
        let o = defaults();
        assert!(o.only_outward_and_cd("bb pr merge 4", &cwd()));
        assert!(o.only_outward_and_cd("cd demo-api && bb pr merge 4", &cwd()));
        for line in [
            "bb pr merge 4 && rm -rf demo",
            "bb pr merge 4 > out.txt",
            "cd demo-api",
            "cd `pwd` && bb pr merge 4",
            "",
        ] {
            assert!(!o.only_outward_and_cd(line, &cwd()), "{line}");
        }
    }

    #[test]
    fn a_quoted_command_word_still_hits() {
        assert_eq!(defaults().bash_hits("'bb' pr merge 4", &cwd()).len(), 1);
    }

    #[test]
    fn tool_globs_match_whole_names() {
        let o = defaults();
        assert!(o.tool_matches("mcp__claude_ai_slack__slack_send_message"));
        assert!(o.tool_matches("mcp__claude_ai_slack__slack_schedule_message"));
        assert!(!o.tool_matches("mcp__claude_ai_slack__slack_read_channel"));
        // A draft is not sent.
        assert!(!o.tool_matches("mcp__claude_ai_slack__slack_send_message_draft"));
        assert!(!o.tool_matches("Bash"));
    }

    #[test]
    fn hook_matcher_is_a_regex_of_the_tool_globs() {
        assert_eq!(
            defaults().hook_matcher().as_deref(),
            Some("mcp__.*slack.*__slack_send_message|mcp__.*slack.*__slack_schedule_message")
        );
        assert_eq!(
            Outward::new(&["Bash(bb pr merge*)".to_string()]).hook_matcher(),
            None
        );
    }

    #[test]
    fn patterns_parse_like_claude_codes_rules() {
        assert_eq!(
            Pattern::parse("Bash(bb pr merge:*)"),
            Some(Pattern::Bash {
                prefix: "bb pr merge".into(),
                exact: false
            })
        );
        assert_eq!(
            Pattern::parse("Bash(bb pr merge 4)"),
            Some(Pattern::Bash {
                prefix: "bb pr merge 4".into(),
                exact: true
            })
        );
        assert_eq!(Pattern::parse("Bash(*)"), None);
        assert_eq!(Pattern::parse("Edit(/x)"), None);
        assert_eq!(Pattern::parse("Write"), None);
        let exact = Outward::new(&["Bash(bb pr merge 4)".to_string()]);
        assert_eq!(exact.bash_hits("bb pr merge 4", &cwd()).len(), 1);
        assert!(exact.bash_hits("bb pr merge 45", &cwd()).is_empty());
    }

    #[test]
    fn parse_command_tells_bash_from_a_tool() {
        assert_eq!(
            parse_command(
                r#"mcp__x__slack_send_message {"channel_id":"C1","message":"{text_file}"}"#
            ),
            Ok(Planned::Tool {
                tool: "mcp__x__slack_send_message".into(),
                input: json!({"channel_id": "C1", "message": "{text_file}"}),
            })
        );
        assert_eq!(
            parse_command(" bb pr merge 12 "),
            Ok(Planned::Bash {
                command: "bb pr merge 12".into()
            })
        );
        assert_eq!(
            parse_command("mcp__x {bad"),
            Ok(Planned::Bash {
                command: "mcp__x {bad".into()
            })
        );
        assert!(parse_command("  ").is_err());
    }

    #[test]
    fn fill_quotes_a_path_with_a_space() {
        let planned = Planned::Bash {
            command: "acli jira workitem comment create --key DEMO-12 --body-file {text_file}"
                .into(),
        };
        assert!(planned.uses_text());
        let filled = planned.fill(
            Path::new("/h/Application Support/Overseer/approvals/7.txt"),
            "Fixed.",
        );
        let want = "acli jira workitem comment create --key DEMO-12 --body-file \
                    '/h/Application Support/Overseer/approvals/7.txt'";
        assert_eq!(
            filled,
            Planned::Bash {
                command: want.into()
            }
        );
        assert_eq!(defaults().bash_hits(want, &cwd()), [want]);
    }

    #[test]
    fn a_cat_of_the_text_file_is_one_command() {
        let planned = parse_command(
            r#"acli jira workitem comment create --key DEMO-12 --body "$(cat {text_file})""#,
        )
        .unwrap();
        let Planned::Bash { command } = planned.fill(
            Path::new("/h/Application Support/Overseer/approvals/7.txt"),
            "Fixed.",
        ) else {
            panic!("bash");
        };
        assert_eq!(segments(&command, &cwd()).len(), 1);
        assert_eq!(defaults().bash_hits(&command, &cwd()), [command.as_str()]);
    }

    #[test]
    fn fill_puts_the_text_into_a_tool_input() {
        let planned = parse_command(
            r#"mcp__x__slack_send_message {"channel_id":"C1","message":"{text_file}"}"#,
        )
        .unwrap();
        assert!(planned.uses_text());
        let Planned::Tool { input, .. } = planned.fill(Path::new("/p"), "Fixed.") else {
            panic!("a tool");
        };
        assert_eq!(input, json!({"channel_id": "C1", "message": "Fixed."}));
        assert!(!parse_command("bb pr merge 4").unwrap().uses_text());
    }

    #[test]
    fn slot_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_slot_file(dir.path(), 3).is_empty());
        write_slot_file(dir.path(), 3, &DEFAULT_OUTWARD.map(String::from)).unwrap();
        assert!(slot_file(dir.path(), 3).ends_with("slots/S3/outward.json"));
        let o = read_slot_file(dir.path(), 3);
        assert_eq!(o.bash_hits("bb pr create x", &cwd()).len(), 1);
        assert!(o.tool_matches("mcp__demo_slack__slack_send_message"));
        assert!(read_slot_file(dir.path(), 4).is_empty());
    }
}
