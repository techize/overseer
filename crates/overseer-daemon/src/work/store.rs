//! The work-item cache and its assignments, shared by every connection.
//!
//! Three sources fill the cache: `bd list --json` in the beads folder, Jira
//! (the REST API when `jira_site` is set, else the configured command) and
//! the PR command, run in each of `pr_repos` and for each active repo of
//! `pr_workspace`. Each runs off the request path with a timeout, so a slow
//! source never stalls a slot request.
//! Ownership lives in the ledger; every decision and its writes happen in
//! one ledger transaction, so two clients assigning the same item cannot
//! both win.
//!
//! Lock order: `change_turn`, then the ledger's lock, then the cache's.
//! None is held across an await. `detail_cache` and `detail_inflight` are
//! never held together, nor with any of the above.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use overseer_proto::{
    owned_by_message, slot_name, ChildBead, Event, ItemDetail, ItemKind, PullRequest, Response,
    Sender, SlotId, SourceStatus, Stage, WorkItem, WorkView, JIRA_OFF, PRS_OFF,
};
use regex::Regex;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::bitbucket_api::{pick_remote, BitbucketApi};
use super::detail::{
    acli_not_found, overview_paragraph, parse_bead_detail, parse_issue_detail, valid_item_key,
    DETAIL_TTL,
};
use super::jira_api::{run_blocking, run_blocking_for, ActiveSprint, JiraApi};
use super::ownership::{decide, promotions, Decision};
use super::sprint::{
    newest_sprint_folder, parse_ymd, sprint_day, sprint_folder_name, sprint_label, to_days,
    weekdays_between, Ymd,
};
use super::stages::Stages;
use super::token::{find_within, jira_token, TokenKind};
use super::{
    active_repos, build_state, compile_pattern, group, parse_beads, parse_jira, parse_prs,
    parse_repos, run_source, Bead, Ticket,
};
use crate::brain::paths::local_date;
use crate::config::Config;
use crate::env::{BaseEnv, Vars};
use crate::ledger::{self, Ledger};
use crate::manager::valid_id;

/// How long `bd`, the Jira command or the PR command may run.
pub const SOURCE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a workspace's repo list is used before it is read again.
pub const REPO_LIST_MAX_AGE: Duration = Duration::from_secs(3600);

/// At most this many PR commands run at once.
const PR_PARALLEL: usize = 4;

/// Where the repo list and the workspace repos' PR commands run: they name
/// the repo themselves, so no clone is needed, and `/` keeps any repo's own
/// settings out of the way. The Jira command runs here too.
const WORKSPACE_CWD: &str = "/";

/// `bd list` stops at 50 rows unless told otherwise; `--limit 0` lists all.
/// Run after the configured `bd_command`.
pub const BD_LIST: [&str; 4] = ["list", "--json", "--limit", "0"];

/// Runs one `bd` write (the arguments after `bd`) somewhere else: the
/// 2ndBrain writer, which holds the vault lock while bd runs.
pub type LabelWriter = Box<
    dyn Fn(
            Vec<String>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// The ticket pattern before any Jira list, or after an empty one, when
/// `ticket_pattern` is empty: any project key.
pub const ANY_PROJECT_KEY: &str = r"[A-Z][A-Z0-9]+-\d+";

/// The `security` tool that reads the API tokens from the Keychain.
pub const SECURITY: &str = "/usr/bin/security";

/// The Jira status after a sudden empty list.
pub const EMPTY_KEPT: &str = "Jira returned no tickets; keeping the last list";

/// The Jira status when a site is set without an email.
pub const NO_JIRA_EMAIL: &str = "jira_email is empty; set it in Settings";

/// The header text when the board has no running sprint.
pub const NO_ACTIVE_SPRINT: &str = "No active sprint";

/// The beads status in an owned folder that has no beads.
pub const BEADS_NOT_SET_UP: &str = "beads not set up here";

/// Where Jira tickets come from.
pub(crate) enum JiraSource {
    /// The REST API, when `jira_site` is set.
    Api(Arc<JiraApi>),
    /// The configured command (acli), when only `jira_command` is set.
    Command(Vec<String>),
    /// Neither: the status says why.
    Off,
}

/// What to do with a Jira list that came back empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmptyGuard {
    Accept,
    /// Keep the previous tickets this once.
    Keep,
}

/// A list of zero after a list of some is kept the first time: one empty
/// answer is more likely a Jira hiccup than a cleared sprint. `streak`
/// counts the empty lists in a row before this one.
pub(crate) fn empty_guard(prev_len: usize, new_len: usize, streak: u32) -> EmptyGuard {
    if new_len == 0 && prev_len > 0 && streak == 0 {
        EmptyGuard::Keep
    } else {
        EmptyGuard::Accept
    }
}

/// The ticket pattern for an empty `ticket_pattern`: the project keys of
/// `keys`, sorted, as `(K1|K2)-\d+`; any project key for an empty list.
pub(crate) fn derive_pattern(keys: &[String]) -> String {
    let projects: std::collections::BTreeSet<&str> = keys
        .iter()
        .filter_map(|k| k.rsplit_once('-').map(|(p, _)| p))
        .filter(|p| !p.is_empty())
        .collect();
    if projects.is_empty() {
        return ANY_PROJECT_KEY.to_owned();
    }
    let alts: Vec<String> = projects.iter().map(|p| regex::escape(p)).collect();
    format!(r"({})-\d+", alts.join("|"))
}

/// How long shutdown waits for queued bead labels to reach `bd`.
pub const LABEL_DRAIN: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Beads,
    Jira,
    Prs,
}

/// Today's local date.
fn today() -> Ymd {
    let d = local_date(unix_now());
    Ymd {
        y: d.year,
        m: d.month,
        d: d.day,
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// What the sources last returned.
struct Cache {
    beads: Vec<Bead>,
    tickets: Vec<Ticket>,
    /// `group` of the two lists, without owners or folders.
    items: Vec<WorkItem>,
    beads_status: SourceStatus,
    jira_status: SourceStatus,
    /// Open PRs by repo name. A repo that failed its last read keeps what
    /// it had; a repo no longer polled is dropped.
    prs: BTreeMap<String, Vec<PullRequest>>,
    /// The workspace's repos at the last good read of `pr_repos_command`.
    repo_list: Option<RepoList>,
    prs_status: SourceStatus,
    /// Ticket folders under `<brain_dir>/Sprints/*/`, as (name, path),
    /// sorted by path. Listed again on every refresh.
    folders: Vec<(String, PathBuf)>,
    /// The newest `Sprints/sprint-*` folder at the last scan.
    sprint_folder: Option<String>,
    /// Empty Jira lists in a row; any non-empty list or error resets it.
    empty_streak: u32,
    /// The board's running sprint at the last good read.
    active_sprint: Option<ActiveSprint>,
}

struct RepoList {
    /// (name, last update), as `parse_repos` gives them.
    repos: Vec<(String, Option<i64>)>,
    read_at: Instant,
}

/// Where one repo's PR command runs.
#[derive(Clone)]
enum PrTarget {
    /// In this clone. Through the API, its `origin` names the repo.
    Folder(PathBuf),
    /// In `WORKSPACE_CWD`, with `--repository <workspace>/<slug>` added.
    Workspace(String),
}

/// How one PR poll reads: `pr_command`, or the Bitbucket API when a
/// Bitbucket token was found. No `Debug`: it holds the token.
#[derive(Clone)]
enum PrReader {
    Command(Vec<String>),
    Api {
        api: Arc<BitbucketApi>,
        token: String,
    },
}

/// The PR source message when a Bitbucket token is found but no email.
pub const NO_BITBUCKET_EMAIL: &str =
    "a Bitbucket token is set but jira_email is empty; set it in Settings";

/// The per-repo error for a `pr_repos` folder the API cannot name.
pub const NO_BITBUCKET_REMOTE: &str = "no Bitbucket remote";

/// The open PRs of one target, as `parse_prs` reads them. Through the API,
/// only `author`'s PRs are kept (see [`author_matches`]), so others cost no
/// statuses reads.
async fn read_target(
    reader: &PrReader,
    repo: &str,
    target: &PrTarget,
    vars: &Vars,
    ai_reviewers: &[String],
    author: &str,
) -> Result<Vec<PullRequest>, String> {
    let out = match (reader, target) {
        (PrReader::Command(cmd), PrTarget::Folder(dir)) => {
            run_source(cmd, dir, SOURCE_TIMEOUT, vars).await?
        }
        (PrReader::Command(cmd), PrTarget::Workspace(full)) => {
            let mut cmd = cmd.clone();
            cmd.extend(["--repository".to_owned(), full.clone()]);
            run_source(&cmd, Path::new(WORKSPACE_CWD), SOURCE_TIMEOUT, vars).await?
        }
        (PrReader::Api { api, token }, target) => {
            let (ws, slug) = match target {
                PrTarget::Folder(dir) => folder_remote(dir, vars).await?,
                PrTarget::Workspace(full) => match full.split_once('/') {
                    Some((ws, slug)) => (ws.to_owned(), slug.to_owned()),
                    None => return Err(format!("bad repo name {full}")),
                },
            };
            let (api, token) = (api.clone(), token.clone());
            let (repo, ai) = (repo.to_owned(), ai_reviewers.to_vec());
            let author = author.to_owned();
            // The statuses are read here too, one PR after another, so the
            // per-repo limit on polls still bounds the requests.
            return run_blocking_for("Bitbucket", move || {
                let started = Instant::now();
                let out = api.open_prs(&token, &ws, &slug)?;
                let mut prs = parse_prs(&out, &repo, &ai)?;
                prs.retain(|p| author_matches(&author, p));
                fill_builds(&api, &token, (&ws, &slug), &mut prs, started, BUILD_BUDGET);
                Ok(prs)
            })
            .await;
        }
    };
    // bb is not asked for these, so they stay unset even if its JSON has them.
    let mut prs = parse_prs(&out, repo, ai_reviewers)?;
    for pr in &mut prs {
        pr.comments = None;
        pr.head = None;
    }
    Ok(prs)
}

/// With `author` set (trimmed and lowercased), only that author's PRs,
/// ignoring case.
fn author_matches(author: &str, pr: &PullRequest) -> bool {
    author.is_empty()
        || pr
            .author
            .as_deref()
            .is_some_and(|a| a.trim().to_lowercase() == author)
}

/// How long after a repo's PR list read starts the build states may still
/// be read. The whole read must end inside the API timeout, so a slow
/// Bitbucket costs build states, never the PR list.
const BUILD_BUDGET: Duration = Duration::from_secs(20);

/// Set `build` on each PR with a `head`, one statuses read after another,
/// until `budget` has passed since `started`. The rest keep `build` as
/// `None`, as does a PR whose statuses read fails.
fn fill_builds(
    api: &BitbucketApi,
    token: &str,
    (ws, slug): (&str, &str),
    prs: &mut [PullRequest],
    started: Instant,
    budget: Duration,
) {
    let mut skipped = 0;
    for pr in prs.iter_mut() {
        let Some(head) = pr.head.clone() else {
            continue;
        };
        if started.elapsed() >= budget {
            skipped += 1;
            continue;
        }
        match api.commit_statuses(token, ws, slug, &head) {
            Ok(statuses) => pr.build = build_state(&statuses),
            Err(e) => tracing::warn!("build state of {slug} #{}: {e}", pr.id),
        }
    }
    if skipped > 0 {
        tracing::info!("{slug}: build state not read for {skipped} PRs, out of time");
    }
}

/// The workspace and slug of `dir`'s Bitbucket remote: `origin`, else the
/// first remote on Bitbucket. A missing folder says so; anything else
/// without a Bitbucket remote is `NO_BITBUCKET_REMOTE`.
async fn folder_remote(dir: &Path, vars: &Vars) -> Result<(String, String), String> {
    let cmd = ["git", "config", "--get-regexp", r"^remote\..*\.url$"].map(String::from);
    match run_source(&cmd, dir, SOURCE_TIMEOUT, vars).await {
        Err(e) if !dir.is_dir() => Err(e),
        read => read
            .ok()
            .and_then(|listing| pick_remote(&listing))
            .ok_or_else(|| NO_BITBUCKET_REMOTE.to_owned()),
    }
}

/// A label change to make on a bead with `bd update`.
struct Label {
    id: String,
    add: Option<SlotId>,
    remove: Option<SlotId>,
}

/// The label queue: one worker task runs the changes in order.
#[derive(Default)]
struct LabelQueue {
    tx: Option<mpsc::UnboundedSender<Label>>,
    worker: Option<JoinHandle<()>>,
    /// Set by `shutdown`; later changes are not queued.
    closed: bool,
}

pub struct WorkStore {
    beads_dir: PathBuf,
    /// The configured `bd` program and its leading arguments.
    bd_command: Vec<String>,
    /// Set when the 2ndBrain writer is on: label writes go through it.
    label_writer: OnceLock<LabelWriter>,
    brain_dir: PathBuf,
    /// The configured sprint name; empty means use the folder found by the scan.
    sprint_name: String,
    sprint_start: Option<Ymd>,
    sprint_days: u32,
    jira: JiraSource,
    /// The Jira email, the Keychain item's account.
    jira_email: String,
    /// The Jira site host; empty on the `acli` path.
    jira_site: String,
    /// Set when `jira_board` is: the API also reads the active sprint.
    has_board: bool,
    /// The `security` tool's path; tests point it at a stub.
    security: String,
    /// How long a PR poll waits on the Keychain; tests shorten it.
    keychain_timeout: Duration,
    /// Used for PRs when a Bitbucket token is found.
    bitbucket: Arc<BitbucketApi>,
    /// The beads folder is one Overseer owns, which may have no beads.
    notes_owned: bool,
    /// Why Overseer would not take the notes folder, for the board banner.
    notes_off: Option<String>,
    jql: String,
    /// The PR source is off when both this and `pr_workspace` are empty.
    pr_repos: Vec<PathBuf>,
    pr_command: Vec<String>,
    /// Trimmed; empty finds no repos.
    pr_workspace: String,
    /// Trimmed; empty lists every repo in the workspace.
    pr_project: String,
    pr_active_days: u64,
    pr_repos_command: Vec<String>,
    /// Lowercased and trimmed; empty keeps every author.
    pr_author: String,
    /// Accounts whose approvals count as AI.
    ai_reviewers: Arc<[String]>,
    /// Which board stage each Jira status belongs to.
    stages: Stages,
    beads_poll: Duration,
    jira_poll: Duration,
    pr_poll: Duration,
    /// The ticket pattern, or one that never matches when the configured
    /// pattern is bad (beads then stay ungrouped). Read it with `pattern()`.
    pattern: RwLock<Regex>,
    /// `ticket_pattern` is empty: `pattern` is derived from each good Jira list.
    derived: bool,
    pattern_error: Option<String>,
    ledger: Arc<Ledger>,
    events: broadcast::Sender<Event>,
    env: BaseEnv,
    cache: Mutex<Cache>,
    /// Fetched item bodies by key: when, what and the unix time.
    detail_cache: Mutex<HashMap<String, (Instant, Fetched, i64)>>,
    /// The detail fetch running for each key, for others to join.
    detail_inflight: Mutex<HashMap<String, InFlight>>,
    /// Numbers each detail fetch for its `InFlight` entry.
    detail_ids: AtomicU64,
    /// Held for the length of one source's refresh, so refreshes of the same
    /// source run one after another.
    beads_turn: tokio::sync::Mutex<()>,
    jira_turn: tokio::sync::Mutex<()>,
    prs_turn: tokio::sync::Mutex<()>,
    /// Bead label changes, run in order by one task (started on first use)
    /// so a quick assign and move cannot reach `bd` swapped.
    labels: Mutex<LabelQueue>,
    /// Held across an assign or release and the queueing of its label, so
    /// labels are queued in the order the ledger committed the changes.
    change_turn: Mutex<()>,
    relay_hook: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Every task the store runs (polls, requested refreshes, the label
    /// worker), so `shutdown` can stop them and the source children they own.
    tasks: Mutex<Tasks>,
}

/// What a detail fetch brings: the parts the view does not already have.
#[derive(Clone, Default)]
struct Fetched {
    body: Option<String>,
    notes: Option<String>,
    depends_on: Vec<String>,
    /// What the source calls the item, for when the view only has the key.
    title: Option<String>,
    status: Option<String>,
    priority: Option<String>,
    /// The Jira assignee.
    assignee: Option<String>,
    /// Linked tickets, `in_flight` from Jira alone.
    links: Vec<overseer_proto::ItemLink>,
}

/// What one detail fetch ends with: the fetched parts and the unix time.
type DetailResult = Result<(Fetched, i64), String>;

/// A detail fetch in progress. `rx` gets the result once it is in.
struct InFlight {
    /// The fetch is a refresh, so a refresh may join it.
    refresh: bool,
    /// Which fetch this is, so only its own leader removes it.
    id: u64,
    rx: watch::Receiver<Option<DetailResult>>,
}

/// Removes a leader's `InFlight` entry when the leader ends, finished or
/// dropped; an entry a later fetch put in its place is left alone.
struct Unregister<'a> {
    map: &'a Mutex<HashMap<String, InFlight>>,
    key: &'a str,
    id: u64,
}

impl Drop for Unregister<'_> {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(self.key).is_some_and(|f| f.id == self.id) {
            map.remove(self.key);
        }
    }
}

struct Tasks {
    set: JoinSet<()>,
    closed: bool,
}

fn status(name: &str, message: Option<String>) -> SourceStatus {
    SourceStatus {
        name: name.into(),
        ok: false,
        count: 0,
        at: None,
        message,
    }
}

/// Joins a source error and a settings problem into one status message.
fn join_messages(a: Option<String>, b: Option<&String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(a), None) => Some(a),
        (None, b) => b.cloned(),
    }
}

