mod agent;
mod attach;
mod bug_report;
mod ctl;
mod hook;
mod mcp;
mod outer;
mod statusline;

use clap::{Parser, Subcommand};
use overseer_daemon::DaemonConfig;
use overseer_proto::paths::{log_dir, socket_path};

#[derive(Parser)]
#[command(
    name = "overseer",
    about = "Host Claude Code sessions in one window",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
    /// Continue a session in the slot that last held it. Claude Code's exit
    /// hint in a slot names this.
    #[arg(long, value_name = "SESSION_ID")]
    resume: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon that owns the sessions.
    Daemon {
        /// Stay attached to this process (what the LaunchAgent uses). The
        /// daemon never forks itself, so this is accepted for clarity.
        #[arg(long)]
        foreground: bool,
    },
    /// Talk to the daemon.
    Ctl {
        #[command(subcommand)]
        cmd: ctl::CtlCmd,
    },
    /// Mirror one slot in this terminal. Ctrl-] detaches.
    Attach { n: overseer_proto::SlotId },
    /// Relay a Claude Code hook event to the daemon (run by Claude, not by hand).
    Hook { event: String },
    /// Send a slot's status line update to the daemon and print a short line (run by Claude, not by hand).
    Statusline,
    /// Serve the lock and relay tools to a Claude session over MCP (run by Claude, not by hand).
    Mcp,
    /// Install the LaunchAgent that keeps the daemon running.
    InstallAgent {
        /// Restart a running daemon without asking.
        #[arg(long)]
        yes: bool,
        /// Keep a running daemon as it is.
        #[arg(long)]
        no_restart: bool,
    },
    /// Remove the LaunchAgent.
    UninstallAgent,
    /// Keep one session's terminal alive across daemon restarts (run by the
    /// daemon, not by hand). Reads the session's spawn spec from stdin.
    #[command(hide = true)]
    Hold {
        /// The daemon's state directory.
        #[arg(required_unless_present = "end", conflicts_with = "end")]
        state_dir: Option<std::path::PathBuf>,
        /// End the holder named by this pid file.
        #[arg(long, value_name = "PIDFILE")]
        end: Option<std::path::PathBuf>,
    },
}

/// How long `hold --end` waits for a holder to go after its final SIGTERM.
const HOLDER_GONE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// `overseer hold --end <pidfile>`: ends the session the pid file names,
/// if its holder still runs, and waits up to [`HOLDER_GONE_WAIT`] for the
/// holder to go. Nothing to end is a success, and so is a pid that now
/// belongs to another process (a stale file after a reboot). It is an
/// error when the pid file exists but cannot be read, or when the holder
/// is still there: alive, or a live process whose identity cannot be read,
/// which is never signalled. On success no pid file naming that holder is
/// left. `scripts/uninstall.sh` goes by this.
fn end_holder(path: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    use overseer_daemon::holder::{end_by_pid, holder_gone, load_pid_file};
    let pid_file =
        load_pid_file(path).with_context(|| format!("read pid file {}", path.display()))?;
    if let Some(p) = pid_file {
        end_by_pid(&p);
        let deadline = std::time::Instant::now() + HOLDER_GONE_WAIT;
        while !holder_gone(&p) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if !holder_gone(&p) {
            anyhow::bail!(
                "the holder in {} (pid {}) is still running",
                path.display(),
                p.holder
            );
        }
        // Its holder is gone, so the file is stale (as the daemon's
        // `forget_stale_pid_file` treats it): removed, unless a new holder
        // has written its own meanwhile. uninstall.sh reads a pid file left
        // after a success as a holder an older build could not end.
        if load_pid_file(path).ok().flatten().as_ref() == Some(&p) {
            if let Err(e) = std::fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_context(|| format!("remove {}", path.display()));
                }
            }
        }
    }
    Ok(())
}

fn default_command() -> Vec<String> {
    match std::env::var("OVERSEER_DEFAULT_COMMAND") {
        Ok(v) if !v.trim().is_empty() => v.split_whitespace().map(String::from).collect(),
        _ => vec!["claude".to_string()],
    }
}

