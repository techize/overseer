//! `overseer ctl` subcommands and daemon autostart.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context};
use clap::Subcommand;
use overseer_proto::paths::{log_dir, socket_path};
use overseer_proto::settings::{parse_text, Applies, SettingEdit, SettingsView};
use overseer_proto::{
    age_text, build_notice, local_hhmm, slot_name, ActivityKind, Approval, ApprovalDecision, Ask,
    AskReply, AskState, AttentionKind, AttentionView, BoardView, BrainRun, BrainView, ClaimKind,
    Client, DaemonInfo, DayDraft, DayView, EnvName, Event, ItemKind, LockView, Plan, PlanDecision,
    PlanRecord, PlanState, QueueState, ReentryCard, RelayState, Request, Response, SlotId,
    SlotInfo, SlotState, SpanKind, WorkItem, WorkView,
};

#[derive(Subcommand)]
pub enum CtlCmd {
    /// One line per slot.
    Status,
    /// The builds of this binary and of the running daemon.
    Version,
    /// Start a session in a slot.
    Start {
        n: SlotId,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "")]
        label: String,
        /// First prompt, passed to claude at launch.
        #[arg(long, allow_hyphen_values = true)]
        prompt: Option<String>,
        /// Command to run instead of the daemon default.
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Stop the session in a slot.
    Stop { n: SlotId },
    /// Continue a session that was running when the daemon stopped.
    Resume { n: SlotId },
    /// Continue every session that was running when the daemon stopped,
    /// one line per slot.
    ResumeAll,
    /// Continue a session by id in the slot that last held it (what
    /// `overseer --resume <id>` runs).
    #[command(hide = true)]
    ResumeSession { session_id: String },
    /// Queue a message for a slot's session. It is typed in when the session
    /// is idle, as `$OVERSEER_SLOT` when set and as you otherwise.
    Send {
        n: SlotId,
        text: String,
        /// Type the text in at once, followed by Enter, without queueing.
        #[arg(long)]
        raw: bool,
    },
    /// List held targets, who waits for them and pending relays.
    Locks {
        /// Print the raw LockView as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim a write target for a slot, queueing it if another slot holds it.
    Claim {
        slot: SlotId,
        target: String,
        reason: Option<String>,
    },
    /// Take a slot's hold on a target away and grant it to the next waiter.
    ForceRelease { target: String },
    /// Act on queued relays: `relay drop <id>` or `relay drop --to S2`.
    Relay {
        #[command(subcommand)]
        action: RelayCmd,
    },
    /// List work items with owners, source health and notices.
    Items {
        /// Print the raw WorkView as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Give a work item to a slot.
    Assign {
        slot: SlotId,
        key: String,
        /// Accept the warning about overlapping work: a bead whose ticket
        /// another slot owns, or a ticket with beads another slot owns.
        #[arg(long)]
        yes: bool,
        /// Take the item from its current owner.
        #[arg(long = "move")]
        move_owner: bool,
    },
    /// Free a work item (`release <key>`) or a claimed target (`release
    /// <slot> <target>`).
    Release {
        first: String,
        target: Option<String>,
    },
    /// Re-read the work sources now.
    Refresh,
    /// Print the kickoff text for a slot's assigned items.
    Kickoff { n: SlotId },
    /// Commit and push files in the notes folder through the daemon's queue.
    /// Paths are relative to the vault or absolute.
    Commit {
        #[arg(short, long)]
        message: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Add text to a section of today's journal. `-` reads the text from stdin.
    Journal {
        section: String,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Set a slot's section of CURRENT_SESSION.md. `-` reads the text from
    /// stdin. The slot is `--slot`, else `$OVERSEER_SLOT`.
    CurrentSession {
        #[arg(long)]
        slot: Option<String>,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Fetch the notes folder, merge its remote and push. `--confirm`
    /// pushes a merge held for making a file much shorter.
    NotesSync {
        #[arg(long)]
        confirm: bool,
    },
    /// Put a notes file back as it was at commit <rev> and commit it.
    NotesRestore { path: String, rev: String },
    /// Run a bd write under the notes folder lock: `ctl bd -- update ov-3 ...`.
    /// Prints bd's output and exits with its code. Stdin, when it is not a
    /// terminal, is passed to bd.
    Bd {
        #[arg(last = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// The notes writer: commit queue, last backup and sync, push trouble.
    Brain {
        /// Print the raw BrainView as JSON.
        #[arg(long)]
        json: bool,
    },
    /// What is waiting on you: approvals, stuck relays, failing or commented PRs.
    Attention {
        /// Print the raw AttentionView as JSON.
        #[arg(long)]
        json: bool,
        /// Also list the rows you dismissed on the board, marked.
        #[arg(long)]
        all: bool,
    },
    /// Today's timeline: each slot's stretches, with the gaps in the session log.
    Timeline {
        /// Print the raw DayView as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cost, tokens and active time per ticket from the slots' telemetry.
    Usage {
        /// Days to cover, today included.
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Today's end-of-day draft: problems, minutes per ticket, hours per epic.
    Eod {
        /// Print the raw DayDraft as JSON.
        #[arg(long)]
        json: bool,
        /// The day's total in hours, in whole quarter hours (for example 9 or 8.75).
        #[arg(long)]
        target: Option<f64>,
    },
    /// A slot's re-entry card: what it did since you last looked, as the
    /// side panel shows it. Reading it does not mark the slot seen.
    Card {
        /// The slot, as S2 or 2.
        slot: String,
        /// Print the raw ReentryCard as JSON (`null` when there is none).
        #[arg(long)]
        json: bool,
    },
    /// Stream the daemon's events as JSON lines until the daemon goes away.
    Events {
        /// Only the events about this slot (slot, conversation and card
        /// changes), as S2 or 2.
        #[arg(long)]
        slot: Option<String>,
    },
    /// Everything on the board: summary, slots, work, locks, pending plan.
    Board {
        /// Print the raw BoardView as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The pending plan and the last five, or decide on one.
    Plan {
        /// Print the plans as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<PlanCmd>,
    },
    /// Set the board summary. `-` reads the text from stdin.
    Summary {
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Ask a running slot for a short status.
    StatusOf { slot: String },
    /// Report your progress to the coordinator. `-` reads the text from
    /// stdin. Needs `$OVERSEER_SLOT`.
    Report {
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// List the drafts slots are waiting for you to approve.
    Approvals {
        /// Print them as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a draft by id; `--edit` sends your text instead of it.
    Approve {
        id: i64,
        #[arg(long, allow_hyphen_values = true)]
        edit: Option<String>,
    },
    /// Tell a slot not to go ahead with a draft.
    Skip { id: i64 },
    /// The asks waiting for an answer, or answer one as the user.
    Ask {
        #[command(subcommand)]
        action: AskCmd,
    },
    /// Write a bug report to a file to read before posting: the builds, the
    /// board, each `--slot`'s screen and the daemon log tail, with the home
    /// folder shown as ~. `--post <file>` then files that report as an issue.
    BugReport {
        /// What happened, and what you expected. `-` reads it from stdin.
        #[arg(allow_hyphen_values = true, required_unless_present = "post")]
        what: Option<String>,
        /// A slot whose screen to include, as S2 or 2. Repeatable.
        #[arg(long = "slot", conflicts_with = "post")]
        slots: Vec<String>,
        /// File a report written earlier, once you have read it.
        #[arg(long, conflicts_with = "what")]
        post: Option<PathBuf>,
        /// The repository the issue goes to.
        #[arg(long, default_value = "techize/overseer")]
        repo: String,
    },
    /// Stop the daemon. Sessions kept by a holder keep running.
    Shutdown,
    /// End every session, kept ones included, so they come back as
    /// resumable under the next daemon, and stop the daemon. Fails, naming
    /// them, when a session cannot be ended. Used by uninstall.
    StopAll,
    /// Restart the daemon. Sessions kept by a holder survive it; others end
    /// and come back as resumable, and you are asked first when any would.
    Restart {
        /// Restart without asking, even with sessions running.
        #[arg(long)]
        yes: bool,
    },
    /// Show config.toml as Settings sees it, or change one key.
    Settings {
        /// Print the raw SettingsView as JSON.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<SettingsCmd>,
    },
}

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// Set a key in config.toml: a number, `true` or `false`, text, or a
    /// list as a JSON array.
    Set {
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Remove a key from config.toml, so its default applies.
    Reset { key: String },
}

#[derive(Subcommand)]
pub enum RelayCmd {
    /// Drop a pending relay unsent: the one with <id> (as `ctl locks`
    /// shows it), or with `--to` every one queued for that slot. Inside a
    /// session ($OVERSEER_SLOT set) only relays that session sent.
    #[command(group(clap::ArgGroup::new("which").required(true).args(["id", "to"])))]
    Drop {
        id: Option<i64>,
        /// The slot, as 2 or S2.
        #[arg(long, value_parser = parse_slot)]
        to: Option<SlotId>,
    },
}

#[derive(Subcommand)]
pub enum AskCmd {
    /// The open asks and those with you, oldest first.
    List {
        /// Print every ask on the board as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Answer ask <id> as the user; the answer is typed into the slot.
    /// `-` reads it from stdin.
    Answer {
        id: i64,
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Close ask <id> with nothing typed in, as the board's Leave idle:
    /// for an idle pickup or a context ask.
    Dismiss { id: i64 },
}

#[derive(Subcommand)]
pub enum PlanCmd {
    /// Approve plan <id> as it is stored. Only you can.
    Approve { id: i64 },
    /// Reject plan <id>, with a reason if you have one. Only you can.
    Reject { id: i64, reason: Option<String> },
    /// Propose a plan from a JSON file, or `-` for stdin.
    Propose { source: String },
}

/// Starts the daemon. With this home's LaunchAgent installed this
/// kickstarts it, so the daemon runs under launchd with the agent's
/// environment. Otherwise it spawns `current_exe() daemon` in its own
/// session, logging to `daemon.log`.
pub fn spawn_daemon() -> io::Result<()> {
    let plist_exists = crate::agent::plist_path().is_ok_and(|p| p.exists());
    if crate::agent::use_launchd(plist_exists) && crate::agent::kickstart() {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let dir = log_dir();
    // If the log cannot be opened the daemon still starts, just silently.
    let log = std::fs::create_dir_all(&dir)
        .and_then(|()| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("daemon.log"))
        })
        .ok();
    let (out, err) = match log.and_then(|f| f.try_clone().ok().map(|c| (f, c))) {
        Some((a, b)) => (Stdio::from(a), Stdio::from(b)),
        None => (Stdio::null(), Stdio::null()),
    };
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map(drop)
}

pub async fn connect() -> anyhow::Result<Client> {
    Client::connect_or_start(socket_path(), spawn_daemon).await
}

fn tilde(p: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") {
        if let Ok(rest) = p.strip_prefix(&home) {
            return if rest.as_os_str().is_empty() {
                "~".into()
            } else {
                format!("~/{}", rest.display())
            };
        }
    }
    p.display().to_string()
}

pub fn format_slot(s: &SlotInfo) -> String {
    let name = slot_name(s.id);
    let mut line = match &s.state {
        SlotState::Empty => return format!("{name}  empty"),
        SlotState::Running { pid, .. } => format!("{name}  running  pid {pid}"),
        SlotState::Exited { code: Some(c), .. } => format!("{name}  exited  code {c}"),
        SlotState::Exited { code: None, .. } => format!("{name}  exited"),
        SlotState::Resumable { .. } => format!("{name}  resumable"),
    };
    if let Some(cwd) = &s.cwd {
        line.push_str(&format!("  {}", tilde(cwd)));
    }
    if !s.label.is_empty() {
        line.push_str(&format!("  {}", s.label));
    }
    line
}

/// Between `send --raw`'s text and its Enter, as the courier waits.
const RAW_RETURN_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// Input is fire-and-forget; a round trip proves the daemon read it (it
/// handles frames in order) before going on or exiting.
async fn synced(client: &overseer_proto::client::Client) -> anyhow::Result<()> {
    expect_ok(
        client
            .request(Request::Hello {
                client: "ctl".into(),
            })
            .await?,
    )
}

/// A re-entry card as lines of plain text, in the order the side panel
/// shows it.
pub fn card_text(slot: SlotId, card: Option<&ReentryCard>) -> Vec<String> {
    let name = slot_name(slot);
    let Some(c) = card else {
        return vec![format!("{name}: nothing new since you looked")];
    };
    let env = |e: &EnvName| match e {
        EnvName::Test => "test",
        EnvName::Uat => "uat",
        EnvName::Prod => "prod",
    };
    let mut out = vec![format!(
        "{name}, since you looked ({})",
        local_hhmm(c.since)
    )];
    if let Some(h) = &c.haiku {
        out.push(format!("Haiku ({}): {}", local_hhmm(h.at), h.text.trim()));
    }
    if let Some(r) = &c.self_report {
        let stale = if r.stale > 0 {
            let commands = r.stale_commands.min(r.stale);
            let parts: Vec<String> = [(r.stale - commands, "edit"), (commands, "command")]
                .into_iter()
                .filter(|&(k, _)| k > 0)
                .map(|(k, one)| match k {
                    1 => format!("1 {one}"),
                    k => format!("{k} {one}s"),
                })
                .collect();
            format!(", {} after it", parts.join(" and "))
        } else {
            String::new()
        };
        out.push(format!(
            "Session ({}{stale}): {}",
            local_hhmm(r.at),
            r.text.trim()
        ));
    }
    if !c.edited.is_empty() {
        out.push(format!("  edited: {}", c.edited.join(", ")));
    }
    for r in &c.ran {
        out.push(format!("  ran: {}", r.line));
    }
    if !c.touched.is_empty() {
        let envs: Vec<&str> = c.touched.iter().map(env).collect();
        out.push(format!("  touched: {}", envs.join(", ")));
    }
    for a in &c.applied {
        out.push(format!("  applied: {a}"));
    }
    if !c.compacted.is_empty() {
        out.push(format!(
            "  compacted: {}",
            overseer_proto::Compaction::list_text(&c.compacted)
        ));
    }
    for r in &c.remarks {
        out.push(format!(
            "  side agent {} ({}): \"{}\"",
            r.agent,
            local_hhmm(r.at),
            r.text
        ));
    }
    out
}

/// Whether `ctl events` prints `e`: every event, or with `--slot` only the
/// ones about that slot.
pub fn shown_event(e: &Event, only: Option<SlotId>) -> bool {
    let Some(slot) = only else {
        return !matches!(e, Event::Unknown { .. });
    };
    let about = match e {
        Event::SlotChanged(s) => s.id,
        Event::ConversationChanged(v) => v.slot,
        Event::ReentryChanged(c) => c.slot,
        _ => return false,
    };
    about == slot
}

fn expect_ok(resp: Response) -> anyhow::Result<()> {
    match resp {
        Response::Ok => Ok(()),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected reply: {other:?}"),
    }
}

/// A slot given as `3` or `S3`.
fn parse_slot(text: &str) -> anyhow::Result<SlotId> {
    let name = if text.starts_with('S') {
        text.to_string()
    } else {
        format!("S{text}")
    };
    crate::hook::slot(&name).with_context(|| format!("not a slot: {text}"))
}

/// Cut to `max` chars on one line, with `...` when cut.
pub(crate) fn cut(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("");
    if line.chars().count() > max || text.lines().count() > 1 {
        let head: String = line.chars().take(max.saturating_sub(3)).collect();
        format!("{head}...")
    } else {
        line.to_string()
    }
}

/// One line per claim (`repo:demo-api:main  S1  command  since 08:40  for
/// DEMO-33`, plus `  at <rev>` for a pin and `  held long` when flagged)
/// with its waiters beneath, then pending and dropped relays. Waits on a
/// target nobody holds follow the claims.
pub fn format_locks(v: &LockView, now: i64) -> Vec<String> {
    let kind = |k: &ClaimKind| match k {
        ClaimKind::Command => "command",
        ClaimKind::Grant => "grant",
        ClaimKind::Claim => "claim",
        ClaimKind::Pin => "pin",
    };
    let waiting = |w: &overseer_proto::Wait| {
        format!(
            "  waiting: {} since {}",
            slot_name(w.slot),
            local_hhmm(w.at)
        )
    };
    let mut out = Vec::new();
    for c in &v.claims {
        let mut line = format!(
            "{}  {}  {}  since {}",
            c.target,
            slot_name(c.slot),
            kind(&c.kind),
            local_hhmm(c.since)
        );
        if let Some(why) = c.item.as_deref().or(c.reason.as_deref()) {
            line.push_str(&format!("  for {why}"));
        }
        if let Some(rev) = &c.pin_revision {
            line.push_str(&format!("  at {rev}"));
        }
        if v.flagged(c, now) {
            line.push_str("  held long");
        }
        out.push(line);
        out.extend(v.waits.iter().filter(|w| w.target == c.target).map(waiting));
    }
    for w in v
        .waits
        .iter()
        .filter(|w| !v.claims.iter().any(|c| c.target == w.target))
    {
        out.push(w.target.clone());
        out.push(waiting(w));
    }
    for r in &v.relays {
        let state = match (r.state, r.held.as_deref()) {
            (RelayState::Delivered, _) => continue,
            (RelayState::Dropped, _) => r.drop_text().unwrap_or_default(),
            // No reason from the courier yet: it simply has not been delivered.
            (RelayState::Pending, None) => format!("pending {}", short_age(now - r.at)),
            (RelayState::Pending, Some(why)) => {
                format!("pending {} ({why})", short_age(now - r.at))
            }
        };
        out.push(format!(
            "relay #{}  {}  {state}  {}",
            r.id,
            slot_name(r.to),
            cut(&r.text, 80)
        ));
    }
    out
}

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Prints a `Text` reply; `Queued` prints its message and exits 2.
fn print_text_or_queued(resp: Response) -> anyhow::Result<()> {
    match resp {
        Response::Text { text } => {
            println!("{text}");
            Ok(())
        }
        Response::Queued { message } => {
            println!("{message}");
            std::process::exit(2);
        }
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected reply: {other:?}"),
    }
}

/// `$OVERSEER_SLOT`, when it names a slot: who a notes write is from.
fn env_slot() -> Option<SlotId> {
    std::env::var("OVERSEER_SLOT")
        .ok()
        .and_then(|s| crate::hook::slot(&s))
}

/// The slot whose CURRENT_SESSION.md section is written: inside a session
/// only its own, so `--slot` must agree with `$OVERSEER_SLOT`.
fn session_slot(named: Option<SlotId>, env: Option<SlotId>) -> anyhow::Result<SlotId> {
    match (named, env) {
        (Some(n), Some(e)) if n != e => {
            bail!("this session is S{e}; it may not write S{n}'s section of CURRENT_SESSION.md")
        }
        (Some(n), _) => Ok(n),
        (None, Some(e)) => Ok(e),
        (None, None) => bail!("name the slot with --slot S<n>"),
    }
}

/// The argument, or all of stdin when it is `-` (trailing newlines cut).
fn text_or_stdin(text: String) -> anyhow::Result<String> {
    if text != "-" {
        return Ok(text);
    }
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf).context("read stdin")?;
    Ok(buf.trim_end_matches('\n').to_string())
}

/// Whether a `bd` argument asks for stdin: exactly `-` or `--flag=-`.
fn wants_stdin(args: &[String]) -> bool {
    args.iter().any(|a| a == "-" || a.ends_with("=-"))
}

/// Stdin for `ctl bd` (a heredoc the hook kept). It is read only when an
/// argument names it, so a stdin that never closes cannot hang a plain write.
fn piped_stdin(args: &[String]) -> Option<String> {
    use std::io::IsTerminal;
    if !wants_stdin(args) || std::io::stdin().is_terminal() {
        return None;
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes).ok()?;
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// Prints a writer reply. A `Queued` entry is durable and will be committed,
/// so it is success: scripts must not retry it.
fn print_brain_text(resp: Response) -> anyhow::Result<()> {
    match resp {
        Response::Text { text } | Response::Queued { message: text } => {
            println!("{text}");
            Ok(())
        }
        // `current-session` answers a bare Ok.
        Response::Ok => Ok(()),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected reply: {other:?}"),
    }
}

/// A short human summary of the writer.
pub fn format_brain(v: &BrainView) -> Vec<String> {
    if !v.on {
        return vec!["Notes writer is off (brain_writer in config.toml)".into()];
    }
    let count = |st: QueueState| v.entries.iter().filter(|e| e.state == st).count();
    let run = |name: &str, r: &Option<BrainRun>| match r {
        Some(r) if r.ok => format!("last {name}  {}  ok", local_hhmm(r.at)),
        Some(r) => format!("last {name}  {}  failed: {}", local_hhmm(r.at), r.detail),
        None => format!("last {name}  never"),
    };
    let mut out = vec![
        "Notes writer is on".to_string(),
        format!(
            "queue  {} queued  {} committed  {} nothing to commit  {} failed",
            count(QueueState::Queued),
            count(QueueState::Committed),
            count(QueueState::NothingToCommit),
            count(QueueState::Failed)
        ),
        run("backup", &v.last_backup),
        run("sync", &v.last_sync),
        run("push", &v.last_push),
    ];
    if let Some(r) = &v.remote {
        let mut line = format!(
            "remote  {} ahead  {} behind  checked {}",
            r.ahead,
            r.behind,
            local_hhmm(r.checked_at)
        );
        if let Some(e) = &r.fetch_error {
            line.push_str(&format!("  fetch failed: {e}"));
        }
        out.push(line);
    }
    if let Some(p) = &v.push_problem {
        out.push(format!("push problem  {p}"));
    }
    out
}

fn item_line(v: &WorkView, i: &WorkItem, indent: &str) -> String {
    let owner = i.owner.map(slot_name).unwrap_or_else(|| "-".into());
    let gone = if i.in_list {
        ""
    } else if v.not_read_yet(i) {
        "  (not read yet)"
    } else {
        "  (left the list)"
    };
    format!(
        "{indent}{}  {}  {owner}  {}{gone}",
        i.key, i.status, i.title
    )
}

/// One line per source: `beads  ok  4 items  14:05` or `jira  <why not>`.
pub fn format_sources(v: &WorkView) -> Vec<String> {
    v.sources
        .iter()
        .map(|s| {
            let name = &s.name;
            if s.ok {
                let at =
                    s.at.map(|a| format!("  {}", local_hhmm(a)))
                        .unwrap_or_default();
                format!("{name}  ok  {} items{at}", s.count)
            } else {
                format!("{name}  {}", s.message.as_deref().unwrap_or("failed"))
            }
        })
        .collect()
}

/// Source lines, then tickets with their beads indented beneath, then
/// notices. A bead whose ticket is not listed stands at the top level.
pub fn format_work(v: &WorkView) -> Vec<String> {
    let mut out = format_sources(v);
    let is_child = |i: &WorkItem| {
        i.kind == ItemKind::Bead
            && i.parent
                .as_ref()
                .is_some_and(|p| v.items.iter().any(|t| &t.key == p))
    };
    for t in v.items.iter().filter(|i| !is_child(i)) {
        out.push(item_line(v, t, ""));
        for b in v
            .items
            .iter()
            .filter(|b| is_child(b) && b.parent.as_deref() == Some(t.key.as_str()))
        {
            out.push(item_line(v, b, "  "));
        }
    }
    for n in &v.notices {
        out.push(format!("notice  {}  {}", slot_name(n.slot), n.text));
    }
    out
}

/// `5m`, or `2h` from an hour on.
pub(crate) fn short_age(secs: i64) -> String {
    let mins = secs.max(0) / 60;
    if mins < 60 {
        format!("{mins}m")
    } else if mins < 24 * 60 {
        format!("{}h", mins / 60)
    } else {
        format!("{}d", mins / (24 * 60))
    }
}

/// `empty`, `exited`, `resumable`, `working 5m`, `needs you 2m`, `idle 12m`.
fn board_state(s: &SlotInfo, now: i64) -> String {
    match (&s.state, &s.activity) {
        (SlotState::Empty, _) => "empty".into(),
        (SlotState::Exited { .. }, _) => "exited".into(),
        (SlotState::Resumable { .. }, _) => "resumable".into(),
        (SlotState::Running { .. }, None) => "running".into(),
        (SlotState::Running { .. }, Some(a)) => {
            let word = match a.kind {
                ActivityKind::Working => "working",
                ActivityKind::NeedsYou => "needs you",
                ActivityKind::Idle => "idle",
            };
            format!("{word} {}", short_age(now - a.since))
        }
    }
}

/// The name of the person at the keyboard, from the config file.
pub fn user_name() -> String {
    let home = overseer_daemon::config::home_from_env();
    let (config, _) = overseer_daemon::Config::load(&overseer_proto::paths::config_path(), &home);
    config.user().to_string()
}

/// The board as text, shared by `get_board` and `ctl board`: the summary,
/// one line per slot (with its last report beneath), work items, locks and
/// the plan waiting for the user.
pub fn format_board(view: &BoardView, now: i64, user: &str) -> String {
    let mut out = Vec::new();
    out.push(match &view.coord.summary {
        Some(s) => format!("Summary ({}): {}", local_hhmm(s.at), s.text),
        None => "Summary: none yet".to_string(),
    });
    for s in &view.slots {
        let mut line = slot_name(s.id);
        if !s.label.is_empty() {
            line.push_str(&format!(" {}", s.label));
        }
        line.push_str(&format!("  {}", board_state(s, now)));
        let keys = |it: Vec<&str>| it.join(", ");
        let owns = keys(
            view.work
                .items
                .iter()
                .filter(|i| i.owner == Some(s.id))
                .map(|i| i.key.as_str())
                .collect(),
        );
        if !owns.is_empty() {
            line.push_str(&format!("  owns {owns}"));
        }
        let holds = keys(
            view.locks
                .claims
                .iter()
                .filter(|c| c.slot == s.id)
                .map(|c| c.target.as_str())
                .collect(),
        );
        if !holds.is_empty() {
            line.push_str(&format!("  holds {holds}"));
        }
        let waits = keys(
            view.locks
                .waits
                .iter()
                .filter(|w| w.slot == s.id)
                .map(|w| w.target.as_str())
                .collect(),
        );
        if !waits.is_empty() {
            line.push_str(&format!("  waiting {waits}"));
        }
        let pending = view
            .locks
            .relays
            .iter()
            .filter(|r| r.to == s.id && r.state == RelayState::Pending)
            .count();
        if pending > 0 {
            line.push_str(&format!("  {pending} relays pending"));
        }
        if let Some((_, at)) = view.coord.status_asked.iter().find(|(id, _)| *id == s.id) {
            line.push_str(&format!("  status asked {}", local_hhmm(*at)));
        }
        out.push(line);
        // Only a report from the slot's current (or last) session.
        if let Some(r) = view.coord.last_report(s) {
            out.push(format!(
                "  last report {}: {}",
                local_hhmm(r.at),
                cut(&r.text, 200)
            ));
        }
    }
    out.push("Work items:".into());
    out.extend(format_work(&view.work));
    out.push("Locks:".into());
    out.extend(format_locks(&view.locks, now));
    if let Some(p) = view.coord.pending_plan() {
        out.push(format!(
            "Plan {} waiting for {user} since {}",
            p.id,
            local_hhmm(p.at)
        ));
    }
    out.join("\n")
}

/// One plan: its state, summary, what it does for each slot, the warnings
/// approval confirms and, once run, the outcome lines.
pub fn format_plan(rec: &PlanRecord) -> String {
    let state = match rec.state {
        PlanState::Pending => "pending".to_string(),
        PlanState::Approved => format!(
            "approved{}",
            rec.decided_at
                .map(|a| format!(" {}", local_hhmm(a)))
                .unwrap_or_default()
        ),
        PlanState::Rejected => "rejected".to_string(),
        PlanState::Superseded => "superseded".to_string(),
    };
    let edited = if rec.edited { " (edited)" } else { "" };
    let mut out = vec![format!(
        "Plan {}  {state}{edited}  proposed {}",
        rec.id,
        local_hhmm(rec.at)
    )];
    if !rec.plan.summary.is_empty() {
        out.push(format!("  {}", rec.plan.summary));
    }
    for s in &rec.plan.slots {
        let mut line = slot_name(s.slot);
        if !s.label.is_empty() {
            line.push_str(&format!(" {}", s.label));
        }
        if !s.items.is_empty() {
            line.push_str(&format!("  items {}", s.items.join(", ")));
        }
        if !s.moves.is_empty() {
            line.push_str(&format!("  moves {}", s.moves.join(", ")));
        }
        if !s.targets.is_empty() {
            let t: Vec<&str> = s.targets.iter().map(|t| t.target.as_str()).collect();
            line.push_str(&format!("  targets {}", t.join(", ")));
        }
        if let Some(w) = &s.worktree {
            line.push_str(&format!("  worktree {} {}", tilde(&w.repo), w.ticket));
        }
        if let Some(c) = &s.cwd {
            line.push_str(&format!("  cwd {}", tilde(c)));
        }
        out.push(format!("  {line}"));
        for r in &s.rules {
            out.push(format!("    rule: {r}"));
        }
    }
    for w in &rec.warnings {
        out.push(format!("  warning: {w}"));
    }
    for o in &rec.outcome {
        out.push(format!("  {o}"));
    }
    out.join("\n")
}

/// `config.toml: <path>`, each group with its keys, then `targets.toml`
/// and any error lines.
pub fn format_settings(v: &SettingsView) -> Vec<String> {
    let mut out = vec![format!("config.toml: {}", v.config_path.display())];
    let mut group = None;
    for s in &v.settings {
        if group != Some(&s.group) {
            out.push(s.group.clone());
            group = Some(&s.group);
        }
        let from = if s.in_file {
            "from the file"
        } else {
            "default"
        };
        let mut line = format!("  {} = {}  ({from})", s.key, s.value);
        if s.restart_needed {
            line.push_str("  restart needed");
        }
        if s.applies == Applies::ReadOnly {
            line.push_str("  read-only");
        }
        out.push(line);
    }
    out.push(format!("targets.toml: {}", v.targets_note));
    if let Some(e) = &v.load_error {
        out.push(format!("config.toml error: {e}"));
    }
    if let Some(e) = &v.targets_error {
        out.push(format!("targets.toml error: {e}"));
    }
    out
}

async fn get_settings(client: &Client) -> anyhow::Result<SettingsView> {
    match client.request(Request::GetSettings).await? {
        Response::Settings(v) => Ok(v),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected reply: {other:?}"),
    }
}

async fn run_settings(
    client: &Client,
    json: bool,
    action: Option<SettingsCmd>,
) -> anyhow::Result<()> {
    let view = get_settings(client).await?;
    let edit = match action {
        None => None,
        Some(SettingsCmd::Set { key, value }) => {
            let Some(s) = view.settings.iter().find(|s| s.key == key) else {
                bail!("no setting {key}");
            };
            if s.applies == Applies::ReadOnly {
                bail!("{key} is read-only here; edit config.toml");
            }
            let value = parse_text(&s.kind, &key, &value).map_err(|e| anyhow::anyhow!(e))?;
            Some(SettingEdit::Set { key, value })
        }
        Some(SettingsCmd::Reset { key }) => Some(SettingEdit::Reset { key }),
    };
    let view = match edit {
        None => view,
        Some(edit) => match client
            .request(Request::SaveSettings {
                base_hash: view.file_hash,
                edits: vec![edit],
            })
            .await?
        {
            Response::Settings(v) => v,
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
    };
    if json {
        println!("{}", serde_json::to_string(&view)?);
    } else {
        for l in format_settings(&view) {
            println!("{l}");
        }
    }
    Ok(())
}

/// `{age:>4}  {who}  {text}`, one line per item, longest waiting first as the daemon sorts them.
/// Dismissed rows are left out, or with `all` listed with `(dismissed)`.
fn attention_lines(v: &AttentionView, now: i64, all: bool) -> Vec<String> {
    let known: Vec<_> = v
        .items
        .iter()
        .filter(|i| i.kind != AttentionKind::Other && (all || !i.dismissed))
        .collect();
    if known.is_empty() {
        return vec!["Nothing waiting on you.".to_string()];
    }
    known
        .into_iter()
        .map(|i| {
            let mut who = match &i.pr {
                Some((repo, id)) => format!("{repo}#{id}"),
                None => String::new(),
            };
            if let Some(s) = i.slot {
                if !who.is_empty() {
                    who.push(' ');
                }
                who.push_str(&slot_name(s));
            }
            let mark = if i.dismissed { "  (dismissed)" } else { "" };
            format!("{:>4}  {who}  {}{mark}", age_text(now - i.since), i.text)
        })
        .collect()
}

/// Turn a target in hours into quarter hours, refusing anything that is not a
/// positive whole number of quarter hours.
fn target_to_quarters(hours: f64) -> anyhow::Result<u32> {
    let quarters = hours * 4.0;
    if !quarters.is_finite()
        || quarters < 1.0
        || quarters.fract() != 0.0
        || quarters > f64::from(u32::MAX)
    {
        bail!("the target must be a positive whole number of quarter hours, such as 9 or 8.75");
    }
    Ok(quarters as u32)
}

/// The end-of-day draft as text: problems, minutes per ticket, then the hours
/// per epic with the total, or a note that the split did not run.
pub fn format_draft(d: &DayDraft) -> Vec<String> {
    let mut out = vec![format!("End of day {}", d.day)];
    if !d.problems.is_empty() {
        out.push("Problems".into());
        for p in &d.problems {
            let mut line = format!("  {}", p.text);
            if let Some(s) = p.slot {
                line.push_str(&format!("  ({})", slot_name(s)));
            }
            if let Some(path) = &p.path {
                line.push_str(&format!("  {}", tilde(Path::new(path))));
            }
            out.push(line);
        }
    }
    if !d.tickets.is_empty() {
        out.push("Minutes per ticket".into());
        for t in &d.tickets {
            let epic = t
                .epic
                .as_deref()
                .map(|e| format!("  ({e})"))
                .unwrap_or_default();
            out.push(format!("  {}  {:.0} min{epic}", t.ticket, t.minutes));
        }
    }
    if !d.usage.is_empty() {
        out.push("Claude cost per ticket".into());
        for u in &d.usage {
            out.push(format!(
                "  {}  ${:.2}  {:.0} min active  {} tokens",
                u.ticket, u.cost, u.active_minutes, u.tokens
            ));
        }
    }
    if !d.split_ok {
        out.push("No hours: the split did not run.".into());
        return out;
    }
    out.push("Hours per epic".into());
    for e in &d.epics {
        out.push(format!(
            "  {}  {}  {:.2} h (from sessions {:.2} h)",
            e.key,
            e.summary,
            f64::from(e.quarters) / 4.0,
            e.derived_hours
        ));
    }
    let total: u32 = d.epics.iter().map(|e| e.quarters).sum();
    out.push(format!(
        "Total {:.2} of {:.2} h",
        f64::from(total) / 4.0,
        f64::from(d.target_quarters) / 4.0
    ));
    if let Some(fit) = &d.fit {
        out.push(fit.clone());
    }
    out
}

/// One line per stretch, then one indented line per gap, unlogged or
/// waiting span. Span kinds this build does not know are left out.
fn timeline_lines(v: &DayView, clock: impl Fn(i64) -> String) -> Vec<String> {
    let mut out = Vec::new();
    for row in &v.rows {
        for st in &row.stretches {
            let work = || {
                st.spans
                    .iter()
                    .filter(|sp| !matches!(sp.kind, SpanKind::Wait | SpanKind::Other))
            };
            let status = if work().all(|sp| matches!(sp.kind, SpanKind::Logged | SpanKind::Short)) {
                "logged"
            } else if st.running {
                "running"
            } else if work().any(|sp| sp.kind == SpanKind::Gap) {
                "gaps"
            } else {
                "not logged"
            };
            let mut line = format!(
                "{} {}-{} {status}",
                slot_name(row.slot),
                clock(st.first),
                clock(st.last)
            );
            if !st.logs.is_empty() {
                line.push_str(&format!(" ({})", st.logs.join(", ")));
            }
            out.push(line);
            for sp in &st.spans {
                let word = match sp.kind {
                    SpanKind::Gap => "gap",
                    SpanKind::Unlogged => "not logged yet",
                    SpanKind::Wait => "waiting",
                    SpanKind::Logged | SpanKind::Short | SpanKind::Other => continue,
                };
                out.push(format!("  {word} {}-{}", clock(sp.from), clock(sp.to)));
            }
        }
    }
    if out.is_empty() {
        out.push("Nothing worked on today.".to_string());
    }
    out
}

/// Pending approvals: `#7  S3  5m  Comment on DEMO-12`, then the draft
/// indented.
fn format_approvals(approvals: &[Approval], now: i64) -> Vec<String> {
    if approvals.is_empty() {
        return vec!["No drafts waiting for approval.".into()];
    }
    let mut out = Vec::new();
    for a in approvals {
        out.push(format!(
            "#{}  {}  {}  {}",
            a.id,
            slot_name(a.slot),
            short_age(now - a.at),
            a.title
        ));
        out.extend(a.draft.lines().map(|l| format!("    {l}")));
    }
    out
}

/// The open and escalated asks, one line each: id, slot, tags, who has
/// it, age and the question's first line.
fn format_asks(asks: &[Ask], now: i64) -> Vec<String> {
    let mut waiting: Vec<&Ask> = asks
        .iter()
        .filter(|a| matches!(a.state, AskState::Open | AskState::Escalated))
        .collect();
    if waiting.is_empty() {
        return vec!["No asks waiting.".into()];
    }
    waiting.sort_by_key(|a| (a.at, a.id));
    waiting
        .into_iter()
        .map(|a| {
            let mut tags: Vec<String> = a.item.iter().filter(|i| !i.is_empty()).cloned().collect();
            tags.push(
                serde_json::to_value(a.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default(),
            );
            tags.push(
                if a.blocking {
                    "blocking"
                } else {
                    "not blocking"
                }
                .into(),
            );
            let with = if a.state == AskState::Escalated {
                "with you"
            } else {
                "with S0"
            };
            format!(
                "#{}  {}  {}  {with}  {}  {}",
                a.id,
                slot_name(a.slot),
                tags.join(", "),
                short_age(now - a.at),
                a.question.lines().next().unwrap_or("").trim()
            )
        })
        .collect()
}

/// The board's reply to ask `id`: the user's answer, or with `None` the
/// empty one that closes it with nothing typed in.
fn ask_reply_request(id: i64, text: Option<String>) -> Request {
    Request::AnswerAsk {
        id,
        reply: AskReply::Answer {
            text: text.unwrap_or_default(),
        },
    }
}

/// Lists asks, or answers one as the user. A slot may not answer: the
/// answer is the user's.
async fn run_ask(client: &overseer_proto::client::Client, action: AskCmd) -> anyhow::Result<()> {
    let (id, text) = match action {
        AskCmd::List { json } => {
            return match client.request(Request::CoordStatus).await? {
                Response::Coord(v) => {
                    if json {
                        println!("{}", serde_json::to_string(&v.asks)?);
                    } else {
                        for line in format_asks(&v.asks, now_secs()) {
                            println!("{line}");
                        }
                    }
                    Ok(())
                }
                Response::Error { message } => bail!("{message}"),
                other => bail!("unexpected reply: {other:?}"),
            };
        }
        AskCmd::Answer { id, text } => (id, Some(text_or_stdin(text)?)),
        AskCmd::Dismiss { id } => (id, None),
    };
    if let Some(slot) = env_slot() {
        bail!(
            "{} cannot answer asks this way; the user answers them",
            slot_name(slot)
        );
    }
    let done = if text.is_some() {
        "answered"
    } else {
        "dismissed"
    };
    expect_ok(client.request(ask_reply_request(id, text)).await?)?;
    println!("ask #{id} {done}");
    Ok(())
}

/// Sends the user's answer to approval `id`. A slot may not answer one:
/// the answer is the user's.
async fn decide_approval(
    client: &overseer_proto::client::Client,
    id: i64,
    decision: ApprovalDecision,
) -> anyhow::Result<()> {
    if let Some(slot) = env_slot() {
        bail!(
            "{} cannot answer approvals; the user answers them",
            slot_name(slot)
        );
    }
    let what = match &decision {
        ApprovalDecision::Approve => "approved",
        ApprovalDecision::Edit { .. } => "approved with your text",
        ApprovalDecision::Skip => "skipped",
    };
    match client
        .request(Request::DecideApproval { id, decision })
        .await?
    {
        Response::Ok => {
            println!("Approval #{id} {what}.");
            Ok(())
        }
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected reply: {other:?}"),
    }
}

/// The pending plan, then the newest five others.
fn plans_to_list(plans: &[PlanRecord]) -> Vec<&PlanRecord> {
    let pending = plans.iter().filter(|p| p.state == PlanState::Pending);
    let rest = plans.iter().filter(|p| p.state != PlanState::Pending);
    pending.chain(rest.take(5)).collect()
}

async fn run_plan(
    client: &overseer_proto::client::Client,
    json: bool,
    action: Option<PlanCmd>,
) -> anyhow::Result<()> {
    match action {
        None => match client.request(Request::CoordStatus).await? {
            Response::Coord(v) => {
                let plans = plans_to_list(&v.plans);
                if json {
                    println!("{}", serde_json::to_string(&plans)?);
                } else if plans.is_empty() {
                    println!("No plans yet.");
                } else {
                    for p in plans {
                        println!("{}", format_plan(p));
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        Some(PlanCmd::Approve { id }) => {
            let from = env_slot();
            // Inside a session the daemon refuses before it looks at the
            // plan, so there is no need to fetch it.
            let plan = if from.is_some() {
                Plan {
                    summary: String::new(),
                    slots: vec![],
                }
            } else {
                match client.request(Request::CoordStatus).await? {
                    Response::Coord(v) => v
                        .plans
                        .into_iter()
                        .find(|p| p.id == id)
                        .map(|p| p.plan)
                        .with_context(|| format!("no plan {id}"))?,
                    Response::Error { message } => bail!("{message}"),
                    other => bail!("unexpected reply: {other:?}"),
                }
            };
            print_brain_text(
                client
                    .request(Request::DecidePlan {
                        id,
                        from,
                        decision: PlanDecision::Approve { plan },
                    })
                    .await?,
            )
        }
        Some(PlanCmd::Reject { id, reason }) => {
            let resp = client
                .request(Request::DecidePlan {
                    id,
                    from: env_slot(),
                    decision: PlanDecision::Reject {
                        reason: reason.unwrap_or_default(),
                    },
                })
                .await?;
            if matches!(resp, Response::Ok) {
                println!("Plan {id} rejected.");
                return Ok(());
            }
            print_brain_text(resp)
        }
        Some(PlanCmd::Propose { source }) => {
            let text = if source == "-" {
                text_or_stdin(source)?
            } else {
                std::fs::read_to_string(&source).with_context(|| format!("read {source}"))?
            };
            let value: serde_json::Value =
                serde_json::from_str(&text).context("the plan is not valid JSON")?;
            let plan = crate::mcp::plan_from_json(&value).map_err(|e| anyhow::anyhow!(e))?;
            print_brain_text(
                client
                    .request(Request::ProposePlan {
                        from: env_slot(),
                        plan,
                    })
                    .await?,
            )
        }
    }
}

/// The `ctl version` lines: this binary, the daemon, and a notice when
/// their builds differ.
pub fn format_version(
    app_version: &str,
    app_build: &str,
    daemon: Option<&DaemonInfo>,
) -> Vec<String> {
    let mut lines = vec![format!("app     {app_version} build {app_build}")];
    match daemon {
        Some(d) => {
            lines.push(format!(
                "daemon  {} build {}  pid {}  since {}",
                d.version,
                d.build,
                d.pid,
                local_hhmm(d.started_at)
            ));
            lines.extend(build_notice(app_build, &d.build));
        }
        None => lines.push("daemon  not running".to_string()),
    }
    lines
}

/// The `ctl version` lines for a daemon that answers but predates
/// `DaemonInfo`, as one left running across an upgrade does.
pub fn format_old_daemon(app_version: &str, app_build: &str) -> Vec<String> {
    vec![
        format!("app     {app_version} build {app_build}"),
        "daemon  running, build unknown (older than this app)".to_string(),
        "Restart the daemon to finish the upgrade (overseer ctl restart, or Settings).".to_string(),
    ]
}

/// Ask a running daemon about itself, without starting one.
async fn version() -> anyhow::Result<()> {
    let (app_version, app_build) = (env!("CARGO_PKG_VERSION"), overseer_proto::current_build());
    let lines = match Client::connect(socket_path()).await {
        Ok(client) => match client.request(Request::DaemonInfo).await {
            Ok(Response::DaemonInfo(info)) => format_version(app_version, app_build, Some(&info)),
            // An old daemon drops the connection or refuses the unknown request.
            Ok(Response::Error { .. }) | Err(_) => format_old_daemon(app_version, app_build),
            Ok(other) => bail!("unexpected reply: {other:?}"),
        },
        Err(_) => format_version(app_version, app_build, None),
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

pub async fn run(cmd: CtlCmd) -> anyhow::Result<()> {
    if matches!(cmd, CtlCmd::Version) {
        return version().await;
    }
    // Never starts a daemon: a report says when none is running.
    if let CtlCmd::BugReport {
        what,
        slots,
        post,
        repo,
    } = cmd
    {
        return match post {
            Some(path) => crate::bug_report::post(&path, &repo),
            None => {
                let slots = slots
                    .iter()
                    .map(|s| parse_slot(s))
                    .collect::<Result<Vec<_>, _>>()?;
                crate::bug_report::write(text_or_stdin(what.unwrap_or_default())?, &slots).await
            }
        };
    }
    if matches!(cmd, CtlCmd::StopAll) {
        // Never starts a daemon: with none running there is nothing for it
        // to end, and a caller (uninstall) then falls back to the pid files.
        let client = Client::connect(socket_path())
            .await
            .map_err(|_| anyhow::anyhow!("no daemon is running"))?;
        return expect_ok(client.request(Request::StopAll).await?);
    }
    let client = connect().await?;
    match cmd {
        CtlCmd::Version => unreachable!("handled before connecting"),
        CtlCmd::Restart { .. } => unreachable!("handled by agent::restart"),
        CtlCmd::Status => match client.request(Request::ListSlots).await? {
            Response::Slots(slots) => {
                for s in &slots {
                    println!("{}", format_slot(s));
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Start {
            n,
            cwd,
            label,
            prompt,
            cmd,
        } => {
            let cwd = std::path::absolute(&cwd).context("resolve --cwd")?;
            let command = (!cmd.is_empty()).then_some(cmd);
            expect_ok(
                client
                    .request(Request::StartSlot {
                        id: n,
                        label,
                        cwd,
                        command,
                        prompt,
                    })
                    .await?,
            )
        }
        CtlCmd::Stop { n } => expect_ok(client.request(Request::StopSlot { id: n }).await?),
        CtlCmd::Resume { n } => expect_ok(client.request(Request::ResumeSlot { id: n }).await?),
        CtlCmd::ResumeAll => print_text_or_queued(client.request(Request::ResumeAll).await?),
        CtlCmd::ResumeSession { session_id } => print_text_or_queued(
            client
                .request(Request::ResumeSession { session_id })
                .await?,
        ),
        CtlCmd::Send { n, text, raw: true } => {
            // Text and Enter go apart: Claude Code reads a long burst as a
            // paste, and an Enter inside a paste is a newline, not a submit.
            client.send_input(n, text.as_bytes()).await?;
            synced(&client).await?;
            tokio::time::sleep(RAW_RETURN_DELAY).await;
            client.send_input(n, b"\r").await?;
            synced(&client).await
        }
        CtlCmd::Send {
            n,
            text,
            raw: false,
        } => {
            let from = env_slot();
            print_text_or_queued(
                client
                    .request(Request::SendRelay { from, to: n, text })
                    .await?,
            )
        }
        CtlCmd::Commit { message, paths } => print_brain_text(
            client
                .request(Request::Commit {
                    from: env_slot(),
                    paths,
                    message,
                })
                .await?,
        ),
        CtlCmd::Journal { section, text } => print_brain_text(
            client
                .request(Request::AppendJournal {
                    from: env_slot(),
                    section,
                    text: text_or_stdin(text)?,
                })
                .await?,
        ),
        CtlCmd::CurrentSession { slot, text } => {
            let named = slot.as_deref().map(parse_slot).transpose()?;
            let slot = session_slot(named, env_slot())?;
            print_brain_text(
                client
                    .request(Request::UpdateCurrentSession {
                        slot,
                        text: text_or_stdin(text)?,
                    })
                    .await?,
            )
        }
        CtlCmd::NotesSync { confirm } => print_brain_text(
            client
                .request(Request::SyncNotes {
                    from: env_slot(),
                    confirm,
                })
                .await?,
        ),
        CtlCmd::NotesRestore { path, rev } => print_brain_text(
            client
                .request(Request::RestoreNotesFile {
                    from: env_slot(),
                    path,
                    rev,
                })
                .await?,
        ),
        CtlCmd::Bd { args } => {
            let stdin = piped_stdin(&args);
            match client
                .request(Request::RunBd {
                    from: env_slot(),
                    args,
                    stdin,
                })
                .await?
            {
                Response::BdOutput {
                    code,
                    stdout,
                    stderr,
                } => {
                    use std::io::Write;
                    let _ = std::io::stdout().write_all(stdout.as_bytes());
                    let _ = std::io::stderr().write_all(stderr.as_bytes());
                    let _ = std::io::stdout().flush();
                    std::process::exit(if code < 0 { 1 } else { code });
                }
                Response::Error { message } => bail!("{message}"),
                other => bail!("unexpected reply: {other:?}"),
            }
        }
        CtlCmd::Brain { json } => match client.request(Request::BrainStatus).await? {
            Response::Brain(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    for l in format_brain(&v) {
                        println!("{l}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Locks { json } => match client.request(Request::ListLocks).await? {
            Response::Locks(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    for l in format_locks(&v, now_secs()) {
                        println!("{l}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Claim {
            slot,
            target,
            reason,
        } => print_text_or_queued(
            client
                .request(Request::ClaimTarget {
                    slot,
                    target,
                    reason,
                    item: None,
                })
                .await?,
        ),
        CtlCmd::Relay {
            action: RelayCmd::Drop { id, to },
        } => print_text_or_queued(
            client
                .request(Request::DropRelays {
                    from: env_slot(),
                    id,
                    to,
                })
                .await?,
        ),
        CtlCmd::ForceRelease { target } => print_text_or_queued(
            client
                .request(Request::ForceRelease {
                    target,
                    holder: None,
                })
                .await?,
        ),
        CtlCmd::Items { json } => match client.request(Request::ListWorkItems).await? {
            Response::Work(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    for l in format_work(&v) {
                        println!("{l}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Assign {
            slot,
            key,
            yes,
            move_owner,
        } => match client
            .request(Request::Assign {
                key,
                slot,
                confirm: yes,
                move_owner,
            })
            .await?
        {
            Response::NeedsConfirm { message } => {
                println!("{message}");
                std::process::exit(2);
            }
            other => expect_ok(other),
        },
        CtlCmd::Release {
            first,
            target: None,
        } => expect_ok(client.request(Request::Release { key: first }).await?),
        CtlCmd::Release {
            first,
            target: Some(target),
        } => print_text_or_queued(
            client
                .request(Request::ReleaseTarget {
                    slot: parse_slot(&first)?,
                    target,
                })
                .await?,
        ),
        CtlCmd::Refresh => match client.request(Request::RefreshWorkItems).await? {
            Response::Work(v) => {
                for l in format_sources(&v) {
                    println!("{l}");
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Kickoff { n } => match client.request(Request::Kickoff { slot: n }).await? {
            Response::Text { text } => {
                println!("{text}");
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Card { slot, json } => {
            let slot = parse_slot(&slot)?;
            match client.request(Request::Reentry { slot }).await? {
                Response::Reentry(card) => {
                    if json {
                        println!("{}", serde_json::to_string(&card)?);
                    } else {
                        for l in card_text(slot, card.as_ref()) {
                            println!("{l}");
                        }
                    }
                    Ok(())
                }
                Response::Error { message } => bail!("{message}"),
                other => bail!("unexpected reply: {other:?}"),
            }
        }
        CtlCmd::Events { slot } => {
            let only = slot.as_deref().map(parse_slot).transpose()?;
            let mut frames = client.subscribe();
            while let Some(frame) = frames.recv().await {
                let overseer_proto::frame::Frame::Event(e) = frame else {
                    continue;
                };
                if shown_event(&e, only) {
                    println!("{}", serde_json::to_string(&e)?);
                }
            }
            if client.inbox_overflowed() {
                bail!(
                    "events came faster than they were printed; the daemon dropped the connection"
                );
            }
            Ok(())
        }
        CtlCmd::Board { json } => match client.request(Request::GetBoard).await? {
            Response::Board(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    println!("{}", format_board(&v, now_secs(), &user_name()));
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Attention { json, all } => match client.request(Request::Attention).await? {
            Response::Attention(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    for l in attention_lines(&v, now_secs(), all) {
                        println!("{l}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Timeline { json } => match client.request(Request::Timeline).await? {
            Response::Timeline(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v)?);
                } else {
                    for l in timeline_lines(&v, local_hhmm) {
                        println!("{l}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Usage { days } => match client.request(Request::Usage { days }).await? {
            Response::Text { text } => {
                print!("{text}");
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Eod { json, target } => {
            let target_quarters = target.map(target_to_quarters).transpose()?;
            match client
                .request(Request::EndOfDay { target_quarters })
                .await?
            {
                Response::EndOfDay(d) => {
                    if json {
                        println!("{}", serde_json::to_string(&d)?);
                    } else {
                        for l in format_draft(&d) {
                            println!("{l}");
                        }
                    }
                    Ok(())
                }
                Response::Error { message } => bail!("{message}"),
                other => bail!("unexpected reply: {other:?}"),
            }
        }
        CtlCmd::Plan { json, action } => run_plan(&client, json, action).await,
        CtlCmd::Settings { json, action } => run_settings(&client, json, action).await,
        CtlCmd::Summary { text } => print_brain_text(
            client
                .request(Request::SetBoardSummary {
                    from: env_slot(),
                    text: text_or_stdin(text)?,
                })
                .await?,
        ),
        CtlCmd::StatusOf { slot } => print_brain_text(
            client
                .request(Request::RequestStatus {
                    from: env_slot(),
                    slot: parse_slot(&slot)?,
                })
                .await?,
        ),
        CtlCmd::Report { text } => {
            let Some(slot) = env_slot() else {
                bail!("report needs a slot; run it from a session");
            };
            print_brain_text(
                client
                    .request(Request::ReportProgress {
                        slot,
                        text: text_or_stdin(text)?,
                        step: None,
                        step_state: None,
                    })
                    .await?,
            )
        }
        CtlCmd::Approvals { json } => match client.request(Request::CoordStatus).await? {
            Response::Coord(v) => {
                if json {
                    println!("{}", serde_json::to_string(&v.approvals)?);
                } else {
                    for line in format_approvals(&v.approvals, now_secs()) {
                        println!("{line}");
                    }
                }
                Ok(())
            }
            Response::Error { message } => bail!("{message}"),
            other => bail!("unexpected reply: {other:?}"),
        },
        CtlCmd::Approve { id, edit } => {
            let decision = match edit {
                Some(text) => ApprovalDecision::Edit { text },
                None => ApprovalDecision::Approve,
            };
            decide_approval(&client, id, decision).await
        }
        CtlCmd::Skip { id } => decide_approval(&client, id, ApprovalDecision::Skip).await,
        CtlCmd::Ask { action } => run_ask(&client, action).await,
        CtlCmd::Shutdown => expect_ok(client.request(Request::Shutdown).await?),
        CtlCmd::StopAll => unreachable!("handled before connecting"),
        CtlCmd::BugReport { .. } => unreachable!("handled before connecting"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brain_summary_says_where_the_folder_stands_against_its_remote() {
        let v = BrainView {
            on: true,
            entries: vec![],
            last_backup: None,
            last_sync: None,
            push_problem: None,
            brain_dir: None,
            notes_dir: None,
            remote: Some(overseer_proto::NotesRemote {
                ahead: 65,
                behind: 4,
                checked_at: 100,
                fetch_error: Some("could not resolve host".into()),
            }),
            last_push: Some(BrainRun {
                at: 90,
                ok: true,
                detail: String::new(),
            }),
        };
        let lines = format_brain(&v);
        assert!(
            lines.contains(&format!("last push  {}  ok", local_hhmm(90))),
            "{lines:?}"
        );
        assert!(
            lines.contains(&format!(
                "remote  65 ahead  4 behind  checked {}  fetch failed: could not resolve host",
                local_hhmm(100)
            )),
            "{lines:?}"
        );
    }

    #[test]
    fn settings_lines_group_keys_and_show_errors() {
        use overseer_proto::settings::{Setting, SettingKind, SettingValue};
        let row =
            |key: &str, group: &str, applies: Applies, in_file: bool, restart: bool| Setting {
                key: key.into(),
                group: group.into(),
                kind: SettingKind::List,
                applies,
                value: SettingValue::List(vec!["a.md".into()]),
                default: SettingValue::List(vec![]),
                in_file,
                restart_needed: restart,
                note: None,
            };
        let v = SettingsView {
            config_path: "/tmp/demo/config.toml".into(),
            file_hash: String::new(),
            load_error: Some("bad line 3".into()),
            settings: vec![
                row("shared_files", "Notes", Applies::Restart, true, true),
                row("jira_command", "Commands", Applies::ReadOnly, false, false),
                row("bd_command", "Commands", Applies::ReadOnly, true, false),
            ],
            targets_path: "/tmp/demo/targets.toml".into(),
            targets_note: "3 built-in patterns; /tmp/demo/targets.toml does not exist".into(),
            targets_error: Some("broken".into()),
            jira_token: Default::default(),
            bitbucket_token: Default::default(),
            daemon: DaemonInfo {
                version: "0.1.0".into(),
                build: "dev".into(),
                pid: 1,
                started_at: 0,
                exe: "/tmp/demo/overseer".into(),
            },
        };
        assert_eq!(
            format_settings(&v),
            vec![
                "config.toml: /tmp/demo/config.toml",
                "Notes",
                r#"  shared_files = ["a.md"]  (from the file)  restart needed"#,
                "Commands",
                r#"  jira_command = ["a.md"]  (default)  read-only"#,
                r#"  bd_command = ["a.md"]  (from the file)  read-only"#,
                "targets.toml: 3 built-in patterns; /tmp/demo/targets.toml does not exist",
                "config.toml error: bad line 3",
                "targets.toml error: broken",
            ]
        );
    }

    #[test]
    fn version_lines_show_both_builds_and_the_notice() {
        let info = DaemonInfo {
            version: "0.1.0".into(),
            build: "abc1234-202611140930".into(),
            pid: 4242,
            started_at: 1_700_000_000,
            exe: "/Applications/Overseer.app/Contents/MacOS/overseer".into(),
        };
        let lines = format_version("0.1.0", "def5678-202611141000", Some(&info));
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "app     0.1.0 build def5678-202611141000");
        let prefix = "daemon  0.1.0 build abc1234-202611140930  pid 4242  since ";
        let clock = lines[1].strip_prefix(prefix).expect(&lines[1]);
        let b = clock.as_bytes();
        assert!(
            b.len() == 5
                && b[2] == b':'
                && clock.chars().filter(|c| c.is_ascii_digit()).count() == 4,
            "{clock}"
        );
        assert_eq!(
            lines[2],
            build_notice("def5678-202611141000", "abc1234-202611140930").unwrap()
        );
        // Same build: no notice. Dev builds never warn.
        assert_eq!(
            format_version("0.1.0", "abc1234-202611140930", Some(&info)).len(),
            2
        );
        assert_eq!(format_version("0.1.0", "dev", Some(&info)).len(), 2);
        assert_eq!(
            format_version("0.1.0", "dev", None),
            vec![
                "app     0.1.0 build dev".to_string(),
                "daemon  not running".to_string()
            ]
        );
    }
    use overseer_proto::{AttentionItem, AttentionKind, ReportKind};

    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCmd,
    }

    #[test]
    fn locks_lines_show_pins_and_relay_states() {
        use overseer_proto::{Claim, Relay, Sender};
        let relay = |id, to, state, held: Option<&str>, text: &str| Relay {
            id,
            at: 100,
            from: Sender::You,
            to,
            text: text.into(),
            state,
            delivered_at: None,
            dropped_at: (state == RelayState::Dropped).then_some(5),
            kind: overseer_proto::RelayKind::Note,
            drop_reason: (state == RelayState::Dropped).then(|| "session ended".into()),
            held: held.map(Into::into),
            held_since: None,
        };
        let v = LockView {
            claims: vec![Claim {
                target: "argo:uat/demo-api".into(),
                slot: 1,
                kind: ClaimKind::Pin,
                reason: None,
                item: Some("DEMO-12".into()),
                since: 0,
                last_used: 0,
                pin_revision: Some("abc123".into()),
            }],
            waits: vec![],
            relays: vec![
                Relay {
                    drop_reason: Some("replaced by plan 20's kickoff".into()),
                    ..relay(5, 3, RelayState::Dropped, None, "start on DEMO-1")
                },
                relay(4, 3, RelayState::Dropped, None, "status?"),
                relay(
                    3,
                    2,
                    RelayState::Pending,
                    Some("session is working"),
                    "hello",
                ),
                relay(2, 2, RelayState::Pending, None, "again"),
                relay(1, 2, RelayState::Delivered, None, "seen"),
            ],
            flag_after_secs: 3600,
            compact_warn_pct: 85,
        };
        let at = local_hhmm(0);
        assert_eq!(
            format_locks(&v, 100 + 32 * 60),
            vec![
                format!("argo:uat/demo-api  S1  pin  since {at}  for DEMO-12  at abc123"),
                "relay #5  S3  dropped: replaced by plan 20's kickoff  start on DEMO-1".to_string(),
                "relay #4  S3  dropped: session ended  status?".to_string(),
                "relay #3  S2  pending 32m (session is working)  hello".to_string(),
                "relay #2  S2  pending 32m  again".to_string(),
            ]
        );
    }

    #[test]
    fn only_a_dash_argument_asks_for_stdin() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(wants_stdin(&v(&["create", "--body-file", "-"])));
        assert!(wants_stdin(&v(&["create", "--body-file=-"])));
        assert!(!wants_stdin(&v(&["list"])));
        assert!(!wants_stdin(&v(&["create", "--title", "a-b", "-x"])));
    }

    #[test]
    fn short_age_counts_minutes_hours_and_days() {
        assert_eq!(short_age(59), "0m");
        assert_eq!(short_age(32 * 60), "32m");
        assert_eq!(short_age(5 * 3600), "5h");
        assert_eq!(short_age(3 * 86_400), "3d");
        assert_eq!(short_age(-30), "0m");
    }

    #[test]
    fn relay_drop_takes_an_id_or_a_slot() {
        use clap::Parser;
        let drop = |args: &[&str]| {
            let mut all = vec!["t", "relay", "drop"];
            all.extend_from_slice(args);
            Cli::try_parse_from(all).map(|cli| match cli.cmd {
                CtlCmd::Relay {
                    action: RelayCmd::Drop { id, to },
                } => (id, to),
                _ => panic!("not relay drop"),
            })
        };
        assert_eq!(drop(&["7"]).unwrap(), (Some(7), None));
        assert_eq!(drop(&["--to", "S2"]).unwrap(), (None, Some(2)));
        assert_eq!(drop(&["--to", "2"]).unwrap(), (None, Some(2)));
        assert!(drop(&[]).is_err(), "needs an id or a slot");
        assert!(drop(&["7", "--to", "S2"]).is_err(), "not both");
        assert!(drop(&["--to", "S9"]).is_err(), "no such slot");
    }

    #[test]
    fn prompt_may_start_with_a_dash() {
        use clap::Parser;
        for p in ["- fix login", "--help me"] {
            let cli =
                Cli::try_parse_from(["t", "start", "3", "--cwd", "/tmp", "--prompt", p]).unwrap();
            match cli.cmd {
                CtlCmd::Start { prompt, .. } => assert_eq!(prompt.as_deref(), Some(p)),
                _ => panic!("not start"),
            }
        }
    }

    fn view(beads_at: Option<i64>) -> WorkView {
        use overseer_proto::SourceStatus;
        WorkView {
            notes_off: None,
            usage: Vec::new(),
            items: vec![WorkItem {
                key: "ov-3".into(),
                kind: ItemKind::Bead,
                title: "ov-3".into(),
                status: "unknown".into(),
                priority: None,
                parent: None,
                owner: Some(4),
                in_list: false,
                folder: None,
                stage: None,
                stage_since: None,
            }],
            sources: vec![
                SourceStatus {
                    name: "beads".into(),
                    ok: beads_at.is_some(),
                    count: 4,
                    at: beads_at,
                    message: beads_at.is_none().then(|| "not read yet".into()),
                },
                SourceStatus {
                    name: "jira".into(),
                    ok: false,
                    count: 0,
                    at: None,
                    message: Some("acli not found".into()),
                },
            ],
            notices: vec![],
            sprint: None,
            prs: Vec::new(),
            sprint_day: None,
        }
    }

    #[test]
    fn owned_item_not_read_yet_is_not_called_gone() {
        assert_eq!(
            format_work(&view(None)),
            [
                "beads  not read yet",
                "jira  acli not found",
                "ov-3  unknown  S4  ov-3  (not read yet)"
            ]
        );
        let lines = format_work(&view(Some(0)));
        assert_eq!(lines[2], "ov-3  unknown  S4  ov-3  (left the list)");
    }

    #[test]
    fn refresh_prints_the_source_lines() {
        assert_eq!(
            format_sources(&view(None)),
            ["beads  not read yet", "jira  acli not found"]
        );
    }

    #[test]
    fn resumable_status_line() {
        let s = SlotInfo {
            id: 3,
            label: "eks".into(),
            cwd: None,
            command: None,
            state: SlotState::Resumable {
                session_id: "abc".into(),
                at: 1,
            },
            cols: 80,
            rows: 24,
            activity: None,
            session_note: None,
            held: false,
            usage: None,
        };
        assert_eq!(format_slot(&s), "S3  resumable  eks");
    }

    fn slot_info(
        id: SlotId,
        label: &str,
        state: SlotState,
        kind: Option<ActivityKind>,
    ) -> SlotInfo {
        SlotInfo {
            id,
            label: label.into(),
            cwd: None,
            command: None,
            state,
            cols: 80,
            rows: 24,
            activity: kind.map(|kind| overseer_proto::Activity {
                kind,
                since: 700,
                now_doing: None,
                reason: None,
                idle_wait: false,
                question: false,
                failed: false,
                background: None,
            }),
            session_note: None,
            held: false,
            usage: None,
        }
    }

    fn board(summary: Option<overseer_proto::Summary>) -> BoardView {
        use overseer_proto::{Claim, CoordView, Relay, Report, Sender, Wait};
        let running = SlotState::Running { pid: 1, since: 0 };
        let mut work = view(Some(0));
        work.items[0].owner = Some(3);
        work.items[0].in_list = true;
        work.items.push(WorkItem {
            key: "DEMO-12".into(),
            kind: ItemKind::Ticket,
            title: "Widget wiring".into(),
            status: "open".into(),
            priority: None,
            parent: None,
            owner: Some(3),
            in_list: true,
            folder: None,
            stage: None,
            stage_since: None,
        });
        let claim = |target: &str, slot| Claim {
            target: target.into(),
            slot,
            kind: ClaimKind::Claim,
            reason: None,
            item: None,
            since: 100,
            last_used: 100,
            pin_revision: None,
        };
        BoardView {
            slots: vec![
                slot_info(0, "", SlotState::Empty, None),
                slot_info(1, "api", running.clone(), Some(ActivityKind::Idle)),
                slot_info(2, "", SlotState::Exited { code: None, at: 1 }, None),
                slot_info(3, "demo lane", running.clone(), Some(ActivityKind::Working)),
                slot_info(4, "", running, Some(ActivityKind::NeedsYou)),
            ],
            work,
            locks: LockView {
                claims: vec![claim("repo:demo-api:main", 3)],
                waits: vec![Wait {
                    target: "argo:uat/root".into(),
                    slot: 3,
                    at: 200,
                    reason: None,
                }],
                relays: vec![Relay {
                    id: 1,
                    at: 0,
                    from: Sender::You,
                    to: 3,
                    text: "hi".into(),
                    state: RelayState::Pending,
                    delivered_at: None,
                    dropped_at: None,
                    kind: overseer_proto::RelayKind::Note,
                    drop_reason: None,
                    held: None,
                    held_since: None,
                }],
                flag_after_secs: 3600,
                compact_warn_pct: 85,
            },
            coord: CoordView {
                summary,
                plans: vec![PlanRecord {
                    id: 2,
                    at: 400,
                    plan: Plan {
                        summary: "two lanes".into(),
                        slots: vec![],
                    },
                    state: PlanState::Pending,
                    decided_at: None,
                    edited: false,
                    warnings: vec![],
                    outcome: vec![],
                }],
                reports: vec![Report {
                    id: 1,
                    at: 500,
                    slot: 3,
                    kind: ReportKind::Report,
                    text: "tests green".into(),
                }],
                status_asked: vec![(3, 600)],
                status_round: None,
                approvals: Vec::new(),
                asks: Vec::new(),
                kickoffs: Vec::new(),
                slots: Vec::new(),
            },
        }
    }

    #[test]
    fn board_text_lists_summary_slots_work_locks_and_plan() {
        let v = board(Some(overseer_proto::Summary {
            at: 300,
            text: "Two lanes running.".into(),
        }));
        let text = format_board(&v, 1000, "Demo");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!("Summary ({}): Two lanes running.", local_hhmm(300))
        );
        assert_eq!(lines[1], "S0  empty");
        assert_eq!(lines[2], "S1 api  idle 5m");
        assert_eq!(lines[3], "S2  exited");
        assert_eq!(
            lines[4],
            format!(
                "S3 demo lane  working 5m  owns ov-3, DEMO-12  holds repo:demo-api:main  waiting argo:uat/root  1 relays pending  status asked {}",
                local_hhmm(600)
            )
        );
        assert_eq!(
            lines[5],
            format!("  last report {}: tests green", local_hhmm(500))
        );
        assert_eq!(lines[6], "S4  needs you 5m");
        let work_at = lines.iter().position(|l| *l == "Work items:").unwrap();
        assert_eq!(
            lines[work_at + 1],
            "beads  ok  4 items  ".to_owned() + &local_hhmm(0)
        );
        let locks_at = lines.iter().position(|l| *l == "Locks:").unwrap();
        assert!(locks_at > work_at);
        assert!(lines[locks_at + 1].starts_with("repo:demo-api:main  S3  claim  since "));
        assert_eq!(
            lines.last().unwrap(),
            &format!("Plan 2 waiting for Demo since {}", local_hhmm(400))
        );
    }

    #[test]
    fn board_text_drops_a_last_report_from_an_earlier_session() {
        let mut v = board(None);
        // S3's report was made at 500; its session now started at 700.
        v.slots[3].state = SlotState::Running { pid: 2, since: 700 };
        let text = format_board(&v, 1000, "Demo");
        assert!(!text.contains("last report"), "{text}");
        // A report from the new session shows.
        v.coord.reports.push(overseer_proto::Report {
            id: 2,
            at: 800,
            slot: 3,
            kind: ReportKind::Report,
            text: "schema done".into(),
        });
        let text = format_board(&v, 1000, "Demo");
        assert!(
            text.contains(&format!("  last report {}: schema done", local_hhmm(800))),
            "{text}"
        );
        assert!(!text.contains("tests green"), "{text}");
    }

    #[test]
    fn board_text_without_summary_says_none_yet() {
        let mut v = board(None);
        v.coord.plans.clear();
        let text = format_board(&v, 1000, "Demo");
        assert_eq!(text.lines().next().unwrap(), "Summary: none yet");
        assert!(!text.contains("waiting for Demo"), "{text}");
    }

    #[test]
    fn plan_text_shows_slots_warnings_and_outcome() {
        use overseer_proto::{PlanSlot, PlanTarget, PlanWorktree};
        let rec = PlanRecord {
            id: 7,
            at: 0,
            plan: Plan {
                summary: "Ship the widget".into(),
                slots: vec![PlanSlot {
                    slot: 3,
                    label: "demo lane".into(),
                    items: vec!["DEMO-12".into(), "ov-3".into()],
                    moves: vec![],
                    targets: vec![PlanTarget {
                        target: "repo:demo-api:main".into(),
                        reason: None,
                    }],
                    worktree: Some(PlanWorktree {
                        repo: "/srv/demo-api".into(),
                        ticket: "DEMO-12".into(),
                    }),
                    cwd: None,
                    kickoff: String::new(),
                    rules: vec!["Do not deploy before S2 merges".into()],
                }],
            },
            state: PlanState::Approved,
            decided_at: Some(0),
            edited: true,
            warnings: vec!["S3 is running; it will be told to work in /x but not moved".into()],
            outcome: vec!["S3: assigned DEMO-12, ov-3".into()],
        };
        let at = local_hhmm(0);
        assert_eq!(
            format_plan(&rec),
            format!(
                "Plan 7  approved {at} (edited)  proposed {at}\n  Ship the widget\n  S3 demo lane  items DEMO-12, ov-3  targets repo:demo-api:main  worktree /srv/demo-api DEMO-12\n    rule: Do not deploy before S2 merges\n  warning: S3 is running; it will be told to work in /x but not moved\n  S3: assigned DEMO-12, ov-3"
            )
        );
    }

    fn attention(
        kind: AttentionKind,
        slot: Option<SlotId>,
        pr: Option<(&str, u64)>,
        since: i64,
        text: &str,
    ) -> AttentionItem {
        AttentionItem {
            key: "k".into(),
            kind,
            slot,
            pr: pr.map(|(r, id)| (r.to_string(), id)),
            url: None,
            since,
            text: text.into(),
            dismissed: false,
        }
    }

    #[test]
    fn attention_lines_leave_out_dismissed_rows_unless_all() {
        let mut gone = attention(AttentionKind::NeedsYou, Some(3), None, 1000, "prompt");
        gone.dismissed = true;
        let v = AttentionView {
            items: vec![
                gone,
                attention(AttentionKind::LogGap, Some(2), None, 1000, "no log for 20m"),
            ],
        };
        assert_eq!(
            attention_lines(&v, 1300, false),
            vec!["  5m  S2  no log for 20m".to_string()]
        );
        assert_eq!(
            attention_lines(&v, 1300, true),
            vec![
                "  5m  S3  prompt  (dismissed)".to_string(),
                "  5m  S2  no log for 20m".to_string(),
            ]
        );
        let only_dismissed = AttentionView {
            items: vec![v.items[0].clone()],
        };
        assert_eq!(
            attention_lines(&only_dismissed, 1300, false),
            vec!["Nothing waiting on you.".to_string()]
        );
    }

    #[test]
    fn attention_lines_format() {
        let v = AttentionView {
            items: vec![
                attention(
                    AttentionKind::NeedsYou,
                    Some(3),
                    None,
                    1000,
                    "wants to run a command",
                ),
                attention(
                    AttentionKind::PrBuildFailed,
                    Some(2),
                    Some(("demo-api", 7)),
                    1000 - 7200,
                    "build failed",
                ),
                attention(
                    AttentionKind::PrComments,
                    None,
                    Some(("demo-api", 9)),
                    1000,
                    "2 new comments",
                ),
            ],
        };
        assert_eq!(
            attention_lines(&v, 1000 + 300, false),
            vec![
                "  5m  S3  wants to run a command".to_string(),
                "  2h  demo-api#7 S2  build failed".to_string(),
                "  5m  demo-api#9  2 new comments".to_string(),
            ]
        );
    }

    #[test]
    fn attention_lines_skip_kinds_this_build_does_not_know() {
        let v = AttentionView {
            items: vec![
                attention(AttentionKind::Other, Some(1), None, 1000, "from the future"),
                attention(AttentionKind::LogGap, Some(2), None, 1000, "no log for 20m"),
            ],
        };
        assert_eq!(
            attention_lines(&v, 1000 + 300, false),
            vec!["  5m  S2  no log for 20m".to_string()]
        );
    }

    #[test]
    fn attention_lines_say_nothing_waits_when_only_unknown_kinds_are_left() {
        let v = AttentionView {
            items: vec![attention(
                AttentionKind::Other,
                Some(1),
                None,
                1000,
                "future",
            )],
        };
        assert_eq!(
            attention_lines(&v, 1300, false),
            vec!["Nothing waiting on you.".to_string()]
        );
    }

    #[test]
    fn attention_lines_say_when_nothing_waits() {
        assert_eq!(
            attention_lines(&AttentionView::default(), 0, false),
            vec!["Nothing waiting on you.".to_string()]
        );
    }

    #[test]
    fn ctl_attention_parses_with_json_flag() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "attention", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Attention {
                json: true,
                all: false
            }
        ));
        let cli = Cli::try_parse_from(["x", "attention", "--all"]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Attention {
                json: false,
                all: true
            }
        ));
    }

    #[test]
    fn the_draft_prints_problems_tickets_and_hours() {
        use overseer_proto::{DayProblem, EpicHours, TicketMinutes};
        let mut d = DayDraft {
            id: 1,
            day: "2026-11-26".into(),
            target_quarters: 30,
            split_ok: true,
            problems: vec![
                DayProblem {
                    text: "No log for the afternoon".into(),
                    slot: Some(2),
                    path: None,
                },
                DayProblem {
                    text: "Log is empty".into(),
                    slot: None,
                    path: Some("/nonexistent-demo/log.md".into()),
                },
            ],
            tickets: vec![TicketMinutes {
                ticket: "DEMO-2".into(),
                minutes: 90.0,
                epic: Some("DEMO-1".into()),
            }],
            epics: vec![
                EpicHours {
                    key: "DEMO-1".into(),
                    summary: "Demo epic".into(),
                    quarters: 13,
                    derived_hours: 3.1,
                    tickets: vec!["DEMO-2".into()],
                },
                EpicHours {
                    key: "DEMO-9".into(),
                    summary: "Other epic".into(),
                    quarters: 17,
                    derived_hours: 4.0,
                    tickets: vec![],
                },
            ],
            fit: Some("Close to the logs".into()),
            target_fixed: false,
            usage: vec![overseer_proto::TicketUsage {
                ticket: "DEMO-2".into(),
                cost: 1.5,
                active_minutes: 41.6,
                tokens: 12_000,
            }],
        };
        let text = format_draft(&d).join("\n");
        assert!(text.contains("Problems"), "{text}");
        assert!(text.contains(&format!("({})", slot_name(2))), "{text}");
        assert!(text.contains("/nonexistent-demo/log.md"), "{text}");
        assert!(text.contains("Minutes per ticket"), "{text}");
        assert!(text.contains("DEMO-2  90 min"), "{text}");
        assert!(
            text.contains("DEMO-1  Demo epic  3.25 h (from sessions 3.10 h)"),
            "{text}"
        );
        assert!(text.contains("Total 7.50 of 7.50 h"), "{text}");
        assert!(
            text.contains("Claude cost per ticket\n  DEMO-2  $1.50  42 min active  12000 tokens"),
            "{text}"
        );
        assert!(text.contains("Close to the logs"), "{text}");
        d.split_ok = false;
        let text = format_draft(&d).join("\n");
        assert!(text.contains("No hours: the split did not run."), "{text}");
        assert!(!text.contains("Total"), "{text}");
    }

    #[test]
    fn the_eod_target_must_be_whole_quarter_hours() {
        assert_eq!(target_to_quarters(9.0).unwrap(), 36);
        assert_eq!(target_to_quarters(8.75).unwrap(), 35);
        assert!(target_to_quarters(8.8).is_err());
        assert!(target_to_quarters(0.0).is_err());
        assert!(target_to_quarters(-1.0).is_err());
        assert!(target_to_quarters(f64::NAN).is_err());
    }

    #[test]
    fn ctl_eod_parses_target_and_json() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "eod", "--target", "9", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Eod {
                json: true,
                target: Some(t)
            } if t == 9.0
        ));
    }

    fn demo_card() -> ReentryCard {
        use overseer_proto::{RanCommand, SelfReport, SideRemark, Stamped};
        ReentryCard {
            slot: 2,
            since: 1_000_000,
            edited: vec!["charts/demo-api/values-uat.yaml".into(), "notes.md".into()],
            ran: vec![RanCommand {
                line: "kubectl top pods (uat)".into(),
                envs: vec![EnvName::Uat],
                write: false,
            }],
            touched: vec![EnvName::Uat, EnvName::Prod],
            applied: vec!["helm upgrade demo-api (uat)".into()],
            remarks: vec![SideRemark {
                agent: "reviewer".into(),
                text: "looks fine".into(),
                at: 1_000_050,
            }],
            refused: Vec::new(),
            compacted: Vec::new(),
            version_note: None,
            self_report: Some(SelfReport {
                text: "UAT values done\n".into(),
                at: 1_000_100,
                stale: 3,
                stale_commands: 1,
            }),
            haiku: Some(Stamped {
                text: "Lowered UAT CPU requests.".into(),
                at: 1_000_200,
            }),
        }
    }

    #[test]
    fn a_card_prints_as_the_panel_shows_it() {
        let t = |at| local_hhmm(at);
        assert_eq!(
            card_text(2, Some(&demo_card())),
            [
                format!("S2, since you looked ({})", t(1_000_000)),
                format!("Haiku ({}): Lowered UAT CPU requests.", t(1_000_200)),
                format!(
                    "Session ({}, 2 edits and 1 command after it): UAT values done",
                    t(1_000_100)
                ),
                "  edited: charts/demo-api/values-uat.yaml, notes.md".into(),
                "  ran: kubectl top pods (uat)".into(),
                "  touched: uat, prod".into(),
                "  applied: helm upgrade demo-api (uat)".into(),
                format!("  side agent reviewer ({}): \"looks fine\"", t(1_000_050)),
            ]
        );
        assert_eq!(card_text(3, None), ["S3: nothing new since you looked"]);
    }

    #[test]
    fn events_for_a_slot_are_its_slot_conversation_and_card() {
        let card = Event::ReentryChanged(demo_card());
        assert!(shown_event(&card, None));
        assert!(shown_event(&card, Some(2)));
        assert!(!shown_event(&card, Some(3)));
        let timeline = Event::TimelineChanged(DayView {
            day: "2026-12-02".into(),
            start: 0,
            now: 0,
            rows: vec![],
        });
        assert!(shown_event(&timeline, None));
        assert!(!shown_event(&timeline, Some(2)));
        let unknown = Event::Unknown {
            kind: "Later".into(),
        };
        assert!(!shown_event(&unknown, None));
    }

    #[test]
    fn ctl_approvals_parse() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "approvals"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Approvals { json: false }));
        let cli = Cli::try_parse_from(["x", "approve", "7"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Approve { id: 7, edit: None }));
        let cli = Cli::try_parse_from(["x", "approve", "7", "--edit", "- new text"]).unwrap();
        assert!(
            matches!(cli.cmd, CtlCmd::Approve { id: 7, edit: Some(ref t) } if t == "- new text")
        );
        let cli = Cli::try_parse_from(["x", "skip", "7"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Skip { id: 7 }));
        assert!(Cli::try_parse_from(["x", "skip"]).is_err());
    }

    #[test]
    fn ask_subcommands_parse() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "ask", "list", "--json"]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Ask {
                action: AskCmd::List { json: true }
            }
        ));
        let cli = Cli::try_parse_from(["x", "ask", "answer", "4", "Use backoff."]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Ask { action: AskCmd::Answer { id: 4, ref text } } if text == "Use backoff."
        ));
        let cli = Cli::try_parse_from(["x", "ask", "dismiss", "4"]).unwrap();
        assert!(matches!(
            cli.cmd,
            CtlCmd::Ask {
                action: AskCmd::Dismiss { id: 4 }
            }
        ));
        assert!(Cli::try_parse_from(["x", "ask", "answer", "4"]).is_err());
    }

    #[test]
    fn answer_and_dismiss_send_the_boards_reply() {
        use overseer_proto::AskReply;
        assert_eq!(
            ask_reply_request(4, Some("Use backoff.".into())),
            Request::AnswerAsk {
                id: 4,
                reply: AskReply::Answer {
                    text: "Use backoff.".into()
                }
            }
        );
        // Dismiss is the board's "Leave idle": nothing is typed in.
        assert_eq!(
            ask_reply_request(4, None),
            Request::AnswerAsk {
                id: 4,
                reply: AskReply::Answer {
                    text: String::new()
                }
            }
        );
    }

    #[test]
    fn asks_list_the_waiting_ones() {
        use overseer_proto::{Ask, AskKind, AskState};
        let base: Ask = serde_json::from_value(serde_json::json!({
            "id": 1,
            "slot": 6,
            "kind": "idle",
            "question": "S6 ended its turn and has been idle 1m.\nSecond line.",
            "by_daemon": true,
            "state": "open",
            "at": 1000,
        }))
        .unwrap();
        let escalated = Ask {
            id: 2,
            slot: 3,
            item: Some("DEMO-12".into()),
            kind: AskKind::Approach,
            question: "Which retry?".into(),
            blocking: true,
            by_daemon: false,
            state: AskState::Escalated,
            ..base.clone()
        };
        let answered = Ask {
            id: 3,
            state: AskState::Answered,
            ..base.clone()
        };
        assert_eq!(
            format_asks(&[base, escalated, answered], 1000 + 600),
            [
                "#1  S6  idle, not blocking  with S0  10m  S6 ended its turn and has been idle 1m.",
                "#2  S3  DEMO-12, approach, blocking  with you  10m  Which retry?",
            ]
        );
        assert_eq!(format_asks(&[], 0), ["No asks waiting."]);
    }

    #[test]
    fn approvals_list_with_the_draft_indented() {
        let a = Approval {
            id: 7,
            slot: 3,
            title: "Comment on DEMO-12".into(),
            kind: "comment".into(),
            draft: "Fixed in demo-api.\nThanks.".into(),
            at: 1000,
            target: String::new(),
            notify: String::new(),
            commands: vec![],
        };
        assert_eq!(
            format_approvals(&[a], 1000 + 300),
            [
                "#7  S3  5m  Comment on DEMO-12",
                "    Fixed in demo-api.",
                "    Thanks."
            ]
        );
        assert_eq!(
            format_approvals(&[], 0),
            ["No drafts waiting for approval."]
        );
    }

    #[test]
    fn ctl_card_and_events_parse() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "card", "S2", "--json"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Card { ref slot, json: true } if slot == "S2"));
        let cli = Cli::try_parse_from(["x", "events", "--slot", "2"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Events { slot: Some(ref s) } if s == "2"));
        let cli = Cli::try_parse_from(["x", "events"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Events { slot: None }));
    }

    #[test]
    fn ctl_timeline_parses_with_json_flag() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["x", "timeline", "--json"]).unwrap();
        assert!(matches!(cli.cmd, CtlCmd::Timeline { json: true }));
    }

    fn at(hh: i64, mm: i64) -> i64 {
        hh * 3600 + mm * 60
    }

    fn clock(t: i64) -> String {
        format!("{:02}:{:02}", t / 3600, t % 3600 / 60)
    }

    fn span(from: i64, to: i64, kind: SpanKind) -> overseer_proto::Span {
        overseer_proto::Span { from, to, kind }
    }

    #[test]
    fn timeline_lines_show_stretches_and_their_trouble_spans() {
        let stretch = |session: &str, first, last, running, spans, logs: &[&str]| {
            overseer_proto::DayStretch {
                session: session.into(),
                first,
                last,
                running,
                spans,
                logs: logs.iter().map(|s| s.to_string()).collect(),
            }
        };
        let v = DayView {
            day: "2026-11-24".into(),
            start: 0,
            now: at(11, 5),
            rows: vec![
                overseer_proto::DayRow {
                    slot: 1,
                    stretches: vec![stretch(
                        "demo-1",
                        at(9, 2),
                        at(10, 40),
                        false,
                        vec![
                            span(at(9, 2), at(10, 30), SpanKind::Logged),
                            span(at(10, 30), at(10, 40), SpanKind::Short),
                        ],
                        &["2026-11-24-s1-demo"],
                    )],
                },
                overseer_proto::DayRow {
                    slot: 2,
                    stretches: vec![stretch(
                        "demo-2",
                        at(9, 30),
                        at(11, 5),
                        true,
                        vec![
                            span(at(9, 30), at(10, 12), SpanKind::Logged),
                            span(at(10, 12), at(10, 40), SpanKind::Gap),
                            span(at(10, 40), at(11, 5), SpanKind::Unlogged),
                        ],
                        &[],
                    )],
                },
            ],
        };
        assert_eq!(
            timeline_lines(&v, clock),
            vec![
                "S1 09:02-10:40 logged (2026-11-24-s1-demo)",
                "S2 09:30-11:05 running",
                "  gap 10:12-10:40",
                "  not logged yet 10:40-11:05",
            ]
        );
    }

    #[test]
    fn timeline_lines_call_an_ended_stretch_with_gaps_gaps_and_list_waits() {
        let v = DayView {
            rows: vec![overseer_proto::DayRow {
                slot: 3,
                stretches: vec![overseer_proto::DayStretch {
                    session: "demo-3".into(),
                    first: at(9, 0),
                    last: at(12, 0),
                    running: false,
                    spans: vec![
                        span(at(9, 0), at(9, 30), SpanKind::Gap),
                        span(at(9, 30), at(11, 0), SpanKind::Wait),
                        span(at(11, 0), at(12, 0), SpanKind::Logged),
                    ],
                    logs: vec!["a".into(), "b".into()],
                }],
            }],
            ..DayView::default()
        };
        assert_eq!(
            timeline_lines(&v, clock),
            vec![
                "S3 09:00-12:00 gaps (a, b)",
                "  gap 09:00-09:30",
                "  waiting 09:30-11:00",
            ]
        );
    }

    #[test]
    fn timeline_lines_call_an_ended_stretch_with_no_gap_not_logged() {
        let v = DayView {
            rows: vec![overseer_proto::DayRow {
                slot: 1,
                stretches: vec![overseer_proto::DayStretch {
                    session: "demo-1".into(),
                    first: at(9, 0),
                    last: at(9, 10),
                    running: false,
                    spans: vec![span(at(9, 0), at(9, 10), SpanKind::Unlogged)],
                    logs: vec![],
                }],
            }],
            ..DayView::default()
        };
        assert_eq!(
            timeline_lines(&v, clock),
            vec!["S1 09:00-09:10 not logged", "  not logged yet 09:00-09:10"]
        );
    }

    #[test]
    fn timeline_lines_skip_span_kinds_they_do_not_know() {
        let v = DayView {
            rows: vec![overseer_proto::DayRow {
                slot: 1,
                stretches: vec![overseer_proto::DayStretch {
                    session: "demo-1".into(),
                    first: at(9, 0),
                    last: at(10, 0),
                    running: false,
                    spans: vec![
                        span(at(9, 0), at(9, 30), SpanKind::Logged),
                        span(at(9, 30), at(10, 0), SpanKind::Other),
                    ],
                    logs: vec!["demo".into()],
                }],
            }],
            ..DayView::default()
        };
        assert_eq!(
            timeline_lines(&v, clock),
            vec!["S1 09:00-10:00 logged (demo)"]
        );
    }

    #[test]
    fn timeline_lines_say_when_nothing_ran_today() {
        assert_eq!(
            timeline_lines(&DayView::default(), clock),
            vec!["Nothing worked on today."]
        );
    }
}