/// The name a repo's PRs are shown under: its folder's name.
fn repo_name(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// Reads each target, at most `PR_PARALLEL` at once, and gives each
/// target's PRs (or error) in the same order.
async fn poll_prs(
    reader: &PrReader,
    targets: &[(String, PrTarget)],
    vars: Arc<Vars>,
    ai_reviewers: Arc<[String]>,
    author: Arc<str>,
) -> Vec<Result<Vec<PullRequest>, String>> {
    let mut results: Vec<Option<Result<Vec<PullRequest>, String>>> =
        targets.iter().map(|_| None).collect();
    // Dropping the set (shutdown) stops the commands still running.
    let mut running = JoinSet::new();
    let mut next = targets.iter().enumerate();
    loop {
        while running.len() < PR_PARALLEL {
            let Some((i, (repo, target))) = next.next() else {
                break;
            };
            let (reader, repo, target, vars, ai, author) = (
                reader.clone(),
                repo.clone(),
                target.clone(),
                vars.clone(),
                ai_reviewers.clone(),
                author.clone(),
            );
            running.spawn(async move {
                let read = read_target(&reader, &repo, &target, &vars, &ai, &author).await;
                (i, read)
            });
        }
        match running.join_next().await {
            Some(Ok((i, read))) => results[i] = Some(read),
            Some(Err(e)) => tracing::warn!("prs source: a poll task failed: {e}"),
            None => break,
        }
    }
    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err("the poll task failed".into())))
        .collect()
}

