//! Unix socket server: one reader task, one writer task and one handler per
//! connection.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use overseer_proto::{
    read_frame,
    settings::{SettingEdit, TokenStatus},
    slot_name, write_frame, BoardView, DaemonInfo, Event, Frame, HookEvent, Request, Response,
    SlotId, SlotState, TokenKind,
};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tokio::task::{JoinHandle, JoinSet};

use crate::attention::AttentionService;
use crate::brain::{BrainContext, BrainOptions, BrainService, WRITER_OFF};
use crate::conversation::send::typist;
use crate::conversation::service::ConversationService;
use crate::coord::plan::PlanCtx;
use crate::coord::CoordService;
use crate::env::{BaseEnv, EnvSource};
use crate::eod::EndOfDay;
use crate::launch::RoleDirs;
use crate::ledger::Ledger;
use crate::locks::{owned_items, LockService};
use crate::manager::{valid_id, Attachment, SlotManager};
use crate::reentry::haiku::{HaikuService, Look};
use crate::reentry::{Announcer, ReentryService, ANNOUNCE_EVERY};
use crate::relay::courier::Courier;
use crate::settings::SettingsFiles;
use crate::slot::CatchUp;
use crate::timeline_service::{LogSource, TimelineService};
use crate::work::store::{unix_now, KickoffFacts};
use crate::work::token::{save_token, token_status};
use crate::work::WorkStore;

/// Frames queued per connection before it is considered too slow.
const OUTBOUND_QUEUE: usize = 256;
const INBOUND_QUEUE: usize = 64;
const EVENT_CHANNEL_CAP: usize = 256;
/// Lets the `Shutdown` reply reach its client before connections are dropped.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(100);

pub struct DaemonConfig {
    pub socket: PathBuf,
    /// Command used when `StartSlot` does not name one. Normally `["claude"]`.
    pub default_command: Vec<String>,
    /// Where sessions get their base environment.
    pub env: EnvSource,
    /// Holds `overseer.db`, `slots/` (generated claude files) and `roles/`.
    pub state_dir: PathBuf,
    /// The binary the generated hooks call (`<hook_program> hook <Event>`).
    pub hook_program: PathBuf,
    /// The binary run as `<holder_program> hold <state_dir>` to keep each
    /// session's terminal in its own process. `None` runs sessions in the
    /// daemon, which then ends them when it stops.
    pub holder_program: Option<PathBuf>,
    /// Settings from `config.toml`.
    pub settings: crate::config::Config,
    /// Write target patterns, from `targets.toml` and the defaults.
    pub patterns: Vec<crate::locks::targets::Pattern>,
    /// The files the Settings view reads and saves.
    pub files: SettingsFiles,
}

/// What `GetSettings` and `SaveSettings` work with. `running` is the
/// config this daemon started with; saves are one at a time.
struct SettingsCtx {
    files: SettingsFiles,
    running: crate::config::Config,
    home: PathBuf,
    save: Mutex<()>,
    env: BaseEnv,
    /// The last token read, used for a save's reply.
    tokens: Mutex<Option<Tokens>>,
}

impl SettingsCtx {
    fn view(&self, info: &DaemonInfo) -> Response {
        Response::Settings(crate::settings::read(
            &self.files,
            &self.running,
            &self.home,
            info.clone(),
        ))
    }

    fn save(&self, info: &DaemonInfo, base_hash: &str, edits: &[SettingEdit]) -> Response {
        let _one = self.save.lock().unwrap();
        match crate::settings::save(&self.files, &self.home, base_hash, edits) {
            Ok(()) => self.view(info),
            Err(message) => Response::Error { message },
        }
    }

    /// Where each token is for the running `jira_email`, read now. Both
    /// reads run at once, each waiting at most `STATUS_TIMEOUT` on the
    /// Keychain, so a locked Keychain costs Settings a few seconds, not 30.
    async fn read_tokens(&self) -> Tokens {
        let email = self.running.jira_email.trim();
        if email.is_empty() {
            return Tokens::default();
        }
        let vars = self.env.get();
        let security = &self.files.security;
        let (jira, bitbucket) = tokio::join!(
            token_status(TokenKind::Jira, email, &vars, security),
            token_status(TokenKind::Bitbucket, email, &vars, security),
        );
        let read = Tokens { jira, bitbucket };
        *self.tokens.lock().unwrap() = Some(read);
        read
    }

    /// `resp` with the token states filled in when it is a Settings view.
    /// `fresh` reads them again; otherwise the last read is used (a settings
    /// save cannot change a token), and only the first view reads them.
    async fn with_token_state(&self, resp: Response, fresh: bool) -> Response {
        match resp {
            Response::Settings(mut v) => {
                let known = *self.tokens.lock().unwrap();
                let t = match known {
                    Some(t) if !fresh => t,
                    _ => self.read_tokens().await,
                };
                v.jira_token = t.jira;
                v.bitbucket_token = t.bitbucket;
                Response::Settings(v)
            }
            other => other,
        }
    }

    /// Stores the `kind` token in the Keychain. It is not logged or
    /// answered. The save reads the item back, so a success is recorded as
    /// stored without asking the Keychain again.
    async fn set_token(&self, kind: TokenKind, token: &str) -> Response {
        let email = self.running.jira_email.trim();
        if email.is_empty() {
            return Response::Error {
                message: "set jira_email first".into(),
            };
        }
        match save_token(kind, email, token, &self.files.security).await {
            Ok(()) => {
                if let Some(t) = self.tokens.lock().unwrap().as_mut() {
                    match kind {
                        TokenKind::Jira => t.jira = TokenStatus::Keychain,
                        TokenKind::Bitbucket => t.bitbucket = TokenStatus::Keychain,
                    }
                }
                Response::Ok
            }
            Err(message) => Response::Error { message },
        }
    }
}

/// Where each API token was last found, for the Settings view.
#[derive(Clone, Copy, Default)]
struct Tokens {
    jira: TokenStatus,
    bitbucket: TokenStatus,
}

/// `run` found another daemon serving the socket. Not a failure: the daemon
/// that was asked for is running, so the process should exit 0 (launchd's
/// KeepAlive would otherwise respawn it every 10 s).
#[derive(Debug)]
pub struct AlreadyRunning;

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("daemon already running")
    }
}

impl std::error::Error for AlreadyRunning {}

type Manager = Arc<Mutex<SlotManager>>;

async fn bind(path: &PathBuf) -> anyhow::Result<UnixListener> {
    if path.exists() {
        match UnixStream::connect(path).await {
            Ok(_) => return Err(AlreadyRunning.into()),
            Err(e) => {
                tracing::info!("removing stale socket {}: {e}", path.display());
                std::fs::remove_file(path).context("remove stale socket")?;
            }
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).context("create socket dir")?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("chmod socket")?;
    }
    Ok(listener)
}

/// The work source a saved token is for.
fn source_for(kind: TokenKind) -> crate::work::store::Source {
    match kind {
        TokenKind::Jira => crate::work::store::Source::Jira,
        TokenKind::Bitbucket => crate::work::store::Source::Prs,
    }
}

/// The notes folder notice goes to S0, whose role works in that folder.
const NOTES_NOTICE_SLOT: SlotId = 0;

/// Leaves `text` for `slot` unless the same notice is still waiting, so a
/// restart does not stack copies.
fn notice_once(ledger: &Ledger, slot: SlotId, text: &str) {
    let waiting = ledger
        .notices()
        .map(|n| n.iter().any(|n| n.slot == slot && n.text == text))
        .unwrap_or(false);
    if !waiting {
        if let Err(e) = ledger.add_notice(slot, unix_now(), text) {
            tracing::warn!("could not store the notes notice: {e:#}");
        }
    }
}

/// Runs the daemon until a `Shutdown` or `StopAll` request. Signals are
/// left alone: an embedding process (the tests) keeps its own. The daemon
/// proper runs [`run_until`] with [`stop_signal`].
pub async fn run(cfg: DaemonConfig) -> anyhow::Result<()> {
    run_until(cfg, std::future::pending()).await
}

/// SIGTERM or SIGINT: launchd stopping the job (`bootout`, `kickstart -k`)
/// or Ctrl-C on a foreground daemon. The handlers are in place once this
/// returns, so a signal sent from then on is never the default kill.
/// Needs a tokio runtime.
pub fn stop_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM: shutting down"),
            _ = int.recv() => tracing::info!("SIGINT: shutting down"),
        }
    })
}