fn main() {
    // Exit 2 blocks a Claude hook, and clap prints usage errors, so on the
    // hook path a parse failure is swallowed: silent, exit 0.
    let cli = if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "hook" || a == "statusline")
    {
        match Cli::try_parse() {
            Ok(cli) => cli,
            Err(_) => return,
        }
    } else {
        Cli::parse()
    };
    let command = match cli.resume {
        Some(session_id) => Some(Cmd::Ctl {
            cmd: ctl::CtlCmd::ResumeSession { session_id },
        }),
        None => cli.command,
    };
    let Some(command) = command else {
        if let Err(e) = gui() {
            eprintln!("overseer: {e:#}");
            std::process::exit(1);
        }
        return;
    };
    let result = match command {
        // No logger and no stdio: the holder outlives the daemon's pipes.
        Cmd::Hold { end: None, .. } => overseer_daemon::holder::main(),
        Cmd::Hold {
            end: Some(pid_file),
            ..
        } => end_holder(&pid_file),
        // No logger and no stderr: a hook must be silent and always exit 0.
        Cmd::Hook { event } => {
            hook::run(&event);
            return;
        }
        // As a hook: no logger, and nothing on stdout but the line.
        Cmd::Statusline => {
            statusline::run();
            return;
        }
        // No logger: stdout carries the protocol, nothing else may use it.
        Cmd::Mcp => mcp::run(),
        Cmd::InstallAgent { yes, no_restart } => {
            agent::install(agent::RestartOpts::from_flags(yes, no_restart))
        }
        Cmd::UninstallAgent => agent::uninstall(),
        Cmd::Daemon { foreground: _ } => {
            init_logging("daemon.log");
            let socket = socket_path();
            tracing::info!(
                "daemon {} starting (pid {}) on {}",
                env!("CARGO_PKG_VERSION"),
                std::process::id(),
                socket.display()
            );
            let home = overseer_daemon::config::home_from_env();
            let config = overseer_proto::paths::config_path();
            // The daemon readies an owned notes folder itself, and puts a
            // notice on the board when it cannot.
            let (settings, config_error) = overseer_daemon::Config::load(&config, &home);
            if let Some(e) = &config_error {
                tracing::warn!("config not loaded, using defaults: {e}");
            }
            let targets = overseer_proto::paths::targets_path();
            let (patterns, targets_error) =
                overseer_daemon::locks::targets::load_patterns(&targets);
            if let Some(e) = &targets_error {
                tracing::warn!("targets not loaded, using the defaults: {e}");
            }
            let files = overseer_daemon::SettingsFiles {
                targets_note: overseer_daemon::settings::targets_note(patterns.len(), &targets),
                config,
                config_error,
                targets,
                targets_error,
                security: overseer_daemon::work::store::SECURITY.to_owned(),
            };
            let result = runtime().and_then(|rt| {
                // launchd stops the job with SIGTERM (bootout, kickstart -k):
                // it takes the same path as a Shutdown request, so held
                // sessions are let go and their activity saved.
                let stop = rt.block_on(async { overseer_daemon::stop_signal() })?;
                rt.block_on(overseer_daemon::run_until(
                    DaemonConfig {
                        socket,
                        default_command: default_command(),
                        env: overseer_daemon::EnvSource::LoginShell,
                        state_dir: overseer_proto::paths::state_dir(),
                        hook_program: std::env::current_exe()?,
                        holder_program: Some(std::env::current_exe()?),
                        settings,
                        patterns,
                        files,
                    },
                    stop,
                ))
            });
            match &result {
                Ok(()) => tracing::info!("daemon stopped"),
                // M4: the daemon that was asked for is running, so this is a
                // success; a non-zero exit would make launchd respawn it.
                Err(e)
                    if e.downcast_ref::<overseer_daemon::AlreadyRunning>()
                        .is_some() =>
                {
                    tracing::info!("another daemon is already running; exiting");
                    eprintln!("overseer: another daemon is already running");
                    return;
                }
                Err(e) => tracing::error!("daemon failed: {e:#}"),
            }
            result
        }
        Cmd::Attach { n } => runtime().and_then(|rt| rt.block_on(attach::run(n))),
        // Synchronous, like install-agent: it makes its own runtimes.
        Cmd::Ctl {
            cmd: ctl::CtlCmd::Restart { yes },
        } => agent::restart(agent::RestartOpts::from_flags(yes, false)),
        Cmd::Ctl { cmd } => runtime().and_then(|rt| rt.block_on(ctl::run(cmd))),
    };
    if let Err(e) = result {
        eprintln!("overseer: {e:#}");
        std::process::exit(1);
    }
}

/// Sends tracing output to `name` in the log dir, filtered by `RUST_LOG`
/// (default `info`). Falls back to stderr if the file cannot be opened.
fn init_logging(name: &str) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let dir = log_dir();
    let file = std::fs::create_dir_all(&dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
    });
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false);
    let _ = match file {
        Ok(f) => builder.with_writer(std::sync::Mutex::new(f)).try_init(),
        Err(e) => {
            eprintln!("overseer: cannot open log in {}: {e}", dir.display());
            builder.with_writer(std::io::stderr).try_init()
        }
    };
}

/// Connects (starting the daemon if needed) and opens the window. If the
/// daemon cannot be reached, shows the error in a window (a Finder launch
/// has no terminal for stderr) and exits 1 once it is dismissed.
fn gui() -> anyhow::Result<()> {
    init_logging("gui.log");
    let rt = runtime()?;
    let client = match rt.block_on(ctl::connect()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("cannot reach the daemon: {e:#}");
            eprintln!("overseer: {e:#}");
            overseer_gui::run_startup_error(
                format!("{e:#}"),
                overseer_gui::startup_error::advice(&log_dir()),
            );
        }
    };
    overseer_gui::run_gui(std::sync::Arc::new(client), rt.handle().clone());
    Ok(())
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Runtime::new()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exit_hint_command_parses() {
        let cli = Cli::try_parse_from(["overseer", "--resume", "demo-session"]).unwrap();
        assert_eq!(cli.resume.as_deref(), Some("demo-session"));
        assert!(cli.command.is_none());
        // It is a command of its own, not a flag of another.
        assert!(Cli::try_parse_from(["overseer", "--resume", "x", "ctl", "status"]).is_err());
    }
}