/// Every folder one level under `<brain>/Sprints/*/`.
pub(crate) fn list_folders(brain: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(sprints) = std::fs::read_dir(brain.join("Sprints")) else {
        return out;
    };
    for sprint in sprints.flatten() {
        if !sprint.path().is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(sprint.path()) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.push((e.file_name().to_string_lossy().into_owned(), path));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// The folder named `key` or starting with `key-`. When several sprints have
/// one, the last by path (normally the latest sprint) wins.
pub(crate) fn folder_for(folders: &[(String, PathBuf)], key: &str) -> Option<PathBuf> {
    let prefix = format!("{key}-");
    folders
        .iter()
        .rev()
        .find(|(name, _)| name == key || name.starts_with(&prefix))
        .map(|(_, p)| p.clone())
}

// Short-lived, built and matched on one call path: boxing buys nothing.
#[allow(clippy::large_enum_variant)]
enum Outcome {
    Reply(Response),
    /// The flag says a relay was queued, so lock watchers need telling.
    Changed(Option<Label>, bool),
}

impl WorkStore {
    pub fn new(
        cfg: &Config,
        ledger: Arc<Ledger>,
        events: broadcast::Sender<Event>,
        env: BaseEnv,
    ) -> Arc<WorkStore> {
        // An empty pattern is derived from the Jira list; any project key
        // until there is one.
        let derived = cfg.ticket_pattern.trim().is_empty();
        let wanted = if derived {
            ANY_PROJECT_KEY
        } else {
            cfg.ticket_pattern.as_str()
        };
        let (pattern, pattern_error) = match compile_pattern(wanted) {
            Ok(p) => (p, None),
            Err(e) => {
                tracing::warn!("{e}; beads will not be grouped under tickets");
                // `\b\B` never matches.
                (Regex::new(r"\b\B").expect("static regex"), Some(e))
            }
        };
        let site = cfg.jira_site.trim();
        let email = cfg.jira_email.trim();
        let (jira, off_message) = if !site.is_empty() {
            if email.is_empty() {
                (JiraSource::Off, NO_JIRA_EMAIL)
            } else {
                let api = JiraApi::new(site, email, &cfg.jira_board, &cfg.jira_cloud_id);
                (JiraSource::Api(Arc::new(api)), "")
            }
        } else if !cfg.jira_command.is_empty() {
            (JiraSource::Command(cfg.jira_command.clone()), "")
        } else {
            (JiraSource::Off, JIRA_OFF)
        };
        let jira_status = status(
            "jira",
            Some(if matches!(jira, JiraSource::Off) {
                off_message.into()
            } else {
                "not read yet".into()
            }),
        );
        let prs_status = status(
            "prs",
            Some(
                if cfg.pr_repos.is_empty() && cfg.pr_workspace.trim().is_empty() {
                    PRS_OFF.into()
                } else {
                    "not read yet".into()
                },
            ),
        );
        let sprint_start = match cfg.sprint_start.trim() {
            "" => None,
            text => {
                let parsed = parse_ymd(text);
                if parsed.is_none() {
                    tracing::warn!(
                        "bad sprint_start {text:?}: want YYYY-MM-DD; the header shows the sprint name alone"
                    );
                }
                parsed
            }
        };
        Arc::new(WorkStore {
            beads_dir: cfg.beads_dir.clone(),
            bd_command: cfg.bd_command.clone(),
            label_writer: OnceLock::new(),
            brain_dir: cfg.brain_dir.clone(),
            sprint_name: cfg.sprint_name.clone(),
            sprint_start,
            sprint_days: cfg.sprint_days,
            jira,
            jira_email: email.to_owned(),
            jira_site: site.to_owned(),
            has_board: !cfg.jira_board.trim().is_empty(),
            security: SECURITY.to_owned(),
            keychain_timeout: SOURCE_TIMEOUT,
            bitbucket: Arc::new(BitbucketApi::new(email)),
            notes_owned: cfg.notes_owned,
            notes_off: cfg.notes_refused.clone(),
            jql: cfg.jql.clone(),
            pr_repos: cfg.pr_repos.clone(),
            pr_command: cfg.pr_command.clone(),
            pr_workspace: cfg.pr_workspace.trim().to_owned(),
            pr_project: cfg.pr_project.trim().to_owned(),
            pr_active_days: cfg.pr_active_days,
            pr_repos_command: cfg.pr_repos_command.clone(),
            pr_author: cfg.pr_author.trim().to_lowercase(),
            ai_reviewers: cfg.ai_reviewers.clone().into(),
            stages: Stages::from_config(cfg),
            beads_poll: Duration::from_secs(cfg.beads_poll_secs.max(1)),
            jira_poll: Duration::from_secs(cfg.jira_poll_secs.max(1)),
            pr_poll: Duration::from_secs(cfg.pr_poll_secs.max(1)),
            pattern: RwLock::new(pattern),
            derived,
            pattern_error,
            ledger,
            events,
            env,
            detail_cache: Mutex::new(HashMap::new()),
            detail_inflight: Mutex::new(HashMap::new()),
            detail_ids: AtomicU64::new(0),
            cache: Mutex::new(Cache {
                beads: Vec::new(),
                tickets: Vec::new(),
                items: Vec::new(),
                beads_status: status("beads", Some("not read yet".into())),
                jira_status,
                prs: BTreeMap::new(),
                repo_list: None,
                prs_status,
                folders: Vec::new(),
                sprint_folder: newest_sprint_folder(&cfg.brain_dir),
                empty_streak: 0,
                active_sprint: None,
            }),
            beads_turn: tokio::sync::Mutex::new(()),
            jira_turn: tokio::sync::Mutex::new(()),
            prs_turn: tokio::sync::Mutex::new(()),
            labels: Mutex::new(LabelQueue::default()),
            change_turn: Mutex::new(()),
            relay_hook: OnceLock::new(),
            tasks: Mutex::new(Tasks {
                set: JoinSet::new(),
                closed: false,
            }),
        })
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    /// The ticket pattern now. A clone, so no lock is held while it is used.
    fn pattern(&self) -> Regex {
        self.pattern
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The tickets Jira last listed.
    pub fn tickets(&self) -> Vec<Ticket> {
        self.cache().tickets.clone()
    }

    /// The board's running sprint at the last good read.
    pub fn active_sprint(&self) -> Option<ActiveSprint> {
        self.cache().active_sprint.clone()
    }

    /// Sends the label writes to `f` instead of running `bd` here. Set once
    /// at start-up, when the 2ndBrain writer is on.
    pub fn route_label_writes(&self, f: LabelWriter) {
        let _ = self.label_writer.set(f);
    }

    /// `bd_command` followed by `args`.
    fn bd(&self, args: &[String]) -> Vec<String> {
        let mut cmd = self.bd_command.clone();
        cmd.extend(args.iter().cloned());
        cmd
    }

    /// The cached items with their owners, folders and stages, owned items
    /// that have left the cache (marked `in_list: false`), the source
    /// statuses, all notices, the open PRs and the sprint day.
    pub fn view(&self) -> WorkView {
        let read = self.ledger.transaction(|conn| {
            Ok((
                ledger::assignments_on(conn)?,
                ledger::notices_on(conn)?,
                ledger::stages_on(conn)?,
            ))
        });
        let (assigned, notices, records) = read.unwrap_or_else(|e| {
            tracing::warn!("ledger read failed: {e:#}");
            (Vec::new(), Vec::new(), HashMap::new())
        });
        let owners: HashMap<&str, SlotId> =
            assigned.iter().map(|(k, s)| (k.as_str(), *s)).collect();
        let cache = self.cache();
        let prs: Vec<PullRequest> = cache.prs.values().flatten().cloned().collect();
        // Only tickets Jira listed have a stage; a placeholder made up from
        // bead titles has none.
        let jira_stages: HashMap<&str, Stage> = cache
            .tickets
            .iter()
            .map(|t| (t.key.as_str(), self.stages.stage_of(&t.status)))
            .collect();
        let mut items = cache.items.clone();
        for it in &mut items {
            it.owner = owners.get(it.key.as_str()).copied();
            it.folder = folder_for(&cache.folders, &it.key);
            if it.kind != ItemKind::Ticket {
                continue;
            }
            let Some(&stage) = jira_stages.get(it.key.as_str()) else {
                continue;
            };
            it.stage = Some(stage);
            // The age shows only once the daemon has seen the ticket move
            // into the stage Jira reports now.
            it.stage_since = records
                .get(&it.key)
                .filter(|(recorded, _, moved)| *moved && *recorded == stage)
                .map(|(_, since, _)| *since);
        }
        for (key, slot) in &assigned {
            if items.iter().any(|i| &i.key == key) {
                continue;
            }
            items.push(WorkItem {
                key: key.clone(),
                kind: self.guess_kind(key),
                title: key.clone(),
                status: overseer_proto::UNKNOWN_STATUS.into(),
                priority: None,
                parent: None,
                owner: Some(*slot),
                in_list: false,
                folder: folder_for(&cache.folders, key),
                stage: None,
                stage_since: None,
            });
        }
        WorkView {
            items,
            sources: vec![
                cache.beads_status.clone(),
                cache.jira_status.clone(),
                cache.prs_status.clone(),
            ],
            notices,
            sprint: self.sprint_text(&cache),
            prs,
            sprint_day: self
                .sprint_dates(&cache)
                .and_then(|(start, days)| sprint_day(start, days, today())),
            notes_off: self.notes_off.clone(),
            usage: self
                .sprint_dates(&cache)
                .map(|(start, _)| self.usage_since(start, unix_now()))
                .unwrap_or_default(),
        }
    }

    /// Claude cost and active time per ticket from the local midnight of
    /// `start` to `now`.
    fn usage_since(&self, start: Ymd, now: i64) -> Vec<overseer_proto::TicketUsage> {
        let today = local_date(now);
        let days_back = to_days(Ymd {
            y: today.year,
            m: today.month,
            d: today.day,
        }) - to_days(start);
        // Noon of the start day, then its midnight: a clock change on the
        // way back moves noon by an hour, never into another day.
        let noon = crate::session_logs::local_day_start(now) - days_back * 86_400 + 43_200;
        let since = crate::session_logs::local_day_start(noon);
        match self.ledger.usage_since(since) {
            Ok(rows) => crate::otel::ticket_usage(&rows),
            Err(e) => {
                tracing::warn!("cannot read the sprint's usage: {e:#}");
                Vec::new()
            }
        }
    }

    /// The configured sprint is used when `sprint_name` or `sprint_start`
    /// is set; else the board's active sprint.
    fn config_sprint(&self) -> bool {
        !self.sprint_name.is_empty() || self.sprint_start.is_some()
    }

    /// The API reads the board's active sprint: a site and a board are set.
    fn reads_sprint(&self) -> bool {
        self.has_board && matches!(self.jira, JiraSource::Api(_))
    }

    /// The header follows the board's sprint: it is read and the config
    /// names no sprint.
    fn follows_board(&self) -> bool {
        self.reads_sprint() && !self.config_sprint()
    }

    /// The sprint's first day and length in weekdays, when known.
    fn sprint_dates(&self, cache: &Cache) -> Option<(Ymd, u32)> {
        if self.follows_board() {
            return cache
                .active_sprint
                .as_ref()
                .map(|s| (s.start, weekdays_between(s.start, s.end)));
        }
        self.sprint_start.map(|start| (start, self.sprint_days))
    }

    /// The header's sprint text, with the day counted from the real clock:
    /// the configured sprint, else the board's active sprint (or that it
    /// has none), else the newest sprint folder at the last scan.
    fn sprint_text(&self, cache: &Cache) -> Option<String> {
        if self.follows_board() {
            let Some(s) = &cache.active_sprint else {
                return Some(NO_ACTIVE_SPRINT.into());
            };
            let days = weekdays_between(s.start, s.end);
            return sprint_label(&sprint_folder_name(&s.name), Some(s.start), days, today());
        }
        let name = if self.sprint_name.is_empty() {
            cache.sprint_folder.as_deref().unwrap_or("")
        } else {
            &self.sprint_name
        };
        sprint_label(name, self.sprint_start, self.sprint_days, today())
    }

    /// A key not in the cache is a ticket when the whole key matches the
    /// ticket pattern, else a bead.
    fn guess_kind(&self, key: &str) -> ItemKind {
        match self.pattern().find(key) {
            Some(m) if m.as_str() == key => ItemKind::Ticket,
            _ => ItemKind::Bead,
        }
    }

    fn kind_of(&self, key: &str) -> ItemKind {
        let known = self
            .cache()
            .items
            .iter()
            .find(|i| i.key == key)
            .map(|i| i.kind.clone());
        known.unwrap_or_else(|| self.guess_kind(key))
    }

    /// Marks the comments on a PR as seen, using the count the last poll
    /// read. An unknown PR, or one with no count, changes nothing.
    pub fn mark_pr_seen(&self, repo: &str, id: u64) -> Response {
        let count = self
            .cache()
            .prs
            .get(repo)
            .and_then(|prs| prs.iter().find(|p| p.id == id))
            .and_then(|p| p.comments);
        let Some(count) = count else {
            return Response::Ok;
        };
        if let Err(e) = self
            .ledger
            .transaction(|c| ledger::mark_pr_seen_on(c, repo, id, count))
        {
            return Response::Error {
                message: format!("recording the seen PR failed: {e:#}"),
            };
        }
        self.announce();
        Response::Ok
    }

    fn announce(&self) {
        let _ = self.events.send(Event::WorkChanged(self.view()));
    }

    /// Sets what runs after a notice also queued a relay, so lock watchers
    /// see it. Set once at start-up.
    pub fn on_relays_queued(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.relay_hook.set(Box::new(f));
    }

    fn relays_queued(&self) {
        if let Some(f) = self.relay_hook.get() {
            f();
        }
    }

    /// Reads one source, regroups, records promotions and tells clients.
    /// Waits for a refresh of the same source that is already running.
    pub async fn refresh(&self, which: Source) {
        let _turn = match which {
            Source::Beads => self.beads_turn.lock().await,
            Source::Jira => self.jira_turn.lock().await,
            Source::Prs => self.prs_turn.lock().await,
        };
        // The login shell's PATH is what finds `bd` and `acli`.
        let mut env = self.env.clone();
        env.wait().await;
        let vars = env.get();
        match which {
            Source::Beads => {
                let cmd = self.bd(&BD_LIST.map(String::from));
                let got = run_source(&cmd, &self.beads_dir, SOURCE_TIMEOUT, &vars)
                    .await
                    .and_then(|out| parse_beads(&out));
                let now = unix_now();
                let mut cache = self.cache();
                match got {
                    Ok(beads) => {
                        cache.beads_status = SourceStatus {
                            name: "beads".into(),
                            ok: true,
                            count: beads.len(),
                            at: Some(now),
                            message: self.pattern_error.clone(),
                        };
                        cache.beads = beads;
                    }
                    Err(e) if self.beads_not_set_up(&e) => {
                        cache.beads_status = SourceStatus {
                            name: "beads".into(),
                            ok: true,
                            count: 0,
                            at: Some(now),
                            message: join_messages(
                                Some(BEADS_NOT_SET_UP.into()),
                                self.pattern_error.as_ref(),
                            ),
                        };
                        cache.beads.clear();
                    }
                    Err(e) => {
                        tracing::warn!("beads source: {e}");
                        let s = &mut cache.beads_status;
                        s.ok = false;
                        s.message = join_messages(Some(e), self.pattern_error.as_ref());
                    }
                }
            }
            Source::Jira => {
                let (got, sprint) = match &self.jira {
                    JiraSource::Off => {
                        self.announce();
                        return;
                    }
                    JiraSource::Command(cmd) => {
                        let cmd: Vec<String> =
                            cmd.iter().map(|a| a.replace("{jql}", &self.jql)).collect();
                        let got = run_source(&cmd, Path::new("/"), SOURCE_TIMEOUT, &vars)
                            .await
                            .map_err(|e| missing_program_hint(&cmd, e))
                            .and_then(|out| parse_jira(&out));
                        (got, None)
                    }
                    JiraSource::Api(api) => self.read_api(api, &vars).await,
                };
                self.take_jira(got, sprint, unix_now());
            }
            Source::Prs => {
                // Off: nothing to read and nothing in the view changes.
                if self.pr_repos.is_empty() && self.pr_workspace.is_empty() {
                    return;
                }
                let (reader, note) = match self.pr_reader(&vars).await {
                    Ok(r) => r,
                    Err(e) => {
                        // The PRs stay as they were; the status says why.
                        tracing::warn!("prs source: {e}");
                        let mut cache = self.cache();
                        cache.prs_status.ok = false;
                        cache.prs_status.message = Some(e);
                        drop(cache);
                        self.announce();
                        return;
                    }
                };
                let repos_error = self.read_repo_list(&reader, &vars).await;
                let targets = self.pr_targets(unix_now());
                let author: Arc<str> = self.pr_author.as_str().into();
                let got =
                    poll_prs(&reader, &targets, vars, self.ai_reviewers.clone(), author).await;
                let now = unix_now();
                let mut cache = self.cache();
                let mut errors = Vec::new();
                if let Some(note) = note {
                    tracing::warn!("prs source: {note}");
                    errors.push(note);
                }
                if let Some(e) = &repos_error {
                    errors.push(format!("repos: {e}"));
                }
                // A workspace with no active repos is a good read too.
                let mut answered = targets.is_empty() && repos_error.is_none();
                let mut read_repos: Vec<String> = Vec::new();
                let mut read_prs: Vec<PullRequest> = Vec::new();
                for ((repo, _), read) in targets.iter().zip(got) {
                    match read {
                        Ok(prs) => {
                            answered = true;
                            let prs: Vec<PullRequest> = prs
                                .into_iter()
                                .filter(|p| self.wants_author(p))
                                .map(|p| self.link_ticket(p))
                                .collect();
                            read_repos.push(repo.clone());
                            read_prs.extend(prs.iter().cloned());
                            cache.prs.insert(repo.clone(), prs);
                        }
                        Err(e) => {
                            tracing::warn!("prs source: {repo}: {e}");
                            errors.push(format!("{repo}: {e}"));
                        }
                    }
                }
                let polled: HashSet<&str> = targets.iter().map(|(r, _)| r.as_str()).collect();
                cache.prs.retain(|repo, _| polled.contains(repo.as_str()));
                let count = cache.prs.values().map(Vec::len).sum();
                let s = &mut cache.prs_status;
                s.ok = errors.is_empty();
                s.count = count;
                if answered {
                    s.at = Some(now);
                }
                s.message = (!errors.is_empty()).then(|| errors.join("; "));
                drop(cache);
                // Not part of the poll's success: the board is right without it.
                // After a failed repo-list read the targets lack the workspace
                // repos, so they cannot be used to prune.
                let names: Vec<String> = targets.iter().map(|(r, _)| r.clone()).collect();
                let known = repos_error.is_none().then_some(names.as_slice());
                if let Err(e) = self
                    .ledger
                    .transaction(|c| ledger::record_prs_on(c, &read_prs, &read_repos, known, now))
                {
                    tracing::warn!("recording seen PRs failed: {e:#}");
                }
            }
        }
        self.regroup(unix_now());
        self.announce();
        if matches!(which, Source::Jira) {
            self.sync_notes().await;
        }
    }

    /// Everything the detail view shows of `key`: the listed fields, its
    /// child beads and PRs, and the body fetched from Jira or `bd`, kept for
    /// [`DETAIL_TTL`] unless `refresh`. A failed fetch is reported in
    /// `error` (and not kept); the last good copy, if any, is shown with it.
    /// With no body the project overview fills in. `Err` only for a key that
    /// is malformed or that the store does not know.
    pub async fn item_detail(&self, key: &str, refresh: bool) -> Result<ItemDetail, String> {
        if !valid_item_key(key) {
            return Err(format!("{key} is not a valid item key"));
        }
        let view = self.view();
        let item = view
            .items
            .iter()
            .find(|i| i.key == key)
            .ok_or_else(|| format!("{key} is not a known item"))?;
        let children = view
            .items
            .iter()
            .filter(|i| i.kind == ItemKind::Bead && i.parent.as_deref() == Some(key))
            .map(|i| ChildBead {
                key: i.key.clone(),
                title: i.title.clone(),
                status: i.status.clone(),
            })
            .collect();
        let mut prs: Vec<PullRequest> = view
            .prs
            .iter()
            .filter(|p| p.ticket.as_deref() == Some(key))
            .cloned()
            .collect();
        // Newest first; `None` sorts below every date, so undated come last.
        prs.sort_by_key(|p| std::cmp::Reverse(p.created));
        let mut detail = ItemDetail {
            key: item.key.clone(),
            kind: item.kind.clone(),
            title: item.title.clone(),
            status: item.status.clone(),
            priority: item.priority.clone(),
            stage: item.stage,
            stage_since: item.stage_since,
            folder: item.folder.clone(),
            body: None,
            notes: None,
            depends_on: Vec::new(),
            children,
            prs,
            overview: None,
            fetched_at: None,
            error: None,
            assignee: None,
            links: Vec::new(),
        };
        let entry = self
            .detail_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|(at, f, when)| (*at, f.clone(), *when));
        let fetched = match entry {
            Some((at, f, when)) if !refresh && at.elapsed() < DETAIL_TTL => Some((f, when)),
            entry => match self.fetch_shared(key, &item.kind, refresh).await {
                Ok(got) => Some(got),
                // The last good copy, however old, beats an empty view.
                Err(e) => {
                    detail.error = Some(e);
                    entry.map(|(_, f, when)| (f, when))
                }
            },
        };
        if let Some((f, when)) = fetched {
            // An item that has left the list shows its key as its title
            // and no status; what the source said fills those in.
            if let Some(t) = f.title.filter(|t| !t.trim().is_empty()) {
                if detail.title.trim().is_empty() || detail.title == detail.key {
                    detail.title = t;
                }
            }
            if let Some(st) = f.status.filter(|s| !s.trim().is_empty()) {
                if detail.status == overseer_proto::UNKNOWN_STATUS {
                    detail.status = st;
                }
            }
            if detail.priority.is_none() {
                detail.priority = f.priority;
            }
            detail.body = f.body;
            detail.notes = f.notes;
            detail.depends_on = f.depends_on;
            detail.assignee = f.assignee;
            // A link is in flight too when a slot owns it on the board.
            detail.links = f
                .links
                .into_iter()
                .map(|mut l| {
                    l.in_flight |= view
                        .items
                        .iter()
                        .any(|i| i.key == l.key && i.owner.is_some());
                    l
                })
                .collect();
            detail.fetched_at = Some(when);
        }
        let no_body = detail.body.as_deref().is_none_or(|b| b.trim().is_empty());
        if no_body {
            if let Some(folder) = detail.folder.clone() {
                detail.overview = tokio::task::spawn_blocking(move || {
                    std::fs::read_to_string(folder.join("00-PROJECT-OVERVIEW.md")).ok()
                })
                .await
                .ok()
                .flatten()
                .and_then(|md| overview_paragraph(&md));
            }
        }
        Ok(detail)
    }

    /// Fetches `key`'s detail, sharing one fetch between callers: a request
    /// joins the fetch already running for `key`, except that a refresh only
    /// joins a refresh. A good result is cached (after dropping expired
    /// entries). If the fetch being joined is dropped before it answers, the
    /// follower starts over.
    async fn fetch_shared(&self, key: &str, kind: &ItemKind, refresh: bool) -> DetailResult {
        loop {
            let joined = {
                let mut map = self
                    .detail_inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match map.get(key) {
                    Some(f) if !refresh || f.refresh => Ok(f.rx.clone()),
                    _ => {
                        let (tx, rx) = watch::channel(None);
                        let id = self.detail_ids.fetch_add(1, Ordering::Relaxed);
                        map.insert(key.to_owned(), InFlight { refresh, id, rx });
                        Err((tx, id))
                    }
                }
            };
            let (tx, id) = match joined {
                Ok(mut rx) => {
                    let got = rx.wait_for(Option::is_some).await.map(|v| v.clone());
                    match got {
                        Ok(Some(result)) => return result,
                        // The leader was dropped without answering.
                        _ => continue,
                    }
                }
                Err(lead) => lead,
            };
            // Declared after `tx`, so it drops first: the entry is gone
            // before a follower sees the sender close.
            let _unregister = Unregister {
                map: &self.detail_inflight,
                key,
                id,
            };
            let result = self.fetch_detail(key, kind).await.map(|f| {
                let when = unix_now();
                let mut cache = self.detail_cache.lock().unwrap_or_else(|e| e.into_inner());
                cache.retain(|_, (at, _, _)| at.elapsed() < DETAIL_TTL);
                cache.insert(key.to_owned(), (Instant::now(), f.clone(), when));
                (f, when)
            });
            tx.send_replace(Some(result.clone()));
            return result;
        }
    }

    /// Reads one item's body from its source.
    async fn fetch_detail(&self, key: &str, kind: &ItemKind) -> Result<Fetched, String> {
        // The login shell's PATH is what finds `bd` and `acli`.
        let mut env = self.env.clone();
        env.wait().await;
        let vars = env.get();
        if *kind == ItemKind::Bead {
            let cmd = self.bd(&["show".into(), key.into(), "--json".into()]);
            let out = run_source(&cmd, &self.beads_dir, SOURCE_TIMEOUT, &vars).await?;
            let d = parse_bead_detail(&out)?;
            return Ok(Fetched {
                body: d.body,
                notes: d.notes,
                depends_on: d.depends_on,
                title: None,
                status: None,
                priority: None,
                assignee: None,
                links: Vec::new(),
            });
        }
        let out = match &self.jira {
            JiraSource::Off => return Err("Jira is off: no jira_site or jira_command".into()),
            JiraSource::Api(api) => {
                let token = jira_token(&self.jira_email, &vars, &self.security).await?;
                let (api, key) = (api.clone(), key.to_owned());
                run_blocking(move || api.issue(&token, &key)).await?
            }
            JiraSource::Command(cmd) => {
                let prog = cmd.first().ok_or("jira_command is empty")?;
                let cmd: Vec<String> = [prog.as_str(), "jira", "workitem", "view", key]
                    .into_iter()
                    .chain([
                        "--fields",
                        "summary,description,status,priority,assignee,issuelinks",
                        "--json",
                    ])
                    .map(str::to_owned)
                    .collect();
                run_source(&cmd, Path::new(WORKSPACE_CWD), SOURCE_TIMEOUT, &vars)
                    .await
                    .map_err(|e| match acli_not_found(key, &e) {
                        Some(gone) => gone,
                        None => format!("{}: {}", cmd.join(" "), missing_program_hint(&cmd, e)),
                    })?
            }
        };
        let d = parse_issue_detail(&out)?;
        Ok(Fetched {
            body: d.body,
            notes: None,
            depends_on: Vec::new(),
            title: Some(d.title),
            status: Some(d.status),
            priority: d.priority,
            assignee: d.assignee,
            links: d.links,
        })
    }

    /// Writes the active sprint's tickets into the owned notes folder, off
    /// the async thread. Only for an owned folder with an active sprint, and
    /// only tickets the board lists in that sprint; an error is logged and
    /// costs nothing else.
    async fn sync_notes(&self) {
        if !self.notes_owned {
            return;
        }
        let Some(sprint) = self.active_sprint() else {
            return;
        };
        let (dir, site) = (self.brain_dir.clone(), self.jira_site.clone());
        let tickets: Vec<Ticket> = self
            .tickets()
            .into_iter()
            .filter(|t| sprint.keys.contains(&t.key))
            .collect();
        let name = sprint_folder_name(&sprint.name);
        let done = tokio::task::spawn_blocking(move || {
            crate::notes::sync_sprint(&dir, &name, &tickets, &site, unix_now())
        })
        .await;
        match done {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("syncing ticket folders failed: {e}"),
            Err(e) => tracing::warn!("syncing ticket folders failed: {e}"),
        }
    }

    /// The tickets and, with a board, the active sprint through the API.
    /// No token fails both; a sprint error leaves the tickets alone.
    async fn read_api(
        &self,
        api: &Arc<JiraApi>,
        vars: &Vars,
    ) -> (
        Result<Vec<Ticket>, String>,
        Option<Result<Option<ActiveSprint>, String>>,
    ) {
        let token = match jira_token(&self.jira_email, vars, &self.security).await {
            Ok(t) => t,
            Err(e) => return (Err(e), None),
        };
        let (a, t, jql) = (api.clone(), token.clone(), self.jql.clone());
        let got = run_blocking(move || a.tickets(&t, &jql)).await;
        let sprint = if self.has_board {
            let a = api.clone();
            Some(run_blocking(move || a.active_sprint(&token)).await)
        } else {
            None
        };
        (got, sprint)
    }

    /// Stores one Jira read: the tickets (a sudden empty list is kept
    /// once), the derived pattern, the active sprint and the status. An
    /// error keeps the last tickets and sprint.
    fn take_jira(
        &self,
        got: Result<Vec<Ticket>, String>,
        sprint: Option<Result<Option<ActiveSprint>, String>>,
        now: i64,
    ) {
        let guard = match &got {
            Ok(tickets) => {
                let cache = self.cache();
                empty_guard(cache.tickets.len(), tickets.len(), cache.empty_streak)
            }
            Err(_) => EmptyGuard::Accept,
        };
        if let (Ok(tickets), EmptyGuard::Accept) = (&got, guard) {
            self.record_stages(tickets, now);
            if self.derived {
                let keys: Vec<String> = tickets.iter().map(|t| t.key.clone()).collect();
                match compile_pattern(&derive_pattern(&keys)) {
                    Ok(p) => *self.pattern.write().unwrap_or_else(|e| e.into_inner()) = p,
                    Err(e) => tracing::warn!("derived ticket pattern: {e}"),
                }
            }
        }
        let mut cache = self.cache();
        match got {
            Ok(tickets) => {
                cache.empty_streak = if tickets.is_empty() {
                    cache.empty_streak.saturating_add(1)
                } else {
                    0
                };
                if guard == EmptyGuard::Keep {
                    tracing::warn!("jira source: {EMPTY_KEPT}");
                    let count = cache.tickets.len();
                    let s = &mut cache.jira_status;
                    s.ok = true;
                    s.count = count;
                    s.message = Some(EMPTY_KEPT.into());
                } else {
                    cache.jira_status = SourceStatus {
                        name: "jira".into(),
                        ok: true,
                        count: tickets.len(),
                        at: Some(now),
                        message: None,
                    };
                    cache.tickets = tickets;
                }
            }
            Err(e) => {
                tracing::warn!("jira source: {e}");
                cache.empty_streak = 0;
                cache.jira_status.ok = false;
                cache.jira_status.message = Some(e);
            }
        }
        match sprint {
            Some(Ok(s)) => cache.active_sprint = s,
            Some(Err(e)) => {
                tracing::warn!("jira source: active sprint: {e}");
                let msg = cache.jira_status.message.take();
                cache.jira_status.message =
                    join_messages(msg, Some(&format!("active sprint: {e}")));
            }
            None => {}
        }
    }

    /// A beads read that failed only because an owned folder has no beads:
    /// `bd` is not installed or the folder has no `.beads`.
    fn beads_not_set_up(&self, e: &str) -> bool {
        // A refused folder is still where the default beads folder points.
        if !self.notes_owned && self.notes_off.is_none() {
            return false;
        }
        let bd_missing = self
            .bd_command
            .first()
            .is_some_and(|prog| e == format!("{prog} not found"));
        bd_missing || !self.beads_dir.join(".beads").exists()
    }

    /// Every source at once; returns when all are done.
    pub async fn refresh_all(&self) {
        tokio::join!(
            self.refresh(Source::Beads),
            self.refresh(Source::Jira),
            self.refresh(Source::Prs)
        );
    }

    /// Records each ticket's Jira stage, so the board can tell how long it
    /// has been there. A failure costs only the stage ages.
    fn record_stages(&self, tickets: &[Ticket], now: i64) {
        let seen: Vec<(String, Stage)> = tickets
            .iter()
            .map(|t| (t.key.clone(), self.stages.stage_of(&t.status)))
            .collect();
        if let Err(e) = self
            .ledger
            .transaction(|conn| ledger::record_stages_on(conn, &seen, now))
        {
            tracing::warn!("recording ticket stages failed: {e:#}");
        }
    }

    /// Reads the workspace's repo list when there is none yet or it is
    /// older than `REPO_LIST_MAX_AGE`. A failed read keeps the last good
    /// list, is tried again on the next poll and gives the error.
    async fn read_repo_list(&self, reader: &PrReader, vars: &Vars) -> Option<String> {
        if self.pr_workspace.is_empty() {
            return None;
        }
        let fresh = self
            .cache()
            .repo_list
            .as_ref()
            .is_some_and(|l| l.read_at.elapsed() < REPO_LIST_MAX_AGE);
        if fresh {
            return None;
        }
        let read = match reader {
            PrReader::Command(_) => {
                let mut cmd: Vec<String> = self
                    .pr_repos_command
                    .iter()
                    .map(|a| a.replace("{workspace}", &self.pr_workspace))
                    .collect();
                if !self.pr_project.is_empty() {
                    cmd.extend(["--project".to_owned(), self.pr_project.clone()]);
                }
                run_source(&cmd, Path::new(WORKSPACE_CWD), SOURCE_TIMEOUT, vars).await
            }
            PrReader::Api { api, token } => {
                let (api, token) = (api.clone(), token.clone());
                let (ws, project) = (self.pr_workspace.clone(), self.pr_project.clone());
                run_blocking_for("Bitbucket", move || api.repos(&token, &ws, &project)).await
            }
        }
        .and_then(|out| parse_repos(&out));
        match read {
            Ok(repos) => {
                self.cache().repo_list = Some(RepoList {
                    repos,
                    read_at: Instant::now(),
                });
                None
            }
            Err(e) => {
                tracing::warn!("prs source: repo list: {e}");
                Some(e)
            }
        }
    }

    /// The Bitbucket API when a Bitbucket token is found, else
    /// `pr_command`. A Keychain that does not answer is not a quiet
    /// fallback: `pr_command` still reads the PRs, and the note it gives
    /// keeps the source marked as failed.
    async fn pr_reader(&self, vars: &Vars) -> Result<(PrReader, Option<String>), String> {
        let found = find_within(
            TokenKind::Bitbucket,
            &self.jira_email,
            vars,
            &self.security,
            self.keychain_timeout,
        )
        .await
        .map(|found| found.map(|(token, _)| token));
        let found = match found {
            Ok(found) => found,
            Err(e) => {
                let note = format!("Bitbucket token: {e}; read with pr_command instead");
                return Ok((PrReader::Command(self.pr_command.clone()), Some(note)));
            }
        };
        match found {
            None => Ok((PrReader::Command(self.pr_command.clone()), None)),
            Some(_) if self.jira_email.is_empty() => Err(NO_BITBUCKET_EMAIL.into()),
            Some(token) => Ok((
                PrReader::Api {
                    api: self.bitbucket.clone(),
                    token,
                },
                None,
            )),
        }
    }

    /// The repos to poll, by name: each `pr_repos` folder, then each active
    /// workspace repo whose name no folder has.
    fn pr_targets(&self, now: i64) -> Vec<(String, PrTarget)> {
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        for dir in &self.pr_repos {
            let name = repo_name(dir);
            if seen.insert(name.clone()) {
                targets.push((name, PrTarget::Folder(dir.clone())));
            }
        }
        if let Some(list) = &self.cache().repo_list {
            for name in active_repos(&list.repos, self.pr_active_days, now) {
                if seen.insert(name.clone()) {
                    let full = format!("{}/{name}", self.pr_workspace);
                    targets.push((name, PrTarget::Workspace(full)));
                }
            }
        }
        targets
    }

    /// With `pr_author` set, only that author's PRs, ignoring case.
    fn wants_author(&self, pr: &PullRequest) -> bool {
        author_matches(&self.pr_author, pr)
    }

    /// `pr` with the first ticket key in its title, else in its branch.
    fn link_ticket(&self, mut pr: PullRequest) -> PullRequest {
        let pattern = self.pattern();
        pr.ticket = pattern
            .find(&pr.title)
            .or_else(|| pattern.find(&pr.branch))
            .map(|m| m.as_str().to_owned());
        pr
    }

    /// Rebuilds the grouped list. A bead that was standalone and owned and is
    /// now under a ticket owned by another slot is a promotion: it is logged
    /// and both slots get a notice.
    fn regroup(&self, now: i64) {
        let folders = list_folders(&self.brain_dir);
        let mut folders = Some(folders);
        let sprint_folder = newest_sprint_folder(&self.brain_dir);
        let pattern = self.pattern();
        let mut told = false;
        let done = self.ledger.transaction(|conn| {
            let owners: HashMap<String, SlotId> =
                ledger::assignments_on(conn)?.into_iter().collect();
            let mut cache = self.cache();
            let after = group(&cache.tickets, &cache.beads, &pattern);
            for (bead, was, ticket_owner) in promotions(&cache.items, &after, &owners) {
                let parent = after
                    .iter()
                    .find(|i| i.key == bead)
                    .and_then(|i| i.parent.clone())
                    .unwrap_or_default();
                let text = format!(
                    "{bead} (owned by {}) is now under {parent}, owned by {}",
                    slot_name(was),
                    slot_name(ticket_owner)
                );
                ledger::log_on(conn, now, &bead, Some(was), "promoted", &text)?;
                tell_on(conn, was, now, &text)?;
                tell_on(conn, ticket_owner, now, &text)?;
                told = true;
            }
            cache.items = after;
            if let Some(f) = folders.take() {
                cache.folders = f;
            }
            cache.sprint_folder = sprint_folder.clone();
            Ok(())
        });
        if told && done.is_ok() {
            self.relays_queued();
        }
        if let Err(e) = done {
            // The list still updates; only the promotion notices are lost.
            tracing::warn!("recording promotions failed: {e:#}");
            let mut cache = self.cache();
            cache.items = group(&cache.tickets, &cache.beads, &pattern);
            if let Some(f) = folders.take() {
                cache.folders = f;
            }
            cache.sprint_folder = sprint_folder;
        }
    }

    /// Decides and records an assignment in one ledger transaction.
    pub fn assign(
        self: &Arc<Self>,
        key: &str,
        slot: SlotId,
        confirm: bool,
        move_owner: bool,
        now: i64,
    ) -> Response {
        if !valid_id(slot) {
            return Response::Error {
                message: format!("invalid slot id {slot}"),
            };
        }
        let _turn = self.change_turn.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.ledger.transaction(|conn| {
            let owners: HashMap<String, SlotId> =
                ledger::assignments_on(conn)?.into_iter().collect();
            let decision = {
                let cache = self.cache();
                decide(&cache.items, &owners, key, slot, confirm, move_owner)
            };
            let decision = match decision {
                Ok(d) => d,
                Err(message) => return Ok(Outcome::Reply(Response::Error { message })),
            };
            let label = |remove| Label {
                id: key.to_owned(),
                add: Some(slot),
                remove,
            };
            Ok(match decision {
                Decision::AlreadyYours => Outcome::Reply(Response::Ok),
                Decision::Refuse { owner } => Outcome::Reply(Response::Error {
                    message: owned_by_message(key, owner),
                }),
                Decision::Warn { message, .. } if !confirm => {
                    Outcome::Reply(Response::NeedsConfirm { message })
                }
                Decision::Warn {
                    message,
                    tell,
                    from,
                } => {
                    ledger::assign_on(conn, key, slot, now)?;
                    let (action, detail) = match from {
                        Some(f) => (
                            "moved",
                            format!("from {}; confirmed: {message}", slot_name(f)),
                        ),
                        None => ("assigned", format!("confirmed: {message}")),
                    };
                    ledger::log_on(conn, now, key, Some(slot), action, &detail)?;
                    let text = format!("{} took {key}, which overlaps your work", slot_name(slot));
                    for t in tell {
                        tell_on(conn, t, now, &text)?;
                    }
                    if let Some(f) = from {
                        tell_on(conn, f, now, &moved_text(key, slot))?;
                    }
                    Outcome::Changed(Some(label(from)), true)
                }
                Decision::Assign => {
                    ledger::assign_on(conn, key, slot, now)?;
                    ledger::log_on(conn, now, key, Some(slot), "assigned", "")?;
                    Outcome::Changed(Some(label(None)), false)
                }
                Decision::Move { from } => {
                    ledger::assign_on(conn, key, slot, now)?;
                    ledger::log_on(
                        conn,
                        now,
                        key,
                        Some(slot),
                        "moved",
                        &format!("from {}", slot_name(from)),
                    )?;
                    tell_on(conn, from, now, &moved_text(key, slot))?;
                    Outcome::Changed(Some(label(Some(from))), true)
                }
            })
        });
        self.finish(done)
    }

    /// Removes `key`'s assignment and logs it.
    pub fn release(self: &Arc<Self>, key: &str, now: i64) -> Response {
        let _turn = self.change_turn.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.ledger.transaction(|conn| {
            Ok(match ledger::release_on(conn, key)? {
                None => Outcome::Reply(Response::Error {
                    message: format!("{key} is not assigned"),
                }),
                Some(old) => {
                    ledger::log_on(conn, now, key, Some(old), "released", "")?;
                    Outcome::Changed(
                        Some(Label {
                            id: key.to_owned(),
                            add: None,
                            remove: Some(old),
                        }),
                        false,
                    )
                }
            })
        });
        self.finish(done)
    }

    /// A slot's session ended (it exited, was stopped, or a resumable one
    /// was declined): every item it owned is released and logged, so the
    /// next plan or ticket click finds them free. Returns the released keys.
    pub fn release_slot(self: &Arc<Self>, slot: SlotId, now: i64) -> Vec<String> {
        let _turn = self.change_turn.lock().unwrap_or_else(|e| e.into_inner());
        let done = self.ledger.transaction(|conn| {
            let mut keys = Vec::new();
            for (key, owner) in ledger::assignments_on(conn)? {
                if owner == slot {
                    ledger::release_on(conn, &key)?;
                    ledger::log_on(conn, now, &key, Some(slot), "released", "session ended")?;
                    keys.push(key);
                }
            }
            Ok(keys)
        });
        let keys = match done {
            Ok(keys) => keys,
            Err(e) => {
                tracing::warn!("releasing {}'s items: {e:#}", slot_name(slot));
                return Vec::new();
            }
        };
        if keys.is_empty() {
            return keys;
        }
        tracing::info!("{} ended; released {}", slot_name(slot), keys.join(", "));
        for key in &keys {
            if self.kind_of(key) == ItemKind::Bead {
                self.queue_label(Label {
                    id: key.clone(),
                    add: None,
                    remove: Some(slot),
                });
            }
        }
        self.announce();
        keys
    }

    /// After a committed change: labels a bead in the background and tells
    /// clients. The caller holds `change_turn`.
    fn finish(self: &Arc<Self>, done: anyhow::Result<Outcome>) -> Response {
        match done {
            Err(e) => Response::Error {
                message: format!("ledger: {e:#}"),
            },
            Ok(Outcome::Reply(r)) => r,
            Ok(Outcome::Changed(label, relayed)) => {
                #[cfg(test)]
                if tests::WIDEN_RACE.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_micros(200));
                }
                // Only a directly assigned bead is labelled, never a ticket.
                if let Some(l) = label.filter(|l| self.kind_of(&l.id) == ItemKind::Bead) {
                    self.queue_label(l);
                }
                self.announce();
                if relayed {
                    self.relays_queued();
                }
                Response::Ok
            }
        }
    }

    /// Leaves `text` on `slot`'s card and, with `relay_to`, also sends it
    /// to that slot as a relay from Overseer.
    pub fn notify(&self, slot: SlotId, relay_to: Option<SlotId>, text: &str, now: i64) {
        self.notify_with(slot, None, relay_to, text, now);
    }

    /// As [`notify`](Self::notify), for a session-log check's notice: it
    /// remembers `run`, so it can be checked again and cleared once the
    /// logs cover the run.
    pub fn notify_run(
        &self,
        run: &crate::session_logs::Run,
        relay_to: Option<SlotId>,
        text: &str,
        now: i64,
    ) {
        self.notify_with(run.slot, Some(run), relay_to, text, now);
    }

    fn notify_with(
        &self,
        slot: SlotId,
        run: Option<&crate::session_logs::Run>,
        relay_to: Option<SlotId>,
        text: &str,
        now: i64,
    ) {
        let done = self.ledger.transaction(|conn| {
            match run {
                Some(run) => ledger::add_run_notice_on(conn, run, now, text)?,
                None => ledger::add_notice_on(conn, slot, now, text)?,
            }
            if let Some(to) = relay_to {
                crate::locks::table::queue_relay_on(conn, &Sender::Overseer, to, text, None, now)?;
            }
            Ok(())
        });
        match done {
            Ok(()) => {
                self.announce();
                if relay_to.is_some() {
                    self.relays_queued();
                }
            }
            Err(e) => tracing::warn!("notice for {}: {e:#}", slot_name(slot)),
        }
    }

    /// A relay from Overseer to a slot's session, with no notice.
    pub fn tell(&self, slot: SlotId, text: &str, now: i64) {
        let done = self.ledger.transaction(|conn| {
            crate::locks::table::queue_relay_on(conn, &Sender::Overseer, slot, text, None, now)?;
            Ok(())
        });
        match done {
            Ok(()) => self.relays_queued(),
            Err(e) => tracing::warn!("relay to {}: {e:#}", slot_name(slot)),
        }
    }

    pub fn clear_notices(&self, slot: SlotId) -> Response {
        if !valid_id(slot) {
            return Response::Error {
                message: format!("invalid slot id {slot}"),
            };
        }
        match self.ledger.clear_notices(slot) {
            Ok(()) => {
                self.announce();
                Response::Ok
            }
            Err(e) => Response::Error {
                message: format!("ledger: {e:#}"),
            },
        }
    }

    /// A fresh session started on `slot`: its notices go, except the
    /// session-log notices that remember a run, which clear once the logs
    /// cover it (#230).
    pub fn clear_notices_for_new_session(&self, slot: SlotId) {
        match self.ledger.clear_plain_notices(slot) {
            Ok(0) => {}
            Ok(_) => self.announce(),
            Err(e) => tracing::warn!("notices for {} not cleared: {e:#}", slot_name(slot)),
        }
    }

    /// Removes the notices with these ids (session-log notices whose logs
    /// now cover their run) and tells clients when any went.
    pub fn drop_notices(&self, ids: &[i64]) {
        let mut gone = false;
        for id in ids {
            match self.ledger.delete_notice(*id) {
                Ok(true) => gone = true,
                Ok(false) => {}
                Err(e) => tracing::warn!("notice {id} not removed: {e:#}"),
            }
        }
        if gone {
            self.announce();
        }
    }

    fn queue_label(self: &Arc<Self>, label: Label) {
        let mut q = self.labels.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            tracing::warn!("stopping: label change for {} not written", label.id);
            return;
        }
        let tx = match &q.tx {
            Some(tx) => tx.clone(),
            None => {
                let (tx, rx) = mpsc::unbounded_channel();
                q.worker = Some(tokio::spawn(label_worker(Arc::downgrade(self), rx)));
                q.tx = Some(tx.clone());
                tx
            }
        };
        let _ = tx.send(label);
    }

    async fn run_label(&self, l: Label) {
        let mut cmd = vec!["update".to_string(), l.id.clone()];
        if let Some(s) = l.add {
            cmd.extend(["--add-label".into(), format!("overseer:{}", slot_name(s))]);
        }
        if let Some(s) = l.remove {
            cmd.extend([
                "--remove-label".into(),
                format!("overseer:{}", slot_name(s)),
            ]);
        }
        let result = match self.label_writer.get() {
            Some(write) => write(cmd).await,
            None => {
                // Right after start the login shell's PATH may not be in yet.
                let mut env = self.env.clone();
                env.wait().await;
                let vars = env.get();
                run_source(&self.bd(&cmd), &self.beads_dir, SOURCE_TIMEOUT, &vars)
                    .await
                    .map(|_| ())
            }
        };
        if let Err(e) = result {
            let text = format!("could not label {} in beads: {e}", l.id);
            tracing::warn!("{text}");
            let Some(slot) = l.add.or(l.remove) else {
                return;
            };
            if let Err(e) = self.ledger.add_notice(slot, unix_now(), &text) {
                tracing::warn!("could not store the notice: {e:#}");
            }
            self.announce();
        }
    }

    /// Runs `fut` as one of the store's tasks. After `shutdown` it is
    /// dropped instead.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.closed {
            return;
        }
        // Reap finished tasks so the set does not grow.
        while tasks.set.try_join_next().is_some() {}
        tasks.set.spawn(fut);
    }

    /// Stops every task the store runs, except that label changes already
    /// queued are left for `drain_labels`. Dropping a running source kills
    /// its child (`kill_on_drop`).
    pub fn shutdown(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.closed = true;
        tasks.set.abort_all();
        drop(tasks);
        let mut q = self.labels.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        // The worker ends once the queue is empty.
        q.tx = None;
    }

    /// After `shutdown`: gives the queued label changes up to `limit` to
    /// reach `bd`, so a release just before a restart is not lost, then
    /// stops the worker (and any `bd` it is running).
    pub async fn drain_labels(&self, limit: Duration) {
        let worker = self
            .labels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .worker
            .take();
        let Some(mut worker) = worker else { return };
        if tokio::time::timeout(limit, &mut worker).await.is_err() {
            tracing::warn!("label changes still queued after {limit:?}; dropping them");
            worker.abort();
        }
    }

    /// Polls each source on its own timer, once at start, until `shutdown`.
    pub fn start_polling(self: &Arc<Self>) {
        for (which, every) in [
            (Source::Beads, self.beads_poll),
            (Source::Jira, self.jira_poll),
            (Source::Prs, self.pr_poll),
        ] {
            let store = self.clone();
            self.spawn(async move {
                loop {
                    store.refresh(which).await;
                    tokio::time::sleep(every).await;
                }
            });
        }
    }
}