/// [`run`], also stopping, by the same path as a `Shutdown` request, when
/// `stop` resolves.
pub async fn run_until(
    mut cfg: DaemonConfig,
    stop: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    let listener = bind(&cfg.socket).await?;
    // Before anything reads the settings: a refused folder turns the notes
    // writer and the sprint sync off.
    let notes_refused = crate::notes::prepare(&mut cfg.settings);
    let info = Arc::new(DaemonInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        build: overseer_proto::current_build().to_string(),
        pid: std::process::id(),
        started_at: unix_now(),
        exe: std::env::current_exe().unwrap_or_default(),
    });
    // Resolved in the background so clients can connect at once; a
    // StartSlot waits for it.
    let env = BaseEnv::start(&cfg.env);
    let settings = Arc::new(SettingsCtx {
        files: cfg.files,
        running: cfg.settings.clone(),
        // The same home `main` expands `config.toml` against.
        home: crate::config::home_from_env(),
        save: Mutex::new(()),
        env: env.clone(),
        tokens: Mutex::new(None),
    });
    let (events, _) = broadcast::channel::<Event>(EVENT_CHANNEL_CAP);
    let db = cfg.state_dir.join("overseer.db");
    let ledger = match Ledger::open(&db) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("ledger {} unusable, not persisting: {e:#}", db.display());
            Ledger::in_memory()
        }
    };
    let ledger = Arc::new(ledger);
    if let Some(text) = &notes_refused {
        notice_once(&ledger, NOTES_NOTICE_SLOT, text);
    }
    let store = WorkStore::new(&cfg.settings, ledger.clone(), events.clone(), env.clone());
    let locks = LockService::new(
        ledger.clone(),
        cfg.patterns,
        events.clone(),
        env.clone(),
        Duration::from_secs(cfg.settings.lock_idle_mins.saturating_mul(60)),
        cfg.settings.compact_warn_pct,
        cfg.settings.user().to_string(),
    );
    let coord = CoordService::new(
        ledger.clone(),
        events.clone(),
        cfg.settings.user().to_string(),
        cfg.state_dir.join("approvals"),
        crate::outward::Outward::new(&cfg.settings.outward_actions),
        crate::coord::AskLimits {
            answer_secs: i64::try_from(cfg.settings.s0_answer_secs).unwrap_or(i64::MAX),
            ask_secs: i64::try_from(cfg.settings.s0_ask_secs).unwrap_or(i64::MAX),
        },
    );
    let reentry = ReentryService::new(ledger.clone(), events.clone(), locks.patterns());
    let timeline = coord.watch(events.subscribe());
    let brain = BrainService::with_options(
        &cfg.settings,
        ledger.clone(),
        events.clone(),
        BrainOptions {
            program: cfg.hook_program.clone(),
            ..BrainOptions::from_config(&cfg.settings)
        },
    );
    // Subscribed before any slot can start, so no exit is missed.
    let exit_events = events.subscribe();
    let courier_events = events.subscribe();
    let log_events = events.subscribe();
    let state_dir = cfg.state_dir.clone();
    let holder_program = cfg.holder_program;
    // Before the slots restore, so a resumed slot reports too.
    let telemetry = if cfg.settings.slot_telemetry {
        crate::otel::start(ledger.clone()).await
    } else {
        None
    };
    let mut mgr = SlotManager::new(cfg.default_command, events.clone())
        .with_env(env.clone())
        .with_telemetry(telemetry)
        .with_session_note(cfg.settings.session_note.clone())
        .with_session_transcript(if cfg.settings.brain_writer {
            cfg.settings.session_transcript.clone()
        } else {
            String::new()
        })
        .with_permission_mode(cfg.settings.permission_mode.clone())
        .with_launch(
            cfg.state_dir,
            cfg.hook_program,
            ledger.clone(),
            RoleDirs {
                brain: cfg.settings.brain_dir.clone(),
                beads: cfg.settings.beads_dir.clone(),
                brain_writer: cfg.settings.brain_writer,
                current_session: cfg.settings.current_session.clone(),
                user: cfg.settings.user().to_string(),
                twg: cfg.settings.twg,
                guardrails: crate::launch::Guardrails {
                    keep_transcripts_days: cfg.settings.keep_transcripts_days,
                    retry_watchdog: cfg.settings.retry_watchdog,
                    retry_max_wait_mins: cfg.settings.retry_max_wait_mins,
                    keep_in_worktree: cfg.settings.workers_stay_in_worktree,
                    sandbox: cfg.settings.workers_sandbox,
                    sandbox_auto_allow: cfg.settings.workers_sandbox_auto_allow,
                    unattended: cfg.settings.workers_unattended,
                },
                outward_actions: cfg.settings.outward_actions.clone(),
            },
        );
    if let Some(program) = holder_program {
        mgr = mgr.with_holder(program);
    }
    mgr.restore();
    // A session that did not survive the restart, or whose exit was never
    // seen, has ended: only a resumable one keeps its waits and relays.
    let ended = sessionless(&mgr.list());
    locks.reconcile_exits(&ended, unix_now());
    // Items and status requests too, for a session that ended while the
    // daemon was down (Exited). An Empty slot may own items assigned ahead
    // of its start, so it keeps them.
    for slot in exited(&mgr.list()) {
        session_over_rest(&locks, &coord, &store, slot, unix_now());
    }
    let manager: Manager = Arc::new(Mutex::new(mgr));
    // Before the spooled hooks, so a new transcript among them is followed.
    let announcer = {
        let (m, c, r) = (manager.clone(), coord.clone(), reentry.clone());
        Announcer::new(
            reentry.clone(),
            Box::new(move |slot| slot_card(&m, &c, &r, slot)),
            ANNOUNCE_EVERY,
        )
    };
    // A call refused at its dialog fires no hook; the transcript says so.
    let on_refused = {
        let (r, a) = (reentry.clone(), announcer.clone());
        Box::new(
            move |slot, rejected: Vec<crate::conversation::parse::Rejected>| {
                let mut kept = false;
                for call in rejected {
                    let refusal = crate::reentry::facts::Refusal {
                        tool: call.tool,
                        line: call.line,
                        by: overseer_proto::RefusedBy::You,
                        reason: None,
                        id: Some(call.id),
                    };
                    let at = if call.at > 0 { call.at } else { unix_now() };
                    kept |= r.refuse(slot, at, refusal);
                }
                if kept && valid_id(slot) {
                    a.schedule(slot);
                }
            },
        )
    };
    let conversation = ConversationService::spawn(
        ledger.clone(),
        manager.clone(),
        events.clone(),
        crate::conversation::service::Told {
            refused: on_refused,
            // A slot's Claude Code far from the tested version is said
            // on its card.
            version: {
                let (r, a) = (reentry.clone(), announcer.clone());
                Box::new(move |slot, version| {
                    if r.set_version(slot, version) && valid_id(slot) {
                        a.schedule(slot);
                    }
                })
            },
        },
    );
    let haiku = {
        let (look_manager, look_coord, look_reentry, look_conv) = (
            manager.clone(),
            coord.clone(),
            reentry.clone(),
            conversation.clone(),
        );
        let turns_conv = conversation.clone();
        let service = HaikuService::new(
            cfg.settings.reentry_haiku,
            reentry.clone(),
            env.clone(),
            &state_dir,
            Box::new(move |slot| {
                let info = look_manager
                    .lock()
                    .unwrap()
                    .list()
                    .swap_remove(slot as usize);
                let prompt = look_conv.open_prompt(slot);
                let waiting = info
                    .activity
                    .as_ref()
                    .is_some_and(|a| a.kind == overseer_proto::ActivityKind::NeedsYou)
                    || prompt.is_some();
                let view = look_coord.slot_view(slot);
                let start = view.session_start(&info);
                let card = look_reentry.card(slot, start, view.last_report(&info));
                Look {
                    card,
                    waiting,
                    start,
                    prompt,
                }
            }),
            Box::new(move |slot| turns_conv.current(slot).entries),
        );
        service.watch(events.subscribe());
        service
    };
    // Hooks that found no daemon were spooled. They come after the restore,
    // so what happened while down wins over the saved activity; an event of
    // a run that is no longer there is dropped by the same run check as a
    // live one. A spool that cannot be read never blocks startup.
    match overseer_proto::spool::take(&state_dir) {
        Ok(events) => {
            if !events.is_empty() {
                tracing::info!("applying {} hook events spooled while down", events.len());
            }
            for ev in &events {
                // A spooled event's session has long started: nothing to tell it.
                coord.pass_hook(ev, unix_now());
                let _ = apply_hook(&manager, &locks, &conversation, &reentry, &announcer, ev);
            }
        }
        Err(e) => tracing::warn!("hook spool not read: {e:#}"),
    }
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    manager.lock().unwrap().feed_stretches(seen_tx);
    // Poked whenever a stretch or wait row is written.
    let timeline_nudge = Arc::new(Notify::new());
    if let Some(b) = &brain {
        {
            let (manager, store, ledger) = (manager.clone(), store.clone(), ledger.clone());
            let dir = cfg.settings.brain_dir.clone();
            b.set_context(move || brain_context(&manager, &store, &ledger, &dir));
        }
        b.set_env(env.clone());
        // Label writes take the vault lock like a session's bd write. Weak:
        // the brain's context already holds the store.
        let weak = Arc::downgrade(b);
        store.route_label_writes(Box::new(move |args| {
            let weak = weak.clone();
            Box::pin(async move {
                match weak.upgrade() {
                    Some(b) => b.write_label(args).await,
                    None => Err("the notes writer has stopped".into()),
                }
            })
        }));
    }
    locks.on_sessionless({
        let manager = manager.clone();
        move || sessionless(&manager.lock().unwrap().list())
    });
    let courier = Courier::spawn(
        ledger.clone(),
        manager.clone(),
        locks.clone(),
        courier_events,
        cfg.settings.user().to_string(),
    );
    store.on_relays_queued({
        let (locks, courier) = (locks.clone(), courier.clone());
        move || {
            // A notice for a slot with no session is never delivered.
            locks.drop_sessionless_relays(unix_now());
            locks.announce();
            courier.poke();
        }
    });
    // Ask deadlines and idle-slot pickup (#244).
    let ask_ticker = coord.spawn_ticker(manager.clone(), locks.clone(), store.clone());
    let exits = tokio::spawn(watch_exits(
        exit_events,
        locks.clone(),
        coord.clone(),
        store.clone(),
        manager.clone(),
        courier.clone(),
    ));
    let log_check = tokio::spawn(watch_session_logs(
        log_events,
        seen_rx,
        LogCheck {
            manager: manager.clone(),
            ledger: ledger.clone(),
            store: store.clone(),
            brain: brain.clone(),
            brain_dir: cfg.settings.brain_dir.clone(),
            home: crate::config::home_from_env(),
            patterns: cfg.settings.session_logs.clone(),
            runs_file: cfg.settings.slot_runs.clone(),
            min_secs: cfg.settings.session_log_min_mins.saturating_mul(60) as i64,
            timeline_nudge: timeline_nudge.clone(),
            transcript_template: cfg.settings.session_transcript.clone(),
            projects: crate::launch::claude_projects_dir(&env.get()),
            notes: Mutex::default(),
            archived: Mutex::default(),
        },
    ));
    store.start_polling();
    let day_timeline = TimelineService::spawn(
        ledger.clone(),
        (!cfg.settings.session_logs.is_empty()).then(|| LogSource {
            brain_dir: cfg.settings.brain_dir.clone(),
            home: crate::config::home_from_env(),
            patterns: cfg.settings.session_logs.clone(),
        }),
        cfg.settings.session_log_min_mins.saturating_mul(60) as i64,
        timeline_nudge.clone(),
        events.clone(),
    );
    let attention = AttentionService::spawn(
        ledger.clone(),
        manager.clone(),
        locks.clone(),
        store.clone(),
        day_timeline.clone(),
        events.clone(),
        crate::attention::Options::of(&cfg.settings),
    );
    let eod = EndOfDay::new(
        &cfg.settings,
        crate::config::home_from_env(),
        env.clone(),
        day_timeline.clone(),
        ledger.clone(),
        state_dir.join("tmp"),
    );
    let plans = Arc::new(PlanCtx {
        manager: manager.clone(),
        store: store.clone(),
        locks: locks.clone(),
        brain: brain.clone(),
        env: env.clone(),
        worktree_root: cfg.settings.worktree_root.clone(),
        brain_dir: cfg.settings.brain_dir.clone(),
        current_session: cfg.settings.current_session.clone(),
        state_dir: state_dir.clone(),
        repos: cfg.settings.pr_repos.clone(),
    });
    let shutdown = Arc::new(Notify::new());
    let mut conns = JoinSet::new();
    tokio::pin!(stop);

    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    conns.spawn(handle_conn(
                        stream,
                        Services {
                            manager: manager.clone(),
                            store: store.clone(),
                            locks: locks.clone(),
                            coord: coord.clone(),
                            plans: plans.clone(),
                            courier: courier.clone(),
                            state_dir: state_dir.clone(),
                            brain: brain.clone(),
                            info: info.clone(),
                            settings: settings.clone(),
                            attention: attention.clone(),
                            timeline: day_timeline.clone(),
                            conversation: conversation.clone(),
                            reentry: reentry.clone(),
                            announcer: announcer.clone(),
                            haiku: haiku.clone(),
                            eod: eod.clone(),
                            ledger: ledger.clone(),
                        },
                        shutdown.clone(),
                        env.clone(),
                    ));
                }
                Err(e) => tracing::warn!("accept failed: {e}"),
            },
            _ = shutdown.notified() => break,
            _ = &mut stop => break,
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }

    // First stop taking connections: a hook sent from now on finds no
    // daemon and spools its event for the next one, rather than queueing
    // on a listener nobody will accept from again. Connections already
    // accepted run on until `conns` is dropped.
    drop(listener);
    let _ = std::fs::remove_file(&cfg.socket);
    store.shutdown();
    // Sessions ended by the shutdown are not checked, and their asks stay.
    log_check.abort();
    ask_ticker.abort();
    // The sessions are let go next; they keep their locks for the restart.
    locks.shutdown();
    manager.lock().unwrap().shutdown_all();
    // A label change just before a restart should still reach the bead.
    store.drain_labels(crate::work::store::LABEL_DRAIN).await;
    tokio::time::sleep(SHUTDOWN_GRACE).await;
    // Dropping `conns` aborts every connection task, closing the sockets.
    drop(conns);
    exits.abort();
    timeline.abort();
    Ok(())
}

/// The slots in `infos` with no session: empty or exited. A resumable
/// slot still has one, waiting to be resumed.
fn sessionless(infos: &[overseer_proto::SlotInfo]) -> Vec<SlotId> {
    infos
        .iter()
        .filter(|i| matches!(i.state, SlotState::Empty | SlotState::Exited { .. }))
        .map(|i| i.id)
        .collect()
}

/// The slots whose session exited and has not been replaced. Unlike
/// `sessionless`, an Empty slot is left out: it may own items assigned
/// ahead of its start.
fn exited(infos: &[overseer_proto::SlotInfo]) -> Vec<SlotId> {
    infos
        .iter()
        .filter(|i| matches!(i.state, SlotState::Exited { .. }))
        .map(|i| i.id)
        .collect()
}

/// Who owns what in the vault and which slots are running or busy, from
/// the slots, the work store and the session notes in the ledger.
fn brain_context(
    manager: &Manager,
    store: &WorkStore,
    ledger: &Ledger,
    brain: &Path,
) -> BrainContext {
    let infos = manager.lock().unwrap().list();
    let running: Vec<SlotId> = infos
        .iter()
        .filter(|i| matches!(i.state, SlotState::Running { .. }))
        .map(|i| i.id)
        .collect();
    let live: Vec<SlotId> = infos
        .iter()
        .filter(|i| {
            matches!(
                i.state,
                SlotState::Running { .. } | SlotState::Resumable { .. }
            )
        })
        .map(|i| i.id)
        .collect();
    // A running slot is quiet only once it says it is idle.
    let busy = infos
        .iter()
        .filter(|i| running.contains(&i.id))
        .filter(|i| {
            i.activity
                .as_ref()
                .is_none_or(|a| a.kind != overseer_proto::ActivityKind::Idle)
        })
        .map(|i| i.id)
        .collect();
    let notes: Vec<(SlotId, String)> = live
        .iter()
        .filter_map(|&s| ledger.session_note(s).ok().flatten().map(|n| (s, n)))
        .collect();
    BrainContext {
        owners: crate::brain::paths::owners(&store.view(), &notes, &live, brain),
        running,
        busy,
    }
}

/// What the session-log check needs (see [`crate::session_logs`]).
struct LogCheck {
    manager: Manager,
    ledger: Arc<Ledger>,
    store: Arc<WorkStore>,
    brain: Option<Arc<BrainService>>,
    brain_dir: PathBuf,
    home: PathBuf,
    patterns: Vec<String>,
    runs_file: String,
    /// Shorter runs are not checked: a session stopped at once has
    /// nothing to log.
    min_secs: i64,
    /// Poked after each stretch or wait row written.
    timeline_nudge: Arc<Notify>,
    /// `session_transcript`: where an ended session's transcript is saved.
    transcript_template: String,
    /// Claude Code's projects folder, to find a transcript the ledger has
    /// no path for.
    projects: Option<PathBuf>,
    /// Each transcript's session note, read when its first event is seen:
    /// a `/clear` moves the ledger on to the next session's note.
    notes: Mutex<std::collections::HashMap<String, String>>,
    /// Per slot, the run (its start) and the transcripts saved for it.
    archived: Mutex<std::collections::HashMap<SlotId, (i64, Vec<String>)>>,
}

