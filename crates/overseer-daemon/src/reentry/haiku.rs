//! A two-line summary of a waiting slot, written by Haiku through `claude -p`.
//!
//! The summary is a convenience on the re-entry card. Whatever goes wrong
//! (no `claude`, a failure, a timeout) leaves the card as it was.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use overseer_proto::msg::{ConvEntry, ConvKind, Prompt, PromptInfo, PromptShown, Question};
use overseer_proto::{Event, ReentryCard, SlotId, Stamped};
use tokio::sync::broadcast;

use super::ReentryService;
use crate::brain::run_program;
use crate::env::{for_session, BaseEnv};
use crate::launch::find_on_path;
use crate::work::store::unix_now;

/// What the model is told it is doing.
const PROMPT: &str = include_str!("haiku_prompt.md");

/// How long `claude -p` gets.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Turns of the conversation given to the model.
const TURNS: usize = 6;

/// Characters of one turn, and of one line of the summary, kept.
const TURN_CHARS: usize = 800;
const LINE_CHARS: usize = 200;

const ARGS: [&str; 12] = [
    "-p",
    "--model",
    "claude-haiku-5-5",
    "--tools",
    "",
    "--strict-mcp-config",
    "--setting-sources",
    "",
    "--no-session-persistence",
    "--safe-mode",
    "--output-format",
    "text",
];

/// Runs `claude -p` with Haiku, no tools and no settings.
pub struct HaikuRunner {
    pub program: PathBuf,
    pub limit: Duration,
    /// Where it runs: the daemon's data directory, so that no project's
    /// files or `CLAUDE.md` are read.
    pub cwd: PathBuf,
}

impl HaikuRunner {
    /// The two lines Haiku wrote for `input`, with `env` as its environment.
    /// `None` when it failed, timed out or wrote nothing.
    pub async fn summarise(&self, input: &str, env: &[(OsString, OsString)]) -> Option<String> {
        let args: Vec<String> = ARGS.iter().map(|a| (*a).to_string()).collect();
        match run_program(
            &self.program,
            &args,
            &self.cwd,
            self.limit,
            Some(input.to_string()),
            Some(env),
        )
        .await
        {
            Ok(out) if out.code == 0 => clip_two_lines(&out.stdout),
            Ok(out) => {
                // Since Claude Code 2.1.314, `claude -p` exits 1 on a lost
                // transcript write, a full disk, a failed start and an
                // auto-mode refusal: say which in the daemon log.
                tracing::warn!("haiku summary: {}", failure(out.code, &out.stderr));
                None
            }
            Err(e) => {
                tracing::warn!("haiku summary failed: {e}");
                None
            }
        }
    }
}

/// Longest stderr kept in the daemon log's line for a failed summary.
const STDERR_CHARS: usize = 300;

/// Why a summary run failed, for the daemon log: the exit code and what it
/// wrote to stderr, as one line.
fn failure(code: i32, stderr: &str) -> String {
    let said = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    if said.is_empty() {
        format!("exited with code {code}, nothing on stderr")
    } else {
        format!("exited with code {code}: {}", cut(&said, STDERR_CHARS))
    }
}