/// `<prog> not found` for the Jira command gets the way out: with
/// `jira_site` set, Overseer reads Jira itself and needs no command.
fn missing_program_hint(cmd: &[String], e: String) -> String {
    match cmd.first() {
        Some(prog) if e == format!("{prog} not found") => format!("{e}: set jira_site"),
        _ => e,
    }
}

/// A notice that tells a session something: shown on the board and also
/// queued as a relay from Overseer, in the caller's transaction.
fn tell_on(conn: &rusqlite::Connection, slot: SlotId, now: i64, text: &str) -> anyhow::Result<()> {
    ledger::add_notice_on(conn, slot, now, text)?;
    crate::locks::table::queue_relay_on(conn, &Sender::Overseer, slot, text, None, now)?;
    Ok(())
}

fn moved_text(key: &str, to: SlotId) -> String {
    format!("{key} was moved to {}", slot_name(to))
}

async fn label_worker(store: Weak<WorkStore>, mut rx: mpsc::UnboundedReceiver<Label>) {
    while let Some(l) = rx.recv().await {
        let Some(store) = store.upgrade() else { return };
        store.run_label(l).await;
    }
}

/// What a kickoff says beyond the items: the targets the slot holds, the
/// worktree it works in, the rules that apply and where its section of
/// `CURRENT_SESSION.md` lives. Every part may be empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KickoffFacts {
    pub held: Vec<String>,
    pub worktree: Option<PathBuf>,
    pub rules: Vec<String>,
    pub current_session: PathBuf,
    /// The kickoff steps (#244), with the ticket key filled in; empty for
    /// work that starts no kickoff.
    pub kickoff_steps: String,
    /// The line about the kickoff's context ask; empty for none.
    pub context_ask: String,
}

/// The items of `mine` as lines: a bead whose ticket is also in `mine` is
/// nested under it, any other item is a top-level line.
fn item_lines(mine: &[&WorkItem]) -> Vec<String> {
    let line =
        |i: &WorkItem, indent: &str| format!("{indent}- {} ({}): {}", i.key, i.status, i.title);
    let in_set = |key: &str| mine.iter().any(|i| i.key == key);
    let mut lines = Vec::new();
    for top in mine {
        if top.parent.as_deref().is_some_and(in_set) {
            continue;
        }
        lines.push(line(top, ""));
        for child in mine
            .iter()
            .filter(|c| c.parent.as_deref() == Some(&top.key))
        {
            lines.push(line(child, "  "));
        }
    }
    lines
}

/// Expands `{name}` placeholders of `line` in one pass, so braces inside a
/// value are never expanded again. The flag says some placeholder in the
/// line expanded to nothing.
fn expand_line(line: &str, values: &[(&str, String)]) -> (String, bool) {
    let mut out = String::new();
    let mut empty = false;
    let mut rest = line;
    'scan: while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        for (name, value) in values {
            let tag = format!("{{{name}}}");
            if let Some(after) = rest.strip_prefix(tag.as_str()) {
                empty |= value.is_empty();
                out.push_str(value);
                rest = after;
                continue 'scan;
            }
        }
        out.push('{');
        rest = &rest[1..];
    }
    out.push_str(rest);
    (out, empty)
}

