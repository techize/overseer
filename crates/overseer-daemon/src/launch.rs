//! What it takes to start `claude` the way Overseer wants: generated
//! per-slot settings (the hooks), a role prompt and a session id.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use overseer_proto::msg::{slot_name, SlotId};

use crate::outward::{write_slot_file, Outward};

/// Compiled-in defaults, written to `<state>/roles/` on first use so
/// the user can edit the copies. S0 uses the coordinator role, S1 to S6 the
/// worker role, and kickoff.md is the first prompt S0 starts with.
const WORKER_ROLE: &str = include_str!("roles/worker.md");
const COORDINATOR_ROLE: &str = include_str!("roles/coordinator.md");
/// What `{brain_rules}` expands to while the notes writer is on.
const BRAIN_RULES_WORKER: &str = include_str!("roles/brain_worker.md");
const BRAIN_RULES_COORDINATOR: &str = include_str!("roles/brain_coordinator.md");
const KICKOFF: &str = include_str!("roles/kickoff.md");
/// The prompt built from a slot's assigned work items.
pub const ASSIGNMENT: &str = include_str!("roles/assignment.md");
/// The brief for a ticket dropped onto a free slot from the board.
pub const START: &str = include_str!("roles/start.md");
/// The ten kickoff steps every ticket runs before work on the fix (#244),
/// added to the start and assignment briefs.
pub const KICKOFF_STEPS: &str = include_str!("roles/kickoff_steps.md");
/// Added to every role when the Teamwork Graph CLI is on the session's PATH
/// and the `twg` setting is on. Not a file in `<state>/roles/`: it is added
/// after the role is filled in, so edited roles get it too.
const TWG_NOTE: &str = include_str!("roles/twg.md");

/// Stable hashes (FNV-1a 64 over the text with trailing whitespace removed)
/// of role files Overseer shipped before and since replaced. A file on disk
/// that matches one was never edited and is upgraded in place.
const PREVIOUS_COORDINATOR: &[u64] = &[
    0x79c8ca136fcc4cb5,
    0x2053126dcf7ec248,
    0xfb1eff022d50a360,
    0x4baeb879ce73cf13,
    0x7ddaa223f4bdd1f6,
    0xf98858507513ed2d,
    0x551d58f77936ffa0, // phase 4
    0xbbd3513e7aa77734, // phase 5
    0x44b728f090b64d9f, // before the user's name was a placeholder
    0x7757a9a9bae5e1c2, // before S0 read tickets in full
    0x017e86523e0bd37f, // before S0 answered first (#244)
];
const PREVIOUS_WORKER: &[u64] = &[
    0x215de771dfd84eb4,
    0xbd3ab0020d4d25b1,
    0xe8deae3b8fe65917,
    0x751ce33e657e6c1f, // phase 5
    0xaba64201957d69d7, // before the user's name was a placeholder
    0x906c2b3901ce9b53, // before workers could message S0
    0x97d8166a334cb45c, // before workers reported doing/next ahead of a question (2026-11-30)
    0xa42447895b9553b8, // before the doing/next report named the `text` field (#148)
    0x1ae8217e8ade3aae, // before workers were told not to use SendMessage (#220)
    0x6dba49324799623a, // before workers asked for approval through the board (#224)
    0x32145655420ff331, // before outward actions (#242)
    0x27f62894771120ce, // before S0 answered first (#244)
];
const PREVIOUS_KICKOFF: &[u64] = &[
    0x05db44420ef92039, // phase 5
];
const PREVIOUS_ASSIGNMENT: &[u64] = &[
    0x7563493817edf95a, // phase 5
    0x4f54f33f72ec31cf, // before the notes folder wording
    0x54b2a6cd3ab94451, // before the kickoff steps (#244)
];
const PREVIOUS_START: &[u64] = &[
    0x42edd4ec92e61d76, // before the kickoff steps (#244)
];

fn text_hash(text: &str) -> u64 {
    text.trim_end().bytes().fold(0xcbf29ce484222325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// Makes `roles/<name>` usable and returns its path. A missing file is
/// created with `default` (create_new, so two racing starts cannot clobber
/// each other). A file equal to `default` or to a `previous` default was not
/// edited: it is replaced by `default` through a temp file and a rename. An
/// edited file is kept and `default` is written beside it as `<name>.new`.
fn ensure_template(
    roles: &Path,
    name: &str,
    default: &str,
    previous: &[u64],
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(roles)?;
    let path = roles.join(name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut f) => {
            io::Write::write_all(&mut f, default.as_bytes())?;
            return Ok(path);
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let Ok(on_disk) = std::fs::read(&path) else {
        return Ok(path);
    };
    let Ok(on_disk) = String::from_utf8(on_disk) else {
        return Ok(path);
    };
    let current = text_hash(default);
    let have = text_hash(&on_disk);
    if have == current {
        return Ok(path);
    }
    // Best effort from here: the file on disk is usable either way.
    if previous.contains(&have) {
        match replace_file(&path, default) {
            Ok(()) => tracing::info!(
                "upgraded role template {} to the current default",
                path.display()
            ),
            Err(e) => tracing::warn!("cannot upgrade role template {}: {e}", path.display()),
        }
    } else {
        let new = roles.join(format!("{name}.new"));
        let up_to_date = std::fs::read_to_string(&new).is_ok_and(|t| t == default);
        if !up_to_date {
            match replace_file(&new, default) {
                Ok(()) => tracing::warn!(
                    "role template {} was edited; the current default is in {}",
                    path.display(),
                    new.display()
                ),
                Err(e) => tracing::warn!("cannot write {}: {e}", new.display()),
            }
        }
    }
    Ok(path)
}

/// Writes `text` to `path` through a temp file in the same folder.
fn replace_file(path: &Path, text: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tmp.push(format!(".tmp{}-{n}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The text S0 starts with, from `<state>/roles/kickoff.md`.
pub fn kickoff_prompt(state_dir: &Path) -> io::Result<String> {
    let path = ensure_template(
        &state_dir.join("roles"),
        "kickoff.md",
        KICKOFF,
        PREVIOUS_KICKOFF,
    )?;
    Ok(std::fs::read_to_string(path)?.trim().to_string())
}

/// The assignment template from `<state>/roles/assignment.md`.
pub fn assignment_template(state_dir: &Path) -> io::Result<String> {
    let path = ensure_template(
        &state_dir.join("roles"),
        "assignment.md",
        ASSIGNMENT,
        PREVIOUS_ASSIGNMENT,
    )?;
    std::fs::read_to_string(path)
}

/// The drop-to-start brief from `<state>/roles/start.md`.
pub fn start_template(state_dir: &Path) -> io::Result<String> {
    let path = ensure_template(&state_dir.join("roles"), "start.md", START, PREVIOUS_START)?;
    std::fs::read_to_string(path)
}

/// The kickoff steps from `<state>/roles/kickoff_steps.md`.
pub fn kickoff_steps(state_dir: &Path) -> io::Result<String> {
    let path = ensure_template(
        &state_dir.join("roles"),
        "kickoff_steps.md",
        KICKOFF_STEPS,
        &[],
    )?;
    std::fs::read_to_string(path)
}

/// The first prompt for a start. An explicit prompt wins; otherwise a fresh
/// S0 gets the kickoff. Resumes get none (the session already has its
/// history), and neither do other slots. An empty or whitespace-only prompt
/// (`--prompt ""`, an emptied kickoff.md) counts as none: claude would
/// otherwise be started with an empty positional prompt.
pub fn first_prompt(
    state_dir: &Path,
    slot: SlotId,
    start: &Start,
    explicit: Option<String>,
) -> io::Result<Option<String>> {
    let explicit = explicit.filter(|p| !p.trim().is_empty());
    if explicit.is_some() || slot != 0 || !matches!(start, Start::New(_)) {
        return Ok(explicit);
    }
    Ok(Some(kickoff_prompt(state_dir)?).filter(|p| !p.is_empty()))
}

/// The hook events Overseer listens to.
const HOOK_EVENTS: [&str; 15] = [
    "SessionStart",
    "UserPromptSubmit",
    "Notification",
    "Stop",
    "PostToolUse",
    "PostToolUseFailure",
    "PreToolUse",
    "PermissionRequest",
    "SubagentStop",
    "Interrupt",
    "PermissionDenied",
    "StopFailure",
    "Elicitation",
    "ElicitationResult",
    "PostCompact",
];

/// One matcher entry of a hook event in a slot's settings.
struct HookShape {
    matcher: Option<String>,
    /// Seconds.
    timeout: u64,
    /// True for the guard: a hook that crashes, cannot be run or times out
    /// counts as a block (Claude Code's `"onFailure": "block"`, since
    /// 2.1.295). Every other hook only observes, so it fails open.
    blocks_on_failure: bool,
}

/// The tools the `PreToolUse` guard checks: Bash and the file-writing tools.
pub const GUARDED_TOOLS: &str = "Bash|Edit|Write|MultiEdit|NotebookEdit";

/// The guard's matcher for `slot`: [`GUARDED_TOOLS`], and for a worker the
/// MCP tools among its outward actions too (#242), so they fail closed as
/// well. S0 is never checked for outward actions.
fn guard_matcher(slot: SlotId, outward: &Outward) -> String {
    match outward.hook_matcher() {
        Some(tools) if slot != 0 => format!("{GUARDED_TOOLS}|{tools}"),
        _ => GUARDED_TOOLS.to_string(),
    }
}

/// The matcher entries of each hook. `PreToolUse` is the lock, 2ndBrain
/// write and outward action check (`guard`, its matcher), which may take up
/// to 1 s, so it gets more room, and it is the only hook whose failure
/// blocks. `AskUserQuestion` is only reported, so it has an entry of its
/// own that fails open. The `PermissionRequest` hook answers for approved
/// outward actions within its own 1 s budget.
fn hook_shapes(event: &str, guard: &str) -> Vec<HookShape> {
    let observe = |matcher: Option<&str>, timeout| HookShape {
        matcher: matcher.map(String::from),
        timeout,
        blocks_on_failure: false,
    };
    match event {
        "PostToolUse" | "PostToolUseFailure" | "PermissionRequest" | "PermissionDenied" => {
            vec![observe(Some("*"), 2)]
        }
        "PreToolUse" => vec![
            HookShape {
                matcher: Some(guard.to_string()),
                timeout: 5,
                blocks_on_failure: true,
            },
            observe(Some("AskUserQuestion"), 5),
        ],
        _ => vec![observe(None, 2)],
    }
}

/// The Overseer MCP tools a session may use without being asked.
const ALLOWED_TOOLS: [&str; 19] = [
    "mcp__overseer__claim_target",
    "mcp__overseer__release_target",
    "mcp__overseer__notify_session",
    "mcp__overseer__drop_relay",
    "mcp__overseer__list_targets",
    "mcp__overseer__commit_2ndbrain",
    "mcp__overseer__append_journal",
    "mcp__overseer__edit_shared_file",
    "mcp__overseer__update_current_session",
    "mcp__overseer__sync_2ndbrain",
    "mcp__overseer__restore_2ndbrain_file",
    "mcp__overseer__get_board",
    "mcp__overseer__get_work_items",
    "mcp__overseer__get_item_detail",
    "mcp__overseer__propose_plan",
    "mcp__overseer__request_status",
    "mcp__overseer__report_progress",
    "mcp__overseer__set_board_summary",
    "mcp__overseer__request_approval",
];

/// Files generated for one slot's start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchFiles {
    pub settings: PathBuf,
    pub role: PathBuf,
    /// The MCP config naming `overseer mcp` for this slot.
    pub mcp: PathBuf,
    /// Folders outside the working folder the session may still edit,
    /// passed as `--add-dir` (#185).
    pub add_dirs: Vec<PathBuf>,
}

/// How the session id is given to claude.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// A fresh session with this (uuid) id.
    New(String),
    /// Continue the session with this id.
    Resume(String),
}

/// Claude's folder of saved conversations: `$CLAUDE_CONFIG_DIR/projects`,
/// else `$HOME/.claude/projects`, read from the slots' environment.
pub fn claude_projects_dir(env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let var = |name: &str| {
        env.iter()
            .find(|(k, v)| k == name && !v.is_empty())
            .map(|(_, v)| PathBuf::from(v))
    };
    var("CLAUDE_CONFIG_DIR")
        .or_else(|| var("HOME").map(|h| h.join(".claude")))
        .map(|d| d.join("projects"))
}

/// True when a project folder under `projects` holds `<session_id>.jsonl`.
/// Claude writes it only once the session has a message, so a slot started
/// and never used has none, and `--resume` on it exits at once with "No
/// conversation found". The folder name is Claude's encoding of the working
/// directory, so every folder is checked rather than guessing the encoding.
pub fn has_transcript(projects: &Path, session_id: &str) -> bool {
    let file = format!("{session_id}.jsonl");
    std::fs::read_dir(projects)
        .is_ok_and(|dirs| dirs.flatten().any(|d| d.path().join(&file).is_file()))
}

/// True when the command is Claude Code (basename of `argv[0]` is `claude`).
/// Anything else is run as given, with no flags and no files.
pub fn is_claude(argv: &[String]) -> bool {
    argv.first()
        .and_then(|a| Path::new(a).file_name())
        .is_some_and(|n| n == "claude")
}

/// Quotes `s` for a POSIX shell, since the hook command is run through one
/// and the binary path can contain spaces (Application Support).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// How often Claude Code re-runs the status line when nothing changed.
const STATUS_LINE_EVERY_SECS: u64 = 30;

/// True when `slot` is a worker held to its working folder.
fn kept_in_worktree(slot: SlotId, guard: &Guardrails) -> bool {
    slot != 0 && guard.keep_in_worktree
}

fn settings_json(
    overseer_bin: &Path,
    guard: &Guardrails,
    slot: SlotId,
    outward: &Outward,
) -> String {
    let bin = shell_quote(&overseer_bin.to_string_lossy());
    let guard_tools = guard_matcher(slot, outward);
    let mut hooks = serde_json::Map::new();
    for event in HOOK_EVENTS {
        let entries: Vec<serde_json::Value> = hook_shapes(event, &guard_tools)
            .into_iter()
            .map(|shape| {
                let mut hook = serde_json::json!({
                    "type": "command",
                    "command": format!("{bin} hook {event}"),
                    "timeout": shape.timeout,
                });
                if shape.blocks_on_failure {
                    hook["onFailure"] = "block".into();
                }
                let mut entry = serde_json::Map::new();
                if let Some(m) = shape.matcher {
                    entry.insert("matcher".into(), m.into());
                }
                entry.insert("hooks".into(), serde_json::json!([hook]));
                serde_json::Value::Object(entry)
            })
            .collect();
        hooks.insert(event.into(), entries.into());
    }
    let mut settings = serde_json::json!({
        "hooks": hooks,
        "permissions": { "allow": ALLOWED_TOOLS },
        // The card's context, cost, model and rate limits (#182). Claude
        // Code runs it on each change, at most every 300 ms, and the
        // interval keeps it going while the session waits.
        "statusLine": {
            "type": "command",
            "command": format!("{bin} statusline"),
            "refreshInterval": STATUS_LINE_EVERY_SECS,
        },
        // Since Claude Code 2.1.332 a message from another session can be
        // held behind a Deny / Deliver dialog that Overseer cannot see or
        // answer, which stalls the slot, so no slot holds them. S0 takes
        // them (#176). A worker refuses them: its messages come through the
        // courier, whose rules stop workers starting conversations with each
        // other (#220).
        "crossSessionInbound": if slot == 0 { "accept" } else { "refuse" },
    });
    if kept_in_worktree(slot, guard) {
        settings["permissions"]["blockWritesOutsideWorkingDirectories"] = true.into();
    }
    // A worker's sandbox prompts are its own, not inherited from your
    // settings, so an unattended worker does not ask on every command.
    if slot != 0 && guard.unattended {
        settings["permissions"]["denyInsteadOfPrompting"] = true.into();
    }
    if slot != 0 {
        if guard.sandbox {
            settings["sandbox"]["enabled"] = true.into();
        }
        settings["sandbox"]["autoAllowBashIfSandboxed"] = guard.sandbox_auto_allow.into();
    }
    if guard.keep_transcripts_days > 0 {
        settings["cleanupPeriodDays"] = guard.keep_transcripts_days.into();
    }
    let mut env = serde_json::Map::new();
    if guard.retry_watchdog {
        env.insert("CLAUDE_CODE_RETRY_WATCHDOG".into(), "1".into());
        if guard.retry_max_wait_mins > 0 {
            let ms = guard.retry_max_wait_mins.saturating_mul(60_000);
            env.insert(
                "CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS".into(),
                ms.to_string().into(),
            );
        }
    }
    if !env.is_empty() {
        settings["env"] = env.into();
    }
    serde_json::to_string_pretty(&settings).expect("settings serialise")
}

/// The slot's MCP config: `overseer mcp` over stdio, told its slot.
fn mcp_json(overseer_bin: &Path, slot: SlotId) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "overseer": {
                "type": "stdio",
                "command": overseer_bin.to_string_lossy(),
                "args": ["mcp"],
                "env": { "OVERSEER_SLOT": slot_name(slot) },
            }
        }
    }))
    .expect("mcp config serialises")
}