/// The first two non-empty lines of `out`, trimmed, without long dashes
/// and cut to 200 characters. `None` when nothing is left.
pub fn clip_two_lines(out: &str) -> Option<String> {
    let lines: Vec<String> = out
        .lines()
        .map(|l| plain_dashes(l.trim()))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .take(2)
        .map(|l| cut(&l, LINE_CHARS))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `line` with its em and en dashes (U+2014, U+2013) replaced: one between
/// two word characters with no space around it, like a range `10\u{2013}12`,
/// becomes `-`; any other, with the spaces around it, becomes `, `.
fn plain_dashes(line: &str) -> String {
    const LONG: [char; 2] = ['\u{2014}', '\u{2013}'];
    if !line.contains(LONG) {
        return line.to_string();
    }
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < chars.len() {
        if !LONG.contains(&chars[i]) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let joined = i > 0
            && chars[i - 1].is_alphanumeric()
            && chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
        if joined {
            out.push('-');
            i += 1;
            continue;
        }
        // A run of dashes and the spaces around it is one break.
        while out.ends_with(' ') {
            out.pop();
        }
        while i < chars.len() && (LONG.contains(&chars[i]) || chars[i] == ' ') {
            i += 1;
        }
        // Nothing before or after it: the break just goes.
        if !out.is_empty() && i < chars.len() {
            if !out.ends_with([',', '.', ';', ':', '!', '?']) {
                out.push(',');
            }
            out.push(' ');
        }
    }
    out
}

/// `text` cut to `max` characters.
fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The questions of `prompt` when it is an `AskUserQuestion` call.
fn questions(prompt: Option<&Prompt>) -> Option<&[Question]> {
    match &prompt?.info {
        PromptShown::Known(PromptInfo::Question { questions }) => Some(questions),
        _ => None,
    }
}

/// What the model is given: the instructions, the card's facts, the
/// question the session is waiting on, if any, and the last six turns of
/// the conversation.
pub fn haiku_input(card: &ReentryCard, turns: &[ConvEntry], prompt: Option<&Prompt>) -> String {
    let mut out = String::from(PROMPT.trim_end());
    out.push_str("\n\nFiles edited:\n");
    if card.edited.is_empty() {
        out.push_str("- none\n");
    }
    for path in &card.edited {
        out.push_str(&format!("- {path}\n"));
    }
    out.push_str("\nCommands run, newest last:\n");
    if card.ran.is_empty() {
        out.push_str("- none\n");
    }
    for c in &card.ran {
        out.push_str(&format!("- {}\n", c.line));
    }
    if !card.remarks.is_empty() {
        out.push_str("\nSide agents said, newest last:\n");
        for r in &card.remarks {
            out.push_str(&format!("- {}: {}\n", r.agent, r.text));
        }
    }
    if let Some(r) = &card.self_report {
        out.push_str(&format!("\nThe session's own report:\n{}\n", r.text));
    }
    if let Some(qs) = questions(prompt).filter(|qs| !qs.is_empty()) {
        out.push_str("\nThe session is waiting on your answer to:\n");
        for q in qs {
            out.push_str(&format!("- {}", cut(q.question.trim(), TURN_CHARS)));
            if !q.options.is_empty() {
                out.push_str(&format!(" ({})", q.options.join(" / ")));
            }
            out.push('\n');
        }
    }
    let said: Vec<(&str, &str)> = turns
        .iter()
        .filter_map(|t| match &t.kind {
            ConvKind::User { text } => Some(("Engineer", text.as_str())),
            ConvKind::Answer { text } => Some(("Engineer answered", text.as_str())),
            ConvKind::Assistant { text } => Some(("Session", text.as_str())),
            _ => None,
        })
        .collect();
    out.push_str("\nLast turns, oldest first:\n");
    if said.is_empty() {
        out.push_str("- none\n");
    }
    for (who, text) in &said[said.len().saturating_sub(TURNS)..] {
        out.push_str(&format!("{who}: {}\n", cut(text.trim(), TURN_CHARS)));
    }
    out
}

/// The slots with a run going, so that no slot has two.
#[derive(Clone, Default)]
pub struct Inflight(Arc<Mutex<HashSet<SlotId>>>);

/// A slot's place in [`Inflight`], given back on drop.
pub struct Running {
    set: Inflight,
    slot: SlotId,
}

impl Inflight {
    /// A place for `slot`, or `None` when it already has one.
    pub fn start(&self, slot: SlotId) -> Option<Running> {
        self.0.lock().unwrap().insert(slot).then(|| Running {
            set: self.clone(),
            slot,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.set.0.lock().unwrap().remove(&self.slot);
    }
}

/// What the server can tell of a slot.
pub struct Look {
    /// Its card; `None` when there is nothing to show.
    pub card: Option<ReentryCard>,
    /// It needs you: its activity says so or a prompt is open.
    pub waiting: bool,
    /// When its session started; `None` without one.
    pub start: Option<i64>,
    /// The prompt it is waiting on, if any.
    pub prompt: Option<Prompt>,
}

type Looker = Box<dyn Fn(SlotId) -> Look + Send + Sync>;
type Turns = Box<dyn Fn(SlotId) -> Vec<ConvEntry> + Send + Sync>;

/// Decides when a slot gets a summary, runs it and stores the result.
pub struct HaikuService {
    enabled: bool,
    reentry: Arc<ReentryService>,
    look: Looker,
    turns: Turns,
    env: BaseEnv,
    cwd: PathBuf,
    limit: Duration,
    inflight: Inflight,
    /// The (slot, session start) pairs whose failure was already logged.
    logged: Mutex<HashSet<(SlotId, i64)>>,
    /// Per slot, the session start and start time of its last failed run:
    /// no new run until a fact is newer than that attempt.
    failed: Mutex<HashMap<SlotId, (i64, i64)>>,
    /// Per slot, the id of the question its last run was given: a new
    /// question makes the summary out of date though no fact is newer.
    asked: Mutex<HashMap<SlotId, String>>,
}

impl HaikuService {
    pub fn new(
        enabled: bool,
        reentry: Arc<ReentryService>,
        env: BaseEnv,
        cwd: &Path,
        look: Looker,
        turns: Turns,
    ) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            reentry,
            look,
            turns,
            env,
            cwd: cwd.to_path_buf(),
            limit: LIMIT,
            inflight: Inflight::default(),
            logged: Mutex::new(HashSet::new()),
            failed: Mutex::new(HashMap::new()),
            asked: Mutex::new(HashMap::new()),
        })
    }

    /// Starts a summary for `slot` when it is waiting on you, has a card and
    /// has no summary of this run that is newer than its newest fact. Does
    /// nothing while a run for the slot is going. Needs a Tokio runtime.
    pub fn maybe_run(self: &Arc<Self>, slot: SlotId) {
        if !self.enabled {
            return;
        }
        let look = (self.look)(slot);
        let (Some(card), Some(start), true) = (look.card, look.start, look.waiting) else {
            return;
        };
        // An open question the last run was not given.
        let question = look
            .prompt
            .as_ref()
            .filter(|p| questions(Some(p)).is_some())
            .map(|p| p.id.clone());
        let new_question = question
            .as_ref()
            .is_some_and(|id| self.asked.lock().unwrap().get(&slot) != Some(id));
        let out_of_date = new_question
            || match self.reentry.haiku(slot).filter(|h| h.at >= start) {
                None => true,
                Some(h) => self.reentry.last_fact_at(slot).is_some_and(|f| f > h.at),
            };
        if !out_of_date {
            return;
        }
        let newest = self.reentry.last_fact_at(slot);
        let failed = self.failed.lock().unwrap().get(&slot).copied();
        if let Some((_, tried)) = failed.filter(|(s, _)| *s == start) {
            if !new_question && !newest.is_some_and(|f| f > tried) {
                return;
            }
        }
        let Some(place) = self.inflight.start(slot) else {
            return;
        };
        if let Some(id) = question {
            self.asked.lock().unwrap().insert(slot, id);
        }
        let this = self.clone();
        // Stamped with the start, so a fact that lands while Haiku works
        // makes the summary out of date.
        let at = unix_now();
        let input = haiku_input(&card, &(self.turns)(slot), look.prompt.as_ref());
        tokio::spawn(async move {
            this.run(slot, start, at, input).await;
            drop(place);
        });
    }

    async fn run(&self, slot: SlotId, start: i64, at: i64, input: String) {
        let mut env = self.env.clone();
        env.wait().await;
        let vars = for_session(&env.get());
        let Some(program) = find_on_path(&vars, "claude") else {
            self.log_once(slot, start, "claude is not on the login PATH");
            self.give_up(slot, start, at);
            return;
        };
        let runner = HaikuRunner {
            program,
            limit: self.limit,
            cwd: self.cwd.clone(),
        };
        let Some(text) = runner.summarise(&input, &vars).await else {
            self.log_once(slot, start, "claude gave no summary");
            self.give_up(slot, start, at);
            return;
        };
        // The session may have restarted while Haiku worked: its text is
        // then of a run that is over.
        if (self.look)(slot).start != Some(start) {
            return;
        }
        self.reentry.set_haiku(slot, Stamped { text, at });
        if let Some(card) = (self.look)(slot).card {
            self.reentry.announce(card);
        }
    }

    /// A run failed: the card shows no summary rather than one older than
    /// the facts, and the slot is not tried again before a newer fact.
    fn give_up(&self, slot: SlotId, start: i64, at: i64) {
        if (self.look)(slot).start != Some(start) {
            return;
        }
        self.failed.lock().unwrap().insert(slot, (start, at));
        if self.reentry.clear_haiku(slot) {
            if let Some(card) = (self.look)(slot).card {
                self.reentry.announce(card);
            }
        }
    }

    fn log_once(&self, slot: SlotId, start: i64, why: &str) {
        if self.logged.lock().unwrap().insert((slot, start)) {
            tracing::info!("no re-entry summary for slot {slot}: {why}");
        }
    }

    /// Follows the events: a slot whose activity becomes `NeedsYou`, or that
    /// raises a prompt, gets a summary.
    pub fn watch(self: &Arc<Self>, mut events: broadcast::Receiver<Event>) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut needs_you: HashSet<SlotId> = HashSet::new();
            let mut prompts: std::collections::HashMap<SlotId, String> = Default::default();
            loop {
                match events.recv().await {
                    Ok(Event::SlotChanged(info)) => {
                        let now = info
                            .activity
                            .is_some_and(|a| a.kind == overseer_proto::ActivityKind::NeedsYou);
                        if now && needs_you.insert(info.id) {
                            this.maybe_run(info.id);
                        } else if !now {
                            needs_you.remove(&info.id);
                        }
                    }
                    Ok(Event::ConversationChanged(view)) => match view.prompt {
                        Some(p) => {
                            if prompts.insert(view.slot, p.id.clone()) != Some(p.id) {
                                this.maybe_run(view.slot);
                            }
                        }
                        None => {
                            prompts.remove(&view.slot);
                        }
                    },
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::Ledger;
    use crate::locks::targets::default_patterns;
    use overseer_proto::msg::{PromptInfo, PromptShown, Question};
    use overseer_proto::{HookEvent, HookKind, RanCommand, SelfReport};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    /// A fake `claude` in `dir` running `body`.
    fn fake(dir: &Path, body: &str) -> PathBuf {
        let file = dir.join("claude");
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file
    }

    fn runner(program: PathBuf, limit: Duration, cwd: &Path) -> HaikuRunner {
        HaikuRunner {
            program,
            limit,
            cwd: cwd.to_path_buf(),
        }
    }

    fn path_env(dir: &Path) -> Vec<(OsString, OsString)> {
        vec![(OsString::from("PATH"), dir.as_os_str().to_os_string())]
    }

    fn card() -> ReentryCard {
        ReentryCard {
            slot: 3,
            since: 0,
            edited: vec!["charts/demo-api/values-uat.yaml".into()],
            ran: vec![RanCommand {
                line: "cargo test -p demo".into(),
                envs: vec![],
                write: false,
            }],
            touched: vec![],
            applied: vec![],
            remarks: vec![],
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
            self_report: Some(SelfReport {
                text: "uat values done".into(),
                at: 5,
                stale: 0,
                stale_commands: 0,
            }),
            haiku: None,
        }
    }

    fn asking(id: &str) -> Prompt {
        Prompt {
            id: id.into(),
            subagent: false,
            info: PromptShown::Known(PromptInfo::Question {
                questions: vec![Question {
                    header: "Old file".into(),
                    question: "Keep or delete values-old.yaml?".into(),
                    options: vec!["Keep".into(), "Delete".into()],
                    multi: false,
                }],
            }),
        }
    }

    #[test]
    fn haiku_input_has_the_open_question() {
        let input = haiku_input(&card(), &[], Some(&asking("q1")));
        assert!(
            input.contains(
                "waiting on your answer to:\n- Keep or delete values-old.yaml? (Keep / Delete)"
            ),
            "{input}"
        );
        let none = haiku_input(&card(), &[], None);
        assert!(!none.contains("waiting on your answer"));
        // A permission prompt is not a question.
        let perm = Prompt {
            id: "p1".into(),
            subagent: false,
            info: PromptShown::Known(PromptInfo::Permission {
                tool: "Bash".into(),
                summary: "ls".into(),
                plan: None,
            }),
        };
        assert!(!haiku_input(&card(), &[], Some(&perm)).contains("waiting on your answer"));
    }

    fn turn(at: i64, kind: ConvKind) -> ConvEntry {
        ConvEntry { at, kind }
    }

    #[tokio::test]
    async fn summarise_reads_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake(
            dir.path(),
            "/bin/cat >/dev/null\nprintf 'Edited uat values.\\nWants a review.\\n'",
        );
        let r = runner(program, Duration::from_secs(5), dir.path());
        assert_eq!(
            r.summarise("input", &path_env(dir.path())).await.as_deref(),
            Some("Edited uat values.\nWants a review.")
        );
    }

    #[tokio::test]
    async fn summarise_gets_the_input_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake(dir.path(), "/bin/cat");
        let r = runner(program, Duration::from_secs(5), dir.path());
        assert_eq!(
            r.summarise("the facts", &path_env(dir.path()))
                .await
                .as_deref(),
            Some("the facts")
        );
    }

    #[tokio::test]
    async fn summarise_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake(dir.path(), "/bin/sleep 5");
        let r = runner(program, Duration::from_millis(200), dir.path());
        let t = Instant::now();
        assert_eq!(r.summarise("x", &path_env(dir.path())).await, None);
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_failure_names_the_exit_code_and_stderr() {
        assert_eq!(
            failure(1, "Error: could not write the transcript\n  disk full\n"),
            "exited with code 1: Error: could not write the transcript disk full"
        );
        assert_eq!(failure(1, " \n"), "exited with code 1, nothing on stderr");
        let long = failure(2, &"x".repeat(1000));
        assert!(long.starts_with("exited with code 2: xxx"));
        assert!(long.chars().count() < 400, "{}", long.len());
    }

    #[tokio::test]
    async fn summarise_gives_nothing_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake(dir.path(), "echo partial; exit 1");
        let r = runner(program, Duration::from_secs(5), dir.path());
        assert_eq!(r.summarise("x", &path_env(dir.path())).await, None);
        let gone = runner(
            dir.path().join("missing"),
            Duration::from_secs(5),
            dir.path(),
        );
        assert_eq!(gone.summarise("x", &[]).await, None);
    }

    #[tokio::test]
    async fn summarise_passes_no_tools() {
        let dir = tempfile::tempdir().unwrap();
        // Only two lines of output are kept, so the script writes its
        // arguments to a file.
        let log = dir.path().join("args");
        let program = fake(
            dir.path(),
            &format!(
                "for a in \"$@\"; do echo \"[$a]\"; done > {}\necho ok",
                log.display()
            ),
        );
        let r = runner(program, Duration::from_secs(5), dir.path());
        assert_eq!(
            r.summarise("x", &path_env(dir.path())).await.as_deref(),
            Some("ok")
        );
        let args = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = args.lines().collect();
        let tools = lines.iter().position(|l| *l == "[--tools]").unwrap();
        assert_eq!(lines[tools + 1], "[]", "an empty tool list");
        assert!(lines.contains(&"[claude-haiku-5-5]"));
        assert!(lines.contains(&"[--no-session-persistence]"));
        assert!(lines.contains(&"[--safe-mode]"));
    }

    #[test]
    fn clip_two_lines_cuts() {
        assert_eq!(
            clip_two_lines("  one \n\n two\nthree\nfour\n").as_deref(),
            Some("one\ntwo")
        );
        assert_eq!(clip_two_lines(" \n\t\n"), None);
        assert_eq!(clip_two_lines(""), None);
        let long = "x".repeat(300);
        assert_eq!(clip_two_lines(&long).unwrap().chars().count(), 200);
    }

    #[test]
    fn clip_two_lines_drops_long_dashes() {
        let em = '\u{2014}';
        let en = '\u{2013}';
        assert_eq!(
            clip_two_lines(&format!(
                "Synced demo-api {em} waits for you\nEdited a.rs{em}b.rs"
            )),
            Some("Synced demo-api, waits for you\nEdited a.rs-b.rs".into())
        );
        assert_eq!(
            clip_two_lines(&format!("Pods 10{en}12 ready {en} check UAT")).as_deref(),
            Some("Pods 10-12 ready, check UAT")
        );
        assert_eq!(
            clip_two_lines(&format!("{em} Done.{em}")).as_deref(),
            Some("Done.")
        );
        assert_eq!(
            clip_two_lines(&format!("Done, {em} next")).as_deref(),
            Some("Done, next")
        );
        assert_eq!(clip_two_lines(&format!(" {em} ")), None);
        let out = clip_two_lines(&format!("a {em}{en} b")).unwrap();
        assert!(!out.contains([em, en]), "{out}");
        assert_eq!(out, "a, b");
    }

    #[test]
    fn haiku_input_has_facts_and_last_six_turns() {
        let turns: Vec<ConvEntry> = (0..8)
            .map(|i| {
                turn(
                    i,
                    if i % 2 == 0 {
                        ConvKind::User {
                            text: format!("question {i}"),
                        }
                    } else {
                        ConvKind::Assistant {
                            text: format!("answer {i}"),
                        }
                    },
                )
            })
            .chain([turn(
                9,
                ConvKind::Tool {
                    name: "Bash".into(),
                    summary: "tool noise".into(),
                },
            )])
            .collect();
        let input = haiku_input(&card(), &turns, None);
        assert!(input.contains("summarising an engineer's coding session"));
        assert!(input.contains("charts/demo-api/values-uat.yaml"));
        assert!(input.contains("cargo test -p demo"));
        assert!(input.contains("uat values done"));
        assert!(!input.contains("question 0") && !input.contains("answer 1"));
        assert!(input.contains("Engineer: question 2"));
        assert!(input.contains("Session: answer 7"));
        assert!(!input.contains("tool noise"));
    }

    #[test]
    fn one_run_per_slot() {
        let inflight = Inflight::default();
        let first = inflight.start(3).expect("first run");
        assert!(inflight.start(3).is_none(), "a second run is refused");
        assert!(inflight.start(4).is_some(), "another slot is free");
        drop(first);
        assert!(inflight.start(3).is_some(), "free again once it ends");
    }

    fn service(
        dir: &Path,
        enabled: bool,
        start: Arc<Mutex<i64>>,
        waiting: bool,
    ) -> (
        Arc<HaikuService>,
        Arc<ReentryService>,
        broadcast::Receiver<Event>,
    ) {
        service_asking(dir, enabled, start, waiting, Arc::default())
    }

    fn service_asking(
        dir: &Path,
        enabled: bool,
        start: Arc<Mutex<i64>>,
        waiting: bool,
        prompt: Arc<Mutex<Option<Prompt>>>,
    ) -> (
        Arc<HaikuService>,
        Arc<ReentryService>,
        broadcast::Receiver<Event>,
    ) {
        let (tx, rx) = broadcast::channel(8);
        let reentry =
            ReentryService::new(Arc::new(Ledger::in_memory()), tx, default_patterns().into());
        let for_look = reentry.clone();
        let look: Looker = Box::new(move |slot| {
            let start = *start.lock().unwrap();
            Look {
                card: for_look.card(slot, Some(start), None),
                waiting,
                start: Some(start),
                prompt: prompt.lock().unwrap().clone(),
            }
        });
        let svc = HaikuService::new(
            enabled,
            reentry.clone(),
            BaseEnv::ready(path_env(dir)),
            dir,
            look,
            Box::new(|_| Vec::new()),
        );
        (svc, reentry, rx)
    }

    fn hook_edit(path: &str) -> HookEvent {
        HookEvent {
            slot: 3,
            event: HookKind::PostToolUse,
            session_id: None,
            tool: Some("Edit".into()),
            detail: Some(path.into()),
            notification: None,
            tool_use_id: None,
            notification_type: None,
            run: None,
            agent_id: None,
            transcript_path: None,
            agent_type: None,
            remark: None,
            agent_transcript: None,
            interrupt_source: None,
            start_source: None,
            reason: None,
            prompt: None,
            last_words: None,
        }
    }

    async fn settled(svc: &HaikuService) {
        for _ in 0..200 {
            if svc.inflight.0.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the run did not end");
    }

    #[tokio::test]
    async fn a_run_stores_the_summary_and_announces_the_card() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), "/bin/cat >/dev/null\necho 'Edited a.rs.'");
        let now = unix_now();
        let (svc, reentry, mut rx) =
            service(dir.path(), true, Arc::new(Mutex::new(now - 100)), true);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        svc.maybe_run(3);
        svc.maybe_run(3); // in flight: refused, not a second run
        settled(&svc).await;
        let stored = reentry.haiku(3).expect("stored");
        assert_eq!(stored.text, "Edited a.rs.");
        let Ok(Event::ReentryChanged(card)) = rx.try_recv() else {
            panic!("no card announced");
        };
        assert_eq!(card.haiku.unwrap().text, "Edited a.rs.");
        // Up to date: nothing runs again until a newer fact comes.
        svc.maybe_run(3);
        assert!(svc.inflight.0.lock().unwrap().is_empty());
        reentry.record(&hook_edit("/w/demo/b.rs"), stored.at + 5);
        svc.maybe_run(3);
        assert!(
            !svc.inflight.0.lock().unwrap().is_empty(),
            "out of date: runs"
        );
        settled(&svc).await;
    }

    #[tokio::test]
    async fn a_new_question_makes_the_summary_out_of_date() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        fake(
            dir.path(),
            &format!("/bin/cat > {}\necho 'Waits on you.'", seen.display()),
        );
        let now = unix_now();
        let prompt: Arc<Mutex<Option<Prompt>>> = Arc::default();
        let (svc, reentry, _rx) = service_asking(
            dir.path(),
            true,
            Arc::new(Mutex::new(now - 100)),
            true,
            prompt.clone(),
        );
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        svc.maybe_run(3);
        settled(&svc).await;
        assert!(reentry.haiku(3).is_some());
        // The question opens after the summary: it runs again and sees it.
        *prompt.lock().unwrap() = Some(asking("q1"));
        svc.maybe_run(3);
        assert!(
            !svc.inflight.0.lock().unwrap().is_empty(),
            "a new question runs"
        );
        settled(&svc).await;
        let input = std::fs::read_to_string(&seen).unwrap();
        assert!(input.contains("Keep or delete values-old.yaml?"), "{input}");
        // The same question again: up to date.
        svc.maybe_run(3);
        assert!(
            svc.inflight.0.lock().unwrap().is_empty(),
            "same question: no run"
        );
        // A permission prompt is not a question and does not rerun it.
        *prompt.lock().unwrap() = Some(Prompt {
            id: "p1".into(),
            subagent: false,
            info: PromptShown::Known(PromptInfo::Permission {
                tool: "Bash".into(),
                summary: "ls".into(),
                plan: None,
            }),
        });
        svc.maybe_run(3);
        assert!(
            svc.inflight.0.lock().unwrap().is_empty(),
            "permission: no run"
        );
    }

    #[tokio::test]
    async fn nothing_runs_when_off_or_not_waiting_or_without_claude() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), "echo 'text'");
        let now = unix_now();
        let start = Arc::new(Mutex::new(now - 100));
        let (off, reentry, _rx) = service(dir.path(), false, start.clone(), true);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        off.maybe_run(3);
        assert!(off.inflight.0.lock().unwrap().is_empty());
        let (busy, reentry, _rx) = service(dir.path(), true, start.clone(), false);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        busy.maybe_run(3);
        assert!(busy.inflight.0.lock().unwrap().is_empty());
        // No claude on the PATH: skipped without a summary.
        let empty = tempfile::tempdir().unwrap();
        let (none, reentry, _rx) = service(empty.path(), true, start, true);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        none.maybe_run(3);
        settled(&none).await;
        assert_eq!(reentry.haiku(3), None);
    }

    #[tokio::test]
    async fn a_summary_of_a_run_that_restarted_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        fake(
            dir.path(),
            "/bin/cat >/dev/null\n/bin/sleep 0.3\necho 'old run'",
        );
        let now = unix_now();
        let start = Arc::new(Mutex::new(now - 100));
        let (svc, reentry, _rx) = service(dir.path(), true, start.clone(), true);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        svc.maybe_run(3);
        *start.lock().unwrap() = now - 10; // the session restarted
        settled(&svc).await;
        assert_eq!(reentry.haiku(3), None);
    }

    #[tokio::test]
    async fn a_failed_rerun_clears_the_old_summary_and_waits_for_a_newer_fact() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        // Succeeds the first time, fails every time after.
        fake(
            dir.path(),
            &format!(
                "/bin/cat >/dev/null\necho x >> {c}\nif [ \"$(/usr/bin/wc -l < {c})\" -gt 1 ]; then exit 1; fi\necho 'First.'",
                c = count.display()
            ),
        );
        let now = unix_now();
        let (svc, reentry, mut rx) =
            service(dir.path(), true, Arc::new(Mutex::new(now - 100)), true);
        reentry.record(&hook_edit("/w/demo/a.rs"), now - 50);
        svc.maybe_run(3);
        settled(&svc).await;
        let first = reentry.haiku(3).expect("first summary");
        let _ = rx.try_recv();
        // A newer fact: the rerun fails, so no stale line stays.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        reentry.record(&hook_edit("/w/demo/b.rs"), unix_now());
        assert!(unix_now() > first.at);
        svc.maybe_run(3);
        settled(&svc).await;
        assert_eq!(reentry.haiku(3), None);
        let Ok(Event::ReentryChanged(card)) = rx.try_recv() else {
            panic!("no card announced");
        };
        assert_eq!(card.haiku, None);
        // Asking again without a newer fact does not start claude again.
        for _ in 0..3 {
            svc.maybe_run(3);
        }
        settled(&svc).await;
        let runs = std::fs::read_to_string(&count).unwrap().lines().count();
        assert_eq!(runs, 2);
        // A fact newer than the failed attempt allows another try.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        reentry.record(&hook_edit("/w/demo/c.rs"), unix_now());
        svc.maybe_run(3);
        settled(&svc).await;
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 3);
    }
}