/// Fills `template` for `slot` from the items it owns (`mine`) and `facts`.
/// `items` is the whole view, for a bead's ticket folder. A line whose
/// placeholder expands to nothing is dropped, and so is a heading (a line
/// ending in a colon, with no placeholder) that the dropped line belonged to.
pub(crate) fn fill_kickoff(
    template: &str,
    slot: SlotId,
    mine: &[&WorkItem],
    items: &[WorkItem],
    brain_dir: &Path,
    facts: &KickoffFacts,
) -> String {
    let ticket_folder = |i: &WorkItem| {
        let parent = i.parent.as_deref()?;
        items.iter().find(|t| t.key == parent)?.folder.as_ref()
    };
    let mut folders: Vec<String> = Vec::new();
    for f in mine
        .iter()
        .flat_map(|i| [i.folder.as_ref(), ticket_folder(i)])
        .flatten()
    {
        let f = f.display().to_string();
        if !folders.contains(&f) {
            folders.push(f);
        }
    }
    let folders = if folders.is_empty() {
        "none found".to_string()
    } else {
        folders.join(", ")
    };
    let lines = item_lines(mine);
    let values = [
        ("slot", slot_name(slot)),
        (
            "items",
            if lines.is_empty() {
                "none yet".to_string()
            } else {
                lines.join("\n")
            },
        ),
        ("folders", folders),
        ("brain", brain_dir.display().to_string()),
        ("targets", facts.held.join(", ")),
        (
            "worktree",
            facts
                .worktree
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        ),
        (
            "current_session",
            if facts.current_session.as_os_str().is_empty() {
                String::new()
            } else {
                facts.current_session.display().to_string()
            },
        ),
        (
            "rules",
            facts
                .rules
                .iter()
                .map(|r| format!("- {r}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ("kickoff_steps", facts.kickoff_steps.trim().to_string()),
        ("context_ask", facts.context_ask.trim().to_string()),
    ];
    let mut out: Vec<String> = Vec::new();
    // The last template line was a heading kept only if what follows stays.
    let mut heading: Option<usize> = None;
    for line in template.lines() {
        let (text, empty) = expand_line(line, &values);
        if empty {
            if let Some(at) = heading.take() {
                out.remove(at);
            }
            continue;
        }
        // Dropped lines must not leave two blank lines side by side.
        if text.is_empty() && out.last().is_some_and(String::is_empty) {
            continue;
        }
        let is_heading = !line.contains('{') && line.trim_end().ends_with(':');
        heading = is_heading.then_some(out.len());
        out.push(text);
    }
    out.join("\n").trim().to_string()
}

/// The first prompt for a slot, built from `template` and the items in
/// `items` (the whole view) that it owns. `None` when it owns none. A bead
/// whose ticket it also owns is listed under it; any other item is a
/// top-level line. The folders are those of its items and, for a bead, of
/// the bead's ticket. `facts` adds held targets, worktree and rules.
pub fn kickoff_text(
    template: &str,
    slot: SlotId,
    items: &[WorkItem],
    brain_dir: &Path,
    facts: &KickoffFacts,
) -> Option<String> {
    let mine: Vec<&WorkItem> = items.iter().filter(|i| i.owner == Some(slot)).collect();
    if mine.is_empty() {
        return None;
    }
    Some(fill_kickoff(template, slot, &mine, items, brain_dir, facts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use overseer_proto::SprintDay;

    /// Makes `finish` pause between the commit and the queueing, so a
    /// missing `change_turn` shows up as labels out of order.
    pub(super) static WIDEN_RACE: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    #[test]
    fn folder_matches_key_or_key_dash_prefix() {
        let f = vec![
            ("DEMO-1".to_string(), PathBuf::from("/b/Sprints/s1/DEMO-1")),
            (
                "DEMO-12-x".to_string(),
                PathBuf::from("/b/Sprints/s1/DEMO-12-x"),
            ),
            (
                "DEMO-12-y".to_string(),
                PathBuf::from("/b/Sprints/s2/DEMO-12-y"),
            ),
        ];
        assert_eq!(
            folder_for(&f, "DEMO-1"),
            Some(PathBuf::from("/b/Sprints/s1/DEMO-1"))
        );
        assert_eq!(
            folder_for(&f, "DEMO-12"),
            Some(PathBuf::from("/b/Sprints/s2/DEMO-12-y"))
        );
        assert_eq!(folder_for(&f, "DEMO-123"), None);
    }

    fn store(pattern: &str) -> Arc<WorkStore> {
        let cfg = Config {
            ticket_pattern: pattern.into(),
            jira_command: vec![],
            ..Config::default()
        };
        let (events, _) = broadcast::channel(4);
        WorkStore::new(
            &cfg,
            Arc::new(Ledger::in_memory()),
            events,
            BaseEnv::ready(vec![]),
        )
    }

    #[test]
    fn usage_counts_from_the_sprint_start_day() {
        let s = store(r"DEMO-\d+");
        let now = 1_795_000_000; // a fixed moment in November 2026
        let day = |back: i64| crate::session_logs::local_day_start(now - back * 86_400);
        let start = local_date(now - 2 * 86_400);
        let start = Ymd {
            y: start.year,
            m: start.month,
            d: start.day,
        };
        let adds = |cost| crate::otel::Totals {
            cost,
            input: 100,
            output: 50,
            active_secs: 120.0,
            ..Default::default()
        };
        s.ledger.add_usage(2, "a", day(3), &adds(9.0)).unwrap();
        s.ledger.add_usage(2, "a", day(2), &adds(1.0)).unwrap();
        s.ledger.add_usage(2, "a", day(0), &adds(0.5)).unwrap();
        let u = s.usage_since(start, now);
        assert_eq!(u.len(), 1, "{u:?}");
        assert_eq!(u[0].ticket, "S2");
        assert_eq!(u[0].cost, 1.5, "the day before the sprint is left out");
        assert_eq!(u[0].active_minutes, 4.0);
        assert_eq!(u[0].tokens, 300);
        // No sprint start: the board gets no figures.
        assert!(s.view().usage.is_empty());
    }

    #[test]
    fn an_empty_pattern_means_any_project_key() {
        let s = store("");
        assert!(s.pattern_error.is_none());
        assert!(s.pattern().is_match("fix ABC1-42 now"));
        assert!(!s.pattern().is_match("abc-42"));
    }

    #[test]
    fn owned_item_missing_from_the_cache_is_listed() {
        let s = store(r"DEMO-\d+");
        s.ledger.assign("DEMO-5", 2, 1).unwrap();
        s.ledger.assign("ov-9", 3, 1).unwrap();
        let v = s.view();
        assert_eq!(v.items.len(), 2);
        assert!(v.items.iter().all(|i| !i.in_list));
        assert_eq!(v.items[0].kind, ItemKind::Ticket);
        assert_eq!(v.items[0].owner, Some(2));
        assert_eq!(v.items[1].kind, ItemKind::Bead);
        let jira = &v.sources[1];
        assert_eq!(
            jira.message.as_deref(),
            Some("jira_command is empty; Jira is off")
        );
    }

    #[test]
    fn view_names_the_sprint_from_the_folder_or_the_config() {
        let dir = std::env::temp_dir().join(format!("ovs-store-sprint-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("Sprints/sprint-26-01")).unwrap();
        let make = |name: &str| {
            let cfg = Config {
                brain_dir: dir.clone(),
                jira_command: vec![],
                sprint_name: name.into(),
                ..Config::default()
            };
            let (events, _) = broadcast::channel(4);
            WorkStore::new(
                &cfg,
                Arc::new(Ledger::in_memory()),
                events,
                BaseEnv::ready(vec![]),
            )
        };
        let s = make("");
        assert_eq!(s.view().sprint.as_deref(), Some("sprint-26-01"));
        // A later scan sees a newer folder.
        std::fs::create_dir_all(dir.join("Sprints/sprint-26-02")).unwrap();
        s.regroup(1);
        assert_eq!(s.view().sprint.as_deref(), Some("sprint-26-02"));
        assert_eq!(
            make("Demo sprint").view().sprint.as_deref(),
            Some("Demo sprint")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_pattern_does_not_panic_and_groups_nothing() {
        let s = store("[DEMO");
        assert!(s.pattern_error.is_some());
        assert_eq!(s.guess_kind("DEMO-1"), ItemKind::Bead);
        assert!(s.pattern().find("DEMO-1 x").is_none());
    }

    #[test]
    fn promotion_logs_and_tells_both_slots() {
        let s = store(r"DEMO-\d+");
        let bead = |title: &str| Bead {
            id: "ov-3".into(),
            title: title.into(),
            status: "open".into(),
            priority: None,
            external_ref: None,
            labels: vec![],
        };
        s.cache().beads = vec![bead("plain")];
        s.regroup(1);
        s.ledger.assign("ov-3", 2, 1).unwrap();
        s.ledger.assign("DEMO-12", 5, 1).unwrap();
        s.cache().beads = vec![bead("now DEMO-12")];
        s.regroup(2);
        let n = s.ledger.notices().unwrap();
        assert_eq!(n.len(), 2, "{n:?}");
        assert_eq!(
            n[0].text,
            "ov-3 (owned by S2) is now under DEMO-12, owned by S5"
        );
        let slots: Vec<_> = n.iter().map(|n| n.slot).collect();
        assert_eq!(slots, [2, 5]);
        // Each notice also queued a relay for the same slot.
        let relays = s.ledger.lock_view(10, 0).unwrap().relays;
        let mut to: Vec<_> = relays.iter().map(|r| (r.to, r.text.clone())).collect();
        to.sort();
        assert_eq!(to[0], (2, n[0].text.clone()));
        assert_eq!(to[1].0, 5);
        // Seen once only.
        s.regroup(3);
        assert_eq!(s.ledger.notices().unwrap().len(), 2);
    }

    #[test]
    fn release_slot_drops_only_that_slots_items() {
        let s = store(r"DEMO-\d+");
        s.ledger.assign("DEMO-12", 5, 1).unwrap();
        s.ledger.assign("DEMO-13", 5, 1).unwrap();
        s.ledger.assign("DEMO-14", 2, 1).unwrap();
        let mut keys = s.release_slot(5, 2);
        keys.sort();
        assert_eq!(keys, ["DEMO-12", "DEMO-13"]);
        assert_eq!(
            s.ledger.assignments().unwrap(),
            vec![("DEMO-14".to_string(), 2)]
        );
        assert!(s.release_slot(5, 3).is_empty());
    }

    /// Many threads assign, move and release one bead. Each queued label
    /// must take off the label the one before it added, or `bd` would end
    /// up with a stale `overseer:S<n>`.
    #[test]
    fn labels_are_queued_in_commit_order() {
        let s = store(r"DEMO-\d+");
        s.cache().beads = vec![Bead {
            id: "ov-3".into(),
            title: "plain".into(),
            status: "open".into(),
            priority: None,
            external_ref: None,
            labels: vec![],
        }];
        s.regroup(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        s.labels.lock().unwrap().tx = Some(tx);
        WIDEN_RACE.store(true, std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|scope| {
            for slot in 1..=6u8 {
                let s = s.clone();
                scope.spawn(move || {
                    for round in 0..200 {
                        if round % 7 == 0 {
                            s.release("ov-3", 1);
                        } else {
                            s.assign("ov-3", slot, true, true, 1);
                        }
                    }
                });
            }
        });
        WIDEN_RACE.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut on_bead = None;
        let mut n = 0;
        while let Ok(l) = rx.try_recv() {
            assert_eq!(l.remove, on_bead, "label {n} out of order");
            on_bead = l.add;
            n += 1;
        }
        assert!(n > 6, "only {n} labels");
        let owner = s.ledger.assignments().unwrap().first().map(|(_, o)| *o);
        assert_eq!(on_bead, owner);
    }

    /// A fresh temp folder for one test.
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ovs-store-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A fake command: `sh -c script`.
    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    /// A store with the ticket pattern `DEMO-\d+` and `edit` applied.
    fn store_with(edit: impl FnOnce(&mut Config)) -> Arc<WorkStore> {
        let mut cfg = Config {
            ticket_pattern: r"DEMO-\d+".into(),
            jira_command: vec![],
            ..Config::default()
        };
        edit(&mut cfg);
        let (events, _) = broadcast::channel(16);
        WorkStore::new(
            &cfg,
            Arc::new(Ledger::in_memory()),
            events,
            BaseEnv::ready(vec![]),
        )
    }

    /// A fake `bb` that prints a PR list chosen by the folder it runs in.
    const FAKE_BB: &str = r#"case "$PWD" in
*/demo-api) printf '%s' '{"values":[{"id":7,"title":"Widget wiring","source":{"branch":{"name":"feature/DEMO-12-widget"}},"author":{"display_name":"Dana Demo"}},{"id":8,"title":"DEMO-3 tidy logs","source":{"branch":{"name":"chore/logs"}},"author":{"display_name":"Sam Sample"}}]}' ;;
*/demo-web) printf '%s' '[{"id":"21","title":"Button colours","source":{"branch":{"name":"fix/buttons"}},"author":{"display_name":"Sam Sample"}}]' ;;
*) echo "no repo here" >&2; exit 1 ;;
esac"#;

    fn prs_source(v: &WorkView) -> &SourceStatus {
        v.sources
            .iter()
            .find(|s| s.name == "prs")
            .expect("prs source")
    }

    #[tokio::test]
    async fn pr_source_reads_each_repo_and_links_tickets() {
        let dir = temp_dir("prs");
        let (api, web) = (dir.join("demo-api"), dir.join("demo-web"));
        std::fs::create_dir_all(&api).unwrap();
        std::fs::create_dir_all(&web).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone(), web.clone()];
            c.pr_command = sh(FAKE_BB);
        });
        s.refresh(Source::Prs).await;
        let v = s.view();
        let got: Vec<_> = v
            .prs
            .iter()
            .map(|p| (p.repo.as_str(), p.id, p.ticket.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("demo-api", 7, Some("DEMO-12")),
                ("demo-api", 8, Some("DEMO-3")),
                ("demo-web", 21, None),
            ]
        );
        assert_eq!(v.sources[2].name, "prs");
        let prs = prs_source(&v);
        assert!(prs.ok, "{prs:?}");
        assert_eq!(prs.count, 3);
        assert_eq!(prs.message, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn one_failing_repo_keeps_the_others() {
        let dir = temp_dir("prs-gone");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone(), dir.join("demo-gone")];
            c.pr_command = sh(FAKE_BB);
        });
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(v.prs.len(), 2);
        assert!(v.prs.iter().all(|p| p.repo == "demo-api"));
        let prs = prs_source(&v);
        assert!(!prs.ok);
        let msg = prs.message.as_deref().unwrap_or("");
        assert!(msg.starts_with("demo-gone: "), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failing_repo_keeps_its_previous_prs() {
        let dir = temp_dir("prs-blip");
        let (api, web) = (dir.join("demo-api"), dir.join("demo-web"));
        std::fs::create_dir_all(&api).unwrap();
        std::fs::create_dir_all(&web).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone(), web.clone()];
            c.pr_command = sh(FAKE_BB);
        });
        s.refresh(Source::Prs).await;
        assert_eq!(s.view().prs.len(), 3);
        // Both repos fail on the next read: the panel keeps what it had.
        std::fs::remove_dir_all(&api).unwrap();
        std::fs::remove_dir_all(&web).unwrap();
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(v.prs.len(), 3);
        let msg = prs_source(&v).message.clone().unwrap_or_default();
        assert!(
            msg.starts_with("demo-api: ") && msg.contains("; demo-web: "),
            "{msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pr_author_filters_prs() {
        let dir = temp_dir("prs-author");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone()];
            c.pr_command = sh(FAKE_BB);
            c.pr_author = "dana demo".into();
        });
        s.refresh(Source::Prs).await;
        let v = s.view();
        let ids: Vec<_> = v.prs.iter().map(|p| p.id).collect();
        assert_eq!(ids, [7]);
        assert_eq!(prs_source(&v).count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_pr_command_leaves_comments_build_and_head_unset() {
        let dir = temp_dir("prs-cmd-extra");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone()];
            c.pr_command = sh(
                r#"printf '%s' '[{"id":7,"title":"t","comment_count":4,"source":{"commit":{"hash":"abc123"}}}]'"#,
            );
        });
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(v.prs.len(), 1);
        let pr = &v.prs[0];
        assert_eq!(
            (pr.comments, pr.build, pr.head.as_deref()),
            (None, None, None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pr_with_head(id: u64, head: &str) -> PullRequest {
        let out =
            format!(r#"{{"values":[{{"id":{id},"source":{{"commit":{{"hash":"{head}"}}}}}}]}}"#);
        parse_prs(&out, "demo-api", &[]).unwrap().remove(0)
    }

    fn demo_api(base: &str) -> BitbucketApi {
        BitbucketApi::new("demo@example.test").with_base(format!("{base}/2.0/"))
    }

    #[test]
    fn no_build_budget_reads_no_statuses() {
        use super::super::jira_api::tests::fake;
        let (base, rx) = fake(vec![]);
        let mut prs = vec![pr_with_head(1, "aaa"), pr_with_head(2, "bbb")];
        fill_builds(
            &demo_api(&base),
            "tok",
            ("demo-ws", "demo-api"),
            &mut prs,
            Instant::now(),
            Duration::ZERO,
        );
        assert!(rx.try_iter().next().is_none());
        assert!(prs.iter().all(|p| p.build.is_none()));
    }

    #[test]
    fn a_failed_statuses_read_leaves_only_that_build_unset() {
        use super::super::jira_api::tests::fake;
        let ok = r#"{"values":[{"state":"SUCCESSFUL"}]}"#;
        let (base, rx) = fake(vec![(500, "boom".into()), (200, ok.into())]);
        let mut prs = vec![pr_with_head(1, "aaa"), pr_with_head(2, "bbb")];
        fill_builds(
            &demo_api(&base),
            "tok",
            ("demo-ws", "demo-api"),
            &mut prs,
            Instant::now(),
            BUILD_BUDGET,
        );
        assert_eq!(rx.try_iter().count(), 2);
        assert_eq!(prs[0].build, None);
        assert_eq!(prs[1].build, Some(overseer_proto::BuildState::Passed));
    }

    #[tokio::test]
    async fn empty_pr_repos_is_off() {
        let s = store_with(|c| c.pr_command = sh("echo ran >&2; exit 1"));
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(prs_source(&v).message.as_deref(), Some(PRS_OFF));
        assert!(v.prs.is_empty());
    }

    /// A fake `bb` for workspace mode, run as `sh -c script fake-bb <args>`.
    /// `repo list` prints `repos.json` from `dir` (failing when it is
    /// missing); `pullrequest list` answers by `--repository`, or by the
    /// folder it runs in. Every call is appended to `calls.log` in `dir`.
    fn fake_ws_bb(dir: &Path) -> String {
        format!(
            r#"echo "$PWD $*" >> '{log}'
case "$*" in
"repo list"*) cat '{repos}' ;;
*"--repository demo-ws/demo-api"*) printf '%s' '[{{"id":7,"title":"DEMO-12 api work"}}]' ;;
*"--repository demo-ws/demo-web"*) printf '%s' '{{"values":[{{"id":21,"title":"Button colours"}}]}}' ;;
*"--repository demo-ws/demo-old"*) printf '%s' '[{{"id":99,"title":"old"}}]' ;;
*"--repository"*) echo "repo not found" >&2; exit 1 ;;
*) case "$PWD" in
   */demo-api) printf '%s' '[{{"id":1,"title":"from the folder"}}]' ;;
   *) echo "no repo here" >&2; exit 1 ;;
   esac ;;