/// Stretch rows older than this are deleted at daemon start.
const STRETCH_KEEP_SECS: i64 = 7 * 86400;
/// A running stretch's row is written again once its last work has moved
/// on this far.
const STRETCH_WRITE_SECS: i64 = 60;

/// The slots' stretches and idle waits, and what of them the ledger has.
#[derive(Default)]
struct Tracker {
    stretches: crate::stretches::Stretches,
    /// Per slot, the open stretch as last written: session, first, last.
    written: std::collections::HashMap<SlotId, (String, i64, i64)>,
    /// Slots with a wait open in the ledger.
    waiting: std::collections::HashSet<SlotId>,
}

impl Tracker {
    /// Picks up from what the last daemon stored: old rows go, a stretch
    /// whose slot still runs its transcript carries on, and any other
    /// ends at its last work. Waits of slots no longer running close now.
    fn reconcile(&mut self, c: &LogCheck, now: i64) {
        if let Err(e) = c.ledger.prune_stretches(now - STRETCH_KEEP_SECS) {
            tracing::warn!("old stretches not pruned: {e:#}");
        }
        let open = c.ledger.open_stretches().unwrap_or_else(|e| {
            tracing::warn!("open stretches not read: {e:#}");
            Vec::new()
        });
        for row in open {
            let s = crate::stretches::Stretch {
                slot: row.slot,
                session: row.session,
                first: row.first,
                last: row.last,
            };
            let running = c.manager.lock().unwrap().running_session(s.slot);
            if running.as_deref() == Some(s.session.as_str()) {
                // Two open rows for one transcript: the earlier one ends.
                if let Some(before) = self.stretches.open(s.slot) {
                    self.end(c, &before, before.last);
                }
                self.stretches.seed(&s);
                self.written
                    .insert(s.slot, (s.session.clone(), s.first, s.last));
            } else {
                self.end(c, &s, s.last);
            }
        }
        let waits = c.ledger.waits_since(i64::MAX).unwrap_or_else(|e| {
            tracing::warn!("open waits not read: {e:#}");
            Vec::new()
        });
        for w in waits.into_iter().filter(|w| w.end.is_none()) {
            if c.manager.lock().unwrap().running_session(w.slot).is_some() {
                self.waiting.insert(w.slot);
            } else {
                store_wait_end(c, w.slot, now);
            }
        }
    }

    /// Takes in one hook event: a stretch it ended is stored and checked,
    /// and the slot's open stretch is stored when it is new or has moved on.
    async fn seen(&mut self, c: &LogCheck, s: &crate::stretches::Seen) {
        remember_note(c, s);
        if let Some(done) = self.stretches.seen(s) {
            self.end(c, &done, s.at);
            stretch_ended(c, &done, true).await;
        }
        let Some(open) = self.stretches.open(s.slot) else {
            return;
        };
        let stored = self
            .written
            .get(&s.slot)
            .is_some_and(|(session, first, last)| {
                *session == open.session
                    && *first == open.first
                    && open.last - last < STRETCH_WRITE_SECS
            });
        if stored {
            return;
        }
        match c
            .ledger
            .put_stretch(open.slot, &open.session, open.first, open.last)
        {
            Ok(()) => {
                self.written
                    .insert(open.slot, (open.session, open.first, open.last));
                c.timeline_nudge.notify_one();
            }
            Err(e) => tracing::warn!("S{} stretch not stored: {e:#}", open.slot),
        }
    }

    /// Stores `s` as ended at `ended`.
    fn end(&mut self, c: &LogCheck, s: &crate::stretches::Stretch, ended: i64) {
        if self
            .written
            .get(&s.slot)
            .is_some_and(|(session, first, _)| *session == s.session && *first == s.first)
        {
            self.written.remove(&s.slot);
        }
        match c
            .ledger
            .end_stretch(s.slot, &s.session, s.first, s.last, ended)
        {
            Ok(()) => c.timeline_nudge.notify_one(),
            Err(e) => tracing::warn!("S{} stretch end not stored: {e:#}", s.slot),
        }
    }

    /// Opens or closes the slot's idle wait from its new state: an idle
    /// wait opens one when its activity starts; anything else, or the
    /// slot exiting, closes it.
    fn slot_changed(&mut self, c: &LogCheck, info: &overseer_proto::SlotInfo) {
        let activity = info.activity.as_ref();
        let idle_wait =
            activity.filter(|a| a.kind == overseer_proto::ActivityKind::Idle && a.idle_wait);
        match (&info.state, idle_wait) {
            (SlotState::Running { .. }, Some(a)) => {
                if self.waiting.contains(&info.id) {
                    return;
                }
                let session = self
                    .stretches
                    .open(info.id)
                    .map(|s| s.session)
                    .or_else(|| c.manager.lock().unwrap().running_session(info.id))
                    .unwrap_or_default();
                match c.ledger.open_wait(info.id, &session, a.since) {
                    Ok(()) => {
                        self.waiting.insert(info.id);
                        c.timeline_nudge.notify_one();
                    }
                    Err(e) => tracing::warn!("S{} wait not stored: {e:#}", info.id),
                }
            }
            (SlotState::Exited { at, .. }, _) => self.close_wait(c, info.id, *at),
            (_, _) => {
                let end = activity.map_or_else(unix_now, |a| a.since);
                self.close_wait(c, info.id, end);
            }
        }
    }

    /// Closes the slot's wait at `end`, if it has one open.
    fn close_wait(&mut self, c: &LogCheck, slot: SlotId, end: i64) {
        if self.waiting.remove(&slot) {
            store_wait_end(c, slot, end);
        }
    }
}

/// Ends the wait the ledger has open for `slot` at `end`.
fn store_wait_end(c: &LogCheck, slot: SlotId, end: i64) {
    match c.ledger.close_wait(slot, end) {
        Ok(()) => c.timeline_nudge.notify_one(),
        Err(e) => tracing::warn!("S{slot} wait end not stored: {e:#}"),
    }
}

/// Checks a slot's session logs each time its session really ends, and
/// tracks each transcript's stretch of work: one a `/clear` ends is
/// recorded, its logs are checked and the slot is told to log the next
/// stretch apart (#80). Stretches and idle waits are stored in the ledger
/// as they happen, for the day timeline (#84).
async fn watch_session_logs(
    mut events: broadcast::Receiver<Event>,
    mut seen: mpsc::UnboundedReceiver<crate::stretches::Seen>,
    c: LogCheck,
) {
    let mut t = Tracker::default();
    t.reconcile(&c, unix_now());
    let mut recheck = tokio::time::interval(NOTICE_RECHECK);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = recheck.tick() => recheck_notices(&c).await,
            s = seen.recv() => {
                let Some(s) = s else { return };
                t.seen(&c, &s).await;
            }
            ev = events.recv() => match ev {
                Ok(Event::SlotChanged(info)) => {
                    t.slot_changed(&c, &info);
                    let SlotState::Exited { at, .. } = info.state else {
                        continue;
                    };
                    // A start may have replaced the session since this was sent.
                    if !sessionless(&c.manager.lock().unwrap().list()).contains(&info.id) {
                        continue;
                    }
                    // Events still queued belong to the session that ended.
                    while let Ok(s) = seen.try_recv() {
                        t.seen(&c, &s).await;
                    }
                    let mut worked_until = None;
                    let mut last = None;
                    if let Some(done) = t.stretches.ended(info.id) {
                        t.end(&c, &done, at);
                        stretch_ended(&c, &done, false).await;
                        worked_until = Some(done.last);
                        last = Some(done);
                    }
                    check_session_logs(&c, info.id, at, worked_until).await;
                    keep_session(&c, info.id, at, last).await;
                }
                Ok(_) => {}
                // A missed exit is not checked: the next one is.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("session log check lagged by {n} events");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// The logs a run wrote, after a notice (to the slot and S0) of what they
/// miss. `record` names the runs file the notice points to.
async fn check_run(
    c: &LogCheck,
    run: crate::session_logs::Run,
    record: Option<&str>,
) -> Vec<crate::session_logs::Log> {
    use crate::session_logs as logs;
    let (brain_dir, home, patterns) = (c.brain_dir.clone(), c.home.clone(), c.patterns.clone());
    let found = tokio::task::spawn_blocking(move || {
        logs::read_logs(&logs::find_logs(&brain_dir, &home, &patterns, &run))
    })
    .await
    .unwrap_or_default();
    // S0, the coordinator, keeps no session note, so it is not held to
    // session logs (#234). S0 follows up on everyone else's.
    if run.slot != 0 {
        if let Some(text) = logs::notice(&run, &found, record) {
            c.store.notify_run(&run, Some(0), &text, unix_now());
        }
    }
    found
}

/// How often session-log notices are checked again.
const NOTICE_RECHECK: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Checks each session-log notice's run again and removes the notices
/// whose logs now cover it, so a log written late clears its row (#230).
async fn recheck_notices(c: &LogCheck) {
    if c.patterns.is_empty() {
        return;
    }
    let (ledger, brain_dir, home, patterns) = (
        c.ledger.clone(),
        c.brain_dir.clone(),
        c.home.clone(),
        c.patterns.clone(),
    );
    let ids = tokio::task::spawn_blocking(move || {
        crate::session_logs::covered_notices(&ledger, &brain_dir, &home, &patterns)
    })
    .await
    .unwrap_or_default();
    c.store.drop_notices(&ids);
}

/// The runs file to record in, when the notes writer is on.
fn runs_record(c: &LogCheck) -> Option<&Arc<BrainService>> {
    c.brain.as_ref().filter(|_| !c.runs_file.is_empty())
}

async fn append_run_line(b: &BrainService, slot: SlotId, file: &str, line: &str, what: &str) {
    let message = format!("{} {what}", overseer_proto::slot_name(slot));
    if let Response::Error { message } = b.append_line(file, line, &message).await {
        tracing::warn!("S{slot} {what} not recorded: {message}")
    }
}

/// A transcript's stretch of work ended: it is recorded and, when a
/// `/clear` ended a stretch long enough to log, its logs are checked and
/// the slot is told to log what comes next apart.
async fn stretch_ended(c: &LogCheck, s: &crate::stretches::Stretch, cleared: bool) {
    use crate::session_logs as logs;
    let run = logs::Run {
        slot: s.slot,
        started: s.first,
        ended: s.last,
        worked_until: Some(s.last),
    };
    let file = logs::runs_file(&c.runs_file, &run);
    let record = runs_record(c);
    if cleared && !c.patterns.is_empty() && s.last - s.first >= c.min_secs {
        check_run(c, run, record.map(|_| file.as_str())).await;
        c.store.tell(s.slot, &logs::cleared_text(s), unix_now());
    }
    if let Some(b) = record {
        append_run_line(b, s.slot, &file, &logs::stretch_line(s), "activity").await;
    }
    // A `/clear` ended this transcript: it is saved now, as the next one
    // will be when it ends.
    if cleared && s.last - s.first >= c.min_secs {
        let run_started = match c.ledger.session_times(s.slot) {
            Ok(Some((started, _))) => started.min(s.first),
            _ => s.first,
        };
        let ended = Ended {
            slot: s.slot,
            session: Some(s.session.clone()),
            run_started,
            from: s.first,
            to: s.last,
            cleared: true,
        };
        archive_transcript(c, ended).await;
    }
}

/// Notes the session note of a transcript the first time one of its
/// events is seen, before a `/clear` moves the ledger on to the next.
fn remember_note(c: &LogCheck, s: &crate::stretches::Seen) {
    if c.brain.is_none() || c.notes.lock().unwrap().contains_key(&s.session) {
        return;
    }
    if let Ok(Some(note)) = c.ledger.session_note(s.slot) {
        let mut notes = c.notes.lock().unwrap();
        // Short sessions are never saved, so their notes are never taken.
        if notes.len() >= 256 {
            notes.clear();
        }
        notes.insert(s.session.clone(), note);
    }
}

/// A transcript whose session ended, to save.
struct Ended {
    slot: SlotId,
    /// The transcript's id, when known; else the ledger's last one.
    session: Option<String>,
    /// When the slot's run started: the file is named for it.
    run_started: i64,
    /// The span of this transcript's work.
    from: i64,
    to: i64,
    /// A `/clear` ended it, so the ledger's session note is the next one's.
    cleared: bool,
}

/// `YYYY-MM-DD HH:MM`, local.
fn local_stamp(t: i64) -> String {
    let (d, m) = crate::session_logs::local_minutes(t);
    format!(
        "{} {}",
        crate::session_logs::ymd(&d),
        crate::session_logs::hhmm(m)
    )
}

/// `HH:MM:SS`, local.
fn local_hms(t: i64) -> String {
    let (_, m) = crate::session_logs::local_minutes(t);
    format!("{}:{:02}", crate::session_logs::hhmm(m), t.rem_euclid(60))
}

/// The JSONL file of transcript `session` in `slot`: the ledger's, one
/// beside it, or one in any project folder.
fn transcript_file(
    ledger: &Ledger,
    projects: Option<&Path>,
    slot: SlotId,
    session: &str,
) -> Option<PathBuf> {
    let file = format!("{session}.jsonl");
    if let Ok(Some((stored, path))) = ledger.transcript(slot) {
        if stored == session && path.is_file() {
            return Some(path);
        }
        if let Some(beside) = path.parent().map(|d| d.join(&file)) {
            if beside.is_file() {
                return Some(beside);
            }
        }
    }
    std::fs::read_dir(projects?)
        .ok()?
        .flatten()
        .map(|d| d.path().join(&file))
        .find(|p| p.is_file())
}

/// Whether `path` was last written at or after `since` (unix seconds),
/// with a minute of slack for clock and filesystem rounding.
fn written_since(path: &std::path::Path, since: i64) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.as_secs() as i64 >= since - 60)
}