/// The folders and name a role names, from the daemon's config: `{user}` is
/// the person at the keyboard, `{brain}` is the
/// notes folder S0 works in and reads the journal from, `{beads}` where
/// it runs `bd`. The rest is the 2ndBrain writer's: whether it is on (so
/// `{brain_rules}` has content), the session note template and the
/// `CURRENT_SESSION.md` path the rules name.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleDirs {
    pub brain: PathBuf,
    pub beads: PathBuf,
    pub brain_writer: bool,
    pub current_session: PathBuf,
    /// What `{user}` expands to. Never empty: use `Config::user`.
    pub user: String,
    /// Add the Teamwork Graph note. The daemon sets this from the `twg`
    /// setting; the slot manager keeps it only when `twg` is on the
    /// session's PATH ([`twg_on_path`]).
    pub twg: bool,
    /// Claude Code settings Overseer adds to every slot (#185).
    pub guardrails: Guardrails,
    /// The outward actions (#242), written into each worker's slot folder
    /// for its hook.
    pub outward_actions: Vec<String>,
}

/// Claude Code settings written into every slot's settings file (#185).
/// The default writes none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Guardrails {
    /// `cleanupPeriodDays`; 0 writes none.
    pub keep_transcripts_days: u64,
    /// Sets `CLAUDE_CODE_RETRY_WATCHDOG=1`.
    pub retry_watchdog: bool,
    /// `CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS`, in minutes; 0 writes none.
    pub retry_max_wait_mins: u64,
    /// Worker slots get `permissions.blockWritesOutsideWorkingDirectories`.
    pub keep_in_worktree: bool,
    /// Worker slots get `sandbox.enabled: true`.
    pub sandbox: bool,
    /// Every worker slot gets `sandbox.autoAllowBashIfSandboxed` set to this.
    pub sandbox_auto_allow: bool,
    /// Worker slots get `permissions.denyInsteadOfPrompting: true`.
    pub unattended: bool,
}

impl Guardrails {
    /// With the retention raised to `user_days`, your own Claude settings'
    /// `cleanupPeriodDays`, when that is longer. A slot's settings win over
    /// yours and its cleanup sweep removes every project's old transcripts,
    /// not only its own, so a shorter value would delete yours.
    pub fn keeping_at_least(self, user_days: Option<u64>) -> Self {
        Guardrails {
            keep_transcripts_days: match self.keep_transcripts_days {
                0 => 0,
                days => days.max(user_days.unwrap_or(0)),
            },
            ..self
        }
    }
}

/// `cleanupPeriodDays` from your own Claude settings (`settings.json` in
/// `CLAUDE_CONFIG_DIR`, else `~/.claude`), if it sets one.
/// The text of the user's own Claude `settings.json`, beside `projects`.
pub fn user_settings_text(env: &[(OsString, OsString)]) -> Option<String> {
    let projects = claude_projects_dir(env)?;
    std::fs::read_to_string(projects.parent()?.join("settings.json")).ok()
}

pub fn user_cleanup_days(env: &[(OsString, OsString)]) -> Option<u64> {
    let text = user_settings_text(env)?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("cleanupPeriodDays")?.as_u64()
}

impl Default for RoleDirs {
    /// As the config defaults name them, unexpanded.
    fn default() -> Self {
        RoleDirs {
            brain: PathBuf::from("~/Repos/2ndBrain"),
            beads: PathBuf::from("~/Repos/2ndBrain"),
            brain_writer: false,
            current_session: PathBuf::from("~/.claude/CURRENT_SESSION.md"),
            user: "you".into(),
            twg: false,
            guardrails: Guardrails::default(),
            outward_actions: crate::outward::DEFAULT_OUTWARD.map(String::from).to_vec(),
        }
    }
}