esac"#,
            log = dir.join("calls.log").display(),
            repos = dir.join("repos.json").display(),
        )
    }

    /// `sh -c script fake-bb` followed by `args`.
    fn fake_cmd(script: &str, args: &[&str]) -> Vec<String> {
        let mut cmd = sh(script);
        cmd.push("fake-bb".into());
        cmd.extend(args.iter().map(|a| a.to_string()));
        cmd
    }

    /// Writes `repos.json` for `fake_ws_bb`: each (slug, days since update),
    /// where `None` leaves `updated_on` out.
    fn write_repos(dir: &Path, repos: &[(&str, Option<i64>)]) {
        let now = unix_now();
        let entries: Vec<String> = repos
            .iter()
            .map(|(slug, days)| match days {
                Some(d) => {
                    let t = utc_iso(now - d * 86_400);
                    format!(r#"{{"slug":"{slug}","updated_on":"{t}"}}"#)
                }
                None => format!(r#"{{"slug":"{slug}"}}"#),
            })
            .collect();
        let json = format!(r#"{{"values":[{}]}}"#, entries.join(","));
        std::fs::write(dir.join("repos.json"), json).unwrap();
    }

    /// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
    fn utc_iso(secs: i64) -> String {
        let days = secs.div_euclid(86_400);
        let rest = secs.rem_euclid(86_400);
        // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rest / 3600,
            rest % 3600 / 60,
            rest % 60
        )
    }

    fn calls(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("calls.log")).unwrap_or_default()
    }

    /// A store in workspace mode `demo-ws` using `fake_ws_bb`.
    fn ws_store(dir: &Path, edit: impl FnOnce(&mut Config)) -> Arc<WorkStore> {
        let script = fake_ws_bb(dir);
        store_with(|c| {
            c.pr_workspace = "demo-ws".into();
            c.pr_repos_command = fake_cmd(
                &script,
                &[
                    "repo",
                    "list",
                    "--workspace",
                    "{workspace}",
                    "--output",
                    "json",
                ],
            );
            c.pr_command = fake_cmd(
                &script,
                &["pullrequest", "list", "--state", "open", "--output", "json"],
            );
            edit(c);
        })
    }

    #[test]
    fn utc_iso_round_trips() {
        assert_eq!(utc_iso(86_400), "1970-01-02T00:00:00Z");
        let t = 1_794_000_123;
        assert_eq!(super::super::sources::parse_iso_time(&utc_iso(t)), Some(t));
    }

    #[tokio::test]
    async fn workspace_mode_polls_active_repos() {
        let dir = temp_dir("ws");
        write_repos(
            &dir,
            &[
                ("demo-api", Some(1)),
                ("demo-web", None),
                ("demo-old", Some(400)),
                ("demo-broken", Some(2)),
            ],
        );
        let s = ws_store(&dir, |_| {});
        s.refresh(Source::Prs).await;
        let v = s.view();
        let got: Vec<_> = v
            .prs
            .iter()
            .map(|p| (p.repo.as_str(), p.id, p.ticket.as_deref()))
            .collect();
        assert_eq!(
            got,
            [("demo-api", 7, Some("DEMO-12")), ("demo-web", 21, None)]
        );
        let log = calls(&dir);
        assert!(
            log.contains("repo list --workspace demo-ws --output json"),
            "{log}"
        );
        assert!(!log.contains("demo-old"), "{log}");
        assert!(log.contains("--repository demo-ws/demo-broken"), "{log}");
        // Workspace repos run in `/`, not in some repo folder.
        assert!(
            log.lines()
                .filter(|l| l.contains("--repository"))
                .all(|l| l.starts_with("/ ")),
            "{log}"
        );
        let prs = prs_source(&v);
        assert!(!prs.ok);
        assert_eq!(prs.count, 2);
        assert!(prs.at.is_some());
        let msg = prs.message.as_deref().unwrap_or("");
        assert!(msg.starts_with("demo-broken: "), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn active_days_zero_polls_every_repo() {
        let dir = temp_dir("ws-all");
        write_repos(&dir, &[("demo-api", Some(1)), ("demo-old", Some(400))]);
        let s = ws_store(&dir, |c| c.pr_active_days = 0);
        s.refresh(Source::Prs).await;
        let repos: Vec<_> = s.view().prs.iter().map(|p| p.repo.clone()).collect();
        assert_eq!(repos, ["demo-api", "demo-old"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pr_project_is_added_to_the_repo_list() {
        let dir = temp_dir("ws-project");
        write_repos(&dir, &[("demo-api", Some(1))]);
        let s = ws_store(&dir, |c| c.pr_project = "DEMO".into());
        s.refresh(Source::Prs).await;
        let log = calls(&dir);
        assert!(
            log.contains("repo list --workspace demo-ws --output json --project DEMO"),
            "{log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repo_list_is_read_once_an_hour() {
        let dir = temp_dir("ws-cache");
        write_repos(&dir, &[("demo-api", Some(1))]);
        let s = ws_store(&dir, |_| {});
        s.refresh(Source::Prs).await;
        s.refresh(Source::Prs).await;
        let log = calls(&dir);
        assert_eq!(log.matches("repo list").count(), 1, "{log}");
        assert_eq!(
            log.matches("--repository demo-ws/demo-api").count(),
            2,
            "{log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Makes the cached repo list look older than `REPO_LIST_MAX_AGE`.
    fn age_repo_list(s: &WorkStore) {
        let mut cache = s.cache();
        let list = cache.repo_list.as_mut().expect("a repo list");
        list.read_at = Instant::now()
            .checked_sub(REPO_LIST_MAX_AGE + Duration::from_secs(1))
            .expect("clock far enough from boot");
    }

    #[tokio::test]
    async fn failed_repo_list_keeps_the_last_good_one() {
        let dir = temp_dir("ws-keep");
        write_repos(&dir, &[("demo-api", Some(1)), ("demo-web", Some(1))]);
        let s = ws_store(&dir, |_| {});
        s.refresh(Source::Prs).await;
        assert_eq!(s.view().prs.len(), 2);
        age_repo_list(&s);
        std::fs::remove_file(dir.join("repos.json")).unwrap();
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(v.prs.len(), 2);
        let prs = prs_source(&v);
        assert!(!prs.ok);
        let msg = prs.message.as_deref().unwrap_or("");
        assert!(msg.starts_with("repos: "), "{msg}");
        // The failed read is tried again on the next poll.
        write_repos(&dir, &[("demo-api", Some(1))]);
        s.refresh(Source::Prs).await;
        let v = s.view();
        // demo-web left the list, so its PRs go.
        let repos: Vec<_> = v.prs.iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["demo-api"]);
        assert!(prs_source(&v).ok, "{:?}", prs_source(&v));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn seen_row(s: &WorkStore, repo: &str, id: u64, comments: Option<u32>, at: i64) {
        let mut pr = pr_with_head(id, "aaa");
        pr.repo = repo.into();
        pr.comments = comments;
        s.ledger
            .transaction(|c| ledger::record_prs_on(c, &[pr], &[repo.to_string()], None, at))
            .unwrap();
    }

    fn cache_pr(s: &WorkStore, repo: &str, id: u64, comments: Option<u32>) {
        let mut pr = pr_with_head(id, "aaa");
        pr.repo = repo.into();
        pr.comments = comments;
        s.cache().prs.insert(repo.into(), vec![pr]);
    }

    #[test]
    fn marking_an_unknown_or_uncounted_pr_changes_nothing() {
        let s = store("");
        seen_row(&s, "demo-api", 1, Some(2), 10);
        seen_row(&s, "demo-api", 1, Some(5), 20);
        cache_pr(&s, "demo-api", 1, None);
        let before = s.ledger.pr_seen().unwrap();
        assert!(matches!(s.mark_pr_seen("demo-web", 9), Response::Ok));
        assert!(matches!(s.mark_pr_seen("demo-api", 1), Response::Ok));
        assert_eq!(s.ledger.pr_seen().unwrap(), before);
        assert_eq!(before[0].comments_since, Some(20));
    }

    #[test]
    fn marking_a_pr_seen_records_the_count_and_announces() {
        let s = store("");
        let mut rx = s.events.subscribe();
        seen_row(&s, "demo-api", 1, Some(2), 10);
        seen_row(&s, "demo-api", 1, Some(5), 20);
        cache_pr(&s, "demo-api", 1, Some(5));
        assert!(matches!(s.mark_pr_seen("demo-api", 1), Response::Ok));
        let row = &s.ledger.pr_seen().unwrap()[0];
        assert_eq!((row.comments, row.comments_since), (Some(5), None));
        assert!(matches!(rx.try_recv(), Ok(Event::WorkChanged(_))));
    }

    #[tokio::test]
    async fn a_poll_records_the_prs_it_read() {
        let dir = temp_dir("prs-seen");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = store_with(|c| {
            c.pr_repos = vec![api.clone()];
            c.pr_command = sh(FAKE_BB);
        });
        s.refresh(Source::Prs).await;
        let rows = s.ledger.pr_seen().unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), prs_source(&s.view()).count, "{ids:?}");
        assert!(ids.contains(&7), "{ids:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_repo_list_keeps_workspace_pr_rows() {
        let dir = temp_dir("ws-seen-keep");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = ws_store(&dir, |c| c.pr_repos = vec![api.clone()]);
        // A workspace repo seen before a restart; its list read now fails.
        seen_row(&s, "demo-web", 21, Some(3), 10);
        s.refresh(Source::Prs).await;
        let msg = prs_source(&s.view()).message.clone().unwrap_or_default();
        assert!(msg.starts_with("repos: "), "{msg}");
        let repos: Vec<_> = s
            .ledger
            .pr_seen()
            .unwrap()
            .into_iter()
            .map(|r| r.repo)
            .collect();
        assert!(repos.contains(&"demo-web".to_string()), "{repos:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repo_list_failing_from_the_start_still_polls_folders() {
        let dir = temp_dir("ws-none");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        let s = ws_store(&dir, |c| c.pr_repos = vec![api.clone()]);
        s.refresh(Source::Prs).await;
        let v = s.view();
        let ids: Vec<_> = v.prs.iter().map(|p| p.id).collect();
        assert_eq!(ids, [1]);
        let msg = prs_source(&v).message.clone().unwrap_or_default();
        assert!(msg.starts_with("repos: "), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_folder_and_a_workspace_repo_of_one_name_poll_once() {
        let dir = temp_dir("ws-both");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        write_repos(&dir, &[("demo-api", Some(1)), ("demo-web", Some(1))]);
        let s = ws_store(&dir, |c| c.pr_repos = vec![api.clone()]);
        s.refresh(Source::Prs).await;
        let v = s.view();
        let got: Vec<_> = v.prs.iter().map(|p| (p.repo.as_str(), p.id)).collect();
        // The folder entry wins for demo-api.
        assert_eq!(got, [("demo-api", 1), ("demo-web", 21)]);
        let log = calls(&dir);
        assert!(!log.contains("--repository demo-ws/demo-api"), "{log}");
        assert_eq!(log.matches("pullrequest list").count(), 2, "{log}");
        assert!(prs_source(&v).ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn workspace_alone_turns_prs_on() {
        let dir = temp_dir("ws-on");
        let s = ws_store(&dir, |_| {});
        let v = s.view();
        assert_eq!(prs_source(&v).message.as_deref(), Some("not read yet"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn many_repos_are_polled_at_most_four_at_once() {
        let dir = temp_dir("ws-limit");
        let names: Vec<String> = (0..9).map(|i| format!("demo-r{i}")).collect();
        let repos: Vec<(&str, Option<i64>)> = names.iter().map(|n| (n.as_str(), Some(1))).collect();
        write_repos(&dir, &repos);
        let live = dir.join("live");
        std::fs::create_dir_all(&live).unwrap();
        // Each PR call marks itself live, records how many are live, waits
        // a little, then leaves.
        let script = format!(
            r#"case "$*" in
"repo list"*) cat '{repos}' ;;
*) f="{live}/$$"; : > "$f"; set -- '{live}'/*; echo $# >> '{peak}'; i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; /bin/rm -f "$f"; printf '[]' ;;
esac"#,
            repos = dir.join("repos.json").display(),
            live = live.display(),
            peak = dir.join("peak.log").display(),
        );
        let s = store_with(|c| {
            c.pr_workspace = "demo-ws".into();
            c.pr_repos_command = fake_cmd(&script, &["repo", "list"]);
            c.pr_command = fake_cmd(&script, &["pullrequest", "list"]);
        });
        s.refresh(Source::Prs).await;
        let peaks: Vec<usize> = std::fs::read_to_string(dir.join("peak.log"))
            .unwrap()
            .lines()
            .map(|l| l.trim().parse().unwrap())
            .collect();
        assert_eq!(peaks.len(), 9, "{peaks:?}");
        assert!(peaks.iter().all(|&n| n <= 4), "{peaks:?}");
        assert!(prs_source(&s.view()).ok, "{:?}", prs_source(&s.view()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Points `s` at a stub `security` running `script` and a Bitbucket
    /// API at `base`, with the developer's `PATH` (for `git`) and no token
    /// variables.
    fn use_bitbucket(s: &mut Arc<WorkStore>, dir: &Path, script: &str, base: &str) {
        use std::os::unix::fs::PermissionsExt;
        let security = dir.join("security");
        std::fs::write(&security, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o755)).unwrap();
        let st = Arc::get_mut(s).expect("only reference");
        st.security = security.to_str().unwrap().to_owned();
        st.bitbucket =
            Arc::new(BitbucketApi::new("demo@example.test").with_base(format!("{base}/2.0/")));
        st.env = BaseEnv::ready(vec![(
            "PATH".into(),
            std::env::var_os("PATH").unwrap_or_default(),
        )]);
    }

    #[tokio::test]
    async fn a_keychain_stall_still_reads_prs_with_pr_command() {
        let dir = temp_dir("bb-stall");
        let recent = utc_iso(unix_now() - 86_400);
        std::fs::write(
            dir.join("repos.json"),
            format!(r#"[{{"slug":"demo-api","updated_on":"{recent}"}}]"#),
        )
        .unwrap();
        let mut s = ws_store(&dir, |c| c.jira_email = "demo@example.test".into());
        use_bitbucket(&mut s, &dir, "sleep 5", "http://127.0.0.1:9");
        Arc::get_mut(&mut s).unwrap().keychain_timeout = Duration::from_millis(200);
        s.refresh(Source::Prs).await;
        let v = s.view();
        assert_eq!(v.prs.iter().map(|p| p.id).collect::<Vec<_>>(), [7]);
        let status = prs_source(&v);
        assert!(!status.ok, "the stall is still reported");
        let message = status.message.clone().unwrap_or_default();
        assert!(
            message.contains("Keychain did not answer") && message.contains("pr_command"),
            "{message}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A git clone stand-in at `dir` whose `origin` is `url`.
    fn git_folder(dir: &Path, url: &str) {
        std::fs::create_dir_all(dir).unwrap();
        for args in [&["init", "-q"][..], &["remote", "add", "origin", url]] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
    }

    #[tokio::test]
    async fn prs_use_the_api_when_a_bitbucket_token_is_set() {
        use super::super::jira_api::tests::fake;
        let dir = temp_dir("bb-api");
        let recent = utc_iso(unix_now() - 86_400);
        let repos = format!(
            r#"{{"values":[{{"slug":"demo-api","updated_on":"{recent}"}}],"next":"{{base}}/2.0/repositories/demo-ws?page=2"}}"#
        );
        let repos2 = r#"{"values":[{"slug":"demo-old","updated_on":"2001-01-01T00:00:00Z"}]}"#;
        let prs = r#"{"values":[{"id":7,"title":"DEMO-12 api work","author":{"display_name":"Dana Demo"},
            "comment_count":2,"source":{"commit":{"hash":"abc123"}}}]}"#;
        let statuses = r#"{"values":[{"state":"SUCCESSFUL"},{"state":"FAILED"}]}"#;
        let (base, rx) = fake(vec![
            (200, repos),
            (200, repos2.into()),
            (200, prs.into()),
            (200, statuses.into()),
        ]);
        let mut s = ws_store(&dir, |c| {
            c.jira_email = "demo@example.test".into();
            c.pr_project = "DEMO".into();
        });
        // Only the Bitbucket item is in the stub Keychain.
        use_bitbucket(
            &mut s,
            &dir,
            "case \"$*\" in *'-s overseer-bitbucket -a demo@example.test '*) echo bb-tok ;; *) exit 44 ;; esac",
            &base,
        );
        s.refresh(Source::Prs).await;
        let v = s.view();
        let got: Vec<_> = v
            .prs
            .iter()
            .map(|p| (p.repo.as_str(), p.id, p.ticket.as_deref()))
            .collect();
        assert_eq!(got, [("demo-api", 7, Some("DEMO-12"))]);
        let pr = &v.prs[0];
        assert_eq!(
            (pr.comments, pr.build, pr.head.as_deref()),
            (
                Some(2),
                Some(overseer_proto::BuildState::Failed),
                Some("abc123")
            )
        );
        assert!(prs_source(&v).ok, "{:?}", prs_source(&v));
        assert_eq!(calls(&dir), "", "pr_command must not run");
        let seen: Vec<_> = rx.try_iter().collect();
        let paths: Vec<_> = seen.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/2.0/repositories/demo-ws?pagelen=100&sort=-updated_on&q=project.key%3D%22DEMO%22",
                "/2.0/repositories/demo-ws?page=2",
                "/2.0/repositories/demo-ws/demo-api/pullrequests?state=OPEN&pagelen=50&fields=%2Bvalues.participants%2C%2Bvalues.comment_count",
                "/2.0/repositories/demo-ws/demo-api/commit/abc123/statuses?pagelen=100",
            ]
        );
        // base64("demo@example.test:bb-tok")
        assert!(seen
            .iter()
            .all(|s| s.auth.as_deref() == Some("Basic ZGVtb0BleGFtcGxlLnRlc3Q6YmItdG9r")));

        // Folders: the remote names the repo; one without a Bitbucket
        // remote is a per-repo error and costs no request.
        let web = dir.join("demo-web");
        git_folder(&web, "git@bitbucket.org:demo-ws/demo-web.git");
        let gh = dir.join("demo-gh");
        git_folder(&gh, "https://github.com/demo-ws/demo-gh.git");
        let web_prs = r#"{"values":[{"id":21,"title":"Button colours"}]}"#;
        let (base, rx) = fake(vec![(200, web_prs.into())]);
        let mut s = store_with(|c| {
            c.jira_email = "demo@example.test".into();
            c.pr_repos = vec![web.clone(), gh.clone()];
            c.pr_command = sh("echo ran >&2; exit 1");
        });
        use_bitbucket(
            &mut s,
            &dir,
            "case \"$*\" in *overseer-bitbucket*) echo bb-tok ;; *) exit 44 ;; esac",
            &base,
        );
        s.refresh(Source::Prs).await;
        let v = s.view();
        let ids: Vec<_> = v.prs.iter().map(|p| (p.repo.as_str(), p.id)).collect();
        assert_eq!(ids, [("demo-web", 21)]);
        assert_eq!(
            prs_source(&v).message.as_deref(),
            Some("demo-gh: no Bitbucket remote")
        );
        let seen: Vec<_> = rx.try_iter().collect();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].path,
            "/2.0/repositories/demo-ws/demo-web/pullrequests?state=OPEN&pagelen=50&fields=%2Bvalues.participants%2C%2Bvalues.comment_count"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pr_author_reads_statuses_only_for_that_authors_prs() {
        use super::super::jira_api::tests::fake;
        let dir = temp_dir("bb-author");
        let web = dir.join("demo-web");
        git_folder(&web, "git@bitbucket.org:demo-ws/demo-web.git");
        let prs = r#"{"values":[
            {"id":5,"title":"Other work","author":{"display_name":"Sam Demo"},
             "source":{"commit":{"hash":"bbb"}}},
            {"id":7,"title":"Own work","author":{"display_name":"Dana Demo"},
             "source":{"commit":{"hash":"aaa"}}}]}"#;
        let statuses = r#"{"values":[{"state":"FAILED"}]}"#;
        let (base, rx) = fake(vec![(200, prs.into()), (200, statuses.into())]);
        let mut s = store_with(|c| {
            c.jira_email = "demo@example.test".into();
            c.pr_repos = vec![web.clone()];
            c.pr_command = sh("echo ran >&2; exit 1");
            c.pr_author = "dana demo".into();
        });
        use_bitbucket(
            &mut s,
            &dir,
            "case \"$*\" in *overseer-bitbucket*) echo bb-tok ;; *) exit 44 ;; esac",
            &base,
        );
        s.refresh(Source::Prs).await;
        let v = s.view();
        let got: Vec<_> = v.prs.iter().map(|p| (p.id, p.build)).collect();
        assert_eq!(got, [(7, Some(overseer_proto::BuildState::Failed))]);
        let paths: Vec<_> = rx.try_iter().map(|s| s.path).collect();
        assert_eq!(
            paths,
            [
                "/2.0/repositories/demo-ws/demo-web/pullrequests?state=OPEN&pagelen=50&fields=%2Bvalues.participants%2C%2Bvalues.comment_count",
                "/2.0/repositories/demo-ws/demo-web/commit/aaa/statuses?pagelen=100",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prs_use_pr_command_when_no_bitbucket_token() {
        let dir = temp_dir("bb-none");
        write_repos(&dir, &[("demo-api", Some(1))]);
        // Nothing listens here: any API call would fail the read.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let mut s = ws_store(&dir, |c| c.jira_email = "demo@example.test".into());
        use_bitbucket(&mut s, &dir, "exit 44", &closed);
        s.refresh(Source::Prs).await;
        let v = s.view();
        let ids: Vec<_> = v.prs.iter().map(|p| (p.repo.as_str(), p.id)).collect();
        assert_eq!(ids, [("demo-api", 7)]);
        assert!(prs_source(&v).ok, "{:?}", prs_source(&v));
        let log = calls(&dir);
        assert!(log.contains("repo list --workspace demo-ws"), "{log}");
        assert!(log.contains("--repository demo-ws/demo-api"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_bitbucket_token_without_an_email_is_an_error() {
        let dir = temp_dir("bb-noemail");
        write_repos(&dir, &[("demo-api", Some(1))]);
        let mut s = ws_store(&dir, |_| {});
        use_bitbucket(&mut s, &dir, "exit 44", "http://127.0.0.1:9");
        Arc::get_mut(&mut s).unwrap().env =
            BaseEnv::ready(vec![("BITBUCKET_API_TOKEN".into(), "bb-env".into())]);
        s.refresh(Source::Prs).await;
        let v = s.view();
        let prs = prs_source(&v);
        assert!(!prs.ok);
        let msg = prs.message.as_deref().unwrap_or("");
        assert!(msg.contains("jira_email"), "{msg}");
        assert!(!msg.contains("bb-env"), "{msg}");
        assert_eq!(calls(&dir), "", "pr_command must not run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fake Jira command that prints whatever `jira.json` in `dir` holds.
    fn fake_jira(dir: &Path) -> Vec<String> {
        sh(&format!("cat '{}'", dir.join("jira.json").display()))
    }

    fn write_jira(dir: &Path, key: &str, status: &str) {
        let json = format!(
            r#"{{"issues":[{{"key":"{key}","fields":{{"summary":"Widget wiring","status":{{"name":"{status}"}}}}}}]}}"#
        );
        std::fs::write(dir.join("jira.json"), json).unwrap();
    }

    fn item<'a>(v: &'a WorkView, key: &str) -> &'a WorkItem {
        v.items.iter().find(|i| i.key == key).expect("item")
    }

    #[tokio::test]
    async fn ticket_with_an_open_pr_stays_in_its_jira_column() {
        let dir = temp_dir("stage-review");
        let api = dir.join("demo-api");
        std::fs::create_dir_all(&api).unwrap();
        write_jira(&dir, "DEMO-12", "To Do");
        let s = store_with(|c| {
            c.jira_command = fake_jira(&dir);
            c.pr_repos = vec![api.clone()];
            c.pr_command = sh(FAKE_BB);
        });
        s.refresh(Source::Jira).await;
        assert_eq!(item(&s.view(), "DEMO-12").stage, Some(Stage::ToDo));
        s.refresh(Source::Prs).await;
        assert_eq!(item(&s.view(), "DEMO-12").stage, Some(Stage::ToDo));
        let records = s.ledger.transaction(ledger::stages_on).unwrap();
        assert_eq!(records["DEMO-12"].0, Stage::ToDo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stage_age_only_after_a_move() {
        let dir = temp_dir("stage-age");
        write_jira(&dir, "DEMO-1", "To Do");
        let s = store_with(|c| c.jira_command = fake_jira(&dir));
        s.refresh(Source::Jira).await;
        let it = item(&s.view(), "DEMO-1").clone();
        assert_eq!(it.stage, Some(Stage::ToDo));
        assert_eq!(it.stage_since, None);
        write_jira(&dir, "DEMO-1", "To Be Tested");
        s.refresh(Source::Jira).await;
        let it = item(&s.view(), "DEMO-1").clone();
        assert_eq!(it.stage, Some(Stage::ToBeTested));
        assert!(it.stage_since.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn beads_and_placeholder_tickets_have_no_stage() {
        let s = store(r"DEMO-\d+");
        s.cache().beads = vec![Bead {
            id: "ov-3".into(),
            title: "about DEMO-40".into(),
            status: "open".into(),
            priority: None,
            external_ref: None,
            labels: vec![],
        }];
        s.regroup(1);
        let v = s.view();
        assert_eq!(v.items.len(), 2);
        assert!(v.items.iter().all(|i| i.stage.is_none()), "{:?}", v.items);
    }

    #[test]
    fn derive_pattern_from_project_keys() {
        let keys: Vec<String> = ["DEMO-2", "OPS-1", "DEMO-9"].map(String::from).into();
        let p = derive_pattern(&keys);
        assert_eq!(p, r"(DEMO|OPS)-\d+");
        assert_eq!(derive_pattern(&[]), r"[A-Z][A-Z0-9]+-\d+");
        let re = compile_pattern(&p).unwrap();
        assert!(re.is_match("OPS-1"));
        assert!(!re.is_match("UTF-8"));
    }

    #[test]
    fn empty_guard_keeps_only_the_first_sudden_empty() {
        assert_eq!(empty_guard(3, 0, 0), EmptyGuard::Keep);
        assert_eq!(empty_guard(3, 0, 1), EmptyGuard::Accept);
        assert_eq!(empty_guard(0, 0, 0), EmptyGuard::Accept);
        assert_eq!(empty_guard(3, 2, 0), EmptyGuard::Accept);
    }

    fn jira_source(v: &WorkView) -> &SourceStatus {
        v.sources
            .iter()
            .find(|s| s.name == "jira")
            .expect("jira source")
    }

    fn write_jira_keys(dir: &Path, keys: &[&str]) {
        let issues: Vec<String> = keys
            .iter()
            .map(|k| {
                format!(r#"{{"key":"{k}","fields":{{"summary":"t","status":{{"name":"To Do"}}}}}}"#)
            })
            .collect();
        let json = format!(r#"{{"issues":[{}]}}"#, issues.join(","));
        std::fs::write(dir.join("jira.json"), json).unwrap();
    }

    #[tokio::test]
    async fn a_sudden_empty_list_is_kept_once() {
        let dir = temp_dir("jira-empty");
        write_jira_keys(&dir, &["DEMO-1", "DEMO-2"]);
        let s = store_with(|c| c.jira_command = fake_jira(&dir));
        s.refresh(Source::Jira).await;
        assert_eq!(s.tickets().len(), 2);
        write_jira_keys(&dir, &[]);
        s.refresh(Source::Jira).await;
        let v = s.view();
        let j = jira_source(&v);
        assert!(j.ok, "{j:?}");
        assert_eq!(j.count, 2);
        assert_eq!(
            j.message.as_deref(),
            Some("Jira returned no tickets; keeping the last list")
        );
        assert_eq!(s.tickets().len(), 2);
        s.refresh(Source::Jira).await;
        let v = s.view();
        let j = jira_source(&v);
        assert!(j.ok && j.count == 0 && j.message.is_none(), "{j:?}");
        assert!(s.tickets().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failing_jira_read_keeps_the_tickets() {
        let dir = temp_dir("jira-fail");
        write_jira_keys(&dir, &["DEMO-1"]);
        let flag = dir.join("down");
        let script = format!(
            "[ -e '{}' ] && {{ echo 'Jira unreachable: connection refused' >&2; exit 1; }}; cat '{}'",
            flag.display(),
            dir.join("jira.json").display()
        );
        let s = store_with(|c| c.jira_command = sh(&script));
        s.refresh(Source::Jira).await;
        std::fs::write(&flag, "").unwrap();
        s.refresh(Source::Jira).await;
        let v = s.view();
        let j = jira_source(&v);
        assert!(!j.ok, "{j:?}");
        assert_eq!(s.tickets().len(), 1);
        assert!(v.items.iter().any(|i| i.key == "DEMO-1"));
        // An error resets the streak: the next empty list is kept again.
        std::fs::remove_file(&flag).unwrap();
        write_jira_keys(&dir, &[]);
        s.refresh(Source::Jira).await;
        assert_eq!(s.tickets().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_jira_command_says_to_set_jira_site() {
        let s = store_with(|c| {
            c.jira_site = String::new();
            c.jira_command = vec!["overseer-no-such-acli".into(), "{jql}".into()];
        });
        s.refresh(Source::Jira).await;
        let v = s.view();
        let j = jira_source(&v);
        assert!(!j.ok, "{j:?}");
        assert_eq!(
            j.message.as_deref(),
            Some("overseer-no-such-acli not found: set jira_site")
        );
        // Any other failure is passed through as it was.
        assert_eq!(
            missing_program_hint(&["acli".into()], "acli failed".into()),
            "acli failed"
        );
    }

    #[tokio::test]
    async fn an_empty_pattern_is_derived_from_the_jira_list() {
        let dir = temp_dir("jira-derive");
        write_jira_keys(&dir, &["DEMO-1", "OPS-4"]);
        let s = store_with(|c| {
            c.ticket_pattern = String::new();
            c.jira_command = fake_jira(&dir);
        });
        assert_eq!(s.guess_kind("UTF-8"), ItemKind::Ticket);
        s.refresh(Source::Jira).await;
        assert_eq!(s.guess_kind("UTF-8"), ItemKind::Bead);
        assert_eq!(s.guess_kind("OPS-12"), ItemKind::Ticket);
        // A set pattern is never replaced.
        let fixed = store_with(|c| c.jira_command = fake_jira(&dir));
        fixed.refresh(Source::Jira).await;
        assert_eq!(fixed.guess_kind("OPS-12"), ItemKind::Bead);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn beads_not_set_up_in_an_owned_folder_is_fine() {
        let dir = temp_dir("owned-beads");
        let s = store_with(|c| {
            c.notes_owned = true;
            c.beads_dir = dir.clone();
            c.bd_command = vec!["overseer-no-such-bd".into()];
        });
        s.refresh(Source::Beads).await;
        let v = s.view();
        let b = &v.sources[0];
        assert!(b.ok, "{b:?}");
        assert_eq!(b.message.as_deref(), Some("beads not set up here"));
        // Not owned: the same failure is an error.
        let s = store_with(|c| {
            c.beads_dir = dir.clone();
            c.bd_command = vec!["overseer-no-such-bd".into()];
        });
        s.refresh(Source::Beads).await;
        assert!(!s.view().sources[0].ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_notes_folder_shows_on_the_board_and_its_beads_are_not_an_error() {
        let dir = temp_dir("refused-beads");
        let s = store_with(|c| {
            c.beads_dir = dir.clone();
            c.bd_command = vec!["overseer-no-such-bd".into()];
            c.notes_refused = Some("Notes are off: demo".into());
        });
        s.refresh(Source::Beads).await;
        let v = s.view();
        assert_eq!(v.notes_off.as_deref(), Some("Notes are off: demo"));
        let b = &v.sources[0];
        assert!(b.ok, "{b:?}");
        assert_eq!(b.message.as_deref(), Some("beads not set up here"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jira_source_is_picked_from_the_config() {
        let api = store_with(|c| {
            c.jira_site = "demo.atlassian.net".into();
            c.jira_email = "demo@example.test".into();
            c.jira_command = sh("true");
        });
        assert!(matches!(api.jira, JiraSource::Api(_)));
        let no_email = store_with(|c| {
            c.jira_site = "demo.atlassian.net".into();
            c.jira_command = sh("true");
        });
        assert!(matches!(no_email.jira, JiraSource::Off));
        assert_eq!(
            jira_source(&no_email.view()).message.as_deref(),
            Some("jira_email is empty; set it in Settings")
        );
        let cmd = store_with(|c| c.jira_command = sh("true"));
        assert!(matches!(cmd.jira, JiraSource::Command(_)));
        let off = store_with(|_| {});
        assert!(matches!(off.jira, JiraSource::Off));
        assert_eq!(jira_source(&off.view()).message.as_deref(), Some(JIRA_OFF));
    }

    fn ymd(y: i32, m: u32, d: u32) -> Ymd {
        Ymd { y, m, d }
    }

    #[test]
    fn the_header_uses_the_active_sprint_unless_the_config_names_one() {
        let dir = temp_dir("active-sprint");
        std::fs::create_dir_all(dir.join("Sprints/sprint-26-01")).unwrap();
        let board = |edit: fn(&mut Config)| {
            store_with(|c| {
                c.brain_dir = dir.clone();
                c.jira_site = "demo.atlassian.net".into();
                c.jira_email = "demo@example.test".into();
                c.jira_board = "7".into();
                edit(c);
            })
        };
        let s = board(|_| {});
        assert_eq!(s.view().sprint.as_deref(), Some("No active sprint"));
        assert_eq!(s.view().sprint_day, None);
        let long_ago = ActiveSprint {
            id: 1,
            keys: Default::default(),
            name: "DEMO Sprint 26-01".into(),
            start: ymd(2020, 1, 6),
            end: ymd(2020, 1, 17),
        };
        s.cache().active_sprint = Some(long_ago.clone());
        assert_eq!(s.active_sprint(), Some(long_ago.clone()));
        let v = s.view();
        assert_eq!(
            v.sprint.as_deref(),
            Some("sprint-demo-sprint-26-01, ended Fri 17 Jan")
        );
        assert_eq!(v.sprint_day, Some(SprintDay { day: 10, days: 10 }));
        // The config wins.
        let named = board(|c| c.sprint_name = "Demo sprint".into());
        named.cache().active_sprint = Some(long_ago);
        assert_eq!(named.view().sprint.as_deref(), Some("Demo sprint"));
        assert_eq!(named.view().sprint_day, None);
        // No board: the folder scan, as before.
        let folder = store_with(|c| c.brain_dir = dir.clone());
        assert_eq!(folder.view().sprint.as_deref(), Some("sprint-26-01"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The network drops mid-sprint: an API store whose Jira cannot be
    /// reached keeps its tickets and its sprint header.
    #[tokio::test]
    async fn an_unreachable_jira_keeps_the_tickets_and_the_sprint() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("jira-down");
        let security = dir.join("security");
        std::fs::write(&security, "#!/bin/sh\necho demo-token\n").unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A port nothing listens on.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let mut s = store_with(|c| {
            c.jira_site = "demo.atlassian.net".into();
            c.jira_email = "demo@example.test".into();
            c.jira_board = "7".into();
        });
        {
            let st = Arc::get_mut(&mut s).expect("only reference");
            st.security = security.to_str().unwrap().to_owned();
            let api = JiraApi::new("demo.atlassian.net", "demo@example.test", "7", "demo-cloud")
                .with_bases(closed.clone(), closed);
            st.jira = JiraSource::Api(Arc::new(api));
        }
        let sprint = ActiveSprint {
            id: 1,
            keys: Default::default(),
            name: "DEMO Sprint 26-01".into(),
            start: ymd(2020, 1, 6),
            end: ymd(2020, 1, 17),
        };
        {
            let mut c = s.cache();
            c.tickets = vec![Ticket {
                key: "DEMO-1".into(),
                title: "Widget wiring".into(),
                status: "To Do".into(),
                priority: None,
            }];
            c.active_sprint = Some(sprint.clone());
        }
        let header = s.view().sprint;
        s.refresh(Source::Jira).await;
        let v = s.view();
        let j = jira_source(&v);
        assert!(!j.ok, "{j:?}");
        let msg = j.message.as_deref().unwrap_or("");
        assert!(msg.contains("Jira unreachable"), "{msg}");
        assert!(msg.contains("active sprint: "), "{msg}");
        assert!(!msg.contains("demo-token"), "{msg}");
        assert_eq!(s.tickets().len(), 1);
        assert!(v.items.iter().any(|i| i.key == "DEMO-1"));
        assert_eq!(s.active_sprint(), Some(sprint));
        assert_eq!(v.sprint, header);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_notes_sync_skips_tickets_outside_the_sprint() {
        let dir = temp_dir("sprint-scope");
        crate::notes::ensure_owned(&dir, "Demo").unwrap();
        let s = store_with(|c| {
            c.brain_dir = dir.clone();
            c.notes_owned = true;
        });
        let ticket = |key: &str| Ticket {
            key: key.into(),
            title: format!("Work {key}"),
            status: "To Do".into(),
            priority: None,
        };
        {
            let mut c = s.cache();
            c.tickets = vec![ticket("DEMO-1"), ticket("DEMO-2")];
            c.active_sprint = Some(ActiveSprint {
                id: 4,
                name: "DEMO Sprint 26-01".into(),
                start: ymd(2026, 11, 16),
                end: ymd(2026, 11, 27),
                keys: ["DEMO-1".to_owned()].into(),
            });
        }
        s.sync_notes().await;
        let sprint = dir
            .join("Sprints")
            .join(sprint_folder_name("DEMO Sprint 26-01"));
        let names: Vec<String> = std::fs::read_dir(&sprint)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].starts_with("DEMO-1"), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sprint_day_comes_from_the_sprint_start() {
        let s = store_with(|c| {
            c.sprint_start = "2020-01-06".into();
            c.sprint_days = 10;
        });
        // Long over: capped at the last day.
        assert_eq!(s.view().sprint_day, Some(SprintDay { day: 10, days: 10 }));
        assert_eq!(store_with(|_| {}).view().sprint_day, None);
    }

    // Item details.

    fn fixture(name: &str) -> String {
        format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    fn bead(id: &str, title: &str) -> Bead {
        Bead {
            id: id.into(),
            title: title.into(),
            status: "open".into(),
            priority: None,
            external_ref: None,
            labels: vec![],
        }
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn detail_for_a_bead_runs_bd_show_and_caches() {
        let dir = temp_dir("detail-bead");
        let log = dir.join("calls.log");
        let script = format!(
            "echo \"$@\" >> '{}'; cat '{}'",
            log.display(),
            fixture("bd-show.json")
        );
        let s = store_with(|c| {
            c.beads_dir = dir.clone();
            c.bd_command = fake_cmd(&script, &[]);
        });
        s.cache().beads = vec![bead("demo-1", "Wire the detail view")];
        s.regroup(1);
        for _ in 0..2 {
            let d = s.item_detail("demo-1", false).await.unwrap();
            assert_eq!(d.error, None);
            assert_eq!(
                d.body.as_deref(),
                Some("Show the item body.\n\nSecond paragraph.")
            );
            let notes = d.notes.unwrap();
            assert!(notes.ends_with("note line 12"), "{notes}");
            assert!(!notes.contains("note line 2\n"), "{notes}");
            assert_eq!(d.depends_on, ["demo-2 (blocks)"]);
            assert!(d.fetched_at.is_some());
        }
        assert_eq!(lines(&log), ["show demo-1 --json"]);
        s.item_detail("demo-1", true).await.unwrap();
        assert_eq!(lines(&log).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detail_for_a_command_ticket_uses_acli_view() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("detail-acli");
        let log = dir.join("calls.log");
        // Only the program is used, so the fake is an executable of its own.
        let acli = dir.join("acli");
        std::fs::write(
            &acli,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\ncat '{}'\n",
                log.display(),
                fixture("acli-view.json")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&acli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = store_with(|c| c.jira_command = vec![acli.to_str().unwrap().to_owned()]);
        s.ledger.assign("DEMO-1", 2, 1).unwrap();
        let d = s.item_detail("DEMO-1", false).await.unwrap();
        assert_eq!(d.error, None);
        assert_eq!(
            lines(&log),
            ["jira workitem view DEMO-1 --fields summary,description,status,priority,assignee,issuelinks --json"]
        );
        assert!(d.body.is_some_and(|b| !b.trim().is_empty()));
        // DEMO-1 is owned but not listed, so the view only knows its key;
        // the fetch supplies the title, status and priority.
        assert_eq!(d.title, "Rotate the demo widget keys");
        assert_eq!(d.status, "In Progress");
        assert_eq!(d.priority.as_deref(), Some("Medium"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detail_says_why_when_jira_is_off() {
        let dir = temp_dir("detail-off");
        let folder = dir.join("Sprints/sprint-26-01/DEMO-1");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("00-PROJECT-OVERVIEW.md"),
            "# DEMO-1 Widget\n\nWidgets glow when wired.\n\nSecond.\n",
        )
        .unwrap();
        let s = store_with(|c| c.brain_dir = dir.clone());
        s.ledger.assign("DEMO-1", 2, 1).unwrap();
        s.regroup(1);
        for _ in 0..2 {
            let d = s.item_detail("DEMO-1", false).await.unwrap();
            assert_eq!(d.body, None);
            assert_eq!(
                d.error.as_deref(),
                Some("Jira is off: no jira_site or jira_command")
            );
            assert_eq!(d.overview.as_deref(), Some("Widgets glow when wired."));
            assert_eq!(d.fetched_at, None);
        }
        assert!(s.detail_cache.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_fetch_is_not_cached() {
        let dir = temp_dir("detail-fail");
        let count = dir.join("count");
        let script = format!(
            "echo x >> '{c}'; if [ \"$(wc -l < '{c}')\" -lt 2 ]; then echo boom >&2; exit 1; fi; cat '{f}'",
            c = count.display(),
            f = fixture("bd-show.json")
        );
        let s = store_with(|c| {
            c.beads_dir = dir.clone();
            c.bd_command = fake_cmd(&script, &[]);
        });
        s.cache().beads = vec![bead("demo-1", "Wire the detail view")];
        s.regroup(1);
        let first = s.item_detail("demo-1", false).await.unwrap();
        assert!(first.error.is_some_and(|e| e.contains("boom")));
        assert_eq!(first.body, None);
        let second = s.item_detail("demo-1", false).await.unwrap();
        assert_eq!(second.error, None);
        assert!(second.body.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_key_is_an_error() {
        let s = store_with(|_| {});
        assert!(s.item_detail("DEMO-999", false).await.is_err());
    }

    /// Writes an executable `sh` script at `path`.
    fn write_exe(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A store whose `bd` is `script`, run in `dir`, listing bead demo-1.
    fn bead_store(dir: &Path, script: &str) -> Arc<WorkStore> {
        let s = store_with(|c| {
            c.beads_dir = dir.to_path_buf();
            c.bd_command = fake_cmd(script, &[]);
        });
        s.cache().beads = vec![bead("demo-1", "Wire the detail view")];
        s.regroup(1);
        s
    }

    /// A `bd` that waits, logs its arguments and prints the fixture.
    fn slow_bd(log: &Path) -> String {
        format!(
            "sleep 0.3; echo \"$@\" >> '{}'; cat '{}'",
            log.display(),
            fixture("bd-show.json")
        )
    }

    #[tokio::test]
    async fn a_bad_key_is_refused_before_any_fetch() {
        let dir = temp_dir("detail-badkey");
        let log = dir.join("calls.log");
        let script = format!(
            "echo \"$@\" >> '{}'; cat '{}'",
            log.display(),
            fixture("bd-show.json")
        );
        let s = bead_store(&dir, &script);
        assert_eq!(
            s.item_detail("demo-1;rm", false).await.unwrap_err(),
            "demo-1;rm is not a valid item key"
        );
        assert!(!log.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_refresh_keeps_the_cached_copy() {
        let dir = temp_dir("detail-keep");
        let count = dir.join("count");
        let script = format!(
            "echo x >> '{c}'; if [ \"$(wc -l < '{c}')\" -ge 2 ]; then echo boom >&2; exit 1; fi; cat '{f}'",
            c = count.display(),
            f = fixture("bd-show.json")
        );
        let s = bead_store(&dir, &script);
        let first = s.item_detail("demo-1", false).await.unwrap();
        assert_eq!(first.error, None);
        assert!(first.body.is_some());
        let t = first.fetched_at;
        assert!(t.is_some());
        let second = s.item_detail("demo-1", true).await.unwrap();
        assert_eq!(second.body, first.body);
        assert_eq!(second.notes, first.notes);
        assert_eq!(second.depends_on, first.depends_on);
        assert_eq!(second.fetched_at, t);
        assert!(
            second.error.as_deref().is_some_and(|e| e.contains("boom")),
            "{:?}",
            second.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_empty_body_brings_the_overview() {
        let dir = temp_dir("detail-empty");
        let folder = dir.join("Sprints/sprint-26-01/DEMO-1");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("00-PROJECT-OVERVIEW.md"),
            "# DEMO-1 Widget\n\nWidgets glow when wired.\n",
        )
        .unwrap();
        let acli = dir.join("acli");
        write_exe(
            &acli,
            r#"echo '{"key":"DEMO-1","fields":{"summary":"S","description":null}}'"#,
        );
        let s = store_with(|c| {
            c.brain_dir = dir.clone();
            c.jira_command = vec![acli.to_str().unwrap().to_owned()];
        });
        s.ledger.assign("DEMO-1", 2, 1).unwrap();
        s.regroup(1);
        let d = s.item_detail("DEMO-1", false).await.unwrap();
        assert_eq!(d.error, None);
        assert_eq!(d.body, None);
        assert_eq!(d.overview.as_deref(), Some("Widgets glow when wired."));
        assert!(d.fetched_at.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn acli_not_found_reads_like_rest() {
        let dir = temp_dir("detail-acli-404");
        let acli = dir.join("acli");
        write_exe(
            &acli,
            "echo '\u{2717} Error: Issue does not exist or you do not have permission to see it.' >&2; exit 1",
        );
        let s = store_with(|c| c.jira_command = vec![acli.to_str().unwrap().to_owned()]);
        s.ledger.assign("DEMO-1", 2, 1).unwrap();
        let d = s.item_detail("DEMO-1", false).await.unwrap();
        assert_eq!(d.error.as_deref(), Some("DEMO-1 was not found in Jira"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expired_entries_are_pruned_on_insert() {
        let dir = temp_dir("detail-prune");
        let s = bead_store(&dir, &format!("cat '{}'", fixture("bd-show.json")));
        let old = Instant::now()
            .checked_sub(DETAIL_TTL + Duration::from_secs(1))
            .unwrap();
        s.detail_cache
            .lock()
            .unwrap()
            .insert("demo-9".into(), (old, Fetched::default(), 1));
        s.item_detail("demo-1", false).await.unwrap();
        let keys: Vec<String> = s.detail_cache.lock().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["demo-1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_opens_share_one_fetch() {
        let dir = temp_dir("detail-share");
        let log = dir.join("calls.log");
        let s = bead_store(&dir, &slow_bd(&log));
        let (a, b) = tokio::join!(
            s.item_detail("demo-1", false),
            s.item_detail("demo-1", false)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a.body.is_some());
        assert_eq!(a.body, b.body);
        assert_eq!(lines(&log).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refresh_does_not_join_a_plain_fetch() {
        let dir = temp_dir("detail-refresh-join");
        let log = dir.join("calls.log");
        let s = bead_store(&dir, &slow_bd(&log));
        let (a, b) = tokio::join!(s.item_detail("demo-1", false), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            s.item_detail("demo-1", true).await
        });
        assert!(a.unwrap().body.is_some());
        assert!(b.unwrap().body.is_some());
        assert_eq!(lines(&log).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_dropped_leader_does_not_strand_the_follower() {
        let dir = temp_dir("detail-dropped");
        let log = dir.join("calls.log");
        let s = bead_store(&dir, &slow_bd(&log));
        let (a, b) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(50), s.item_detail("demo-1", false)),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                s.item_detail("demo-1", false).await
            }
        );
        assert!(a.is_err());
        let b = b.unwrap();
        assert_eq!(b.error, None);
        assert!(b.body.is_some());
        assert!(s.detail_inflight.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn detail_lists_child_beads_and_prs_newest_first() {
        let s = store_with(|_| {});
        s.cache().beads = vec![
            bead("ov-1", "DEMO-1 first step"),
            bead("ov-2", "DEMO-1 second step"),
            bead("ov-3", "unrelated"),
        ];
        let pr = |id: u64, ticket: Option<&str>, created: Option<i64>| PullRequest {
            repo: "demo-api".into(),
            id,
            title: format!("pr {id}"),
            branch: "b".into(),
            url: None,
            author: None,
            created,
            ticket: ticket.map(str::to_owned),
            approvals: None,
            build: None,
            comments: None,
            head: None,
        };
        s.cache().prs.insert(
            "demo-api".into(),
            vec![
                pr(1, Some("DEMO-1"), None),
                pr(2, Some("DEMO-1"), Some(100)),
                pr(3, Some("DEMO-2"), Some(900)),
                pr(4, Some("DEMO-1"), Some(200)),
            ],
        );
        s.regroup(1);
        s.ledger.assign("DEMO-1", 2, 1).unwrap();
        let d = s.item_detail("DEMO-1", false).await.unwrap();
        let kids: Vec<_> = d.children.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(kids, ["ov-1", "ov-2"]);
        let prs: Vec<_> = d.prs.iter().map(|p| p.id).collect();
        assert_eq!(prs, [4, 2, 1]);
    }
}

#[cfg(test)]
mod kickoff_tests {
    use super::*;
    use crate::launch::ASSIGNMENT;

    fn it(key: &str, kind: ItemKind, status: &str, title: &str, parent: Option<&str>) -> WorkItem {
        WorkItem {
            key: key.into(),
            kind,
            title: title.into(),
            status: status.into(),
            priority: None,
            parent: parent.map(String::from),
            owner: Some(3),
            in_list: true,
            folder: None,
            stage: None,
            stage_since: None,
        }
    }

    #[test]
    fn kickoff_lists_items_and_folders() {
        let mut t = it(
            "DEMO-12",
            ItemKind::Ticket,
            "In Progress",
            "Widget wiring",
            None,
        );
        t.folder = Some(PathBuf::from("/b/Sprints/s1/DEMO-12-widget"));
        let text = kickoff_text(
            ASSIGNMENT,
            3,
            &[t],
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        assert!(text.starts_with("You are S3. Overseer has assigned you this work:\n\n"));
        assert!(
            text.contains("\n- DEMO-12 (In Progress): Widget wiring\n"),
            "{text}"
        );
        assert!(
            text.contains("Ticket folders in the notes folder: /b/Sprints/s1/DEMO-12-widget\n"),
            "{text}"
        );
        assert!(!text.contains('{'), "{text}");
    }

    #[test]
    fn kickoff_none_without_items() {
        assert_eq!(
            kickoff_text(
                ASSIGNMENT,
                3,
                &[],
                Path::new("/b"),
                &KickoffFacts::default()
            ),
            None
        );
    }

    #[test]
    fn kickoff_says_none_found_without_folders() {
        let b = it("ov-3", ItemKind::Bead, "open", "Fix {slot} thing", None);
        let text = kickoff_text(
            ASSIGNMENT,
            3,
            &[b],
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        assert!(
            text.contains("Ticket folders in the notes folder: none found"),
            "{text}"
        );
        // Braces in a title are not expanded again.
        assert!(text.contains("- ov-3 (open): Fix {slot} thing"), "{text}");
    }

    #[test]
    fn bead_under_ticket_is_indented() {
        let items = [
            it(
                "DEMO-12",
                ItemKind::Ticket,
                "In Progress",
                "Widget wiring",
                None,
            ),
            it("ov-2", ItemKind::Bead, "open", "Wire it", Some("DEMO-12")),
            it(
                "ov-9",
                ItemKind::Bead,
                "open",
                "Loose bead",
                Some("DEMO-40"),
            ),
        ];
        let text = kickoff_text(
            "{items}",
            3,
            &items,
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        assert_eq!(
            text,
            "- DEMO-12 (In Progress): Widget wiring\n  - ov-2 (open): Wire it\n- ov-9 (open): Loose bead"
        );
    }

    #[test]
    fn bead_kickoff_names_its_tickets_folder() {
        let mut ticket = it("DEMO-12", ItemKind::Ticket, "To Do", "Widget wiring", None);
        ticket.owner = Some(5);
        ticket.folder = Some(PathBuf::from("/b/Sprints/s1/DEMO-12-widget"));
        let bead = it("ov-3", ItemKind::Bead, "open", "Wire it", Some("DEMO-12"));
        let mut other = it("ov-4", ItemKind::Bead, "open", "Other", None);
        other.owner = Some(5);
        let items = [ticket.clone(), bead.clone(), other];
        let text = kickoff_text(
            "{items}|{folders}",
            3,
            &items,
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        // Only S3's item is listed, with the ticket's folder.
        assert_eq!(text, "- ov-3 (open): Wire it|/b/Sprints/s1/DEMO-12-widget");
        // Owning the ticket too lists the folder once.
        ticket.owner = Some(3);
        let text = kickoff_text(
            "{folders}",
            3,
            &[ticket, bead],
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        assert_eq!(text, "/b/Sprints/s1/DEMO-12-widget");
    }

    #[test]
    fn child_listed_before_its_ticket_still_nests() {
        let items = [
            it("ov-2", ItemKind::Bead, "open", "Wire it", Some("DEMO-12")),
            it("DEMO-12", ItemKind::Ticket, "To Do", "Widget wiring", None),
        ];
        let text = kickoff_text(
            "{items}",
            3,
            &items,
            Path::new("/b"),
            &KickoffFacts::default(),
        )
        .unwrap();
        assert_eq!(
            text,
            "- DEMO-12 (To Do): Widget wiring\n  - ov-2 (open): Wire it"
        );
    }
}