/// Saves a session's whole transcript as markdown in the notes folder,
/// with the notes writer on and `session_transcript` set. Returns the
/// vault-relative file written.
async fn archive_transcript(c: &LogCheck, e: Ended) -> Option<String> {
    use crate::session_archive as archive;
    let b = c.brain.as_ref()?;
    if c.transcript_template.trim().is_empty() {
        return None;
    }
    let session = match e.session {
        Some(s) => s,
        None => c.ledger.transcript(e.slot).ok().flatten()?.0,
    };
    let remembered = c.notes.lock().unwrap().remove(&session);
    let note = match remembered {
        Some(n) => Some(n),
        None if !e.cleared => c.ledger.session_note(e.slot).ok().flatten(),
        None => None,
    };
    let label = c
        .ledger
        .session_label(e.slot)
        .ok()
        .flatten()
        .unwrap_or_default();
    let (ledger, projects, brain_dir, template) = (
        c.ledger.clone(),
        c.projects.clone(),
        c.brain_dir.clone(),
        c.transcript_template.clone(),
    );
    let slot = e.slot;
    let made = tokio::task::spawn_blocking(move || {
        let path = transcript_file(&ledger, projects.as_deref(), slot, &session)?;
        // The ledger keeps a slot's last transcript across runs, so a run
        // that never got a session of its own would find the one before.
        // Only a file written during this run belongs to it.
        if !written_since(&path, e.run_started) {
            return None;
        }
        let main = std::fs::read_to_string(&path).ok()?;
        let rel = archive::transcript_rel(&template, e.run_started, slot, &label, |r| {
            brain_dir.join(r).exists()
        })?;
        let meta = archive::Meta {
            slot,
            label,
            session: session.clone(),
            started: local_stamp(e.from),
            ended: local_stamp(e.to),
            note,
            source: path.to_string_lossy().into_owned(),
        };
        let subagents = archive::subagents(&path, &session);
        Some((rel, archive::render(&meta, &main, &subagents, &local_hms)))
    })
    .await
    .ok()
    .flatten();
    let Some((rel, text)) = made else {
        tracing::info!("S{slot}: no transcript found to save");
        return None;
    };
    let message = format!("{} transcript", slot_name(slot));
    if let Response::Error { message } = b.add_file(&rel, &text, &message).await {
        tracing::warn!("S{slot} transcript not saved: {message}");
        return None;
    }
    let mut archived = c.archived.lock().unwrap();
    let run = archived.entry(slot).or_insert((e.run_started, Vec::new()));
    if run.0 != e.run_started {
        *run = (e.run_started, Vec::new());
    }
    run.1.push(rel.clone());
    Some(rel)
}

/// A slot's session really ended: its last transcript is saved, and a
/// worker that wrote no journal entry during the run gets one from
/// Overseer, and a notice. Runs shorter than `session_log_min_mins` are
/// left alone, as the session-log check leaves them.
async fn keep_session(
    c: &LogCheck,
    slot: SlotId,
    ended: i64,
    last: Option<crate::stretches::Stretch>,
) {
    let started = match c.ledger.session_times(slot) {
        Ok(Some((started, _))) => started,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("session end for S{slot}: {e:#}");
            return;
        }
    };
    if c.brain.is_none() || ended - started < c.min_secs {
        c.archived.lock().unwrap().remove(&slot);
        return;
    }
    let ended_at = Ended {
        slot,
        session: last.as_ref().map(|s| s.session.clone()),
        run_started: started,
        from: last.as_ref().map_or(started, |s| s.first.max(started)),
        to: ended,
        cleared: false,
    };
    archive_transcript(c, ended_at).await;
    let transcripts = match c.archived.lock().unwrap().remove(&slot) {
        Some((run, saved)) if run == started => saved,
        _ => Vec::new(),
    };
    // A run that never got a Claude session (it sat at a trust prompt, or
    // the command failed) did no work, so there is nothing to journal.
    if last.is_none() && transcripts.is_empty() {
        return;
    }
    check_journal(c, slot, started, ended, transcripts).await;
}

/// What Overseer knows of `slot`'s run from `started` to `ended`.
fn run_facts(
    c: &LogCheck,
    slot: SlotId,
    started: i64,
    ended: i64,
    transcripts: Vec<String>,
) -> crate::session_archive::Fallback {
    use crate::session_archive::one_line;
    use crate::session_logs::{hhmm, local_minutes};
    let span = format!(
        "{}-{}",
        hhmm(local_minutes(started).1),
        hhmm(local_minutes(ended).1)
    );
    let mut reports: Vec<String> = c
        .ledger
        .slot_reports(slot)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.kind == overseer_proto::msg::ReportKind::Report)
        .filter(|r| r.at >= started && r.at <= ended)
        .map(|r| format!("{} {}", hhmm(local_minutes(r.at).1), one_line(&r.text, 200)))
        .collect();
    // Newest first from the ledger; the entry reads oldest first.
    reports.truncate(20);
    reports.reverse();
    let approvals = c
        .ledger
        .slot_approvals_since(slot, started)
        .unwrap_or_default()
        .into_iter()
        .map(|(title, kind, state)| format!("{kind}: {} ({state})", one_line(&title, 200)))
        .collect();
    crate::session_archive::Fallback {
        slot,
        label: c
            .ledger
            .session_label(slot)
            .ok()
            .flatten()
            .unwrap_or_default(),
        span,
        tickets: c.ledger.slot_keys_since(slot, started).unwrap_or_default(),
        reports,
        approvals,
        note: c.ledger.session_note(slot).ok().flatten(),
        transcripts,
    }
}

/// A worker (not S0, which keeps no session note) that added no journal
/// entry during its run gets a factual one from Overseer, and the slot's
/// card and S0 are told.
async fn check_journal(
    c: &LogCheck,
    slot: SlotId,
    started: i64,
    ended: i64,
    transcripts: Vec<String>,
) {
    use crate::session_archive as archive;
    let Some(b) = c.brain.as_ref() else {
        return;
    };
    if slot == 0 || archive::journal_written(b.journal_written_at(slot), started) {
        return;
    }
    let facts = run_facts(c, slot, started, ended, transcripts);
    let entry = archive::fallback_entry(&facts);
    if let Response::Error { message } = b
        .append_journal(overseer_proto::Sender::Overseer, "Work Log", &entry)
        .await
    {
        tracing::warn!("S{slot} journal entry by Overseer not written: {message}");
    }
    c.store.notify(
        slot,
        Some(0),
        &archive::journal_notice(slot, &facts.span),
        unix_now(),
    );
}

/// `worked_until` is the last work seen in the session, when its final
/// stretch is known: the logs need cover only up to there.
async fn check_session_logs(c: &LogCheck, slot: SlotId, ended: i64, worked_until: Option<i64>) {
    use crate::session_logs as logs;
    if c.patterns.is_empty() {
        return;
    }
    let started = match c.ledger.session_times(slot) {
        Ok(Some((started, _))) => started,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("session log check for S{slot}: {e:#}");
            return;
        }
    };
    if ended - started < c.min_secs {
        return;
    }
    let run = logs::Run {
        slot,
        started,
        ended,
        worked_until,
    };
    let file = logs::runs_file(&c.runs_file, &run);
    let record = runs_record(c);
    let found = check_run(c, run, record.map(|_| file.as_str())).await;
    if let Some(b) = record {
        append_run_line(b, slot, &file, &logs::run_line(&run, &found), "run times").await;
    }
}

/// The rest of a session's end, after its locks: the slot's items are
/// released and a status request it never answered goes. Callers skip it
/// once the daemon is stopping, so a session that outlives it keeps them.
fn session_over_rest(
    locks: &LockService,
    coord: &CoordService,
    store: &Arc<WorkStore>,
    slot: SlotId,
    now: i64,
) {
    coord.session_ended(slot, locks);
    store.release_slot(slot, now);
}