/// The executable file `name` in one of the PATH folders of `vars`, the
/// first one found.
pub fn find_on_path(vars: &[(OsString, OsString)], name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let (_, path) = vars.iter().rev().find(|(k, _)| k == "PATH")?;
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|file| {
            std::fs::metadata(file)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// True when `twg` is an executable file in one of the PATH folders of the
/// environment a session starts with. Overseer never runs it.
pub fn twg_on_path(vars: &[(OsString, OsString)]) -> bool {
    find_on_path(vars, "twg").is_some()
}

/// True when the writer is on but the role text has no `{brain_rules}`: an
/// edited file from before the placeholder existed.
fn lacks_brain_rules(template: &str, writer_on: bool) -> bool {
    writer_on && !template.contains("{brain_rules}")
}

/// Writes `slots/S<n>/settings.json`, `mcp.json` and `role.md` under
/// `state_dir`, replacing them on every start. The role is copied from
/// `roles/coordinator.md` for S0 and `roles/worker.md` otherwise (created from the compiled-in default if missing;
/// an unedited older default is upgraded, an edited file is kept) with `{slot}`, `{label}`, `{overseer}`,
/// `{brain}`, `{beads}`, `{user}`, `{session_note}` (`note`, vault-relative),
/// `{session_transcript}` (`transcript`, vault-relative) and `{current_session}` filled in,
/// and `{brain_rules}` expanded when the 2ndBrain writer is on. With
/// `dirs.twg` the Teamwork Graph note goes on the end.
pub fn write_slot_files(
    state_dir: &Path,
    slot: SlotId,
    label: &str,
    overseer_bin: &Path,
    dirs: &RoleDirs,
    note: Option<&str>,
    transcript: Option<&str>,
) -> io::Result<LaunchFiles> {
    let roles = state_dir.join("roles");
    // All defaults are written so the user finds every file to edit.
    let worker = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER)?;
    let coordinator = ensure_template(
        &roles,
        "coordinator.md",
        COORDINATOR_ROLE,
        PREVIOUS_COORDINATOR,
    )?;
    ensure_template(&roles, "kickoff.md", KICKOFF, PREVIOUS_KICKOFF)?;
    ensure_template(&roles, "assignment.md", ASSIGNMENT, PREVIOUS_ASSIGNMENT)?;
    ensure_template(&roles, "start.md", START, PREVIOUS_START)?;
    ensure_template(&roles, "kickoff_steps.md", KICKOFF_STEPS, &[])?;
    let template_path = if slot == 0 { coordinator } else { worker };
    let template = std::fs::read_to_string(&template_path)?;
    if lacks_brain_rules(&template, dirs.brain_writer) {
        let which = if slot == 0 {
            "coordinator.md"
        } else {
            "worker.md"
        };
        tracing::warn!(
            "role {which} is edited and has no {{brain_rules}}: add it, see {which}.new"
        );
    }
    // `{brain_rules}` goes first: its text holds more placeholders. Off, it
    // leaves nothing behind, not even its line break.
    let template = if dirs.brain_writer {
        let rules = if slot == 0 {
            BRAIN_RULES_COORDINATOR
        } else {
            BRAIN_RULES_WORKER
        };
        template.replace("{brain_rules}", &format!("\n{}", rules.trim_end()))
    } else if template.contains("\n{brain_rules}") {
        template.replace("\n{brain_rules}", "")
    } else {
        template.replace("{brain_rules}", "")
    };
    // The session note is the ledger's, vault-relative. With none, its line
    // is left out rather than naming a path the hook would not treat as the
    // slot's note.
    let template = match note {
        Some(rel) => template.replace(
            "{session_note}",
            &Path::new(&dirs.brain).join(rel).to_string_lossy(),
        ),
        None => template
            .split_inclusive('\n')
            .filter(|l| !l.contains("{session_note}"))
            .collect(),
    };
    // So is the transcript Overseer saves when the session ends.
    let template = match transcript {
        Some(rel) => template.replace(
            "{session_transcript}",
            &Path::new(&dirs.brain).join(rel).to_string_lossy(),
        ),
        None => template
            .split_inclusive('\n')
            .filter(|l| !l.contains("{session_transcript}"))
            .collect(),
    };
    let user = match dirs.user.trim() {
        "" => "you",
        name => name,
    };
    // The label goes in last so braces inside it are not expanded again.
    let role_text = template
        .replace("{current_session}", &dirs.current_session.to_string_lossy())
        .replace("{slot}", &slot_name(slot))
        .replace("{overseer}", &overseer_bin.to_string_lossy())
        .replace("{brain}", &dirs.brain.to_string_lossy())
        .replace("{beads}", &dirs.beads.to_string_lossy())
        .replace("{user}", user)
        .replace("{label}", label);
    let role_text = if dirs.twg {
        format!("{}\n\n{}\n", role_text.trim_end(), TWG_NOTE.trim_end())
    } else {
        role_text
    };

    let dir = state_dir.join("slots").join(slot_name(slot));
    std::fs::create_dir_all(&dir)?;
    let files = LaunchFiles {
        settings: dir.join("settings.json"),
        role: dir.join("role.md"),
        mcp: dir.join("mcp.json"),
        // A worker held to its worktree still writes its session note and
        // ticket folders in the notes folder with its file tools.
        add_dirs: if kept_in_worktree(slot, &dirs.guardrails) && dirs.brain_writer {
            vec![dirs.brain.clone()]
        } else {
            Vec::new()
        },
    };
    // A worker's outward actions are checked; S0's never are (#242).
    let outward_list: &[String] = if slot == 0 {
        &[]
    } else {
        &dirs.outward_actions
    };
    write_slot_file(state_dir, slot, outward_list)?;
    let outward = Outward::new(outward_list);
    std::fs::write(
        &files.settings,
        settings_json(overseer_bin, &dirs.guardrails, slot, &outward),
    )?;
    std::fs::write(&files.mcp, mcp_json(overseer_bin, slot))?;
    std::fs::write(&files.role, role_text)?;
    Ok(files)
}

/// Whether a command already picks Claude's permission mode, so a slot
/// started with its own mode keeps it.
fn chooses_mode(base: &[String]) -> bool {
    base.iter().any(|a| {
        a == "--permission-mode"
            || a.starts_with("--permission-mode=")
            || a == "--dangerously-skip-permissions"
    })
}

/// `base` plus Overseer's flags. Each value is its own argument, so a label
/// with spaces needs no quoting. A first prompt goes last, as the positional
/// argument, on a fresh start only: it is passed at launch because text typed
/// before Claude's input box is ready can be lost. `permission_mode` becomes
/// `--permission-mode` unless it is empty or `base` already chooses a mode.
pub fn claude_argv(
    base: &[String],
    slot: SlotId,
    label: &str,
    files: &LaunchFiles,
    start: Start,
    permission_mode: &str,
    prompt: Option<&str>,
) -> Vec<String> {
    let mut argv = base.to_vec();
    let fresh = matches!(start, Start::New(_));
    match start {
        Start::New(id) => argv.extend(["--session-id".into(), id]),
        Start::Resume(id) => argv.extend(["--resume".into(), id]),
    }
    argv.extend([
        "--name".into(),
        format!("{} {label}", slot_name(slot))
            .trim_end()
            .to_string(),
        "--settings".into(),
        files.settings.to_string_lossy().into_owned(),
        "--mcp-config".into(),
        files.mcp.to_string_lossy().into_owned(),
        "--append-system-prompt-file".into(),
        files.role.to_string_lossy().into_owned(),
    ]);
    for dir in &files.add_dirs {
        argv.extend(["--add-dir".into(), dir.to_string_lossy().into_owned()]);
    }
    if !permission_mode.is_empty() && !chooses_mode(base) {
        argv.extend(["--permission-mode".into(), permission_mode.to_string()]);
    }
    if let (true, Some(p)) = (fresh, prompt) {
        // "--" so a prompt starting with "-" is not parsed as a flag.
        argv.push("--".into());
        argv.push(p.to_string());
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_dir_prefers_claude_config_dir() {
        let home = vec![(OsString::from("HOME"), OsString::from("/Users/j"))];
        assert_eq!(
            claude_projects_dir(&home),
            Some(PathBuf::from("/Users/j/.claude/projects"))
        );
        let mut both = home.clone();
        both.push(("CLAUDE_CONFIG_DIR".into(), "/cfg".into()));
        assert_eq!(
            claude_projects_dir(&both),
            Some(PathBuf::from("/cfg/projects"))
        );
        assert_eq!(claude_projects_dir(&[]), None);
    }

    #[test]
    fn transcript_is_found_in_any_project_folder() {
        let projects = temp("transcript").join("projects");
        assert!(!has_transcript(&projects, "abc"), "missing folder");
        std::fs::create_dir_all(projects.join("-Users-j-repo")).unwrap();
        assert!(!has_transcript(&projects, "abc"));
        std::fs::write(projects.join("-Users-j-repo").join("abc.jsonl"), "{}").unwrap();
        assert!(has_transcript(&projects, "abc"));
        assert!(!has_transcript(&projects, "ab"));
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn files() -> LaunchFiles {
        LaunchFiles {
            settings: "/st/slots/S2/settings.json".into(),
            role: "/st/slots/S2/role.md".into(),
            mcp: "/st/slots/S2/mcp.json".into(),
            add_dirs: Vec::new(),
        }
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ovl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_claude_gets_flags() {
        assert!(!is_claude(&s(&["/bin/sh"])));
        assert!(is_claude(&s(&["/opt/homebrew/bin/claude", "--model", "x"])));
        assert!(is_claude(&s(&["claude"])));
        assert!(!is_claude(&[]));
        let base = s(&["/opt/homebrew/bin/claude", "--model", "x"]);
        let argv = claude_argv(
            &base,
            2,
            "api",
            &files(),
            Start::New("uuid-1".into()),
            "",
            None,
        );
        assert_eq!(&argv[..3], &base[..]);
        assert_eq!(
            &argv[3..],
            &s(&[
                "--session-id",
                "uuid-1",
                "--name",
                "S2 api",
                "--settings",
                "/st/slots/S2/settings.json",
                "--mcp-config",
                "/st/slots/S2/mcp.json",
                "--append-system-prompt-file",
                "/st/slots/S2/role.md",
            ])[..]
        );
    }

    fn mode_after(argv: &[String]) -> Option<&str> {
        let i = argv.iter().position(|a| a == "--permission-mode")?;
        argv.get(i + 1).map(String::as_str)
    }

    #[test]
    fn permission_mode_is_passed_on_start_and_resume() {
        let base = s(&["claude"]);
        for start in [Start::New("u".into()), Start::Resume("u".into())] {
            let argv = claude_argv(&base, 1, "api", &files(), start, "default", None);
            assert_eq!(mode_after(&argv), Some("default"), "{argv:?}");
        }
        let argv = claude_argv(
            &base,
            1,
            "api",
            &files(),
            Start::New("u".into()),
            "plan",
            Some("go"),
        );
        assert_eq!(mode_after(&argv), Some("plan"));
        // The prompt stays the last argument, after "--".
        assert_eq!(&argv[argv.len() - 2..], &s(&["--", "go"])[..]);
    }

    #[test]
    fn empty_permission_mode_passes_no_flag() {
        let argv = claude_argv(
            &s(&["claude"]),
            1,
            "",
            &files(),
            Start::New("u".into()),
            "",
            None,
        );
        assert!(!argv.iter().any(|a| a.starts_with("--permission-mode")));
    }

    #[test]
    fn a_command_with_its_own_mode_keeps_it() {
        for base in [
            s(&["claude", "--permission-mode", "acceptEdits"]),
            s(&["claude", "--permission-mode=acceptEdits"]),
            s(&["claude", "--dangerously-skip-permissions"]),
        ] {
            let argv = claude_argv(
                &base,
                1,
                "",
                &files(),
                Start::New("u".into()),
                "default",
                None,
            );
            assert_eq!(
                argv.iter()
                    .filter(|a| a.starts_with("--permission-mode"))
                    .count(),
                usize::from(base.iter().any(|a| a.starts_with("--permission-mode"))),
                "{argv:?}"
            );
            assert_ne!(mode_after(&argv), Some("default"), "{argv:?}");
        }
    }

    #[test]
    fn resume_uses_resume_not_session_id() {
        let argv = claude_argv(
            &s(&["claude"]),
            2,
            "api",
            &files(),
            Start::Resume("uuid-9".into()),
            "",
            None,
        );
        assert!(!argv.contains(&"--session-id".to_string()));
        let i = argv.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(argv[i + 1], "uuid-9");
    }

    fn json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn guardrails_go_into_the_slot_settings() {
        let dir = temp("guardrails");
        let dirs = RoleDirs {
            guardrails: Guardrails {
                keep_transcripts_days: 3650,
                retry_watchdog: true,
                retry_max_wait_mins: 30,
                keep_in_worktree: false,
                ..Guardrails::default()
            },
            ..RoleDirs::default()
        };
        let f = write_slot_files(&dir, 2, "api", Path::new("/o"), &dirs, None, None).unwrap();
        let v = json(&f.settings);
        assert_eq!(v["cleanupPeriodDays"], 3650);
        assert_eq!(v["env"]["CLAUDE_CODE_RETRY_WATCHDOG"], "1");
        assert_eq!(
            v["env"]["CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS"],
            "1800000"
        );
        // No limit: the watchdog alone.
        let dirs = RoleDirs {
            guardrails: Guardrails {
                retry_max_wait_mins: 0,
                ..dirs.guardrails
            },
            ..dirs
        };
        let f = write_slot_files(&dir, 2, "api", Path::new("/o"), &dirs, None, None).unwrap();
        let v = json(&f.settings);
        assert_eq!(v["env"]["CLAUDE_CODE_RETRY_WATCHDOG"], "1");
        assert!(v["env"]
            .get("CLAUDE_CODE_RETRY_WATCHDOG_MAX_WAIT_MS")
            .is_none());
        // All off: none of them, and no env at all.
        let f = write_slot_files(
            &dir,
            2,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let v = json(&f.settings);
        assert!(v.get("cleanupPeriodDays").is_none());
        assert!(v.get("env").is_none());
    }

    #[test]
    fn workers_kept_in_their_worktree_may_still_edit_the_notes_folder() {
        let dir = temp("keep-in-worktree");
        let dirs = RoleDirs {
            brain: PathBuf::from("/notes"),
            brain_writer: true,
            guardrails: Guardrails {
                keep_in_worktree: true,
                ..Guardrails::default()
            },
            ..RoleDirs::default()
        };
        let block = |v: &serde_json::Value| {
            v["permissions"]["blockWritesOutsideWorkingDirectories"] == true
        };
        let f = write_slot_files(&dir, 3, "api", Path::new("/o"), &dirs, None, None).unwrap();
        assert!(block(&json(&f.settings)));
        assert_eq!(f.add_dirs, [PathBuf::from("/notes")]);
        let argv = claude_argv(
            &["claude".into()],
            3,
            "api",
            &f,
            Start::New("sid".into()),
            "",
            Some("go"),
        );
        let at = argv.iter().position(|a| a == "--add-dir").unwrap();
        assert_eq!(argv[at + 1], "/notes");
        assert!(at < argv.iter().position(|a| a == "--").unwrap());
        // The coordinator is never held.
        let f = write_slot_files(&dir, 0, "lbl", Path::new("/o"), &dirs, None, None).unwrap();
        assert!(!block(&json(&f.settings)));
        assert!(f.add_dirs.is_empty());
        // No notes writer: nothing to let through.
        let quiet = RoleDirs {
            brain_writer: false,
            ..dirs.clone()
        };
        let f = write_slot_files(&dir, 3, "api", Path::new("/o"), &quiet, None, None).unwrap();
        assert!(block(&json(&f.settings)));
        assert!(f.add_dirs.is_empty());
        // Off: no block and no extra folders.
        let f = write_slot_files(
            &dir,
            3,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert!(!block(&json(&f.settings)));
        assert!(f.add_dirs.is_empty());
    }

    #[test]
    fn workers_get_their_own_sandbox_settings() {
        let dir = temp("sandbox");
        let on = RoleDirs {
            guardrails: Guardrails {
                sandbox: true,
                sandbox_auto_allow: true,
                ..Guardrails::default()
            },
            ..RoleDirs::default()
        };
        let f = write_slot_files(&dir, 4, "api", Path::new("/o"), &on, None, None).unwrap();
        let v = json(&f.settings);
        assert_eq!(v["sandbox"]["enabled"], true);
        assert_eq!(v["sandbox"]["autoAllowBashIfSandboxed"], true);
        // Off: the sandbox is left to your settings, but its prompt is not.
        let f = write_slot_files(
            &dir,
            4,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let v = json(&f.settings);
        assert!(v["sandbox"].get("enabled").is_none());
        assert_eq!(v["sandbox"]["autoAllowBashIfSandboxed"], false);
        // The coordinator keeps your settings.
        let f = write_slot_files(&dir, 0, "lbl", Path::new("/o"), &on, None, None).unwrap();
        assert!(json(&f.settings).get("sandbox").is_none());
    }

    #[test]
    fn unattended_workers_are_denied_instead_of_asked() {
        let dir = temp("unattended");
        let on = RoleDirs {
            guardrails: Guardrails {
                unattended: true,
                ..Guardrails::default()
            },
            ..RoleDirs::default()
        };
        let deny = |slot| {
            let f = write_slot_files(&dir, slot, "api", Path::new("/o"), &on, None, None).unwrap();
            json(&f.settings)["permissions"]["denyInsteadOfPrompting"] == true
        };
        assert!(deny(5));
        assert!(!deny(0), "the coordinator still asks");
        let f = write_slot_files(
            &dir,
            5,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert!(json(&f.settings)["permissions"]
            .get("denyInsteadOfPrompting")
            .is_none());
        // Overseer's own tools stay allowed beside it.
        let f = write_slot_files(&dir, 5, "api", Path::new("/o"), &on, None, None).unwrap();
        assert!(json(&f.settings)["permissions"]["allow"].is_array());
    }

    #[test]
    fn retention_is_never_shorter_than_your_own() {
        let g = Guardrails {
            keep_transcripts_days: 3650,
            ..Guardrails::default()
        };
        assert_eq!(g.keeping_at_least(None).keep_transcripts_days, 3650);
        assert_eq!(g.keeping_at_least(Some(30)).keep_transcripts_days, 3650);
        assert_eq!(g.keeping_at_least(Some(9999)).keep_transcripts_days, 9999);
        // Off stays off: your own setting applies.
        let off = Guardrails::default();
        assert_eq!(off.keeping_at_least(Some(9999)).keep_transcripts_days, 0);
    }

    #[test]
    fn user_cleanup_days_reads_your_claude_settings() {
        let home = temp("user-cleanup");
        let claude = home.join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        let env = vec![(OsString::from("HOME"), home.clone().into_os_string())];
        assert_eq!(user_cleanup_days(&env), None, "no settings file");
        std::fs::write(claude.join("settings.json"), r#"{"model":"opus"}"#).unwrap();
        assert_eq!(user_cleanup_days(&env), None, "no key");
        std::fs::write(
            claude.join("settings.json"),
            r#"{"cleanupPeriodDays": 400}"#,
        )
        .unwrap();
        assert_eq!(user_cleanup_days(&env), Some(400));
        // CLAUDE_CONFIG_DIR wins over HOME.
        let other = temp("user-cleanup-config");
        std::fs::write(other.join("settings.json"), r#"{"cleanupPeriodDays": 90}"#).unwrap();
        let env = vec![
            (OsString::from("HOME"), home.into_os_string()),
            (OsString::from("CLAUDE_CONFIG_DIR"), other.into_os_string()),
        ];
        assert_eq!(user_cleanup_days(&env), Some(90));
    }

    #[test]
    fn settings_file_has_fifteen_hooks() {
        let dir = temp("settings");
        let bin = Path::new("/Applications/My App/overseer");
        let f = write_slot_files(&dir, 3, "api", bin, &RoleDirs::default(), None, None).unwrap();
        let v = json(&f.settings);
        let hooks = v["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), 15);
        assert!(hooks.contains_key("PostCompact"));
        assert!(hooks.contains_key("PostToolUseFailure"));
        assert!(hooks.contains_key("StopFailure"));
        assert!(hooks.contains_key("Elicitation"));
        assert!(hooks.contains_key("ElicitationResult"));
        assert!(hooks.contains_key("Interrupt"));
        assert!(hooks.contains_key("PermissionDenied"));
        let line = &v["statusLine"];
        assert_eq!(line["type"], "command");
        assert_eq!(
            line["command"],
            "'/Applications/My App/overseer' statusline"
        );
        assert_eq!(line["refreshInterval"], 30);
        for ev in HOOK_EVENTS {
            let entry = &hooks[ev][0];
            let h = &entry["hooks"][0];
            assert_eq!(h["type"], "command");
            assert_eq!(
                h["command"],
                format!("'/Applications/My App/overseer' hook {ev}")
            );
            match ev {
                "PostToolUse" | "PostToolUseFailure" | "PermissionRequest" | "PermissionDenied" => {
                    assert_eq!(entry["matcher"], "*");
                    assert_eq!(h["timeout"], 2);
                }
                "PreToolUse" => {
                    assert_eq!(
                        entry["matcher"],
                        "Bash|Edit|Write|MultiEdit|NotebookEdit|mcp__.*slack.*__slack_send_message|mcp__.*slack.*__slack_schedule_message"
                    );
                    assert_eq!(h["timeout"], 5);
                }
                _ => {
                    assert!(entry.get("matcher").is_none(), "{ev}");
                    assert_eq!(h["timeout"], 2);
                }
            }
        }
        let role = std::fs::read_to_string(&f.role).unwrap();
        assert!(role.contains("You are S3 of an Overseer team"), "{role}");
        assert!(role.contains("working on api."), "{role}");
        assert!(f.settings.ends_with("slots/S3/settings.json"));
    }

    #[test]
    fn permission_request_hook_is_registered_for_all_tools() {
        let dir = temp("permreq");
        let f = write_slot_files(
            &dir,
            1,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let entry = &json(&f.settings)["hooks"]["PermissionRequest"][0];
        assert_eq!(entry["matcher"], "*");
        assert_eq!(entry["hooks"][0]["timeout"], 2);
    }

    #[test]
    fn ask_user_question_has_a_pre_tool_use_entry_that_fails_open() {
        let dir = temp("askq");
        let f = write_slot_files(
            &dir,
            1,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let entries = json(&f.settings)["hooks"]["PreToolUse"].clone();
        let ask = entries
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["matcher"] == "AskUserQuestion")
            .expect("an AskUserQuestion entry");
        assert_eq!(ask["hooks"][0]["timeout"], 5);
        assert!(ask["hooks"][0].get("onFailure").is_none(), "{ask}");
    }

    /// Only the guard fails closed: a crashed, missing or timed-out
    /// `overseer hook PreToolUse` blocks Bash and file writes, while every
    /// hook that only observes leaves Claude Code's default, which goes on.
    #[test]
    fn only_the_guard_blocks_when_its_hook_fails() {
        let dir = temp("onfail");
        let f = write_slot_files(
            &dir,
            1,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let v = json(&f.settings);
        let mut blocking = Vec::new();
        for (event, entries) in v["hooks"].as_object().unwrap() {
            for entry in entries.as_array().unwrap() {
                for hook in entry["hooks"].as_array().unwrap() {
                    match hook.get("onFailure") {
                        None => {}
                        Some(f) => {
                            assert_eq!(f, "block", "{event}");
                            blocking.push((event.clone(), entry["matcher"].clone()));
                        }
                    }
                }
            }
        }
        assert_eq!(
            blocking,
            [(
                "PreToolUse".to_string(),
                serde_json::json!(format!(
                    "{GUARDED_TOOLS}|mcp__.*slack.*__slack_send_message|mcp__.*slack.*__slack_schedule_message"
                ))
            )]
        );
    }

    #[test]
    fn a_worker_guard_covers_the_outward_tools() {
        let dir = temp("outward-guard");
        let f = write_slot_files(
            &dir,
            3,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let guard = &json(&f.settings)["hooks"]["PreToolUse"][0];
        assert_eq!(
            guard["matcher"],
            "Bash|Edit|Write|MultiEdit|NotebookEdit|mcp__.*slack.*__slack_send_message|mcp__.*slack.*__slack_schedule_message"
        );
        assert_eq!(guard["hooks"][0]["onFailure"], "block");
        let f = write_slot_files(
            &dir,
            0,
            "coordinator",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            json(&f.settings)["hooks"]["PreToolUse"][0]["matcher"],
            GUARDED_TOOLS
        );
        // With no tool patterns a worker's guard is as before.
        let bash_only = RoleDirs {
            outward_actions: vec!["Bash(bb pr merge*)".into()],
            ..RoleDirs::default()
        };
        let f = write_slot_files(&dir, 4, "api", Path::new("/o"), &bash_only, None, None).unwrap();
        assert_eq!(
            json(&f.settings)["hooks"]["PreToolUse"][0]["matcher"],
            GUARDED_TOOLS
        );
    }

    #[test]
    fn outward_json_is_written_for_workers_only() {
        let dir = temp("outward-json");
        for slot in [0, 3] {
            write_slot_files(
                &dir,
                slot,
                "api",
                Path::new("/o"),
                &RoleDirs::default(),
                None,
                None,
            )
            .unwrap();
        }
        let worker = crate::outward::read_slot_file(&dir, 3);
        assert_eq!(worker.bash_hits("bb pr create x", Path::new("/w")).len(), 1);
        assert!(crate::outward::read_slot_file(&dir, 0).is_empty());
        assert!(
            crate::outward::slot_file(&dir, 0).exists(),
            "S0 has an empty list"
        );
    }

    #[test]
    fn post_tool_use_failure_observes_every_tool() {
        let dir = temp("ptuf");
        let f = write_slot_files(
            &dir,
            2,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let entry = &json(&f.settings)["hooks"]["PostToolUseFailure"][0];
        assert_eq!(entry["matcher"], "*");
        assert_eq!(entry["hooks"][0]["timeout"], 2);
        assert!(entry["hooks"][0].get("onFailure").is_none());
    }

    #[test]
    fn only_s0_takes_messages_from_other_sessions() {
        let dir = temp("inbound");
        let f = write_slot_files(
            &dir,
            0,
            "coordinator",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(json(&f.settings)["crossSessionInbound"], "accept");
        // A worker refuses them, never holds them behind a dialog (#220).
        let f = write_slot_files(
            &dir,
            2,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(json(&f.settings)["crossSessionInbound"], "refuse");
    }

    #[test]
    fn settings_allow_the_overseer_tools() {
        let dir = temp("allow");
        let f = write_slot_files(
            &dir,
            2,
            "api",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let v = json(&f.settings);
        assert_eq!(
            v["permissions"]["allow"],
            serde_json::json!([
                "mcp__overseer__claim_target",
                "mcp__overseer__release_target",
                "mcp__overseer__notify_session",
                "mcp__overseer__drop_relay",
                "mcp__overseer__list_targets",
                "mcp__overseer__commit_2ndbrain",
                "mcp__overseer__append_journal",
                "mcp__overseer__edit_shared_file",
                "mcp__overseer__update_current_session",
                "mcp__overseer__sync_2ndbrain",
                "mcp__overseer__restore_2ndbrain_file",
                "mcp__overseer__get_board",
                "mcp__overseer__get_work_items",
                "mcp__overseer__get_item_detail",
                "mcp__overseer__propose_plan",
                "mcp__overseer__request_status",
                "mcp__overseer__report_progress",
                "mcp__overseer__set_board_summary",
                "mcp__overseer__request_approval",
            ])
        );
    }

    #[test]
    fn mcp_file_names_the_slot() {
        let dir = temp("mcp");
        let bin = Path::new("/Applications/My App/overseer");
        let f = write_slot_files(&dir, 4, "api", bin, &RoleDirs::default(), None, None).unwrap();
        assert!(f.mcp.ends_with("slots/S4/mcp.json"));
        assert_eq!(
            json(&f.mcp),
            serde_json::json!({"mcpServers": {"overseer": {
                "type": "stdio",
                "command": "/Applications/My App/overseer",
                "args": ["mcp"],
                "env": {"OVERSEER_SLOT": "S4"},
            }}})
        );
    }

    #[test]
    fn argv_passes_mcp_config() {
        let argv = claude_argv(
            &s(&["claude"]),
            2,
            "api",
            &files(),
            Start::Resume("u".into()),
            "",
            None,
        );
        let i = argv.iter().position(|a| a == "--mcp-config").unwrap();
        assert_eq!(argv[i + 1], "/st/slots/S2/mcp.json");
        assert_eq!(argv[i - 2], "--settings");
        assert_eq!(argv.iter().filter(|a| *a == "--mcp-config").count(), 1);
    }

    #[test]
    fn edited_role_template_is_kept() {
        let dir = temp("template");
        write_slot_files(
            &dir,
            1,
            "a",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        std::fs::write(
            dir.join("roles/worker.md"),
            "mine {slot} {label} {overseer}",
        )
        .unwrap();
        let f = write_slot_files(
            &dir,
            1,
            "{slot}",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(f.role).unwrap(),
            "mine S1 {slot} /o"
        );
    }

    #[test]
    fn old_shipped_default_is_upgraded() {
        let dir = temp("upgrade");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        let old = "old shipped text\n";
        std::fs::write(roles.join("x.md"), format!("{old}\n")).unwrap();
        let prev = [text_hash(old)];
        let p = ensure_template(&roles, "x.md", "new default\n", &prev).unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "new default\n");
        assert!(!roles.join("x.md.new").exists());
    }

    #[test]
    fn edited_template_is_kept_and_new_default_written_beside_it() {
        let dir = temp("edited");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("x.md"), "mine").unwrap();
        std::fs::write(roles.join("x.md.new"), "stale").unwrap();
        let p = ensure_template(&roles, "x.md", "new default\n", &[1]).unwrap();
        assert_eq!(std::fs::read_to_string(p).unwrap(), "mine");
        assert_eq!(
            std::fs::read_to_string(roles.join("x.md.new")).unwrap(),
            "new default\n"
        );
    }

    #[test]
    fn read_only_roles_dir_with_edited_file_still_works() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("ro");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("x.md"), "mine").unwrap();
        std::fs::write(roles.join("y.md"), "old").unwrap();
        std::fs::set_permissions(&roles, std::fs::Permissions::from_mode(0o500)).unwrap();
        let edited = ensure_template(&roles, "x.md", "new\n", &[1]);
        let old = ensure_template(&roles, "y.md", "new\n", &[text_hash("old")]);
        std::fs::set_permissions(&roles, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(std::fs::read_to_string(edited.unwrap()).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(old.unwrap()).unwrap(), "old");
    }

    #[test]
    fn temp_names_are_unique() {
        let dir = temp("tmpnames");
        let p = dir.join("f");
        // Many concurrent writers of one file never trip over a shared temp.
        std::thread::scope(|sc| {
            for _ in 0..8 {
                sc.spawn(|| {
                    for _ in 0..50 {
                        replace_file(&p, "x").unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x");
    }

    #[test]
    fn current_default_is_left_alone() {
        let dir = temp("current");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("x.md"), "cur").unwrap();
        ensure_template(&roles, "x.md", "cur\n", &[]).unwrap();
        assert_eq!(std::fs::read_to_string(roles.join("x.md")).unwrap(), "cur");
        assert!(!roles.join("x.md.new").exists());
    }

    #[test]
    fn label_with_spaces_stays_one_argument() {
        let argv = claude_argv(
            &s(&["claude"]),
            1,
            "fix the login bug",
            &files(),
            Start::New("u".into()),
            "",
            None,
        );
        let i = argv.iter().position(|a| a == "--name").unwrap();
        assert_eq!(argv[i + 1], "S1 fix the login bug");
    }

    #[test]
    fn prompt_is_last_positional_on_new() {
        let argv = claude_argv(
            &s(&["claude"]),
            2,
            "api",
            &files(),
            Start::New("u".into()),
            "",
            Some("do the thing"),
        );
        assert_eq!(argv.last().unwrap(), "do the thing");
        assert_eq!(argv[argv.len() - 2], "--");
        assert_eq!(argv[argv.len() - 3], "/st/slots/S2/role.md");
    }

    #[test]
    fn dash_prompt_follows_double_dash() {
        for p in ["--help me", "- fix login"] {
            let argv = claude_argv(
                &s(&["claude"]),
                2,
                "api",
                &files(),
                Start::New("u".into()),
                "",
                Some(p),
            );
            assert_eq!(argv.last().unwrap(), p);
            assert_eq!(argv[argv.len() - 2], "--");
        }
        let argv = claude_argv(
            &s(&["claude"]),
            2,
            "api",
            &files(),
            Start::New("u".into()),
            "",
            None,
        );
        assert!(!argv.contains(&"--".to_string()));
    }

    #[test]
    fn prompt_is_dropped_on_resume() {
        let argv = claude_argv(
            &s(&["claude"]),
            2,
            "api",
            &files(),
            Start::Resume("u".into()),
            "",
            Some("do the thing"),
        );
        assert!(!argv.contains(&"do the thing".to_string()));
    }

    #[test]
    fn s0_fresh_gets_the_kickoff() {
        let dir = temp("kick");
        let p = first_prompt(&dir, 0, &Start::New("u".into()), None).unwrap();
        assert_eq!(
            p.as_deref(),
            Some("Run the start-of-day round: call get_board, read today's journal, and propose a plan with propose_plan.")
        );
        // An explicit prompt wins; other slots get none.
        let p = first_prompt(&dir, 0, &Start::New("u".into()), Some("mine".into())).unwrap();
        assert_eq!(p.as_deref(), Some("mine"));
        assert_eq!(
            first_prompt(&dir, 2, &Start::New("u".into()), None).unwrap(),
            None
        );
    }

    #[test]
    fn empty_prompts_are_none() {
        let dir = temp("empty");
        let fresh = Start::New("u".into());
        for p in ["", "  \n\t "] {
            assert_eq!(
                first_prompt(&dir, 2, &fresh, Some(p.into())).unwrap(),
                None,
                "{p:?}"
            );
            // On S0 an empty prompt counts as none given, so the kickoff runs.
            assert_eq!(
                first_prompt(&dir, 0, &fresh, Some(p.into())).unwrap(),
                Some(kickoff_prompt(&dir).unwrap()),
                "{p:?}"
            );
        }
        // An emptied kickoff.md gives no prompt rather than `-- ""`.
        std::fs::create_dir_all(dir.join("roles")).unwrap();
        std::fs::write(dir.join("roles/kickoff.md"), " \n").unwrap();
        assert_eq!(first_prompt(&dir, 0, &fresh, None).unwrap(), None);
    }

    #[test]
    fn s0_resumed_gets_no_kickoff() {
        let dir = temp("nokick");
        let p = first_prompt(&dir, 0, &Start::Resume("u".into()), None).unwrap();
        assert_eq!(p, None);
    }

    #[test]
    fn edited_template_is_not_overwritten() {
        let dir = temp("keep");
        write_slot_files(
            &dir,
            0,
            "a",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        std::fs::write(dir.join("roles/coordinator.md"), "my coordinator").unwrap();
        std::fs::write(dir.join("roles/kickoff.md"), "my kickoff").unwrap();
        let f = write_slot_files(
            &dir,
            0,
            "a",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(f.role).unwrap(), "my coordinator");
        assert_eq!(kickoff_prompt(&dir).unwrap(), "my kickoff");
    }

    #[test]
    fn slot_zero_uses_the_coordinator_and_others_the_worker() {
        let dir = temp("which");
        let o = Path::new("/Apps/overseer");
        let c = std::fs::read_to_string(
            write_slot_files(&dir, 0, "", o, &RoleDirs::default(), None, None)
                .unwrap()
                .role,
        )
        .unwrap();
        let w = std::fs::read_to_string(
            write_slot_files(&dir, 4, "x", o, &RoleDirs::default(), None, None)
                .unwrap()
                .role,
        )
        .unwrap();
        assert!(c.contains("bd ready --json"), "{c}");
        assert!(!c.contains("You are S0 of an Overseer team"), "{c}");
        assert!(w.contains("You are S4 of an Overseer team"), "{w}");
    }

    #[test]
    fn overseer_path_with_a_space_is_quoted() {
        let dir = temp("space");
        let o = Path::new("/Applications/My App/overseer");
        let f = write_slot_files(&dir, 1, "", o, &RoleDirs::default(), None, None).unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(
            role.contains("\"/Applications/My App/overseer\" ctl items"),
            "{role}"
        );
    }

    #[test]
    fn placeholders_are_filled() {
        let dir = temp("fill");
        let f = write_slot_files(
            &dir,
            1,
            "lbl",
            Path::new("/Apps/overseer"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(role.contains("\"/Apps/overseer\" ctl items"), "{role}");
        assert!(
            !role.contains("{overseer}") && !role.contains("{slot}"),
            "{role}"
        );
        assert!(!role.contains('\u{2014}'), "no em dashes");
        // The folders come from the config, never a fixed path.
        let dirs = RoleDirs {
            brain: PathBuf::from("/tmp/demo-brain"),
            beads: PathBuf::from("/tmp/demo-beads"),
            ..RoleDirs::default()
        };
        let f = write_slot_files(
            &dir,
            0,
            "lbl",
            Path::new("/Apps/overseer"),
            &dirs,
            None,
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(
            role.contains("Your working folder is /tmp/demo-brain."),
            "{role}"
        );
        assert!(
            role.contains("`bd ready --json` in /tmp/demo-beads"),
            "{role}"
        );
        assert!(
            !role.contains("2ndBrain") && !role.contains("{brain}"),
            "{role}"
        );
        assert!(role.contains("Call `notify_session`"), "{role}");
    }

    #[test]
    fn role_names_the_user() {
        let dir = temp("user");
        let dirs = RoleDirs {
            user: "Demo".into(),
            ..brain_dirs(true)
        };
        for slot in [0, 2] {
            let f = write_slot_files(&dir, slot, "x", Path::new("/o"), &dirs, Some(NOTE), None)
                .unwrap();
            let role = std::fs::read_to_string(f.role).unwrap();
            assert!(
                !role.contains("Jonathan") && !role.contains("{user}"),
                "{role}"
            );
            assert!(role.contains("Demo runs up to six"), "{role}");
        }
        // An empty name still reads as a sentence.
        let nameless = RoleDirs {
            user: String::new(),
            ..RoleDirs::default()
        };
        let f = write_slot_files(&dir, 0, "x", Path::new("/o"), &nameless, None, None).unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(role.contains("you runs up to six"), "{role}");
        let f = write_slot_files(&dir, 0, "x", Path::new("/o"), &dirs, None, None).unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(role.contains("once Demo approves"), "{role}");
        assert!(role.contains("Notes rules."), "{role}");
        assert!(
            role.contains("the notes folder at /tmp/demo-brain"),
            "{role}"
        );
        assert!(
            !role.contains("2ndBrain rules") && !role.contains("vault"),
            "{role}"
        );
        // The tool names are unchanged.
        assert!(role.contains("`commit_2ndbrain`"), "{role}");
        let f = write_slot_files(&dir, 3, "x", Path::new("/o"), &dirs, Some(NOTE), None).unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(role.contains("ask Demo."), "{role}");
    }

    const BEFORE_USER_WORKER: &str = include_str!("../tests/fixtures/roles-before-user/worker.md");
    const BEFORE_USER_COORDINATOR: &str =
        include_str!("../tests/fixtures/roles-before-user/coordinator.md");

    #[test]
    fn assignment_from_before_the_notes_wording_upgrades() {
        let old = include_str!("../tests/fixtures/roles-before-user/assignment.md");
        assert!(PREVIOUS_ASSIGNMENT.contains(&text_hash(old)));
        let dir = temp("assignold");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("assignment.md"), old).unwrap();
        write_slot_files(
            &dir,
            1,
            "x",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("assignment.md")).unwrap(),
            ASSIGNMENT
        );
    }

    #[test]
    fn roles_from_before_the_user_placeholder_upgrade() {
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_USER_WORKER)));
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(BEFORE_USER_COORDINATOR)));
        let dir = temp("beforeuser");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_USER_WORKER).unwrap();
        std::fs::write(roles.join("coordinator.md"), BEFORE_USER_COORDINATOR).unwrap();
        write_slot_files(
            &dir,
            1,
            "x",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md")).unwrap(),
            WORKER_ROLE
        );
        write_slot_files(
            &dir,
            0,
            "x",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("coordinator.md")).unwrap(),
            COORDINATOR_ROLE
        );
    }

    const PHASE_3_WORKER: &str = include_str!("../tests/fixtures/roles-phase3/worker.md");
    const PHASE_3_COORDINATOR: &str = include_str!("../tests/fixtures/roles-phase3/coordinator.md");

    #[test]
    fn phase_3_roles_upgrade() {
        assert_eq!(text_hash(PHASE_3_WORKER), 0xbd3ab0020d4d25b1);
        assert_eq!(text_hash(PHASE_3_COORDINATOR), 0x7ddaa223f4bdd1f6);
        assert!(PREVIOUS_WORKER.contains(&text_hash(PHASE_3_WORKER)));
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(PHASE_3_COORDINATOR)));
        let dir = temp("phase3");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), PHASE_3_WORKER).unwrap();
        std::fs::write(roles.join("coordinator.md"), PHASE_3_COORDINATOR).unwrap();
        write_slot_files(
            &dir,
            1,
            "lbl",
            Path::new("/Apps/overseer"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        write_slot_files(
            &dir,
            0,
            "lbl",
            Path::new("/Apps/overseer"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md")).unwrap(),
            WORKER_ROLE
        );
        assert_eq!(
            std::fs::read_to_string(roles.join("coordinator.md")).unwrap(),
            COORDINATOR_ROLE
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(!roles.join("coordinator.md.new").exists());
    }

    #[test]
    fn worker_role_names_the_tools() {
        let dir = temp("workertools");
        let f = write_slot_files(
            &dir,
            2,
            "lbl",
            Path::new("/Apps/overseer"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        for t in [
            "claim_target",
            "release_target",
            "notify_session",
            "list_targets",
        ] {
            assert!(role.contains(&format!("`{t}`")), "{t}: {role}");
        }
        assert!(
            role.contains("Overseer locks shared write targets"),
            "{role}"
        );
        assert!(!role.contains('\u{2014}'), "no em dashes");
    }

    #[test]
    fn coordinator_role_reads_the_journal() {
        assert!(COORDINATOR_ROLE.contains("Before you propose work, read today's journal."));
        assert!(COORDINATOR_ROLE.contains("date '+%Y/%m-%B/%Y-%m-%d'"));
        assert!(COORDINATOR_ROLE.contains("06-Daily/"));
    }

    const PHASE_5_ASSIGNMENT: &str = include_str!("../tests/fixtures/roles-phase5/assignment.md");

    #[test]
    fn previous_assignment_hash_is_listed() {
        assert!(PREVIOUS_ASSIGNMENT.contains(&text_hash(PHASE_5_ASSIGNMENT)));
        // An unedited phase 5 file is upgraded in place.
        let dir = temp("phase5assign");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("assignment.md"), PHASE_5_ASSIGNMENT).unwrap();
        assert_eq!(
            assignment_template(&dir).unwrap().trim_end(),
            ASSIGNMENT.trim_end()
        );
        assert!(!roles.join("assignment.md.new").exists());
    }

    const PHASE_5_COORDINATOR: &str = include_str!("../tests/fixtures/roles-phase5/coordinator.md");
    const PHASE_5_WORKER: &str = include_str!("../tests/fixtures/roles-phase5/worker.md");
    const PHASE_5_KICKOFF: &str = include_str!("../tests/fixtures/roles-phase5/kickoff.md");

    #[test]
    fn phase5_roles_are_previous_defaults() {
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(PHASE_5_COORDINATOR)));
        assert!(PREVIOUS_WORKER.contains(&text_hash(PHASE_5_WORKER)));
        assert!(PREVIOUS_KICKOFF.contains(&text_hash(PHASE_5_KICKOFF)));
        // Unedited phase 5 files are upgraded in place.
        let dir = temp("phase5roles");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        for (name, old, current, previous) in [
            ("worker.md", PHASE_5_WORKER, WORKER_ROLE, PREVIOUS_WORKER),
            (
                "coordinator.md",
                PHASE_5_COORDINATOR,
                COORDINATOR_ROLE,
                PREVIOUS_COORDINATOR,
            ),
            ("kickoff.md", PHASE_5_KICKOFF, KICKOFF, PREVIOUS_KICKOFF),
        ] {
            std::fs::write(roles.join(name), old).unwrap();
            let path = ensure_template(&roles, name, current, previous).unwrap();
            assert_eq!(
                std::fs::read_to_string(path).unwrap().trim_end(),
                current.trim_end()
            );
            assert!(!roles.join(format!("{name}.new")).exists());
        }
    }

    const BEFORE_S0_NOTES_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-s0-notes/worker.md");

    #[test]
    fn worker_role_from_before_s0_notes_upgrades() {
        assert_eq!(text_hash(BEFORE_S0_NOTES_WORKER), 0x906c2b3901ce9b53);
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_S0_NOTES_WORKER)));
        let dir = temp("befores0notes");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_S0_NOTES_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(!roles.join("worker.md.new").exists());
    }

    const BEFORE_REENTRY_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-reentry/worker.md");

    const BEFORE_SEND_MESSAGE_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-send-message/worker.md");

    #[test]
    fn worker_role_from_before_send_message_rule_upgrades() {
        assert_eq!(text_hash(BEFORE_SEND_MESSAGE_WORKER), 0x1ae8217e8ade3aae);
        let dir = temp("beforesendmessage");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_SEND_MESSAGE_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(WORKER_ROLE.contains("never with `SendMessage`"));
    }

    const BEFORE_APPROVALS_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-approvals/worker.md");

    #[test]
    fn worker_role_from_before_approvals_upgrades() {
        assert_eq!(text_hash(BEFORE_APPROVALS_WORKER), 0x6dba49324799623a);
        let dir = temp("beforeapprovals");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_APPROVALS_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(WORKER_ROLE.contains("call `request_approval` with a short `title`"));
    }

    const BEFORE_OUTWARD_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-outward/worker.md");

    #[test]
    fn a_worker_role_from_before_outward_is_upgraded() {
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_OUTWARD_WORKER)));
        let dir = temp("beforeoutward");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_OUTWARD_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(WORKER_ROLE.contains("the exact `commands` you will run with `{text_file}`"));
        assert!(WORKER_ROLE.contains("Never ask in the terminal for an outward action."));
    }

    const BEFORE_S0_FIRST_START: &str =
        include_str!("../tests/fixtures/roles-before-s0-first/start.md");
    const BEFORE_S0_FIRST_ASSIGNMENT: &str =
        include_str!("../tests/fixtures/roles-before-s0-first/assignment.md");
    const BEFORE_S0_FIRST_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-s0-first/worker.md");
    const BEFORE_S0_FIRST_COORDINATOR: &str =
        include_str!("../tests/fixtures/roles-before-s0-first/coordinator.md");

    #[test]
    fn a_worker_role_from_before_s0_first_is_upgraded() {
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_S0_FIRST_WORKER)));
        let roles = temp("workers0first").join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_S0_FIRST_WORKER).unwrap();
        ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md")).unwrap(),
            WORKER_ROLE
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(WORKER_ROLE.contains("`ask_s0`") && WORKER_ROLE.contains("`kind: scope`"));
    }

    #[test]
    fn a_coordinator_role_from_before_s0_first_is_upgraded() {
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(BEFORE_S0_FIRST_COORDINATOR)));
        let roles = temp("coords0first").join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("coordinator.md"), BEFORE_S0_FIRST_COORDINATOR).unwrap();
        ensure_template(
            &roles,
            "coordinator.md",
            COORDINATOR_ROLE,
            PREVIOUS_COORDINATOR,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("coordinator.md")).unwrap(),
            COORDINATOR_ROLE
        );
        assert!(!roles.join("coordinator.md.new").exists());
        assert!(COORDINATOR_ROLE.contains("Answering slots"));
        assert!(COORDINATOR_ROLE.contains("`answer_slot`"));
        assert!(COORDINATOR_ROLE.contains("Slack and meetings were not searched"));
    }

    #[test]
    fn a_start_role_from_before_s0_first_is_upgraded() {
        assert!(PREVIOUS_START.contains(&text_hash(BEFORE_S0_FIRST_START)));
        let dir = temp("starts0first");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("start.md"), BEFORE_S0_FIRST_START).unwrap();
        assert_eq!(start_template(&dir).unwrap(), START);
        assert!(!roles.join("start.md.new").exists());
        assert!(START.contains("{kickoff_steps}") && START.contains("{context_ask}"));
        // An edited one is kept, with the new default beside it.
        std::fs::write(roles.join("start.md"), "Mine: {items}").unwrap();
        assert_eq!(start_template(&dir).unwrap(), "Mine: {items}");
        assert!(roles.join("start.md.new").exists());
    }

    #[test]
    fn an_assignment_role_from_before_s0_first_is_upgraded() {
        assert!(PREVIOUS_ASSIGNMENT.contains(&text_hash(BEFORE_S0_FIRST_ASSIGNMENT)));
        let dir = temp("assigns0first");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("assignment.md"), BEFORE_S0_FIRST_ASSIGNMENT).unwrap();
        assert_eq!(assignment_template(&dir).unwrap(), ASSIGNMENT);
        assert!(!roles.join("assignment.md.new").exists());
        assert!(ASSIGNMENT.contains("{kickoff_steps}") && ASSIGNMENT.contains("{context_ask}"));
    }

    #[test]
    fn the_kickoff_steps_are_a_template_too() {
        let dir = temp("kickoffsteps");
        assert_eq!(kickoff_steps(&dir).unwrap(), KICKOFF_STEPS);
        assert!(dir.join("roles/kickoff_steps.md").exists());
        for step in 1..=10 {
            assert!(
                KICKOFF_STEPS.contains(&format!("\n{step}. ")),
                "step {step}"
            );
        }
        assert!(!KICKOFF_STEPS.contains('\u{2014}'));
    }

    #[test]
    fn worker_role_from_before_reentry_upgrades() {
        assert_eq!(text_hash(BEFORE_REENTRY_WORKER), 0x97d8166a334cb45c);
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_REENTRY_WORKER)));
        let dir = temp("beforereentry");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_REENTRY_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(!roles.join("worker.md.new").exists());
        assert!(WORKER_ROLE.contains("Before you ask the user anything, call `report_progress`"));
    }

    const BEFORE_PROGRESS_TEXT_WORKER: &str =
        include_str!("../tests/fixtures/roles-before-progress-text/worker.md");

    #[test]
    fn worker_role_from_before_progress_text_upgrades() {
        assert_eq!(text_hash(BEFORE_PROGRESS_TEXT_WORKER), 0xa42447895b9553b8);
        assert!(PREVIOUS_WORKER.contains(&text_hash(BEFORE_PROGRESS_TEXT_WORKER)));
        let dir = temp("beforeprogresstext");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), BEFORE_PROGRESS_TEXT_WORKER).unwrap();
        let path = ensure_template(&roles, "worker.md", WORKER_ROLE, PREVIOUS_WORKER).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            WORKER_ROLE.trim_end()
        );
        assert!(WORKER_ROLE.contains("call `report_progress` with `text` set to"));
    }

    #[test]
    fn worker_role_says_workers_may_message_s0() {
        assert!(WORKER_ROLE.contains("`notify_session` to S0 is for housekeeping only"));
        assert!(WORKER_ROLE.contains("go to S0 with `ask_s0`"));
        assert!(WORKER_ROLE.contains("cannot start a conversation with another worker"));
    }

    const BEFORE_DETAIL_COORDINATOR: &str =
        include_str!("../tests/fixtures/roles-before-detail/coordinator.md");

    #[test]
    fn roles_from_before_the_detail_reads_upgrade() {
        assert_eq!(text_hash(BEFORE_DETAIL_COORDINATOR), 0x7757a9a9bae5e1c2);
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(BEFORE_DETAIL_COORDINATOR)));
        let dir = temp("beforedetail");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("coordinator.md"), BEFORE_DETAIL_COORDINATOR).unwrap();
        let path = ensure_template(
            &roles,
            "coordinator.md",
            COORDINATOR_ROLE,
            PREVIOUS_COORDINATOR,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap().trim_end(),
            COORDINATOR_ROLE.trim_end()
        );
        assert!(!roles.join("coordinator.md.new").exists());
    }

    #[test]
    fn coordinator_role_reads_tickets_through_overseer() {
        assert!(COORDINATOR_ROLE.contains("get_item_detail"));
        assert!(COORDINATOR_ROLE.contains("acceptance criteria"));
        assert!(!COORDINATOR_ROLE.contains("Do not read Jira yourself"));
    }

    #[test]
    fn coordinator_role_names_the_board_tools() {
        for tool in [
            "get_board",
            "get_work_items",
            "get_item_detail",
            "propose_plan",
            "request_status",
            "set_board_summary",
            "notify_session",
        ] {
            assert!(COORDINATOR_ROLE.contains(tool), "missing {tool}");
        }
        for gone in [
            "ctl assign",
            "ctl start",
            "Never claim targets",
            "To give work to a running slot",
            "Only propose idle slots",
        ] {
            assert!(!COORDINATOR_ROLE.contains(gone), "still has {gone}");
        }
    }

    #[test]
    fn worker_role_mentions_report_progress() {
        assert!(WORKER_ROLE.contains("report_progress"));
    }

    #[test]
    fn coordinator_role_keeps_brain_rules() {
        assert!(COORDINATOR_ROLE.contains("{brain_rules}"));
    }

    #[test]
    fn roles_have_no_em_dashes() {
        for text in [COORDINATOR_ROLE, WORKER_ROLE, KICKOFF, TWG_NOTE] {
            assert!(!text.contains('\u{2014}'));
        }
    }

    const PHASE_4_WORKER: &str = include_str!("../tests/fixtures/roles-phase4/worker.md");
    const PHASE_4_COORDINATOR: &str = include_str!("../tests/fixtures/roles-phase4/coordinator.md");

    #[test]
    fn phase_4_roles_upgrade() {
        assert!(PREVIOUS_WORKER.contains(&text_hash(PHASE_4_WORKER)));
        assert!(PREVIOUS_COORDINATOR.contains(&text_hash(PHASE_4_COORDINATOR)));
        let dir = temp("phase4");
        let roles = dir.join("roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("worker.md"), PHASE_4_WORKER).unwrap();
        std::fs::write(roles.join("coordinator.md"), PHASE_4_COORDINATOR).unwrap();
        for slot in [1, 0] {
            write_slot_files(
                &dir,
                slot,
                "lbl",
                Path::new("/o"),
                &RoleDirs::default(),
                None,
                None,
            )
            .unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md")).unwrap(),
            WORKER_ROLE
        );
        assert_eq!(
            std::fs::read_to_string(roles.join("coordinator.md")).unwrap(),
            COORDINATOR_ROLE
        );
        assert!(!roles.join("worker.md.new").exists());
        // An edited phase 4 file is kept and the new default lands beside it.
        let edited = format!("{PHASE_4_WORKER}\nMy own rule.\n");
        std::fs::write(roles.join("worker.md"), &edited).unwrap();
        write_slot_files(
            &dir,
            1,
            "lbl",
            Path::new("/o"),
            &RoleDirs::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md")).unwrap(),
            edited
        );
        assert_eq!(
            std::fs::read_to_string(roles.join("worker.md.new")).unwrap(),
            WORKER_ROLE
        );
    }

    const NOTE: &str = "Sessions/2026/11-November/2026-11-13-s3-demo-lane.md";

    fn brain_dirs(on: bool) -> RoleDirs {
        RoleDirs {
            brain: PathBuf::from("/tmp/demo-brain"),
            beads: PathBuf::from("/tmp/demo-brain"),
            brain_writer: on,
            current_session: PathBuf::from("/tmp/demo-home/CURRENT_SESSION.md"),
            ..RoleDirs::default()
        }
    }

    #[test]
    fn worker_role_names_the_brain_tools() {
        let tools = [
            "commit_2ndbrain",
            "append_journal",
            "edit_shared_file",
            "update_current_session",
        ];
        let dir = temp("brainon");
        let f = write_slot_files(
            &dir,
            3,
            "Demo Lane",
            Path::new("/o"),
            &brain_dirs(true),
            Some(NOTE),
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        for t in tools {
            assert!(role.contains(&format!("`{t}`")), "{t}: {role}");
        }
        let note = role
            .lines()
            .find_map(|l| l.split("session note is ").nth(1))
            .expect("session note line");
        assert!(
            note.starts_with(&format!("/tmp/demo-brain/{NOTE}.")),
            "{note}"
        );
        assert!(role.contains("`${`"), "{role}");
        assert!(role.contains("/tmp/demo-home/CURRENT_SESSION.md"), "{role}");
        assert!(role.contains("Never `git commit`"), "{role}");
        assert!(!role.contains("{brain_rules}") && !role.contains("{session_note}"));
        assert!(!role.contains("{current_session}"), "{role}");
        assert!(!role.contains('\u{2014}'), "no em dashes");
        // Off: none of it, and no blank lines left behind.
        let f = write_slot_files(
            &dir,
            3,
            "Demo Lane",
            Path::new("/o"),
            &brain_dirs(false),
            None,
            None,
        )
        .unwrap();
        let off = std::fs::read_to_string(f.role).unwrap();
        for t in tools {
            assert!(!off.contains(t), "{t}: {off}");
        }
        assert!(
            !off.contains("{brain_rules}") && !off.contains("Sessions/"),
            "{off}"
        );
        assert!(
            off.ends_with("put it on the board with `request_approval`.\n"),
            "{off:?}"
        );
        assert!(!off.contains("\n\n\n"), "{off:?}");
    }

    #[test]
    fn no_note_leaves_the_session_note_line_out() {
        let dir = temp("nonote");
        let f =
            write_slot_files(&dir, 3, "x", Path::new("/o"), &brain_dirs(true), None, None).unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(
            !role.contains("Your session note") && !role.contains("{session_note}"),
            "{role}"
        );
        assert!(role.contains("`commit_2ndbrain`"), "{role}");
    }

    #[test]
    fn worker_role_asks_for_a_journal_entry_and_names_the_transcript() {
        let dir = temp("transcript-role");
        let rel = "Sessions/2026-12-10-s3-x-transcript.md";
        let f = write_slot_files(
            &dir,
            3,
            "x",
            Path::new("/o"),
            &brain_dirs(true),
            Some(NOTE),
            Some(rel),
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(
            role.contains("detailed entry to the journal with `append_journal`"),
            "{role}"
        );
        assert!(
            role.contains("why (each decision and its reason)"),
            "{role}"
        );
        assert!(
            role.contains(&format!(
                "whole transcript as /tmp/demo-brain/{rel} (with -part2"
            )),
            "{role}"
        );
        assert!(!role.contains('\u{2014}'), "no em dashes");
        // With no transcript named, its line goes but the journal one stays.
        let f = write_slot_files(
            &dir,
            3,
            "x",
            Path::new("/o"),
            &brain_dirs(true),
            Some(NOTE),
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        assert!(!role.contains("{session_transcript}"), "{role}");
        assert!(!role.contains("whole transcript as"), "{role}");
        assert!(
            role.contains("`append_journal` (section Work Log)"),
            "{role}"
        );
    }

    #[test]
    fn missing_brain_rules_is_noticed_only_when_on() {
        assert!(lacks_brain_rules("my role", true));
        assert!(!lacks_brain_rules("my role", false));
        assert!(!lacks_brain_rules("my role\n{brain_rules}\n", true));
    }

    #[test]
    fn coordinator_role_gets_the_shared_file_rules_only() {
        let dir = temp("coordbrain");
        let f = write_slot_files(
            &dir,
            0,
            "x",
            Path::new("/o"),
            &brain_dirs(true),
            Some(NOTE),
            None,
        )
        .unwrap();
        let role = std::fs::read_to_string(f.role).unwrap();
        for t in ["commit_2ndbrain", "append_journal", "edit_shared_file"] {
            assert!(role.contains(&format!("`{t}`")), "{t}: {role}");
        }
        assert!(!role.contains("update_current_session"), "{role}");
        assert!(!role.contains("session note"), "{role}");
        assert!(!role.contains("{brain_rules}"), "{role}");
        assert!(!role.contains('\u{2014}'), "no em dashes");
        let f = write_slot_files(
            &dir,
            0,
            "x",
            Path::new("/o"),
            &brain_dirs(false),
            None,
            None,
        )
        .unwrap();
        let off = std::fs::read_to_string(f.role).unwrap();
        assert!(
            !off.contains("append_journal") && !off.contains("{brain_rules}"),
            "{off}"
        );
        assert!(off.ends_with("into this session.\n"), "{off:?}");
    }

    #[test]
    fn twg_note_is_added_only_when_asked() {
        let dir = temp("twg");
        for slot in [0, 1] {
            let on = RoleDirs {
                twg: true,
                ..brain_dirs(true)
            };
            let f = write_slot_files(&dir, slot, "lbl", Path::new("/o"), &on, Some(NOTE), None)
                .unwrap();
            let role = std::fs::read_to_string(f.role).unwrap();
            assert!(role.contains("Teamwork Graph CLI, `twg`"), "{role}");
            assert!(role.contains("Rovo credits"), "{role}");
            assert!(role.ends_with("on the board.\n"), "{role:?}");
            assert!(!role.contains("\n\n\n"), "{role:?}");

            let f = write_slot_files(
                &dir,
                slot,
                "lbl",
                Path::new("/o"),
                &brain_dirs(true),
                Some(NOTE),
                None,
            )
            .unwrap();
            let role = std::fs::read_to_string(f.role).unwrap();
            assert!(!role.contains("twg"), "{role}");
        }
        // The note is not a role file the user is asked to edit.
        assert!(!dir.join("roles/twg.md").exists());
    }

    #[test]
    fn twg_is_found_only_as_an_executable_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("twg-path");
        let (empty, bin) = (dir.join("empty"), dir.join("bin"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let twg = bin.join("twg");
        std::fs::write(&twg, "#!/bin/sh\n").unwrap();
        let path =
            |dirs: &[&Path]| vec![(OsString::from("PATH"), std::env::join_paths(dirs).unwrap())];

        std::fs::set_permissions(&twg, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!twg_on_path(&path(&[&empty, &bin])), "not executable");
        std::fs::set_permissions(&twg, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(twg_on_path(&path(&[&empty, &bin])));
        assert_eq!(
            find_on_path(&path(&[&empty, &bin]), "twg"),
            Some(twg.clone())
        );
        assert!(!twg_on_path(&path(&[&empty])));
        assert!(!twg_on_path(&[]), "no PATH");
        // A folder named twg is not the CLI.
        std::fs::create_dir_all(empty.join("twg")).unwrap();
        assert!(!twg_on_path(&path(&[&empty])));
    }
}