/// The reply to `ResumeAll`: one line per slot tried.
fn resume_all_text(tried: &[(SlotId, Result<(), String>)]) -> String {
    if tried.is_empty() {
        return "Nothing to resume.".into();
    }
    tried
        .iter()
        .map(|(id, r)| match r {
            Ok(()) => format!("{}: resumed", slot_name(*id)),
            Err(e) => format!("{}: not resumed: {e}", slot_name(*id)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A slot's session ended (it exited, or a resumable one was declined):
/// its locks, items and status request go. Nothing once the daemon is
/// stopping.
fn session_over(
    locks: &LockService,
    coord: &CoordService,
    store: &Arc<WorkStore>,
    slot: SlotId,
    now: i64,
) {
    if locks.is_stopping() {
        return;
    }
    locks.on_session_ended(slot, now);
    session_over_rest(locks, coord, store, slot, now);
}

/// Ends the locks, items and status request of each slot whose session
/// exits. After a lag, which may have lost exit events, every slot with no
/// session is reconciled.
async fn watch_exits(
    mut events: broadcast::Receiver<Event>,
    locks: Arc<LockService>,
    coord: Arc<CoordService>,
    store: Arc<WorkStore>,
    manager: Manager,
    courier: Arc<Courier>,
) {
    loop {
        match events.recv().await {
            Ok(Event::SlotChanged(info)) if matches!(info.state, SlotState::Exited { .. }) => {
                // A start may have replaced the session since this was
                // sent, and the start already ended the old one.
                let ended = sessionless(&manager.lock().unwrap().list());
                if !ended.contains(&info.id) {
                    continue;
                }
                session_over(&locks, &coord, &store, info.id, unix_now());
                // A handoff may have queued a relay.
                courier.poke();
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("lock exit watcher lagged by {n} events; reconciling");
                let ended = sessionless(&manager.lock().unwrap().list());
                locks.reconcile_exits(&ended, unix_now());
                if !locks.is_stopping() {
                    for slot in exited(&manager.lock().unwrap().list()) {
                        session_over_rest(&locks, &coord, &store, slot, unix_now());
                    }
                }
                courier.poke();
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The answer to a request frame this daemon cannot decode.
pub const UNKNOWN_REQUEST: &str =
    "the daemon does not understand this request; restart the daemon to finish an upgrade";

/// Bounded outbound queue for one connection. Sending never waits: if the
/// queue is full the client is too slow and the connection is dropped.
#[derive(Clone)]
struct Outbox {
    tx: mpsc::Sender<Frame>,
    dead: Arc<watch::Sender<bool>>,
}

impl Outbox {
    fn send(&self, frame: Frame) -> bool {
        match self.tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.dead.send_replace(true) {
                    tracing::warn!("client too slow, disconnected");
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dead.send_replace(true);
                false
            }
        }
    }
}

/// One connection's output streams, one per slot.
///
/// `abort` does not wait, so a stream task that is mid-poll could still queue
/// a chunk after the reply to a re-attach or detach, and the client would
/// take it as new output. Each stream therefore carries the epoch it was
/// started in and only sends while that epoch is current, checking and
/// queueing under one lock. `cut` bumps the epoch before the reply is
/// queued, so nothing from an earlier stream can follow that reply.
struct Streams {
    epochs: Arc<Mutex<[u64; crate::manager::SLOT_COUNT]>>,
    tasks: [Option<JoinHandle<()>>; crate::manager::SLOT_COUNT],
}

/// A stream's right to send `Output` for one slot.
#[derive(Clone)]
struct StreamGate {
    epochs: Arc<Mutex<[u64; crate::manager::SLOT_COUNT]>>,
    id: SlotId,
    epoch: u64,
}

impl StreamGate {
    /// Queues `data` unless a later `cut` ended this stream. Returns false
    /// when the stream should stop.
    fn send(&self, outbox: &Outbox, data: Bytes) -> bool {
        let epochs = self.epochs.lock().unwrap();
        if epochs[self.id as usize] != self.epoch {
            return false;
        }
        outbox.send(Frame::Output { id: self.id, data })
    }

    /// `send` into a queue slot already reserved, so it cannot find the
    /// queue full.
    fn send_with(&self, permit: mpsc::Permit<'_, Frame>, data: Bytes) -> bool {
        let epochs = self.epochs.lock().unwrap();
        if epochs[self.id as usize] != self.epoch {
            return false;
        }
        permit.send(Frame::Output { id: self.id, data });
        true
    }
}

impl Streams {
    fn new() -> Streams {
        Streams {
            epochs: Arc::new(Mutex::new([0; crate::manager::SLOT_COUNT])),
            tasks: Default::default(),
        }
    }

    /// Ends `id`'s stream: from now on its task can queue nothing. Returns
    /// the gate for a stream started after this point.
    fn cut(&mut self, id: SlotId) -> StreamGate {
        let epoch = {
            let mut epochs = self.epochs.lock().unwrap();
            epochs[id as usize] += 1;
            epochs[id as usize]
        };
        if let Some(old) = self.tasks[id as usize].take() {
            old.abort();
        }
        StreamGate {
            epochs: self.epochs.clone(),
            id,
            epoch,
        }
    }

    fn abort_all(&mut self) {
        for h in self.tasks.iter_mut().filter_map(Option::take) {
            h.abort();
        }
    }
}

/// What every connection serves requests from.
struct Services {
    manager: Manager,
    store: Arc<WorkStore>,
    locks: Arc<LockService>,
    coord: Arc<CoordService>,
    plans: Arc<PlanCtx>,
    courier: Arc<Courier>,
    state_dir: PathBuf,
    brain: Option<Arc<BrainService>>,
    info: Arc<DaemonInfo>,
    settings: Arc<SettingsCtx>,
    attention: Arc<AttentionService>,
    timeline: Arc<TimelineService>,
    conversation: Arc<ConversationService>,
    reentry: Arc<ReentryService>,
    announcer: Arc<Announcer>,
    haiku: Arc<HaikuService>,
    eod: Arc<EndOfDay>,
    ledger: Arc<Ledger>,
}

async fn handle_conn(
    stream: UnixStream,
    services: Services,
    shutdown: Arc<Notify>,
    mut env: BaseEnv,
) {
    let Services {
        manager,
        store,
        locks,
        coord,
        plans,
        courier,
        state_dir,
        brain,
        info,
        settings,
        attention,
        timeline,
        conversation,
        reentry,
        announcer,
        haiku,
        eod,
        ledger,
    } = services;
    let (mut rd, mut wr) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<Frame>(OUTBOUND_QUEUE);
    let (dead_tx, mut dead_rx) = watch::channel(false);
    let dead_tx = Arc::new(dead_tx);
    let outbox = Outbox {
        tx: out_tx,
        dead: dead_tx.clone(),
    };

    // N1: read_frame is not cancel-safe, so it lives in its own task and is
    // never polled inside a select!. The handler only selects on channels.
    let (in_tx, mut in_rx) = mpsc::channel::<Frame>(INBOUND_QUEUE);
    let reader_outbox = outbox.clone();
    // Aborts on drop: the reader holds an outbox clone, and the writer only
    // ends once every clone is gone, so a handler that is itself dropped (at
    // shutdown) must not leave the reader behind.
    let reader = AbortOnDrop(tokio::spawn(async move {
        loop {
            match read_frame(&mut rd).await {
                Ok(Some(frame)) => {
                    if in_tx.send(frame).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    if let Some(seq) = overseer_proto::undecodable_request(&e) {
                        tracing::debug!("undecodable request {seq}: {e}");
                        reader_outbox.send(Frame::Response {
                            seq,
                            resp: Response::Error {
                                message: UNKNOWN_REQUEST.into(),
                            },
                        });
                        continue;
                    }
                    tracing::debug!("read error: {e}");
                    break;
                }
            }
        }
    }));

    let writer_dead = dead_tx.clone();
    let writer = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if let Err(e) = write_frame(&mut wr, &frame).await {
                tracing::debug!("write error: {e}");
                break;
            }
        }
        let _ = wr.shutdown().await;
        writer_dead.send_replace(true);
    });

    let mut events = manager.lock().unwrap().subscribe_events();
    let mut streams = Streams::new();

    loop {
        tokio::select! {
            frame = in_rx.recv() => match frame {
                Some(f) => {
                    // The first starts after launch wait for the login
                    // shell's environment (bounded by its timeout).
                    if matches!(
                        &f,
                        Frame::Request {
                            req: Request::StartSlot { .. }
                                | Request::ResumeSlot { .. }
                                | Request::ResumeAll,
                            ..
                        }
                    ) {
                        env.wait().await;
                    }
                    // A fresh session starts with no section of its own.
                    // Cleared before the start, so its first update cannot
                    // be lost to the clear.
                    if let (
                        Frame::Request {
                            req: Request::StartSlot { id, .. },
                            ..
                        },
                        Some(b),
                    ) = (&f, &brain)
                    {
                        let id = *id;
                        let running = valid_id(id)
                            && matches!(
                                manager.lock().unwrap().list()[id as usize].state,
                                SlotState::Running { .. }
                            );
                        if valid_id(id) && !running {
                            b.clear_current_session(id).await;
                        }
                    }
                    let ctx = Ctx {
                        manager: &manager,
                        store: &store,
                        locks: &locks,
                        coord: &coord,
                        plans: &plans,
                        courier: &courier,
                        state_dir: &state_dir,
                        brain: brain.as_ref(),
                        info: &info,
                        settings: &settings,
                        attention: &attention,
                        timeline: &timeline,
                        conversation: &conversation,
                        reentry: &reentry,
                        announcer: &announcer,
                        haiku: &haiku,
                        eod: &eod,
                        ledger: &ledger,
                    };
                    handle_frame(f, &ctx, &outbox, &shutdown, &mut streams)
                }
                None => break, // client hung up
            },
            ev = events.recv() => match ev {
                Ok(ev) => {
                    if !outbox.send(Frame::Event(ev)) { break; }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("event stream lagged by {n}");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = dead_rx.changed() => break,
        }
    }

    streams.abort_all();
    drop(reader);
    writer.abort();
}

/// A task that is aborted when this handle is dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What a request handler works with.
struct Ctx<'a> {
    manager: &'a Manager,
    store: &'a Arc<WorkStore>,
    locks: &'a Arc<LockService>,
    coord: &'a Arc<CoordService>,
    plans: &'a Arc<PlanCtx>,
    courier: &'a Arc<Courier>,
    state_dir: &'a Path,
    brain: Option<&'a Arc<BrainService>>,
    info: &'a DaemonInfo,
    settings: &'a Arc<SettingsCtx>,
    attention: &'a Arc<AttentionService>,
    timeline: &'a Arc<TimelineService>,
    conversation: &'a Arc<ConversationService>,
    reentry: &'a Arc<ReentryService>,
    announcer: &'a Arc<Announcer>,
    haiku: &'a Arc<HaikuService>,
    eod: &'a Arc<EndOfDay>,
    ledger: &'a Arc<Ledger>,
}

fn handle_frame(
    frame: Frame,
    ctx: &Ctx,
    outbox: &Outbox,
    shutdown: &Notify,
    streams: &mut Streams,
) {
    let (manager, store) = (ctx.manager, ctx.store);
    match frame {
        // Runs the sources, which can take up to their timeout, so it is
        // answered from a task of its own and the connection keeps serving.
        Frame::Request {
            seq,
            req: Request::RefreshWorkItems,
        } => {
            let task_store = store.clone();
            let outbox = outbox.clone();
            store.spawn(async move {
                task_store.refresh_all().await;
                outbox.send(Frame::Response {
                    seq,
                    resp: Response::Work(task_store.view()),
                });
            });
        }
        // An item's detail can wait on the Keychain, a Jira call or `bd`, so
        // it is answered from a task like a refresh.
        Frame::Request {
            seq,
            req: Request::GetItemDetail { key, refresh },
        } => {
            let task_store = store.clone();
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = match task_store.item_detail(&key, refresh).await {
                    Ok(d) => Response::ItemDetail(d),
                    Err(message) => Response::Error { message },
                };
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // The Settings view says whether a token is stored, which reads the
        // Keychain (bounded, but not instant), so the settings requests are
        // answered from a task. Saves stay one at a time inside `save`.
        Frame::Request {
            seq,
            req: Request::GetSettings,
        } => {
            let (settings, info) = (ctx.settings.clone(), ctx.info.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = settings.with_token_state(settings.view(&info), true).await;
                outbox.send(Frame::Response { seq, resp });
            });
        }
        Frame::Request {
            seq,
            req: Request::SaveSettings { base_hash, edits },
        } => {
            let (settings, info) = (ctx.settings.clone(), ctx.info.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let saved = settings.save(&info, &base_hash, &edits);
                let resp = settings.with_token_state(saved, false).await;
                outbox.send(Frame::Response { seq, resp });
            });
        }
        Frame::Request {
            seq,
            req: Request::SetToken { kind, token },
        } => {
            let settings = ctx.settings.clone();
            let outbox = outbox.clone();
            let task_store = store.clone();
            store.spawn(async move {
                let resp = settings.set_token(kind, token.expose()).await;
                let saved = resp == Response::Ok;
                outbox.send(Frame::Response { seq, resp });
                // The source that uses the token reads again now, not at
                // its next poll.
                if saved {
                    task_store.refresh(source_for(kind)).await;
                }
            });
        }
        // Approving a plan creates worktrees and starts sessions, so it is
        // answered from a task. Two approvals at once race in the ledger;
        // only one wins.
        Frame::Request {
            seq,
            req: Request::DecidePlan { id, from, decision },
        } => {
            let (coord, plans, courier) =
                (ctx.coord.clone(), ctx.plans.clone(), ctx.courier.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = coord.decide(id, from, decision, &plans, unix_now()).await;
                courier.poke();
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // A ticket dropped on a slot (#87): the draft runs git to find a
        // free branch, and the start creates a worktree, so both are
        // answered from tasks.
        Frame::Request {
            seq,
            req: Request::PrepareStart { slot, key, repo },
        } => {
            let (coord, plans) = (ctx.coord.clone(), ctx.plans.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = tokio::task::spawn_blocking(move || {
                    coord.prepare_start(slot, &key, repo, &plans)
                })
                .await
                .unwrap_or_else(|e| Response::Error {
                    message: format!("draft failed: {e}"),
                });
                outbox.send(Frame::Response { seq, resp });
            });
        }
        Frame::Request {
            seq,
            req:
                Request::StartTicket {
                    slot,
                    key,
                    repo,
                    branch,
                },
        } => {
            let (coord, plans, courier) =
                (ctx.coord.clone(), ctx.plans.clone(), ctx.courier.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = coord
                    .start_ticket(slot, &key, repo, &branch, &plans, unix_now())
                    .await;
                courier.poke();
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // Go on a kickoff makes a branch with git, so it is answered from a
        // task (#244).
        Frame::Request {
            seq,
            req: Request::DecideKickoff { slot, decision },
        } => {
            // Running or resumable: the slot's session can still be told.
            let slot_live = valid_id(slot)
                && matches!(
                    manager.lock().unwrap().list()[slot as usize].state,
                    SlotState::Running { .. } | SlotState::Resumable { .. }
                );
            let (coord, locks, courier) =
                (ctx.coord.clone(), ctx.locks.clone(), ctx.courier.clone());
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = coord
                    .decide_kickoff(slot, &decision, slot_live, &locks, unix_now())
                    .await;
                courier.poke();
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // The end of day runs the notes folder's scripts (up to 180 s each)
        // and writes files, so both requests are answered from tasks.
        Frame::Request {
            seq,
            req: Request::EndOfDay { target_quarters },
        } => {
            let eod = ctx.eod.clone();
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = Response::EndOfDay(eod.run(unix_now(), target_quarters).await);
                outbox.send(Frame::Response { seq, resp });
            });
        }
        Frame::Request {
            seq,
            req: Request::SaveDay { id, hours, replace },
        } => {
            let eod = ctx.eod.clone();
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp =
                    tokio::task::spawn_blocking(move || eod.save(id, &hours, replace, unix_now()))
                        .await
                        .unwrap_or_else(|e| Response::Error {
                            message: format!("saving the day failed: {e}"),
                        });
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // Resolving targets can run git or kubectl (bounded by
        // `RESOLVE_WITHIN`), so it too is answered from a task.
        Frame::Request {
            seq,
            req: Request::CheckBash(check),
        } => {
            // The outward check comes first (#242), then the writer's own
            // checks; none needs a lookup, and a rewrite or deny answers at
            // once.
            let refused = guard_refusal(
                check.slot,
                "Bash",
                &check.command,
                check.tool_use_id.clone(),
            );
            let call = crate::coord::Call::Bash {
                command: check.command.clone(),
                cwd: check.cwd.clone().unwrap_or_default(),
            };
            if let crate::coord::OutwardVerdict::Deny(reason) =
                ctx.coord
                    .check_outward(check.slot, &call, check.tool_use_id.as_deref(), unix_now())
            {
                let resp = Response::Verdict {
                    deny: Some(reason),
                    rewrite: None,
                };
                note_guard_refusal(ctx.reentry, ctx.announcer, &refused, &resp);
                outbox.send(Frame::Response { seq, resp });
                return;
            }
            // A later deny means the call never runs, so a pass the outward
            // check armed is freed for the retry.
            let (slot, call_id) = (check.slot, check.tool_use_id.clone());
            if let Some(b) = ctx.brain {
                if let Some(resp) = b.check_bash(&check, &b.context().owners) {
                    if is_deny(&resp) {
                        ctx.coord.free_call(slot, call_id.as_deref());
                    }
                    note_guard_refusal(ctx.reentry, ctx.announcer, &refused, &resp);
                    outbox.send(Frame::Response { seq, resp });
                    return;
                }
            }
            let owned = owned_items(&store.view(), check.slot);
            let (locks, coord) = (ctx.locks.clone(), ctx.coord.clone());
            let outbox = outbox.clone();
            let (reentry, announcer) = (ctx.reentry.clone(), ctx.announcer.clone());
            store.spawn(async move {
                let resp = locks.check_bash(check, owned).await;
                if is_deny(&resp) {
                    coord.free_call(slot, call_id.as_deref());
                }
                note_guard_refusal(&reentry, &announcer, &refused, &resp);
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // A commit waits for its turn in the queue and `bd` for the vault
        // lock, so the writer's requests are answered from a task.
        Frame::Request {
            seq,
            req:
                req @ (Request::Commit { .. }
                | Request::AppendJournal { .. }
                | Request::EditShared { .. }
                | Request::UpdateCurrentSession { .. }
                | Request::SyncNotes { .. }
                | Request::RestoreNotesFile { .. }
                | Request::RunBd { .. }),
        } => {
            let Some(brain) = ctx.brain.cloned() else {
                outbox.send(Frame::Response {
                    seq,
                    resp: Response::Error {
                        message: WRITER_OFF.into(),
                    },
                });
                return;
            };
            let label = match &req {
                Request::UpdateCurrentSession { slot, .. } if valid_id(*slot) => {
                    manager.lock().unwrap().list()[*slot as usize].label.clone()
                }
                _ => String::new(),
            };
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = brain_request(&brain, req, &label).await;
                outbox.send(Frame::Response { seq, resp });
            });
        }
        // Typing into a slot waits on its key lock and its screen, so it is
        // answered from a task.
        Frame::Request {
            seq,
            req:
                req @ (Request::Answer { slot, .. }
                | Request::Reply { slot, .. }
                | Request::Interrupt { slot }),
        } => {
            let typist = typist(manager, ctx.conversation, slot);
            let outbox = outbox.clone();
            store.spawn(async move {
                let resp = match typist {
                    Ok(t) => t.handle(req).await,
                    Err(message) => Response::Error { message },
                };
                outbox.send(Frame::Response { seq, resp });
            });
        }
        Frame::Request { seq, req } => {
            let is_shutdown = matches!(req, Request::Shutdown | Request::StopAll);
            // Each of these can queue a relay or make one deliverable.
            let pokes = matches!(
                req,
                Request::SendRelay { .. }
                    | Request::ClaimTarget { .. }
                    | Request::ReleaseTarget { .. }
                    | Request::ForceRelease { .. }
                    | Request::Release { .. }
                    | Request::Assign { .. }
                    | Request::StartSlot { .. }
                    | Request::StopSlot { .. }
                    | Request::RequestStatus { .. }
                    | Request::RequestStatusAll
                    | Request::ProposePlan { .. }
                    | Request::ReportProgress { .. }
                    | Request::DecideApproval { .. }
                    | Request::AskS0 { .. }
                    | Request::AnswerSlot { .. }
                    | Request::EscalateToUser { .. }
                    | Request::AnswerAsk { .. }
                    | Request::OverruleAsk { .. }
                    | Request::CancelKickoff { .. }
                    | Request::Hook(_)
            );
            let mut pending_attach = None;
            let resp = handle_request(req, ctx, streams, &mut pending_attach);
            if pokes {
                ctx.courier.poke();
            }
            // A re-attach ends the earlier stream before its Ok is queued.
            let gate = pending_attach.as_ref().map(|(id, _)| streams.cut(*id));
            outbox.send(Frame::Response { seq, resp });
            // Ok first, then the snapshot, then live output.
            if let (Some((_, att)), Some(gate)) = (pending_attach, gate) {
                start_stream(gate, att, outbox, streams);
            }
            if is_shutdown {
                shutdown.notify_one();
            }
        }
        Frame::Input { id, data } => {
            // N2: a bad id on a fire-and-forget frame is logged and dropped.
            if !valid_id(id) {
                tracing::warn!("ignoring input frame for invalid slot id {id}");
                return;
            }
            let slot = manager.lock().unwrap().slot(id);
            match slot {
                Some(slot) => {
                    // The PTY write is a short blocking call; the kernel
                    // buffer absorbs keystroke-sized input.
                    match slot.write(&data) {
                        // A key that answers a permission prompt ends the wait.
                        Ok(()) => manager.lock().unwrap().keys_typed(id, &data),
                        Err(e) => tracing::debug!("input to {} failed: {e}", slot_name(id)),
                    }
                }
                None => tracing::debug!("ignoring input for empty slot {}", slot_name(id)),
            }
        }
        other => tracing::debug!("ignoring unexpected frame from client: {other:?}"),
    }
}

/// The writer's requests that wait (see `handle_frame`).
async fn brain_request(brain: &BrainService, req: Request, label: &str) -> Response {
    let sender = |from: Option<SlotId>| -> Result<overseer_proto::Sender, String> {
        match from {
            None => Ok(overseer_proto::Sender::You),
            Some(slot) if valid_id(slot) => Ok(overseer_proto::Sender::Slot { slot }),
            Some(slot) => Err(format!("invalid slot id {slot}")),
        }
    };
    let from = match &req {
        Request::Commit { from, .. }
        | Request::AppendJournal { from, .. }
        | Request::EditShared { from, .. }
        | Request::SyncNotes { from, .. }
        | Request::RestoreNotesFile { from, .. }
        | Request::RunBd { from, .. } => match sender(*from) {
            Ok(s) => s,
            Err(message) => return Response::Error { message },
        },
        _ => overseer_proto::Sender::You,
    };
    match req {
        Request::Commit { paths, message, .. } => {
            let owners = brain.context().owners;
            brain.commit(from, paths, message, &owners).await
        }
        Request::AppendJournal { section, text, .. } => {
            brain.append_journal(from, &section, &text).await
        }
        Request::EditShared {
            path,
            old_text,
            new_text,
            ..
        } => brain.edit_shared(from, &path, &old_text, &new_text).await,
        Request::UpdateCurrentSession { slot, .. } if !valid_id(slot) => Response::Error {
            message: format!("invalid slot id {slot}"),
        },
        Request::UpdateCurrentSession { slot, text } => {
            brain.update_current_session(slot, label, &text).await
        }
        Request::RunBd { args, stdin, .. } => brain.run_bd(args, stdin).await,
        Request::SyncNotes { confirm, .. } => brain.sync_notes(confirm).await,
        Request::RestoreNotesFile { path, rev, .. } => {
            let owners = brain.context().owners;
            brain.restore_file(from, &path, &rev, &owners).await
        }
        other => Response::Error {
            message: format!("not a notes writer request: {other:?}"),
        },
    }
}

/// A call the guard is asked about, as the card would show it if refused:
/// the slot, and the call with Overseer as its refuser.
fn guard_refusal(
    slot: SlotId,
    tool: &str,
    detail: &str,
    id: Option<String>,
) -> (SlotId, crate::reentry::facts::Refusal) {
    let first = detail.lines().next().unwrap_or("").trim();
    // A command is cut like a hook's detail; a path is kept whole, since the
    // card shortens it to its last parts.
    let line = if tool == "Bash" {
        first.chars().take(GUARD_LINE_MAX).collect()
    } else {
        first.to_string()
    };
    (
        slot,
        crate::reentry::facts::Refusal {
            tool: tool.to_string(),
            line,
            by: overseer_proto::RefusedBy::Overseer,
            reason: None,
            id,
        },
    )
}

/// True when the guard's answer refuses the call.
fn is_deny(resp: &Response) -> bool {
    matches!(resp, Response::Verdict { deny: Some(_), .. })
}

/// A refused command is kept to this many chars, as a hook's detail is.
const GUARD_LINE_MAX: usize = 80;

/// Puts the guard's deny on the slot's card. A rewrite or an allow is not
/// a refusal.
fn note_guard_refusal(
    reentry: &ReentryService,
    announcer: &Arc<Announcer>,
    (slot, refusal): &(SlotId, crate::reentry::facts::Refusal),
    resp: &Response,
) {
    let Response::Verdict {
        deny: Some(reason), ..
    } = resp
    else {
        return;
    };
    let mut refusal = refusal.clone();
    refusal.reason = reason.lines().next().map(|l| l.trim().to_string());
    if valid_id(*slot) && reentry.refuse(*slot, unix_now(), refusal) {
        announcer.schedule(*slot);
    }
}

fn handle_request(
    req: Request,
    ctx: &Ctx,
    streams: &mut Streams,
    pending_attach: &mut Option<(SlotId, Attachment)>,
) -> Response {
    let (manager, store, locks, state_dir) = (ctx.manager, ctx.store, ctx.locks, ctx.state_dir);
    let err = |message: String| Response::Error { message };
    match req {
        Request::Hello { client } => {
            tracing::debug!("hello from {client}");
            Response::Ok
        }
        Request::PrSeen { repo, id } => store.mark_pr_seen(&repo, id),
        Request::Attention => Response::Attention(ctx.attention.current()),
        Request::DismissAttention { key, since, text } => {
            match ctx.attention.dismiss(&key, since, &text) {
                Ok(()) => Response::Ok,
                Err(e) => err(format!("dismissing {key} failed: {e:#}")),
            }
        }
        Request::Timeline => Response::Timeline(ctx.timeline.current()),
        Request::Usage { days } => {
            let days = days.clamp(1, 3660);
            let today = crate::session_logs::local_day_start(unix_now());
            // Back whole days from noon, so a clock change cannot skip one.
            let from =
                crate::session_logs::local_day_start(today + 43_200 - (days as i64 - 1) * 86_400);
            match ctx.ledger.usage_since(from) {
                Ok(rows) => Response::Text {
                    text: crate::otel::usage_report(&rows, days),
                },
                Err(e) => err(format!("cannot read usage: {e:#}")),
            }
        }
        Request::Conversation { slot } if !valid_id(slot) => err(format!("invalid slot id {slot}")),
        Request::Conversation { slot } => Response::Conversation(ctx.conversation.current(slot)),
        Request::Reentry { slot } if !valid_id(slot) => err(format!("invalid slot id {slot}")),
        Request::Reentry { slot } => {
            // Out of date or missing summaries are made in the background;
            // the card is announced again when one lands.
            ctx.haiku.maybe_run(slot);
            Response::Reentry(slot_card(ctx.manager, ctx.coord, ctx.reentry, slot))
        }
        Request::MarkSeen { slot } if !valid_id(slot) => err(format!("invalid slot id {slot}")),
        Request::MarkSeen { slot } => match ctx.reentry.mark_seen(slot, unix_now()) {
            Ok(()) => Response::Ok,
            Err(e) => err(format!(
                "marking {} seen failed: {e:#}",
                overseer_proto::slot_name(slot)
            )),
        },
        // Answered in `handle_frame` from a task of their own (they wait on
        // the key lock and the screen); this arm only keeps the match whole.
        Request::Answer { .. } | Request::Reply { .. } | Request::Interrupt { .. } => {
            err("typing requests are answered by the connection".into())
        }
        Request::ListSlots => Response::Slots(manager.lock().unwrap().list()),
        Request::DaemonInfo => Response::DaemonInfo(ctx.info.clone()),
        Request::SlotScreen { id } if !valid_id(id) => err(format!("invalid slot id {id}")),
        Request::SlotScreen { id } => match manager.lock().unwrap().slot(id) {
            Some(slot) => Response::Text {
                text: crate::relay::screen::describe(&slot.screen().0),
            },
            None => err(format!("{} has no session", overseer_proto::slot_name(id))),
        },
        // RefreshWorkItems, GetItemDetail and the settings requests are answered in
        // `handle_frame` from a task of their own (they can wait on the
        // Keychain); this arm only keeps the match whole.
        Request::ListWorkItems | Request::RefreshWorkItems => Response::Work(store.view()),
        Request::GetItemDetail { .. } => Response::Error {
            message: "item details are answered by the connection".into(),
        },
        Request::GetSettings | Request::SaveSettings { .. } | Request::SetToken { .. } => {
            Response::Error {
                message: "settings requests are answered by the connection".into(),
            }
        }
        Request::Assign {
            key,
            slot,
            confirm,
            move_owner,
        } => {
            let owner = |v: overseer_proto::WorkView| {
                v.items.iter().find(|i| i.key == key).and_then(|i| i.owner)
            };
            let before = owner(store.view());
            let now = unix_now();
            let resp = store.assign(&key, slot, confirm, move_owner, now);
            // A move: the targets claimed for the item go with the old owner.
            if resp == Response::Ok && before.is_some_and(|b| b != slot) {
                locks.on_item_released(&key, now);
            }
            resp
        }
        Request::Release { key } => {
            let now = unix_now();
            let resp = store.release(&key, now);
            if resp == Response::Ok {
                locks.on_item_released(&key, now);
            }
            resp
        }
        Request::ClearNotices { slot } => store.clear_notices(slot),
        Request::ListLocks => Response::Locks(locks.view()),
        Request::ClaimTarget {
            slot,
            target,
            reason,
            item,
        } => locks.claim(
            slot,
            &target,
            reason.as_deref(),
            item.as_deref(),
            &owned_items(&store.view(), slot),
            unix_now(),
        ),
        Request::ReleaseTarget { slot, target } => locks.release(slot, &target, unix_now()),
        Request::ForceRelease { target, holder } => {
            locks.force_release(&target, holder, unix_now())
        }
        Request::DropRelays { from, id, to } => locks.drop_relays(from, id, to, unix_now()),
        Request::TakeStaleRelays { slot } => {
            let running = valid_id(slot)
                && matches!(
                    manager.lock().unwrap().list()[slot as usize].state,
                    SlotState::Running { .. }
                );
            if !running {
                return Response::Text {
                    text: String::new(),
                };
            }
            match ctx.courier.take_stale(slot, unix_now()) {
                Ok(text) => Response::Text { text },
                Err(message) => err(message),
            }
        }
        Request::SendRelay { from, to, text } => {
            // An empty or exited slot has no session to type into; a
            // resumable one gets it once resumed.
            let live = valid_id(to)
                && !matches!(
                    manager.lock().unwrap().list()[to as usize].state,
                    SlotState::Empty | SlotState::Exited { .. }
                );
            let resp = crate::relay::send(locks, from, to, &text, live, unix_now());
            // S0's message may have answered an ask (#251).
            if from == Some(0) && matches!(resp, Response::Text { .. }) {
                ctx.coord.asks_changed();
            }
            resp
        }
        Request::CheckPlan { plan } => {
            let owned = ctx.coord.gather(ctx.plans);
            match crate::coord::plan::validate(&plan, &owned.facts()) {
                Ok(warnings) => Response::PlanCheck {
                    warnings,
                    refusal: None,
                },
                Err(refusal) => Response::PlanCheck {
                    warnings: Vec::new(),
                    refusal: Some(refusal),
                },
            }
        }
        // Answered in `handle_frame` from a task; this arm only keeps the
        // match whole.
        Request::CheckBash(_) => Response::Verdict {
            deny: None,
            rewrite: None,
        },
        Request::CheckTool {
            slot,
            tool,
            tool_use_id,
            input,
        } => {
            let call = crate::coord::Call::of(&tool, &input, None);
            let deny =
                match ctx
                    .coord
                    .check_outward(slot, &call, tool_use_id.as_deref(), unix_now())
                {
                    crate::coord::OutwardVerdict::Deny(reason) => Some(reason),
                    _ => None,
                };
            let resp = Response::Verdict {
                deny,
                rewrite: None,
            };
            let refused = guard_refusal(slot, &tool, &tool, tool_use_id);
            note_guard_refusal(ctx.reentry, ctx.announcer, &refused, &resp);
            resp
        }
        Request::AnswerPermission {
            slot,
            tool,
            input,
            cwd,
        } => {
            let call = crate::coord::Call::of(&tool, &input, cwd);
            Response::Permission {
                allow: ctx.coord.answer_permission(slot, &call, unix_now()),
            }
        }
        // Answered in `handle_frame` from a task; this arm only keeps the
        // match whole.
        Request::Commit { .. }
        | Request::AppendJournal { .. }
        | Request::EditShared { .. }
        | Request::UpdateCurrentSession { .. }
        | Request::SyncNotes { .. }
        | Request::RestoreNotesFile { .. }
        | Request::RunBd { .. } => err(WRITER_OFF.to_string()),
        Request::BrainStatus => Response::Brain(ctx.brain.map_or_else(
            || BrainService::off_view(&ctx.settings.running.brain_dir),
            |b| b.view(),
        )),
        // While the writer is off the hook applies none of its checks.
        Request::CheckWrite(check) => {
            let resp = Response::Verdict {
                deny: ctx
                    .brain
                    .and_then(|b| b.check_write(&check, &b.context().owners)),
                rewrite: None,
            };
            if let Some(path) = check.paths.first() {
                let refused = guard_refusal(check.slot, &check.tool, &path.to_string_lossy(), None);
                note_guard_refusal(ctx.reentry, ctx.announcer, &refused, &resp);
            }
            resp
        }
        Request::Kickoff { slot } if !valid_id(slot) => err(format!("invalid slot id {slot}")),
        Request::Kickoff { slot } => {
            let items = store.view().items;
            let template = match crate::launch::assignment_template(state_dir) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("assignment template unreadable, using the default: {e}");
                    crate::launch::ASSIGNMENT.to_string()
                }
            };
            let facts = KickoffFacts {
                held: locks
                    .view()
                    .claims
                    .iter()
                    .filter(|c| c.slot == slot)
                    .map(|c| c.target.clone())
                    .collect(),
                worktree: slot_worktree(ctx.plans, ctx.manager, slot),
                rules: Vec::new(),
                current_session: ctx.plans.current_session.clone(),
                ..KickoffFacts::default()
            };
            match crate::work::store::kickoff_text(
                &template,
                slot,
                &items,
                store.brain_dir(),
                &facts,
            ) {
                Some(text) => Response::Text { text },
                None => err(format!("{} owns no work items", slot_name(slot))),
            }
        }
        Request::StartSlot {
            id,
            label,
            cwd,
            command,
            prompt,
        } => {
            // Held across both, so no other start or stop comes between.
            let mut m = manager.lock().unwrap();
            // A fresh start replaces whatever session the slot had (an
            // exited one, perhaps not announced yet, or a resumable one):
            // its waits, unused grants and pending relays are not the new
            // session's. A resume keeps them.
            let running =
                valid_id(id) && matches!(m.list()[id as usize].state, SlotState::Running { .. });
            if !running {
                locks.on_session_ended(id, unix_now());
                ctx.coord.session_ended(id, locks);
            }
            let started = m.start(id, label, &cwd, command, prompt);
            drop(m);
            match started {
                // CURRENT_SESSION.md was cleared before this (`handle_conn`).
                Ok(()) => {
                    // The old session's notices are done with, except the
                    // session-log ones, which clear when the logs are
                    // written (#230).
                    if !running {
                        store.clear_notices_for_new_session(id);
                    }
                    Response::Ok
                }
                Err(e) => err(e),
            }
        }
        Request::StopSlot { id } => {
            let mut m = manager.lock().unwrap();
            // Stopping a resumable slot declines it: that session has ended
            // and no exit event will say so.
            let declined =
                valid_id(id) && matches!(m.list()[id as usize].state, SlotState::Resumable { .. });
            match m.stop(id) {
                Ok(()) => {
                    if declined {
                        session_over(locks, ctx.coord, store, id, unix_now());
                    }
                    Response::Ok
                }
                Err(e) => err(e),
            }
        }
        Request::ResumeSlot { id } => match manager.lock().unwrap().resume(id) {
            Ok(()) => Response::Ok,
            Err(m) => err(m),
        },
        Request::ResumeAll => Response::Text {
            text: resume_all_text(&manager.lock().unwrap().resume_all()),
        },
        Request::ResumeSession { session_id } => {
            match manager.lock().unwrap().resume_session(&session_id) {
                Ok(id) => Response::Text {
                    text: format!("Resumed in {}", slot_name(id)),
                },
                Err(m) => err(m),
            }
        }
        Request::Attach { id } => match manager.lock().unwrap().attach(id) {
            Ok(a) => {
                *pending_attach = Some((id, a));
                Response::Ok
            }
            Err(m) => err(m),
        },
        Request::Detach { id } => {
            if !valid_id(id) {
                return err(format!("invalid slot id {id}"));
            }
            // Ends the stream before the Ok is queued.
            streams.cut(id);
            Response::Ok
        }
        // A terminal that reports no size (a bare pty) must not shrink the
        // slot to nothing: the relay courier reads the screen at this size.
        Request::Resize { cols, rows, .. } if cols == 0 || rows == 0 => {
            err(format!("a {cols}x{rows} terminal has no usable size"))
        }
        Request::Resize { id, cols, rows } => match manager.lock().unwrap().slot(id) {
            Some(slot) => match slot.resize(cols, rows) {
                Ok(()) => Response::Ok,
                Err(e) => err(format!("{e:#}")),
            },
            None if !valid_id(id) => err(format!("invalid slot id {id}")),
            None => err(format!("{} is empty", slot_name(id))),
        },
        Request::Shutdown => Response::Ok,
        // The daemon stops after answering (see `handle_frame`): it has
        // been told to end its sessions, so it must not go on serving.
        Request::StopAll => match manager.lock().unwrap().end_all() {
            Ok(()) => Response::Ok,
            Err(e) => err(e),
        },
        // Coordinator requests.
        Request::GetBoard => Response::Board(BoardView {
            slots: manager.lock().unwrap().list(),
            work: store.view(),
            locks: locks.view(),
            coord: ctx.coord.view(),
        }),
        Request::CoordStatus => Response::Coord(ctx.coord.view()),
        Request::SetBoardSummary { from, text } => ctx.coord.set_summary(from, &text, unix_now()),
        Request::RequestStatus { from, slot } => {
            let running = valid_id(slot)
                && matches!(
                    manager.lock().unwrap().list()[slot as usize].state,
                    SlotState::Running { .. }
                );
            ctx.coord
                .request_status(from, slot, running, locks, unix_now())
        }
        Request::RequestStatusAll => {
            let running: Vec<SlotId> = manager
                .lock()
                .unwrap()
                .list()
                .iter()
                .filter(|s| s.id != 0 && matches!(s.state, SlotState::Running { .. }))
                .map(|s| s.id)
                .collect();
            ctx.coord.request_status_all(&running, locks, unix_now())
        }
        Request::ReportProgress {
            slot,
            text,
            step,
            step_state,
        } => {
            let live_s0 = matches!(
                manager.lock().unwrap().list()[0].state,
                SlotState::Running { .. }
            );
            let step = match (step, step_state) {
                (None, None) => None,
                (Some(n), Some(state)) => Some((n, state)),
                // Half a step is refused like a bad one.
                (n, _) => Some((n.unwrap_or(0), overseer_proto::StepState::Other)),
            };
            ctx.coord
                .report(slot, &text, step, live_s0, locks, unix_now())
        }
        Request::RequestApproval {
            slot,
            title,
            kind,
            draft,
            target,
            notify,
            commands,
        } => {
            let ask = crate::coord::ApprovalAsk {
                title,
                kind,
                draft,
                target,
                notify,
                commands,
            };
            ctx.coord.request_approval(slot, &ask, unix_now())
        }
        Request::DecideApproval { id, decision } => {
            ctx.coord.decide_approval(id, &decision, locks, unix_now())
        }
        Request::AskS0 {
            slot,
            question,
            kind,
            blocking,
            item,
        } => {
            let s0_live = slot_running(manager, 0);
            let q = crate::coord::asks::AskQuestion {
                question,
                kind,
                blocking,
                item,
            };
            ctx.coord.ask_s0(slot, &q, s0_live, locks, unix_now())
        }
        Request::AnswerSlot {
            from,
            ask,
            answer,
            source,
        } => ctx
            .coord
            .answer_slot(from, ask, &answer, &source, locks, unix_now()),
        Request::EscalateToUser {
            from,
            ask,
            need,
            checked,
            default,
        } => {
            let e = crate::coord::asks::EscalationAsk {
                need,
                checked,
                default,
            };
            ctx.coord.escalate(from, ask, &e, locks, unix_now())
        }
        Request::AnswerAsk { id, reply } => {
            let s0_live = slot_running(manager, 0);
            ctx.coord.answer_ask(id, &reply, s0_live, locks, unix_now())
        }
        Request::OverruleAsk { id, text } => {
            // Running or resumable: the slot's session can still be told.
            let slot_live = match ctx.ledger.ask(id) {
                Ok(Some(a)) => {
                    valid_id(a.slot)
                        && matches!(
                            manager.lock().unwrap().list()[a.slot as usize].state,
                            SlotState::Running { .. } | SlotState::Resumable { .. }
                        )
                }
                _ => true,
            };
            ctx.coord
                .overrule_ask(id, &text, slot_live, locks, unix_now())
        }
        Request::RequestGo {
            slot,
            plan,
            checks,
            approvals,
            targets,
            split,
            move_commands,
            move_comment,
        } => {
            let go = crate::coord::kickoff::GoAsk {
                plan,
                checks,
                approvals,
                targets,
                split,
                move_commands,
                move_comment,
            };
            ctx.coord.request_go(slot, &go, unix_now())
        }
        Request::CancelKickoff { from, slot } => {
            ctx.coord.cancel_kickoff(from, slot, locks, unix_now())
        }
        Request::ProposePlan { from, plan } => {
            let owned = ctx.coord.gather(ctx.plans);
            ctx.coord.propose(from, plan, &owned.facts(), unix_now())
        }
        // Answered in `handle_frame` from a task (they run git, start
        // sessions or run the end-of-day scripts); this arm only keeps the
        // match whole.
        Request::DecidePlan { .. } => err("not answered here".into()),
        Request::PrepareStart { .. }
        | Request::StartTicket { .. }
        | Request::DecideKickoff { .. }
        | Request::EndOfDay { .. }
        | Request::SaveDay { .. } => err("not answered here".into()),
        // Always Ok: a hook runs inside Claude and must never see a failure
        // because of the daemon's state.
        // Ok, or on a `SessionStart` after a `/clear`, the text the hook
        // gives the new session (#211).
        // A call that ran uses its approval pass; a refused one frees it.
        Request::Hook(ev) => {
            ctx.coord.pass_hook(&ev, unix_now());
            ctx.coord.note_hook(&ev, unix_now());
            match apply_hook(
                manager,
                locks,
                ctx.conversation,
                ctx.reentry,
                ctx.announcer,
                &ev,
            ) {
                Some(text) => Response::Text { text },
                None => Response::Ok,
            }
        }
        // Always Ok, as a hook.
        Request::StatusLine { slot, run, usage } => {
            let warn = manager.lock().unwrap().status_line(
                slot,
                run.as_deref(),
                *usage,
                locks.compact_warn_pct(),
            );
            if let Some(pct) = warn {
                warn_before_compact(locks, ctx.courier, slot, pct, unix_now());
            }
            Response::Ok
        }
    }
}

/// True when slot `id` has a running session.
fn slot_running(manager: &Manager, id: SlotId) -> bool {
    valid_id(id)
        && matches!(
            manager.lock().unwrap().list()[id as usize].state,
            SlotState::Running { .. }
        )
}

/// What a slot near auto-compact is asked to do (#222).
pub fn compact_warning(pct: u64) -> String {
    format!(
        "Your context is {pct}% of the way to auto-compact. Update your session note \
         and report your progress now, before it compacts."
    )
}

/// Queues [`compact_warning`] for `slot` from Overseer and wakes the
/// courier. Its idleness is not checked here: the courier types a relay
/// only into a slot that is idle, so the note never lands while the slot
/// works or waits at a prompt.
fn warn_before_compact(locks: &LockService, courier: &Courier, slot: SlotId, pct: u64, now: i64) {
    tracing::info!(
        "{} is {pct}% of the way to auto-compact; asking it to save its note",
        slot_name(slot)
    );
    let text = compact_warning(pct);
    let queued = locks.change("compact warning", |conn| {
        crate::locks::table::queue_kind_on(
            conn,
            &overseer_proto::msg::Sender::Overseer,
            slot,
            &text,
            None,
            &overseer_proto::RelayKind::Note,
            now,
        )
    });
    if queued.is_ok() {
        courier.poke();
    }
}

/// A log line for the hook events that move a slot's state (a turn starts
/// or ends, Claude waits on the user), so they sit next to the OSC 7501
/// states in the log. `None` for the rest and for side agents.
fn state_hook_line(ev: &HookEvent) -> Option<String> {
    use overseer_proto::HookKind as K;
    if ev.agent_id.is_some() {
        return None;
    }
    match ev.event {
        K::UserPromptSubmit => Some("UserPromptSubmit".into()),
        K::Stop => Some("Stop".into()),
        K::Notification => Some(format!(
            "Notification {}",
            ev.notification_type.as_deref().unwrap_or("unknown")
        )),
        K::PermissionRequest => Some(format!(
            "PermissionRequest {}",
            ev.tool.as_deref().unwrap_or("unknown")
        )),
        K::PostCompact => Some(format!(
            "PostCompact {}",
            ev.detail.as_deref().unwrap_or("unknown")
        )),
        K::PreToolUse if ev.tool.as_deref() == Some("AskUserQuestion") => {
            Some("PreToolUse AskUserQuestion".into())
        }
        _ => None,
    }
}

/// Applies one hook event to its slot, to the lock table and, when it is of
/// the slot's current run, to its conversation. Shared by the `Hook`
/// request and the replay of the events spooled while the daemon was down.
fn apply_hook(
    manager: &Manager,
    locks: &LockService,
    conversation: &ConversationService,
    reentry: &ReentryService,
    announcer: &Arc<Announcer>,
    ev: &HookEvent,
) -> Option<String> {
    if let Some(line) = state_hook_line(ev) {
        tracing::info!("{} hook {line}", slot_name(ev.slot));
    }
    if ev.event == overseer_proto::HookKind::Interrupt {
        tracing::info!(
            "{} turn interrupted by {}",
            slot_name(ev.slot),
            ev.interrupt_source.as_deref().unwrap_or("unknown")
        );
    }
    let (applies, context) = {
        let m = manager.lock().unwrap();
        let context = m.clear_note(ev);
        m.hook(ev);
        (m.hook_applies(ev), context)
    };
    let now = unix_now();
    if applies {
        conversation.hook(ev);
        // Only the fact is kept here; the card is built and sent after the
        // hook's reply, at most once a second per slot.
        if valid_id(ev.slot) && reentry.record(ev, now) {
            announcer.schedule(ev.slot);
        }
    }
    locks.on_hook(ev, now);
    context
}

/// The slot's re-entry card, by the board's notion of its session start and
/// its own last report.
fn slot_card(
    manager: &Manager,
    coord: &CoordService,
    reentry: &ReentryService,
    slot: SlotId,
) -> Option<overseer_proto::ReentryCard> {
    let info = manager.lock().unwrap().list().swap_remove(slot as usize);
    let view = coord.slot_view(slot);
    reentry.card(slot, view.session_start(&info), view.last_report(&info))
}

/// Largest Output frame built by merging queued chunks.
const COALESCE_MAX: usize = 64 * 1024;

/// Appends the chunks already waiting in `live` to `first`, up to
/// `COALESCE_MAX` bytes, so a program that writes one line per syscall (each
/// a tiny PTY read) costs one frame per wakeup instead of one per line. The
/// outbound queue counts frames, so without this a client that keeps up is
/// still cut off as slow during a burst.
fn coalesce(first: Bytes, live: &mut broadcast::Receiver<Bytes>) -> Merged {
    let mut buf: Option<Vec<u8>> = None;
    let mut end = None;
    while buf.as_ref().map_or(first.len(), Vec::len) < COALESCE_MAX {
        match live.try_recv() {
            Ok(more) => buf
                .get_or_insert_with(|| first.to_vec())
                .extend_from_slice(&more),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                end = Some(StreamEnd::Lagged);
                break;
            }
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(broadcast::error::TryRecvError::Closed) => {
                end = Some(StreamEnd::Closed);
                break;
            }
        }
    }
    Merged {
        data: buf.map_or(first, Bytes::from),
        end,
    }
}

/// Output merged by `coalesce`, and why merging stopped early, if it did.
struct Merged {
    data: Bytes,
    end: Option<StreamEnd>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum StreamEnd {
    /// The receiver fell behind and lost chunks after `data`.
    Lagged,
    /// The output stream ended after `data`.
    Closed,
}

/// Free outbound slots a stream leaves for replies and events. A stream
/// waits for room above this instead of filling the queue, so a burst
/// cannot crowd out a reply and get the client cut off.
const STREAM_HEADROOM: usize = 32;
/// How long a stream waits for room in the outbound queue before the client
/// counts as too slow and is disconnected.
pub const SLOW_CLIENT_GRACE: Duration = Duration::from_secs(2);

/// Queues one `Output` frame for a live stream, waiting (up to
/// `SLOW_CLIENT_GRACE`) while the client drains its queue. Meanwhile the
/// slot's output piles up in the broadcast, and the next frame carries more
/// of it. Returns false when the stream should stop.
async fn send_live(gate: &StreamGate, outbox: &Outbox, data: Bytes) -> bool {
    let wait = outbox.tx.reserve_many(STREAM_HEADROOM + 1);
    match tokio::time::timeout(SLOW_CLIENT_GRACE, wait).await {
        Ok(Ok(mut permits)) => match permits.next() {
            Some(permit) => gate.send_with(permit, data),
            None => false,
        },
        Ok(Err(_)) => {
            outbox.dead.send_replace(true);
            false
        }
        Err(_) => {
            if !outbox.dead.send_replace(true) {
                tracing::warn!("client too slow, disconnected");
            }
            false
        }
    }
}

/// Sends the snapshot as one `Output` frame, then forwards live output until
/// the stream ends, the connection dies or the client detaches.
/// `gate` comes from the `cut` that ended any earlier stream for the slot.
fn start_stream(gate: StreamGate, att: Attachment, outbox: &Outbox, streams: &mut Streams) {
    let id = gate.id;
    if !gate.send(outbox, Bytes::from(att.snapshot)) {
        return;
    }
    let Some(mut live) = att.live else { return };
    let (slot, mut pos) = (att.slot, att.pos);
    let outbox = outbox.clone();
    streams.tasks[id as usize] = Some(tokio::spawn(async move {
        loop {
            let merged = match live.recv().await {
                Ok(first) => coalesce(first, &mut live),
                Err(broadcast::error::RecvError::Lagged(_)) => Merged {
                    data: Bytes::new(),
                    end: Some(StreamEnd::Lagged),
                },
                // Output ended (child exited and the PTY drained). Everything
                // buffered before the close has already been delivered.
                Err(broadcast::error::RecvError::Closed) => break,
            };
            pos += merged.data.len() as u64;
            if !merged.data.is_empty() && !send_live(&gate, &outbox, merged.data).await {
                break;
            }
            match merged.end {
                None => {}
                Some(StreamEnd::Closed) => break,
                // Chunks were lost: fill the gap from the ring and carry on
                // with a fresh receiver, so the client sees the exact stream.
                Some(StreamEnd::Lagged) => {
                    let (missed, end, rx) = slot.catch_up(pos);
                    let bytes = match missed {
                        CatchUp::Missed(bytes) => bytes,
                        CatchUp::Resync(bytes) => {
                            tracing::warn!(
                                "{} output lagged past the ring, resyncing",
                                slot_name(id)
                            );
                            bytes
                        }
                    };
                    pos = end;
                    if !bytes.is_empty() && !send_live(&gate, &outbox, Bytes::from(bytes)).await {
                        break;
                    }
                    match rx {
                        Some(rx) => live = rx,
                        // The stream has ended; the catch-up held all of it.
                        None => break,
                    }
                }
            }
        }
    }));
}

/// The slot's cwd when it lies under `worktree_root`, else `None`. The guard
/// is dropped before the caller awaits anything.
fn slot_worktree(plans: &PlanCtx, manager: &Mutex<SlotManager>, slot: SlotId) -> Option<PathBuf> {
    let cwd = manager
        .lock()
        .unwrap()
        .list()
        .get(slot as usize)?
        .cwd
        .clone()?;
    let root = &plans.worktree_root;
    let under = |cwd: &Path, root: &Path| cwd != root && cwd.starts_with(root);
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    (under(&cwd, root) || under(&canon(&cwd), &canon(root))).then_some(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_from_before_the_run_is_not_this_runs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let now = unix_now();
        assert!(written_since(&file, now));
        assert!(
            !written_since(&file, now + 3600),
            "written an hour before the run"
        );
        assert!(!written_since(&dir.path().join("missing.jsonl"), 0));
    }

    #[test]
    fn a_saved_token_refreshes_its_own_source() {
        use crate::work::store::Source;
        assert_eq!(source_for(TokenKind::Jira), Source::Jira);
        assert_eq!(source_for(TokenKind::Bitbucket), Source::Prs);
    }

    fn outbox() -> (Outbox, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel(16);
        let (dead, _) = watch::channel(false);
        let dead = Arc::new(dead);
        (Outbox { tx, dead }, rx)
    }

    fn output(rx: &mut mpsc::Receiver<Frame>) -> Vec<Bytes> {
        let mut got = Vec::new();
        while let Ok(f) = rx.try_recv() {
            match f {
                Frame::Output { data, .. } => got.push(data),
                other => panic!("unexpected {other:?}"),
            }
        }
        got
    }

    #[test]
    fn a_cut_stream_queues_nothing_more() {
        let (outbox, mut rx) = outbox();
        let mut streams = Streams::new();
        let old = streams.cut(1);
        assert!(old.send(&outbox, Bytes::from_static(b"old")));
        // A re-attach (or detach) cuts the stream; the old task may still
        // be running, but whatever it sends now is dropped and it stops.
        let new = streams.cut(1);
        assert!(!old.send(&outbox, Bytes::from_static(b"stale")));
        assert!(new.send(&outbox, Bytes::from_static(b"new")));
        // Other slots are untouched.
        let other = streams.cut(2);
        assert!(new.send(&outbox, Bytes::from_static(b"still")));
        assert!(other.send(&outbox, Bytes::from_static(b"two")));
        assert_eq!(output(&mut rx), ["old", "new", "still", "two"]);
    }
}
