use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use overseer_daemon::locks::targets::{default_patterns, load_patterns, Pattern};
use overseer_daemon::{run, DaemonConfig};
use overseer_proto::{
    read_frame, write_frame, Activity, ActivityKind, ApprovalDecision, AskKind, AskReply, AskState,
    BashCheck, BoardView, ClaimKind, CoordView, Event, Frame, HookEvent, HookKind, ItemKind,
    LockView, Plan, PlanDecision, PlanSlot, PlanState, PlanTarget, PlanWorktree, RelayKind,
    RelayState, ReportKind, Request, Response, Sender, SlotInfo, SlotState, SourceStatus, WorkItem,
    WorkView,
};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fake-claude.sh");
const WAIT: Duration = Duration::from_secs(5);
/// Every daemon the harness starts runs its sessions through this holder.
const HOLDER: &str = env!("CARGO_BIN_EXE_overseer-test-holder");

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_socket() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ovs-{}-{n}", std::process::id()));
    // A run before this one, under the same pid, may have left the dir,
    // holder pid files and all.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("s.sock")
}

struct Daemon {
    socket: PathBuf,
    state_dir: PathBuf,
    task: JoinHandle<anyhow::Result<()>>,
    /// Leaves the held sessions running on drop, for a restart test that
    /// starts a second daemon on the same state dir.
    keep: bool,
}

async fn start_daemon() -> Daemon {
    let socket = temp_socket();
    start_daemon_at(socket).await
}

async fn start_daemon_at(socket: PathBuf) -> Daemon {
    start_daemon_with(socket, overseer_daemon::EnvSource::Inherit).await
}

async fn start_daemon_with(socket: PathBuf, env: overseer_daemon::EnvSource) -> Daemon {
    start_daemon_cfg(socket, env, offline_settings()).await
}

/// Settings that read no real work sources: Jira is off and the beads
/// folder does not exist.
fn offline_settings() -> overseer_daemon::Config {
    overseer_daemon::Config {
        beads_dir: PathBuf::from("/nonexistent/overseer-test-beads"),
        brain_dir: PathBuf::from("/nonexistent/overseer-test-brain"),
        jira_command: vec![],
        // Never a real `claude` from a test.
        reentry_haiku: false,
        user_name: "Demo".into(),
        ..overseer_daemon::Config::default()
    }
}

async fn start_daemon_cfg(
    socket: PathBuf,
    env: overseer_daemon::EnvSource,
    settings: overseer_daemon::Config,
) -> Daemon {
    start_daemon_full(socket, env, settings, default_patterns()).await
}

async fn start_daemon_full(
    socket: PathBuf,
    env: overseer_daemon::EnvSource,
    settings: overseer_daemon::Config,
    patterns: Vec<Pattern>,
) -> Daemon {
    start_daemon_holder(socket, env, settings, patterns, HOLDER.into()).await
}

/// [`start_daemon_full`], running sessions under the holder `holder`.
async fn start_daemon_holder(
    socket: PathBuf,
    env: overseer_daemon::EnvSource,
    settings: overseer_daemon::Config,
    patterns: Vec<Pattern>,
    holder: PathBuf,
) -> Daemon {
    let state_dir = socket.parent().unwrap().join("state");
    let cfg = DaemonConfig {
        socket: socket.clone(),
        default_command: vec![SCRIPT.to_string()],
        env,
        state_dir: state_dir.clone(),
        files: overseer_daemon::SettingsFiles::in_dir(&state_dir),
        hook_program: PathBuf::from("/bin/true"),
        holder_program: Some(holder),
        settings,
        patterns,
    };
    let task = tokio::spawn(run(cfg));
    for _ in 0..100 {
        if UnixStream::connect(&socket).await.is_ok() {
            return Daemon {
                socket,
                state_dir,
                task,
                keep: false,
            };
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon did not come up");
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket);
        if !self.keep {
            end_holders(&self.state_dir);
        }
    }
}

/// Ends every holder still running in `state_dir`, and its child's process
/// group, so no test leaves processes behind, even when it fails. Aborting
/// the daemon task skips its shutdown, which would otherwise end them.
fn end_holders(state_dir: &std::path::Path) {
    let Ok(dir) = std::fs::read_dir(overseer_daemon::holder::holders_dir(state_dir)) else {
        return;
    };
    let mut holders = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "pid") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(p) = serde_json::from_slice::<overseer_daemon::holder::PidFile>(&bytes) else {
            continue;
        };
        // SAFETY: plain signals to pids this test's holders wrote. The child
        // leads its own session and process group.
        unsafe {
            libc::kill(-(p.child as i32), libc::SIGKILL);
            libc::kill(p.child as i32, libc::SIGKILL);
            libc::kill(p.holder as i32, libc::SIGKILL);
        }
        holders.push((p.holder as i32, path));
    }
    // The daemon's reaper threads collect them; wait until they are gone.
    let start = std::time::Instant::now();
    while start.elapsed() < WAIT
        && holders
            .iter()
            // SAFETY: signal 0 only checks that the pid exists.
            .any(|(pid, _)| unsafe { libc::kill(*pid, 0) } == 0)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    // A killed holder leaves its pid file, which a later start in this
    // state dir would read as a holder that might still run.
    for (_, path) in holders {
        let _ = std::fs::remove_file(path);
    }
}

/// Test client. Frames are read in a dedicated task (read_frame is not
/// cancel-safe), so timeouts here only ever cancel a channel receive.
struct Client {
    w: OwnedWriteHalf,
    rx: mpsc::UnboundedReceiver<Frame>,
    backlog: VecDeque<Frame>,
    seq: u32,
}

impl Client {
    async fn connect(path: &PathBuf) -> Client {
        let (mut rd, w) = UnixStream::connect(path).await.unwrap().into_split();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(f)) = read_frame(&mut rd).await {
                if tx.send(f).is_err() {
                    break;
                }
            }
        });
        Client {
            w,
            rx,
            backlog: VecDeque::new(),
            seq: 0,
        }
    }

    async fn send(&mut self, frame: Frame) {
        write_frame(&mut self.w, &frame).await.unwrap();
    }

    /// Writes one frame of any kind with a payload the proto crate cannot build.
    async fn send_raw(&mut self, kind: u8, payload: &[u8]) {
        use tokio::io::AsyncWriteExt;
        let mut buf = ((payload.len() + 1) as u32).to_be_bytes().to_vec();
        buf.push(kind);
        buf.extend_from_slice(payload);
        self.w.write_all(&buf).await.unwrap();
    }

    async fn recv(&mut self) -> Option<Frame> {
        if let Some(f) = self.backlog.pop_front() {
            return Some(f);
        }
        timeout(WAIT, self.rx.recv()).await.expect("timed out")
    }

    async fn request(&mut self, req: Request) -> Response {
        self.seq += 1;
        let seq = self.seq;
        self.send(Frame::Request { seq, req }).await;
        self.response(seq).await
    }

    /// The reply to request `seq`. Frames before it (broadcast events,
    /// output) are kept for later, in order, so an event that happens to
    /// come first cannot be taken for the reply (#164).
    async fn response(&mut self, seq: u32) -> Response {
        let mut skipped = VecDeque::new();
        let resp = loop {
            match self.recv().await.expect("connection closed") {
                Frame::Response { seq: s, resp } if s == seq => break resp,
                other => skipped.push_back(other),
            }
        };
        // Keep unrelated frames (events, output) for later, in order.
        skipped.extend(self.backlog.drain(..));
        self.backlog = skipped;
        resp
    }

    async fn start(&mut self, id: u8) -> Response {
        self.request(Request::StartSlot {
            id,
            label: format!("t{id}"),
            cwd: PathBuf::from("/tmp"),
            command: None,
            prompt: None,
        })
        .await
    }

    async fn list(&mut self) -> Vec<SlotInfo> {
        match self.request(Request::ListSlots).await {
            Response::Slots(s) => s,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Accumulate Output for `id` until `needle` shows up.
    async fn output_until(&mut self, id: u8, needle: &str) -> String {
        let mut acc = String::new();
        loop {
            match self.recv().await.expect("connection closed") {
                Frame::Output { id: i, data } if i == id => {
                    acc.push_str(&String::from_utf8_lossy(&data));
                    if acc.contains(needle) {
                        return acc;
                    }
                }
                _ => {}
            }
        }
    }

    async fn exited_event(&mut self, id: u8) -> SlotInfo {
        loop {
            match self.recv().await.expect("connection closed") {
                Frame::Event(Event::SlotChanged(info))
                    if info.id == id && matches!(info.state, SlotState::Exited { .. }) =>
                {
                    return info
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn start_list_stop() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(1).await, Response::Ok);
    let slots = c.list().await;
    assert_eq!(slots.len(), 7);
    assert!(matches!(slots[1].state, SlotState::Running { .. }));
    assert_eq!(slots[0].state, SlotState::Empty);
    assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
    let info = c.exited_event(1).await;
    assert!(matches!(info.state, SlotState::Exited { .. }));
}

#[tokio::test]
async fn held_slot_reports_held() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(1).await, Response::Ok);
    let slots = c.list().await;
    assert!(slots[1].held, "{:?}", slots[1]);
    assert!(matches!(slots[1].state, SlotState::Running { .. }));
    assert!(!slots[0].held);
}

#[tokio::test]
async fn an_unknown_request_is_answered_and_the_connection_stays_open() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.send_raw(0, br#"{"seq":7,"req":{"type":"NoSuchRequest"}}"#)
        .await;
    assert_eq!(
        c.response(7).await,
        Response::Error {
            message: overseer_daemon::server::UNKNOWN_REQUEST.into()
        }
    );
    assert!(matches!(
        c.request(Request::ListSlots).await,
        Response::Slots(_)
    ));
}

#[tokio::test]
async fn a_frame_without_a_seq_still_closes_the_connection() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.send_raw(0, br#"{"req":{"type":"NoSuchRequest"}}"#).await;
    // A broadcast event may come first; nothing else may.
    loop {
        match c.recv().await {
            None => break,
            Some(Frame::Event(_)) => {}
            Some(other) => panic!("expected the close, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn daemon_info_reports_pid_and_start() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let Response::DaemonInfo(info) = c.request(Request::DaemonInfo).await else {
        panic!("not a DaemonInfo reply");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert_eq!(info.pid, std::process::id());
    assert_eq!(info.build, "dev");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert!((now - info.started_at).abs() <= 5, "{}", info.started_at);
}

/// A daemon whose Settings use `security` for the Jira token.
async fn start_daemon_with_security(email: &str, security: String) -> Daemon {
    let socket = temp_socket();
    let state_dir = socket.parent().unwrap().join("state");
    let mut files = overseer_daemon::SettingsFiles::in_dir(&state_dir);
    files.security = security;
    let cfg = DaemonConfig {
        socket: socket.clone(),
        default_command: vec![SCRIPT.to_string()],
        // Empty token variables hide any from the developer's shell.
        env: overseer_daemon::EnvSource::InheritWith(vec![
            ("ATLASSIAN_API_TOKEN".into(), String::new()),
            ("BITBUCKET_API_TOKEN".into(), String::new()),
        ]),
        state_dir: state_dir.clone(),
        files,
        hook_program: PathBuf::from("/bin/true"),
        holder_program: Some(HOLDER.into()),
        settings: overseer_daemon::Config {
            jira_email: email.into(),
            ..offline_settings()
        },
        patterns: default_patterns(),
    };
    let task = tokio::spawn(run(cfg));
    for _ in 0..100 {
        if UnixStream::connect(&socket).await.is_ok() {
            return Daemon {
                socket,
                state_dir,
                task,
                keep: false,
            };
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon did not come up");
}

#[tokio::test]
async fn tokens_are_saved_through_security_and_never_answered() {
    use overseer_proto::settings::TokenStatus;
    use overseer_proto::TokenKind;
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("overseer-token-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A stand-in for `security`: `-i` keeps the command it is given under
    // its service, and the read-back prints that service's token (nothing
    // before a save).
    let stub = dir.join("security");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nd='{d}'\n\
             if [ \"$1\" = -i ]; then read -r line; \
             svc=$(printf '%s' \"$line\" | sed -n 's/.* -s \\([^ ]*\\) .*/\\1/p'); \
             printf '%s\\n' \"$line\" > \"$d/$svc\"; exit 0; fi\n\
             [ -f \"$d/$3\" ] || exit 44\n\
             sed -n 's/.* -w \"\\(.*\\)\"$/\\1/p' \"$d/$3\"\n",
            d = dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let d = start_daemon_with_security("demo@example.test", stub.to_str().unwrap().into()).await;
    let mut c = Client::connect(&d.socket).await;
    let Response::Settings(v) = c.request(Request::GetSettings).await else {
        panic!("not a Settings reply");
    };
    assert_eq!(v.jira_token, TokenStatus::NotSet, "no token yet");
    assert_eq!(v.bitbucket_token, TokenStatus::NotSet);
    let resp = c
        .request(Request::SetToken {
            kind: TokenKind::Jira,
            token: "demo-token-123".into(),
        })
        .await;
    assert_eq!(resp, Response::Ok);
    let Response::Settings(v) = c.request(Request::GetSettings).await else {
        panic!("not a Settings reply");
    };
    assert_eq!(v.jira_token, TokenStatus::Keychain);
    assert_eq!(v.bitbucket_token, TokenStatus::NotSet);
    let resp = c
        .request(Request::SetToken {
            kind: TokenKind::Bitbucket,
            token: "demo-bb-456".into(),
        })
        .await;
    assert_eq!(resp, Response::Ok);
    assert!(dir.join("overseer-bitbucket").exists());
    // A settings save answers the states it knows without asking again:
    // the stub is gone, yet the reply still says both are set.
    std::fs::remove_file(&stub).unwrap();
    let resp = c
        .request(Request::SaveSettings {
            base_hash: v.file_hash.clone(),
            edits: vec![],
        })
        .await;
    let Response::Settings(v) = resp else {
        panic!("not a Settings reply: {resp:?}");
    };
    assert_eq!(v.jira_token, TokenStatus::Keychain);
    assert_eq!(v.bitbucket_token, TokenStatus::Keychain);
    let shown = format!("{v:?}");
    assert!(!shown.contains("demo-token-123") && !shown.contains("demo-bb-456"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn jira_token_needs_an_email_first() {
    // The stub would fail the test if it ran: no email means no Keychain call.
    let d = start_daemon_with_security(" ", "/nonexistent/overseer-security".into()).await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c
        .request(Request::SetToken {
            kind: overseer_proto::TokenKind::Bitbucket,
            token: "demo-token-123".into(),
        })
        .await;
    assert_eq!(
        resp,
        Response::Error {
            message: "set jira_email first".into()
        }
    );
    let Response::Settings(v) = c.request(Request::GetSettings).await else {
        panic!("not a Settings reply");
    };
    assert_eq!(v.jira_token, overseer_proto::settings::TokenStatus::NotSet);
    assert_eq!(
        v.bitbucket_token,
        overseer_proto::settings::TokenStatus::NotSet
    );
}

#[tokio::test]
async fn settings_round_trip_over_the_socket() {
    use overseer_proto::settings::{SettingEdit, SettingValue};
    let d = start_daemon().await;
    // `start_daemon_full` names `config.toml` in this temp folder.
    let config = d.state_dir.join("config.toml");
    let mut c = Client::connect(&d.socket).await;
    let Response::Settings(v) = c.request(Request::GetSettings).await else {
        panic!("not a Settings reply");
    };
    assert_eq!(v.config_path, config);
    assert_eq!(v.file_hash, "");
    assert_eq!(v.daemon.pid, std::process::id());
    let save = |base_hash: String| Request::SaveSettings {
        base_hash,
        edits: vec![SettingEdit::Set {
            key: "jql".into(),
            value: SettingValue::Text("project = DEMO".into()),
        }],
    };
    let Response::Settings(after) = c.request(save(v.file_hash.clone())).await else {
        panic!("not a Settings reply");
    };
    let jql = after.settings.iter().find(|s| s.key == "jql").unwrap();
    assert!(jql.in_file);
    assert!(jql.restart_needed);
    assert_eq!(jql.value, SettingValue::Text("project = DEMO".into()));
    assert_ne!(after.file_hash, v.file_hash);
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "jql = \"project = DEMO\"\n"
    );
    // The first view's hash is stale now.
    let Response::Error { message } = c.request(save(v.file_hash)).await else {
        panic!("a stale save was not refused");
    };
    assert_eq!(
        message,
        "config.toml changed on disk since Settings read it. Close and reopen Settings to see the new text."
    );
}

#[tokio::test]
async fn double_start_refused() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(1).await, Response::Ok);
    match c.start(1).await {
        Response::Error { message } => assert!(message.contains("S1 is already running")),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn attach_replays_then_streams() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(0).await, Response::Ok);
    sleep(Duration::from_millis(300)).await;
    assert_eq!(c.request(Request::Attach { id: 0 }).await, Response::Ok);
    // First Output after the Ok is the snapshot (the Running event may come first).
    let snapshot = loop {
        match c.recv().await.unwrap() {
            Frame::Output { id: 0, data } => break data,
            Frame::Event(_) => {}
            other => panic!("expected snapshot, got {other:?}"),
        }
    };
    assert!(String::from_utf8_lossy(&snapshot).contains("READY"));
    c.send(Frame::Input {
        id: 0,
        data: Bytes::from_static(b"hi\r"),
    })
    .await;
    c.output_until(0, "ECHO:hi").await;
}

#[tokio::test]
async fn two_clients_same_slot() {
    let d = start_daemon().await;
    let mut a = Client::connect(&d.socket).await;
    let mut b = Client::connect(&d.socket).await;
    assert_eq!(a.start(2).await, Response::Ok);
    assert_eq!(a.request(Request::Attach { id: 2 }).await, Response::Ok);
    assert_eq!(b.request(Request::Attach { id: 2 }).await, Response::Ok);
    a.output_until(2, "READY").await;
    b.output_until(2, "READY").await;

    a.send(Frame::Input {
        id: 2,
        data: Bytes::from_static(b"yo\r"),
    })
    .await;
    a.output_until(2, "ECHO:yo").await;
    b.output_until(2, "ECHO:yo").await;

    let resize = |cols, rows| Request::Resize { id: 2, cols, rows };
    assert_eq!(b.request(resize(100, 30)).await, Response::Ok);
    assert_eq!(a.request(resize(90, 25)).await, Response::Ok);
    let info = &a.list().await[2];
    assert_eq!((info.cols, info.rows), (90, 25));
    // A terminal reporting no size (a bare pty) must not shrink the slot to
    // nothing: the relay courier reads the screen at the recorded size.
    for (cols, rows) in [(0, 0), (0, 25), (90, 0)] {
        let Response::Error { message } = a.request(resize(cols, rows)).await else {
            panic!("a {cols}x{rows} resize was accepted");
        };
        assert!(message.contains("no usable size"), "{message}");
    }
    let info = &a.list().await[2];
    assert_eq!((info.cols, info.rows), (90, 25));
}

#[tokio::test]
async fn slow_client_dropped() {
    let d = start_daemon().await;
    // A raw stream with no reader task: nothing ever drains its socket.
    let mut slow = UnixStream::connect(&d.socket).await.unwrap();
    let req = |seq, req| Frame::Request { seq, req };
    write_frame(
        &mut slow,
        &req(
            1,
            Request::StartSlot {
                id: 3,
                label: "t3".into(),
                cwd: PathBuf::from("/tmp"),
                command: None,
                prompt: None,
            },
        ),
    )
    .await
    .unwrap();
    write_frame(&mut slow, &req(2, Request::Attach { id: 3 }))
        .await
        .unwrap();
    write_frame(
        &mut slow,
        &Frame::Input {
            id: 3,
            data: Bytes::from_static(b"flood\r"),
        },
    )
    .await
    .unwrap();
    // Give the flood time to overrun the socket buffer and the queue, and
    // the stream's grace for a full queue to run out.
    sleep(overseer_daemon::server::SLOW_CLIENT_GRACE + Duration::from_secs(2)).await;

    let mut other = Client::connect(&d.socket).await;
    let slots = timeout(Duration::from_secs(1), other.list())
        .await
        .expect("daemon blocked on slow client");
    assert_eq!(slots.len(), 7);

    // The slow connection was closed by the daemon: reading it now reaches
    // EOF (or a reset) after whatever was already buffered.
    let closed = timeout(WAIT, async {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 65536];
        loop {
            match slow.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "slow connection was not closed");
}

/// A client that stops reading for a moment (less than the slow-client
/// grace) is not cut off, and the output it gets once it reads again has no
/// gap: chunks the daemon's stream lost while waiting are filled from the
/// ring.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_client_gets_the_whole_stream() {
    let d = start_daemon().await;
    let mut raw = UnixStream::connect(&d.socket).await.unwrap();
    let req = |seq, req| Frame::Request { seq, req };
    let count = "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); echo $i; done; sleep 30";
    let start = Request::StartSlot {
        id: 4,
        label: "t4".into(),
        cwd: PathBuf::from("/tmp"),
        command: Some(vec!["/bin/sh".into(), "-c".into(), count.into()]),
        prompt: None,
    };
    write_frame(&mut raw, &req(1, start)).await.unwrap();
    write_frame(&mut raw, &req(2, Request::Attach { id: 4 }))
        .await
        .unwrap();
    // Read nothing while the loop runs, so the socket and the queue fill.
    sleep(overseer_daemon::server::SLOW_CLIENT_GRACE / 2).await;

    let (mut rd, _w) = raw.into_split();
    let mut text = Vec::new();
    let done = timeout(Duration::from_secs(60), async {
        while let Ok(Some(f)) = read_frame(&mut rd).await {
            if let Frame::Output { id: 4, data } = f {
                text.extend_from_slice(&data);
                let tail = &text[text.len().saturating_sub(16)..];
                let tail: Vec<u8> = tail.iter().copied().filter(|&b| b != b'\r').collect();
                if tail.ends_with(b"\n400000\n") {
                    return true;
                }
            }
        }
        false
    })
    .await
    .expect("timed out waiting for the end of the count");
    assert!(done, "connection closed before the count ended");
    let text = String::from_utf8_lossy(&text);
    // A resync (ring overrun) starts over with a reset and a snapshot.
    let text = text.rsplit("\x1bc").next().unwrap();
    let mut prev: Option<u64> = None;
    // Split on LF and drop every CR: under output pressure the macOS line
    // discipline can emit `\r\r\n` for one newline, which a terminal shows
    // the same as `\r\n`.
    for line in text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
    {
        let n: u64 = line
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {line:?}"));
        if let Some(p) = prev {
            if n != p + 1 {
                let at = text.find(&format!("\n{p}\r")).unwrap_or(0);
                let around = &text[at..(at + 40).min(text.len())];
                panic!("stream jumped from {p} to {n}: {around:?}");
            }
        }
        prev = Some(n);
    }
    assert_eq!(prev, Some(400000));
}

#[tokio::test]
async fn stale_socket_removed() {
    let socket = temp_socket();
    std::fs::write(&socket, b"not a socket").unwrap();
    let d = start_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.list().await.len(), 7);
}

#[tokio::test]
async fn second_daemon_refused() {
    let d = start_daemon().await;
    let err = run(DaemonConfig {
        socket: d.socket.clone(),
        default_command: vec![SCRIPT.to_string()],
        env: overseer_daemon::EnvSource::Inherit,
        state_dir: d.state_dir.clone(),
        files: overseer_daemon::SettingsFiles::in_dir(&d.state_dir),
        hook_program: PathBuf::from("/bin/true"),
        holder_program: Some(HOLDER.into()),
        settings: offline_settings(),
        patterns: default_patterns(),
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("daemon already running"), "{err}");
    // M4: typed, so main can exit 0 and launchd does not respawn it.
    assert!(err
        .downcast_ref::<overseer_daemon::AlreadyRunning>()
        .is_some());
}

#[tokio::test]
async fn exit_then_restart() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(4).await, Response::Ok);
    c.send(Frame::Input {
        id: 4,
        data: Bytes::from_static(b"quit\r"),
    })
    .await;
    let info = c.exited_event(4).await;
    assert!(matches!(
        info.state,
        SlotState::Exited { code: Some(3), .. }
    ));
    assert_eq!(c.start(4).await, Response::Ok);
    assert!(matches!(c.list().await[4].state, SlotState::Running { .. }));
}

#[tokio::test]
async fn bad_slot_ids_rejected() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for req in [
        Request::StopSlot { id: 7 },
        Request::Attach { id: 200 },
        Request::Detach { id: 9 },
        Request::Resize {
            id: 7,
            cols: 80,
            rows: 24,
        },
    ] {
        assert!(
            matches!(c.request(req.clone()).await, Response::Error { .. }),
            "{req:?}"
        );
    }
    assert!(matches!(c.start(7).await, Response::Error { .. }));
    // Input with a bad id is ignored and the connection survives.
    c.send(Frame::Input {
        id: 99,
        data: Bytes::from_static(b"x"),
    })
    .await;
    assert_eq!(c.list().await.len(), 7);
}

#[tokio::test]
async fn exit_event_follows_final_output() {
    // N5: by the time Exited is announced, a fresh attach sees the whole tail.
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(5).await, Response::Ok);
    c.send(Frame::Input {
        id: 5,
        data: Bytes::from_static(b"flood\r"),
    })
    .await;
    c.exited_event(5).await;
    assert_eq!(c.request(Request::Attach { id: 5 }).await, Response::Ok);
    c.output_until(5, "FLOOD-END").await;
}

#[tokio::test]
async fn shutdown_kills_and_removes_socket() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(6).await, Response::Ok);
    assert_eq!(c.request(Request::Shutdown).await, Response::Ok);
    let res = timeout(WAIT, async {
        let mut d = d;
        let r = (&mut d.task).await;
        (r, d)
    })
    .await
    .expect("run did not return");
    assert!(res.0.unwrap().is_ok());
    assert!(!res.1.socket.exists());
}

/// A program writing one short line per syscall (as `seq` does on a TTY)
/// produces a flood of tiny PTY reads. An attached client that keeps up must
/// not be dropped as slow, which needs queued chunks merged into few frames.
#[tokio::test]
async fn line_at_a_time_burst_does_not_drop_live_client() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 2,
        label: "burst".into(),
        cwd: PathBuf::from("/tmp"),
        command: Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "sleep 0.5; seq 1 200000; echo BURST-END".into(),
        ]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    assert_eq!(c.request(Request::Attach { id: 2 }).await, Response::Ok);
    let out = timeout(WAIT * 4, c.output_until(2, "BURST-END"))
        .await
        .expect("burst did not arrive");
    assert!(out.contains("199999"));
}

fn live_slots(d: &Daemon) -> Vec<u8> {
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    ledger
        .live_at_shutdown()
        .unwrap()
        .iter()
        .map(|r| r.slot)
        .collect()
}

#[tokio::test]
async fn exit_is_recorded_in_the_ledger() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(4).await, Response::Ok);
    assert_eq!(live_slots(&d), vec![4]);
    c.send(Frame::Input {
        id: 4,
        data: Bytes::from_static(b"quit\r"),
    })
    .await;
    c.exited_event(4).await;
    assert!(live_slots(&d).is_empty(), "self exit not recorded");

    // StopSlot counts too.
    assert_eq!(c.start(5).await, Response::Ok);
    assert_eq!(live_slots(&d), vec![5]);
    assert_eq!(c.request(Request::StopSlot { id: 5 }).await, Response::Ok);
    c.exited_event(5).await;
    assert!(live_slots(&d).is_empty(), "stop not recorded");
}

#[tokio::test]
async fn shutdown_does_not_record_exits() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(6).await, Response::Ok);
    assert_eq!(c.request(Request::Shutdown).await, Response::Ok);
    let mut d = d;
    timeout(WAIT, &mut d.task)
        .await
        .expect("run returned")
        .unwrap()
        .unwrap();
    // Give the exit monitor time to see the killed child.
    sleep(Duration::from_millis(500)).await;
    assert_eq!(
        live_slots(&d),
        vec![6],
        "shutdown kill was recorded as an exit"
    );
}

fn hook(slot: u8, event: HookKind) -> HookEvent {
    HookEvent {
        slot,
        event,
        session_id: None,
        tool: None,
        detail: None,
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

impl Client {
    /// The next SlotChanged for `id`, whatever it carries.
    async fn next_change(&mut self, id: u8) -> SlotInfo {
        loop {
            match self.recv().await.expect("connection closed") {
                Frame::Event(Event::SlotChanged(info)) if info.id == id => return info,
                _ => {}
            }
        }
    }

    /// The next SlotChanged for `id` whose activity is of `kind`.
    async fn next_kind(&mut self, id: u8, kind: ActivityKind) -> SlotInfo {
        loop {
            let info = self.next_change(id).await;
            if info.activity.as_ref().is_some_and(|a| a.kind == kind) {
                return info;
            }
        }
    }

    async fn hook(&mut self, ev: HookEvent) {
        assert_eq!(
            self.request(Request::Hook(Box::new(ev))).await,
            Response::Ok
        );
    }
}

fn activity_of(info: &SlotInfo) -> &Activity {
    info.activity.as_ref().expect("activity set")
}

#[tokio::test]
async fn hook_requests_change_slot_activity() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    // The start announcement carries no activity yet.
    assert_eq!(c.next_change(2).await.activity, None);

    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    let info = c.next_change(2).await;
    assert_eq!(activity_of(&info).kind, ActivityKind::Working);
    let since = activity_of(&info).since;

    let mut tool = hook(2, HookKind::PostToolUse);
    tool.tool = Some("Bash".into());
    tool.detail = Some("cargo test".into());
    c.hook(tool).await;
    let info = c.next_change(2).await;
    let a = activity_of(&info);
    assert_eq!(a.kind, ActivityKind::Working);
    assert_eq!(a.since, since);
    assert_eq!(a.now_doing.as_deref(), Some("Bash cargo test"));
    // list agrees with the event.
    assert_eq!(c.list().await[2].activity.as_ref(), Some(a));

    let mut note = hook(2, HookKind::Notification);
    note.notification = Some("needs permission".into());
    c.hook(note).await;
    let info = c.next_change(2).await;
    assert_eq!(activity_of(&info).kind, ActivityKind::NeedsYou);
    assert_eq!(
        activity_of(&info).reason.as_deref(),
        Some("needs permission")
    );

    c.hook(hook(2, HookKind::Stop)).await;
    let info = c.next_change(2).await;
    assert_eq!(activity_of(&info).kind, ActivityKind::Idle);

    // A repeat changes nothing, so the next change seen is the exit.
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    let info = c.exited_event(2).await;
    assert_eq!(info.activity, None, "exit clears activity");
    assert_eq!(c.list().await[2].activity, None);
}

/// With no OSC 7501 states the hook after a permission prompt is the
/// tool's `PostToolUse`; the key that answers the prompt ends the wait at
/// once (#230). A form waits on until its own hook.
#[tokio::test]
async fn a_key_that_answers_a_permission_prompt_ends_the_wait() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let mut note = hook(2, HookKind::Notification);
    note.notification = Some("Claude needs your permission to use Bash".into());
    note.notification_type = Some("permission_prompt".into());
    c.hook(note).await;
    c.next_kind(2, ActivityKind::NeedsYou).await;
    let input = |data: &'static [u8]| Frame::Input {
        id: 2,
        data: Bytes::from_static(data),
    };
    // Moving the choice answers nothing.
    c.send(input(b"\x1b[B")).await;
    let a = c.list().await[2].activity.clone().unwrap();
    assert_eq!(a.kind, ActivityKind::NeedsYou);
    c.send(input(b"\r")).await;
    c.next_kind(2, ActivityKind::Working).await;

    let mut form = hook(2, HookKind::Elicitation);
    form.notification = Some("demo-api asks for a token".into());
    c.hook(form).await;
    c.next_kind(2, ActivityKind::NeedsYou).await;
    c.send(input(b"\r")).await;
    let a = c.list().await[2].activity.clone().unwrap();
    assert_eq!(a.kind, ActivityKind::NeedsYou, "{a:?}");
}

/// A background subagent keeps calling tools after the main turn's `Stop`.
/// Its events say nothing about the main conversation, which is idle and
/// ready for a relay (#58).
#[tokio::test]
async fn a_subagent_tool_call_after_stop_leaves_the_slot_idle() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    assert_eq!(c.next_change(2).await.activity, None);
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    c.next_change(2).await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(
        activity_of(&c.next_change(2).await).kind,
        ActivityKind::Idle
    );
    let mut sub = hook(2, HookKind::PostToolUse);
    sub.tool = Some("Bash".into());
    sub.agent_id = Some("ag-1".into());
    c.hook(sub).await;
    // The hook is answered before list is: had it applied, list shows it.
    assert_eq!(
        activity_of(&c.list().await[2]).kind,
        ActivityKind::Idle,
        "a subagent's tool call set the main session working"
    );
}

#[tokio::test]
async fn hooks_for_slots_that_are_not_running_are_ignored() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    // Empty slot, and an id that does not exist: still Ok, nothing happens.
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    c.hook(hook(99, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.start(4).await, Response::Ok);
    assert_eq!(c.next_change(4).await.activity, None);
    c.send(Frame::Input {
        id: 4,
        data: Bytes::from_static(b"quit\r"),
    })
    .await;
    c.exited_event(4).await;
    // A late hook after the exit must not revive the slot's activity.
    c.hook(hook(4, HookKind::UserPromptSubmit)).await;
    // The next observable change is slot 5's start, not slot 4's.
    assert_eq!(c.start(5).await, Response::Ok);
    loop {
        let Frame::Event(Event::SlotChanged(info)) = c.recv().await.unwrap() else {
            continue;
        };
        assert_ne!(info.id, 3, "empty slot announced");
        assert_ne!(info.id, 4, "exited slot announced after its exit");
        if info.id == 5 {
            break;
        }
    }
    assert_eq!(c.list().await[4].activity, None);
}

/// #181: a session that reports its state over OSC 7501 is shown by those
/// states, and its hooks no longer change the kind: a `Stop` does not end a
/// turn the session still reports as working.
#[tokio::test]
async fn reported_states_drive_activity_and_hooks_only_add_detail() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let script = r#"stty raw -echo
p() { printf '\033]7501;%s\033\\' "$1"; }
p state=working; head -c1 >/dev/null
p 'state=blocked:kind=permission:msg=dHJ1c3QgdGhpcyBmb2xkZXI='; head -c1 >/dev/null
p state=idle; exec cat"#;
    let start = Request::StartSlot {
        id: 2,
        label: "t2".into(),
        cwd: PathBuf::from("/tmp"),
        command: Some(vec!["/bin/sh".into(), "-c".into(), script.into()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    c.next_kind(2, ActivityKind::Working).await;

    c.hook(hook(2, HookKind::Stop)).await;
    let mut tool = hook(2, HookKind::PostToolUse);
    tool.tool = Some("Read".into());
    c.hook(tool).await;
    let a = c.list().await[2].activity.clone().expect("activity set");
    assert_eq!(a.kind, ActivityKind::Working, "a Stop hook ended the turn");
    assert_eq!(a.now_doing.as_deref(), Some("Read"));

    let key = Frame::Input {
        id: 2,
        data: Bytes::from_static(b"x"),
    };
    c.send(key.clone()).await;
    let info = c.next_kind(2, ActivityKind::NeedsYou).await;
    assert_eq!(
        activity_of(&info).reason.as_deref(),
        Some("trust this folder")
    );
    c.send(key).await;
    c.next_kind(2, ActivityKind::Idle).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(
        c.list().await[2].activity.as_ref().map(|a| a.kind),
        Some(ActivityKind::Idle),
        "a hook changed the kind"
    );
}

/// #182: a status line update shows on the slot's info; one from another
/// run is dropped, and an exit clears it.
#[tokio::test]
async fn status_line_updates_show_on_the_slot() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    assert_eq!(c.next_change(2).await.usage, None);
    let usage = overseer_proto::Usage {
        model: Some("Opus".into()),
        context_pct: Some(42.0),
        cost_usd: Some(0.5),
        ..Default::default()
    };
    let update = |run: Option<&str>, usage: &overseer_proto::Usage| Request::StatusLine {
        slot: 2,
        run: run.map(Into::into),
        usage: Box::new(usage.clone()),
    };
    assert_eq!(
        c.request(update(Some("not-this-run"), &usage)).await,
        Response::Ok
    );
    assert_eq!(
        c.list().await[2].usage,
        None,
        "another run's update applied"
    );
    assert_eq!(c.request(update(None, &usage)).await, Response::Ok);
    assert_eq!(c.next_change(2).await.usage.as_ref(), Some(&usage));
    assert_eq!(c.list().await[2].usage.as_ref(), Some(&usage));
    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    assert_eq!(c.exited_event(2).await.usage, None, "exit keeps the usage");
}

/// The Overseer relays to `to` that ask it to save its note before
/// auto-compact, pending or not, oldest first.
fn compact_warnings(v: &LockView, to: u8) -> Vec<String> {
    let mut texts: Vec<(i64, String)> = v
        .relays
        .iter()
        .filter(|r| r.to == to && r.from == Sender::Overseer && r.text.contains("auto-compact"))
        .map(|r| (r.id, r.text.clone()))
        .collect();
    texts.sort();
    texts.into_iter().map(|(_, t)| t).collect()
}

fn context_at(slot: u8, pct: f64) -> Request {
    Request::StatusLine {
        slot,
        run: None,
        usage: Box::new(overseer_proto::Usage {
            context_pct: Some(pct),
            ..Default::default()
        }),
    }
}

/// #222: a running slot whose status line crosses `compact_warn_pct` gets
/// one note from Overseer asking it to save its session note; more updates
/// over the threshold add nothing, and a new session (a compaction) arms it
/// again.
#[tokio::test]
async fn a_slot_near_auto_compact_is_asked_once_to_save_its_note() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    c.next_change(2).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.locks().await.compact_warn_pct, 85);

    assert_eq!(c.request(context_at(2, 84.4)).await, Response::Ok);
    assert!(compact_warnings(&c.locks().await, 2).is_empty());

    assert_eq!(c.request(context_at(2, 86.2)).await, Response::Ok);
    let v = c.locks().await;
    let want = "Your context is 86% of the way to auto-compact. Update your session note \
                and report your progress now, before it compacts.";
    assert_eq!(compact_warnings(&v, 2), [want]);
    let r = v.relays.iter().find(|r| r.text == want).unwrap();
    assert_eq!(
        (r.kind.clone(), r.state),
        (RelayKind::Note, RelayState::Pending)
    );

    for pct in [86.2, 90.0, 99.0] {
        assert_eq!(c.request(context_at(2, pct)).await, Response::Ok);
    }
    assert_eq!(compact_warnings(&c.locks().await, 2).len(), 1);

    // Claude Code compacted: the new context gets its own warning.
    c.hook(HookEvent {
        start_source: Some("compact".into()),
        ..hook(2, HookKind::SessionStart)
    })
    .await;
    assert_eq!(c.request(context_at(2, 12.0)).await, Response::Ok);
    assert_eq!(compact_warnings(&c.locks().await, 2).len(), 1);
    assert_eq!(c.request(context_at(2, 91.0)).await, Response::Ok);
    let got = compact_warnings(&c.locks().await, 2);
    assert_eq!(got.len(), 2);
    assert!(
        got[1].starts_with("Your context is 91% of the way"),
        "{got:?}"
    );
    // No other slot was told.
    assert!(c
        .locks()
        .await
        .relays
        .iter()
        .all(|r| r.to == 2 || !r.text.contains("auto-compact")));
}

/// #222: the threshold is `compact_warn_pct`; under it nothing is queued,
/// and a slot that is not running is never warned.
#[tokio::test]
async fn the_compact_warning_follows_the_setting() {
    let settings = overseer_daemon::Config {
        compact_warn_pct: 70,
        ..offline_settings()
    };
    let d = start_daemon_cfg(temp_socket(), overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.locks().await.compact_warn_pct, 70);
    // Slot 3 has no session.
    assert_eq!(c.request(context_at(3, 99.0)).await, Response::Ok);
    assert_eq!(c.start(2).await, Response::Ok);
    c.next_change(2).await;
    assert_eq!(c.request(context_at(2, 69.0)).await, Response::Ok);
    assert!(compact_warnings(&c.locks().await, 2).is_empty());
    assert_eq!(c.request(context_at(2, 70.0)).await, Response::Ok);
    let v = c.locks().await;
    assert_eq!(compact_warnings(&v, 2).len(), 1);
    assert!(compact_warnings(&v, 3).is_empty());
}

/// L1: a hook from the run before a restart of the same slot is dropped; one
/// from this run, or with no run at all, is applied.
#[tokio::test]
async fn a_hook_from_an_earlier_run_is_ignored() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 2,
        label: "t2".into(),
        cwd: PathBuf::from("/tmp"),
        command: Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo \"RUN=[$OVERSEER_RUN]\"; exec cat".into(),
        ]),
        prompt: None,
    };
    let run_of = |out: &str| {
        let at = out.find("RUN=[").expect("run printed") + 5;
        out[at..at + out[at..].find(']').unwrap()].to_string()
    };
    assert_eq!(c.request(start.clone()).await, Response::Ok);
    assert_eq!(c.request(Request::Attach { id: 2 }).await, Response::Ok);
    let first = run_of(&c.output_until(2, "]").await);
    assert!(!first.is_empty());
    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    c.exited_event(2).await;
    assert_eq!(c.request(start).await, Response::Ok);
    assert_eq!(c.request(Request::Attach { id: 2 }).await, Response::Ok);
    let second = run_of(&c.output_until(2, "]").await);
    assert_ne!(first, second);

    let mut late = hook(2, HookKind::UserPromptSubmit);
    late.run = Some(first);
    c.hook(late).await;
    assert_eq!(
        c.list().await[2].activity,
        None,
        "the old run's hook applied"
    );
    let mut now = hook(2, HookKind::UserPromptSubmit);
    now.run = Some(second);
    c.hook(now).await;
    assert_eq!(
        c.list().await[2].activity.as_ref().map(|a| a.kind),
        Some(ActivityKind::Working)
    );
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(
        c.list().await[2].activity.as_ref().map(|a| a.kind),
        Some(ActivityKind::Idle),
        "a hook with no run is applied"
    );
}

#[tokio::test]
async fn session_start_with_new_id_updates_the_ledger() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(1).await, Response::Ok);
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    let id_of =
        |l: &overseer_daemon::ledger::Ledger| l.live_at_shutdown().unwrap()[0].session_id.clone();
    assert_eq!(id_of(&ledger), "", "non-claude slots start with no id");

    let mut ev = hook(1, HookKind::SessionStart);
    ev.session_id = Some("new-session-id".into());
    c.hook(ev).await;
    c.next_change(1).await; // start
    let info = c.next_change(1).await;
    assert_eq!(activity_of(&info).kind, ActivityKind::Idle);
    assert_eq!(id_of(&ledger), "new-session-id");

    // A later change is picked up too.
    let mut ev = hook(1, HookKind::SessionStart);
    ev.session_id = Some("later-id".into());
    c.hook(ev).await;
    // Already idle, so no change is announced; the next event proves the
    // hook was handled before the ledger is read.
    c.hook(hook(1, HookKind::UserPromptSubmit)).await;
    c.next_change(1).await;
    assert_eq!(id_of(&ledger), "later-id");
}

/// A script named `claude` that logs its cwd and argv, then sleeps.
fn stub_claude(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(dir).unwrap();
    let log = dir.join("calls.log");
    let bin = dir.join("claude");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\n\
             # Like claude, save the conversation for a new session id. Saved\n\
             # before the call is logged, so a test that has seen the log line\n\
             # never stops the stub between the two.\n\
             if [ \"$1\" = --session-id ] && [ -n \"$STUB_SAVES\" ]; then\n\
             mkdir -p \"$CLAUDE_CONFIG_DIR/projects/p\" && : > \"$CLAUDE_CONFIG_DIR/projects/p/$2.jsonl\"\n\
             fi\nprintf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'\nexec sleep 30\n",
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}

/// Stops the daemon through its shutdown path, so exits are not recorded.
async fn shutdown(mut d: Daemon) -> PathBuf {
    let socket = d.socket.clone();
    let mut c = Client::connect(&socket).await;
    assert_eq!(c.request(Request::Shutdown).await, Response::Ok);
    timeout(WAIT, &mut d.task)
        .await
        .expect("run returned")
        .unwrap()
        .unwrap();
    // Give the exit monitors time to see the killed children.
    sleep(Duration::from_millis(500)).await;
    socket
}

async fn wait_for_log(log: &std::path::Path, lines: usize) -> Vec<String> {
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(log) {
            if s.lines().count() >= lines {
                return s.lines().map(String::from).collect();
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("stub never logged {lines} lines");
}

fn arg_after(line: &str, flag: &str) -> Option<String> {
    let args = line.split_once('|').unwrap().1;
    let mut it = args.split(' ');
    it.find(|a| *a == flag)?;
    it.next().map(String::from)
}

/// Slots see their own Claude config folder; with `saves` the stub writes a
/// transcript for each new session, as claude does once it has a message.
fn claude_env(dir: &std::path::Path, saves: bool) -> overseer_daemon::EnvSource {
    let mut vars = vec![(
        "CLAUDE_CONFIG_DIR".to_string(),
        dir.join("cfg").to_string_lossy().into_owned(),
    )];
    if saves {
        vars.push(("STUB_SAVES".into(), "1".into()));
    }
    std::fs::create_dir_all(dir.join("cfg/projects")).unwrap();
    overseer_daemon::EnvSource::InheritWith(vars)
}

/// F6: Claude's folder-trust question comes before any hook, so the daemon
/// reads it off the screen and marks the slot Needs you; the session's own
/// `SessionStart` after the answer takes over.
#[tokio::test]
async fn the_folder_trust_question_needs_you() {
    let dir = std::env::temp_dir().join(format!("ovs-trust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let bin = dir.join("claude");
    write_script(
        &bin,
        r"printf '\033[2J\033[H\033[1mIs\033[1Cthis a project you\033[0m created or one you trust?\r\n'
exec cat",
    );
    let d = start_daemon_with(temp_socket(), claude_env(&dir, false)).await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 3,
        label: "t3".into(),
        cwd: dir.join("work"),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let info = loop {
        let info = c.next_change(3).await;
        if info.activity.is_some() {
            break info;
        }
    };
    let a = activity_of(&info);
    assert_eq!(a.kind, ActivityKind::NeedsYou);
    assert_eq!(
        a.reason.as_deref(),
        Some("Claude asks whether to trust this folder")
    );
    c.hook(hook(3, HookKind::SessionStart)).await;
    assert_eq!(
        activity_of(&c.next_change(3).await).kind,
        ActivityKind::Idle
    );
}

#[tokio::test]
async fn restart_offers_resume() {
    let dir = std::env::temp_dir().join(format!("ovs-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();

    let d = start_daemon_with(temp_socket(), claude_env(&dir, true)).await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 3,
        label: "resumer".into(),
        cwd: cwd.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let first = wait_for_log(&log, 1).await;
    let session_id = arg_after(&first[0], "--session-id").expect("fresh start has an id");
    drop(c);

    let socket = shutdown(d).await;
    let d = start_daemon_with(socket, claude_env(&dir, true)).await;
    let mut c = Client::connect(&d.socket).await;
    let info = c.list().await.remove(3);
    assert_eq!(
        info.state,
        SlotState::Resumable {
            session_id: session_id.clone(),
            at: match info.state {
                SlotState::Resumable { at, .. } => at,
                _ => 0,
            }
        }
    );
    assert_eq!(info.label, "resumer");
    assert_eq!(info.cwd.as_deref(), Some(cwd.as_path()));

    assert_eq!(c.request(Request::ResumeSlot { id: 3 }).await, Response::Ok);
    let lines = wait_for_log(&log, 2).await;
    assert_eq!(lines[1].split_once('|').unwrap().0, cwd.to_string_lossy());
    assert_eq!(
        arg_after(&lines[1], "--resume").as_deref(),
        Some(session_id.as_str())
    );
    assert!(!lines[1].contains("--session-id"), "{}", lines[1]);
    assert!(matches!(c.list().await[3].state, SlotState::Running { .. }));
    // Same ledger row, same id, live again.
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    let live = ledger.live_at_shutdown().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].session_id, session_id);
    // A second resume is refused: it is running now.
    assert!(matches!(
        c.request(Request::ResumeSlot { id: 3 }).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn a_session_is_resumed_by_id_in_the_slot_that_held_it() {
    let dir = std::env::temp_dir().join(format!("ovs-resume-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();

    let d = start_daemon_with(temp_socket(), claude_env(&dir, true)).await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 4,
        label: "by id".into(),
        cwd: cwd.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let first = wait_for_log(&log, 1).await;
    let session_id = arg_after(&first[0], "--session-id").expect("fresh start has an id");
    let resume = |s: &str| Request::ResumeSession {
        session_id: s.into(),
    };

    // Still running: refused.
    assert!(matches!(
        c.request(resume(&session_id)).await,
        Response::Error { message } if message.contains("still running in S4")
    ));
    // Not a session any slot held: refused.
    assert!(matches!(
        c.request(resume("demo-unknown-session")).await,
        Response::Error { .. }
    ));

    // Exited: started again in the same slot and folder, resuming it.
    assert_eq!(c.request(Request::StopSlot { id: 4 }).await, Response::Ok);
    c.exited_event(4).await;
    assert_eq!(
        c.request(resume(&session_id)).await,
        Response::Text {
            text: "Resumed in S4".into()
        }
    );
    let lines = wait_for_log(&log, 2).await;
    assert_eq!(lines[1].split_once('|').unwrap().0, cwd.to_string_lossy());
    assert_eq!(
        arg_after(&lines[1], "--resume").as_deref(),
        Some(session_id.as_str())
    );
    let info = c.list().await.remove(4);
    assert!(matches!(info.state, SlotState::Running { .. }));
    assert_eq!(info.label, "by id");
}

/// After a restart every resumable slot comes back in one step with its
/// label and its items; an empty slot is skipped and a slot that cannot
/// start stays resumable and is named.
#[tokio::test]
async fn resume_all_brings_back_each_resumable_slot() {
    let s = stub_sources("resume-all", false);
    let dir = s.dir.join("claude");
    let (bin, log) = stub_claude(&dir);
    let cwd = |name: &str| {
        let p = dir.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.canonicalize().unwrap()
    };
    let (keep, gone, other) = (cwd("keep"), cwd("gone"), cwd("other"));
    let path = format!(
        "{}:{}",
        s.dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = || {
        overseer_daemon::EnvSource::InheritWith(vec![
            ("PATH".into(), path.clone()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                dir.join("cfg").to_string_lossy().into_owned(),
            ),
            ("STUB_SAVES".into(), "1".into()),
        ])
    };
    std::fs::create_dir_all(dir.join("cfg/projects")).unwrap();

    let d = start_daemon_cfg(temp_socket(), env(), s.settings()).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(
        c.request(Request::ResumeAll).await,
        Response::Text {
            text: "Nothing to resume.".into()
        }
    );
    for (id, label, cwd) in [
        (1, "demo-a", &keep),
        (2, "demo-b", &gone),
        (3, "demo-c", &other),
    ] {
        let start = Request::StartSlot {
            id,
            label: label.into(),
            cwd: cwd.clone(),
            command: Some(vec![bin.to_string_lossy().into_owned()]),
            prompt: None,
        };
        assert_eq!(c.request(start).await, Response::Ok);
    }
    wait_for_log(&log, 3).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    drop(c);

    let socket = shutdown(d).await;
    std::fs::remove_dir_all(&gone).unwrap();
    let d = start_daemon_cfg(socket, env(), s.settings()).await;
    let mut c = Client::connect(&d.socket).await;
    let slots = c.list().await;
    assert_eq!(slots[0].state, SlotState::Empty);
    for slot in &slots[1..=3] {
        assert!(
            matches!(slot.state, SlotState::Resumable { .. }),
            "{slot:?}"
        );
    }

    let text = match c.request(Request::ResumeAll).await {
        Response::Text { text } => text,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "S1: resumed".to_string(),
            format!(
                "S2: not resumed: working directory {} does not exist or is not a directory",
                gone.display()
            ),
            "S3: resumed".to_string(),
        ]
    );
    let lines = wait_for_log(&log, 5).await;
    assert!(
        lines[3..].iter().all(|l| l.contains("--resume")),
        "{lines:?}"
    );
    let slots = c.list().await;
    assert_eq!(slots[0].state, SlotState::Empty);
    assert!(matches!(slots[1].state, SlotState::Running { .. }));
    assert_eq!(slots[1].label, "demo-a");
    assert!(matches!(slots[2].state, SlotState::Resumable { .. }));
    assert_eq!(slots[2].label, "demo-b");
    assert!(matches!(slots[3].state, SlotState::Running { .. }));
    assert_eq!(slots[3].label, "demo-c");
    // S1 still owns its item.
    assert_eq!(item(&c.refresh().await, "DEMO-12").owner, Some(1));
}

#[tokio::test]
async fn non_claude_slot_is_not_resumable() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    drop(c);
    let socket = shutdown(d).await;
    let d = start_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.list().await[2].state,
        SlotState::Exited { code: None, .. }
    ));
    assert!(matches!(
        c.request(Request::ResumeSlot { id: 2 }).await,
        Response::Error { .. }
    ));
    assert!(live_slots(&d).is_empty(), "row marked exited");
}

#[tokio::test]
async fn exited_slot_is_not_resumable() {
    let dir = std::env::temp_dir().join(format!("ovs-exited-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, _log) = stub_claude(&dir);
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 1,
        label: "x".into(),
        cwd: PathBuf::from("/tmp"),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
    c.exited_event(1).await;
    drop(c);
    let socket = shutdown(d).await;
    let d = start_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.list().await[1].state, SlotState::Empty);
    assert!(matches!(
        c.request(Request::ResumeSlot { id: 1 }).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn start_and_stop_on_a_resumable_slot() {
    let dir = std::env::temp_dir().join(format!("ovs-offer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let cmd = Some(vec![bin.to_string_lossy().into_owned()]);
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [0u8, 1] {
        let start = Request::StartSlot {
            id,
            label: format!("s{id}"),
            cwd: PathBuf::from("/tmp"),
            command: cmd.clone(),
            prompt: None,
        };
        assert_eq!(c.request(start).await, Response::Ok);
    }
    wait_for_log(&log, 2).await;
    drop(c);
    let socket = shutdown(d).await;
    let d = start_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    let slots = c.list().await;
    assert!(matches!(slots[0].state, SlotState::Resumable { .. }));
    assert!(matches!(slots[1].state, SlotState::Resumable { .. }));

    // Stop declines the offer.
    assert_eq!(c.request(Request::StopSlot { id: 0 }).await, Response::Ok);
    assert_eq!(c.list().await[0].state, SlotState::Empty);
    // Start goes fresh, with a new session id and no --resume.
    let start = Request::StartSlot {
        id: 1,
        label: "s1".into(),
        cwd: PathBuf::from("/tmp"),
        command: cmd,
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let lines = wait_for_log(&log, 3).await;
    assert!(lines[2].contains("--session-id"), "{}", lines[2]);
    assert!(!lines[2].contains("--resume"), "{}", lines[2]);
    assert!(matches!(c.list().await[1].state, SlotState::Running { .. }));
    // Only the running one is live in the ledger; the declined one is gone.
    assert_eq!(live_slots(&d), vec![1]);
}

/// The last argv element of a stub log line.
fn last_arg(line: &str) -> String {
    line.split_once('|')
        .unwrap()
        .1
        .rsplit(' ')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn start_with_prompt_reaches_the_command() {
    let dir = std::env::temp_dir().join(format!("ovs-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 2,
        label: "p".into(),
        cwd: dir.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        // One word: the stub joins argv with spaces.
        prompt: Some("hello".into()),
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let lines = wait_for_log(&log, 1).await;
    assert_eq!(last_arg(&lines[0]), "hello");
}

#[tokio::test]
async fn s0_started_fresh_gets_the_kickoff_last() {
    let dir = std::env::temp_dir().join(format!("ovs-kick-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 0,
        label: String::new(),
        cwd: dir.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let lines = wait_for_log(&log, 1).await;
    // Check the whole tail of the kickoff, not one word.
    assert!(
        lines[0].ends_with("propose a plan with propose_plan."),
        "{}",
        lines[0]
    );
    assert!(
        lines[0].contains("Run the start-of-day round:"),
        "{}",
        lines[0]
    );
    // The coordinator role, not the worker role, was written for S0.
    let role = std::fs::read_to_string(d.state_dir.join("slots/S0/role.md")).unwrap();
    assert!(role.contains("bd ready --json"), "{role}");
    assert!(!role.contains("You are S0 of an Overseer team"), "{role}");
}

/// How many argv elements of a stub log line equal `arg`.
fn count_arg(line: &str, arg: &str) -> usize {
    line.split_once('|')
        .unwrap()
        .1
        .split(' ')
        .filter(|a| *a == arg)
        .count()
}

/// Starts `id` with `command`, stops it, then starts it again with the
/// command `list` reports, as the GUI's Restart and Start dialog do. Returns
/// the second argv line and the slot info after the second start.
async fn restart_with_listed_command(
    c: &mut Client,
    log: &std::path::Path,
    id: u8,
    command: Vec<String>,
    cwd: &std::path::Path,
) -> (String, SlotInfo) {
    let start = |command| Request::StartSlot {
        id,
        label: "again".into(),
        cwd: cwd.to_path_buf(),
        command: Some(command),
        prompt: None,
    };
    assert_eq!(c.request(start(command.clone())).await, Response::Ok);
    wait_for_log(log, 1).await;
    assert_eq!(c.list().await[id as usize].command, Some(command.clone()));
    assert_eq!(c.request(Request::StopSlot { id }).await, Response::Ok);
    c.exited_event(id).await;
    let listed = c.list().await[id as usize]
        .command
        .clone()
        .expect("exited slot keeps its command");
    assert_eq!(listed, command, "exited slot reports the base command");
    assert_eq!(c.request(start(listed)).await, Response::Ok);
    let lines = wait_for_log(log, 2).await;
    let info = c.list().await.remove(id as usize);
    (lines[1].clone(), info)
}

#[tokio::test]
async fn restart_with_listed_command_does_not_double_the_flags() {
    let dir = std::env::temp_dir().join(format!("ovs-again-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let base = vec![bin.to_string_lossy().into_owned()];
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let (line, info) = restart_with_listed_command(&mut c, &log, 2, base.clone(), &dir).await;
    for flag in ["--session-id", "--name", "--settings", "--mcp-config"] {
        assert_eq!(count_arg(&line, flag), 1, "{flag} in {line}");
    }
    assert_eq!(info.command, Some(base.clone()));
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    let live = ledger.live_at_shutdown().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].command, base, "ledger keeps the base command");
}

#[tokio::test]
async fn s0_restart_with_listed_command_gets_one_kickoff() {
    let dir = std::env::temp_dir().join(format!("ovs-again0-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let base = vec![bin.to_string_lossy().into_owned()];
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let (line, info) = restart_with_listed_command(&mut c, &log, 0, base.clone(), &dir).await;
    let kickoff = overseer_daemon::launch::kickoff_prompt(&d.state_dir).unwrap();
    assert!(line.ends_with(&format!(" -- {kickoff}")), "{line}");
    assert_eq!(count_arg(&line, "--"), 1, "{line}");
    assert_eq!(line.matches(kickoff.as_str()).count(), 1, "{line}");
    for flag in ["--session-id", "--name", "--settings", "--mcp-config"] {
        assert_eq!(count_arg(&line, flag), 1, "{flag} in {line}");
    }
    assert_eq!(info.command, Some(base.clone()));
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    assert_eq!(ledger.live_at_shutdown().unwrap()[0].command, base);
}

#[tokio::test]
async fn resume_without_a_saved_conversation_starts_fresh_under_the_same_id() {
    let dir = std::env::temp_dir().join(format!("ovs-unsaved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (bin, log) = stub_claude(&dir);
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();

    // Started and never used: claude saved nothing for this session.
    let d = start_daemon_with(temp_socket(), claude_env(&dir, false)).await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 1,
        label: "unused".into(),
        cwd: cwd.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let first = wait_for_log(&log, 1).await;
    let session_id = arg_after(&first[0], "--session-id").expect("fresh start has an id");
    drop(c);

    let socket = shutdown(d).await;
    let d = start_daemon_with(socket, claude_env(&dir, false)).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.list().await[1].state,
        SlotState::Resumable { .. }
    ));
    assert_eq!(c.request(Request::ResumeSlot { id: 1 }).await, Response::Ok);
    let lines = wait_for_log(&log, 2).await;
    assert!(!lines[1].contains("--resume"), "{}", lines[1]);
    assert_eq!(
        arg_after(&lines[1], "--session-id").as_deref(),
        Some(session_id.as_str())
    );
    assert!(matches!(c.list().await[1].state, SlotState::Running { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Work items ----

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// Stub `bd` and Jira commands in a fresh folder, plus a beads folder and a
/// 2ndBrain folder with one ticket folder. Each stub logs `cwd|argv`.
struct Sources {
    dir: PathBuf,
    beads_dir: PathBuf,
    bd_log: PathBuf,
    jira_log: PathBuf,
}

fn write_script(path: &std::path::Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// With `hang`, both stubs sleep instead of answering.
fn stub_sources(name: &str, hang: bool) -> Sources {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ovs-work-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    let beads_dir = dir.join("beads");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&beads_dir).unwrap();
    std::fs::create_dir_all(dir.join("brain/Sprints/sprint-1/DEMO-12-widget")).unwrap();
    std::fs::create_dir_all(dir.join("brain/Sprints/sprint-1/DEMO-400")).unwrap();
    let beads_dir = beads_dir.canonicalize().unwrap();
    let bd_log = dir.join("bd.log");
    let jira_log = dir.join("jira.log");
    let log = |l: &PathBuf| {
        format!(
            "printf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> '{}'\n",
            l.display()
        )
    };
    let (bd_body, jira_body) = if hang {
        let hang = format!(
            "echo $$ >> '{}'\nexec sleep 10\n",
            dir.join("pids").display()
        );
        (hang.clone(), hang)
    } else {
        (
            format!(
                "{}if [ \"$1\" = list ]; then cat '{FIXTURES}/bd-list.json'; fi\n",
                log(&bd_log)
            ),
            format!("{}cat '{FIXTURES}/acli-search.json'\n", log(&jira_log)),
        )
    };
    write_script(&bin.join("bd"), &bd_body);
    write_script(&bin.join("jira-stub"), &jira_body);
    Sources {
        dir,
        beads_dir,
        bd_log,
        jira_log,
    }
}

impl Sources {
    fn settings(&self) -> overseer_daemon::Config {
        overseer_daemon::Config {
            beads_dir: self.beads_dir.clone(),
            brain_dir: self.dir.join("brain"),
            jira_command: vec![
                self.dir
                    .join("bin/jira-stub")
                    .to_string_lossy()
                    .into_owned(),
                "--jql".into(),
                "{jql}".into(),
            ],
            jql: "project = DEMO".into(),
            ticket_pattern: r"DEMO-\d+".into(),
            // Never a real `claude` from a test.
            reentry_haiku: false,
            user_name: "Demo".into(),
            ..overseer_daemon::Config::default()
        }
    }

    /// `bd` is found on PATH, like the real one.
    fn env(&self) -> overseer_daemon::EnvSource {
        let path = format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        overseer_daemon::EnvSource::InheritWith(vec![("PATH".into(), path)])
    }

    async fn daemon(&self) -> Daemon {
        start_daemon_cfg(temp_socket(), self.env(), self.settings()).await
    }
}

impl Drop for Sources {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Client {
    async fn refresh(&mut self) -> WorkView {
        match self.request(Request::RefreshWorkItems).await {
            Response::Work(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn work(&mut self) -> WorkView {
        match self.request(Request::ListWorkItems).await {
            Response::Work(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn assign(&mut self, key: &str, slot: u8, confirm: bool, move_owner: bool) -> Response {
        self.request(Request::Assign {
            key: key.into(),
            slot,
            confirm,
            move_owner,
        })
        .await
    }
}

fn item<'a>(v: &'a WorkView, key: &str) -> &'a WorkItem {
    v.items
        .iter()
        .find(|i| i.key == key)
        .unwrap_or_else(|| panic!("no {key} in {:?}", v.items))
}

fn source<'a>(v: &'a WorkView, name: &str) -> &'a SourceStatus {
    v.sources
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no {name} source in {:?}", v.sources))
}

#[tokio::test]
async fn work_items_load_from_stub_sources() {
    let s = stub_sources("load", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.refresh().await;
    let keys: Vec<_> = v.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(
        keys,
        ["DEMO-12", "ov-1", "ov-2", "DEMO-40", "DEMO-7", "DEMO-30", "ov-4", "ov-3"]
    );
    assert_eq!(item(&v, "DEMO-12").kind, ItemKind::Ticket);
    assert_eq!(item(&v, "DEMO-12").title, "Widget wiring");
    assert_eq!(item(&v, "ov-2").parent.as_deref(), Some("DEMO-12"));
    assert!(v.items.iter().all(|i| i.in_list && i.owner.is_none()));
    // The ticket folder is found; DEMO-400 is not DEMO-40's.
    assert_eq!(
        item(&v, "DEMO-12").folder.as_deref(),
        Some(
            s.dir
                .join("brain/Sprints/sprint-1/DEMO-12-widget")
                .as_path()
        )
    );
    assert_eq!(item(&v, "DEMO-40").folder, None);
    let beads = source(&v, "beads");
    assert!(
        beads.ok && beads.count == 4 && beads.at.is_some(),
        "{beads:?}"
    );
    let jira = source(&v, "jira");
    assert!(jira.ok && jira.count == 3 && jira.at.is_some(), "{jira:?}");
    // bd runs in the beads folder; the jql reaches the Jira command.
    let bd = wait_for_log(&s.bd_log, 1).await;
    assert_eq!(
        bd[0],
        format!("{}|list --json --limit 0", s.beads_dir.display())
    );
    let jira = wait_for_log(&s.jira_log, 1).await;
    assert!(jira[0].ends_with("|--jql project = DEMO"), "{}", jira[0]);
    // The list is cached: ListWorkItems answers with the same view.
    assert_eq!(c.work().await.items, v.items);
}

#[tokio::test]
async fn get_item_detail_is_answered() {
    let s = stub_sources("detail", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    match c
        .request(Request::GetItemDetail {
            key: "DEMO-999".into(),
            refresh: false,
        })
        .await
    {
        Response::Error { message } => assert!(message.contains("DEMO-999"), "{message}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn assign_then_second_slot_is_refused() {
    let s = stub_sources("refuse", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    // Clients hear about it.
    loop {
        if let Frame::Event(Event::WorkChanged(v)) = c.recv().await.unwrap() {
            if item(&v, "DEMO-12").owner == Some(1) {
                break;
            }
        }
    }
    assert_eq!(
        c.assign("DEMO-12", 2, false, false).await,
        Response::Error {
            message: "DEMO-12 is owned by S1".into()
        }
    );
    // Asking again for the owner is fine and changes nothing.
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    assert_eq!(item(&c.work().await, "DEMO-12").owner, Some(1));
    assert!(matches!(
        c.assign("DEMO-999", 1, false, false).await,
        Response::Error { .. }
    ));
    assert!(matches!(
        c.assign("DEMO-40", 9, false, false).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn move_releases_old_owner_and_adds_a_notice() {
    let s = stub_sources("move", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-40", 1, false, false).await, Response::Ok);
    assert_eq!(c.assign("DEMO-40", 2, false, true).await, Response::Ok);
    let v = c.work().await;
    assert_eq!(item(&v, "DEMO-40").owner, Some(2));
    let for_s1: Vec<_> = v.notices.iter().filter(|n| n.slot == 1).collect();
    assert_eq!(for_s1.len(), 1, "{:?}", v.notices);
    assert_eq!(for_s1[0].text, "DEMO-40 was moved to S2");
    // Clearing the notices empties S1's list only.
    assert_eq!(
        c.request(Request::ClearNotices { slot: 1 }).await,
        Response::Ok
    );
    assert!(c.work().await.notices.iter().all(|n| n.slot != 1));
    // Release frees it.
    assert_eq!(
        c.request(Request::Release {
            key: "DEMO-40".into()
        })
        .await,
        Response::Ok
    );
    assert_eq!(item(&c.work().await, "DEMO-40").owner, None);
}

#[tokio::test]
async fn a_fresh_start_clears_the_slots_notices() {
    let s = stub_sources("fresh-notices", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-40", 1, false, false).await, Response::Ok);
    assert_eq!(c.assign("DEMO-40", 2, false, true).await, Response::Ok);
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    assert_eq!(c.assign("DEMO-12", 3, false, true).await, Response::Ok);
    let v = c.work().await;
    assert!(v.notices.iter().any(|n| n.slot == 1), "{:?}", v.notices);
    assert!(v.notices.iter().any(|n| n.slot == 2), "{:?}", v.notices);
    // A new session on S1 takes its notices away; S2 keeps its own.
    assert_eq!(c.start(1).await, Response::Ok);
    let v = c.work().await;
    assert!(v.notices.iter().all(|n| n.slot != 1), "{:?}", v.notices);
    assert!(v.notices.iter().any(|n| n.slot == 2), "{:?}", v.notices);
    // Clients hear about it: before the start, a view with S2's notice
    // also had S1's.
    loop {
        if let Frame::Event(Event::WorkChanged(v)) = c.recv().await.unwrap() {
            if v.notices.iter().any(|n| n.slot == 2) && v.notices.iter().all(|n| n.slot != 1) {
                break;
            }
        }
    }
}

#[tokio::test]
async fn warn_needs_confirm_then_assigns() {
    let s = stub_sources("warn", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    assert_eq!(
        c.assign("ov-1", 2, false, false).await,
        Response::NeedsConfirm {
            message: "This bead is under DEMO-12, owned by S1. Assign to S2 anyway?".into()
        }
    );
    assert_eq!(item(&c.work().await, "ov-1").owner, None);
    assert_eq!(c.assign("ov-1", 2, true, false).await, Response::Ok);
    let v = c.work().await;
    assert_eq!(item(&v, "ov-1").owner, Some(2));
    assert_eq!(item(&v, "DEMO-12").owner, Some(1));
    assert!(
        v.notices
            .iter()
            .any(|n| n.slot == 1 && n.text.contains("ov-1")),
        "{:?}",
        v.notices
    );
}

/// Waits for a line ending with `suffix` in a stub's log.
async fn wait_for_line(log: &std::path::Path, suffix: &str) -> String {
    for _ in 0..100 {
        if let Ok(s) = std::fs::read_to_string(log) {
            if let Some(l) = s.lines().find(|l| l.ends_with(suffix)) {
                return l.to_string();
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "no line ending {suffix:?} in {:?}",
        std::fs::read_to_string(log)
    );
}

#[tokio::test]
async fn bead_assign_labels_through_bd() {
    let s = stub_sources("label", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    let line = wait_for_line(&s.bd_log, "|update ov-3 --add-label overseer:S2").await;
    assert_eq!(
        line,
        format!(
            "{}|update ov-3 --add-label overseer:S2",
            s.beads_dir.display()
        )
    );
    // A move swaps the label.
    assert_eq!(c.assign("ov-3", 4, false, true).await, Response::Ok);
    wait_for_line(
        &s.bd_log,
        "|update ov-3 --add-label overseer:S4 --remove-label overseer:S2",
    )
    .await;
    assert_eq!(
        c.request(Request::Release { key: "ov-3".into() }).await,
        Response::Ok
    );
    wait_for_line(&s.bd_log, "|update ov-3 --remove-label overseer:S4").await;
    // A ticket is never labelled.
    assert_eq!(c.assign("DEMO-40", 1, false, false).await, Response::Ok);
    sleep(Duration::from_millis(300)).await;
    let all = std::fs::read_to_string(&s.bd_log).unwrap();
    assert!(!all.contains("DEMO-40"), "{all}");
}

/// A bd stub at `bin/<name>` that logs `cwd|OVERSEER_COMMIT|args` and
/// answers `list` (its first argument after `--sandbox`).
fn configured_bd(s: &Sources, name: &str) -> String {
    let path = s.dir.join("bin").join(name);
    write_script(
        &path,
        &format!(
            "printf '%s|%s|%s\\n' \"$(pwd -P)\" \"$OVERSEER_COMMIT\" \"$*\" >> '{}'\n\
             if [ \"$2\" = list ]; then cat '{FIXTURES}/bd-list.json'; fi\n",
            s.bd_log.display()
        ),
    );
    std::fs::remove_file(s.dir.join("bin/bd")).unwrap();
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn work_store_runs_the_configured_bd_command() {
    let s = stub_sources("bdcmd", false);
    let bd = configured_bd(&s, "bd-alt");
    let settings = overseer_daemon::Config {
        bd_command: vec![bd, "--sandbox".into()],
        ..s.settings()
    };
    let d = start_daemon_cfg(temp_socket(), s.env(), settings).await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(
        item(&c.work().await, "ov-3").owner,
        None,
        "listed through bd-alt"
    );
    wait_for_line(&s.bd_log, "||--sandbox list --json --limit 0").await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    wait_for_line(&s.bd_log, "||--sandbox update ov-3 --add-label overseer:S2").await;
}

#[tokio::test]
async fn label_writes_go_through_the_brain_when_the_writer_is_on() {
    let s = stub_sources("bdbrain", false);
    let bd = configured_bd(&s, "bd-alt");
    // The beads live in the vault, as on the home Mac.
    let brain = s.beads_dir.clone();
    let settings = overseer_daemon::Config {
        brain_writer: true,
        brain_dir: brain.clone(),
        current_session: s.dir.join("home/.claude/CURRENT_SESSION.md"),
        backup_mins: 0,
        bd_command: vec![bd, "--sandbox".into()],
        ..s.settings()
    };
    let d = start_daemon_cfg(temp_socket(), s.env(), settings).await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    // OVERSEER_COMMIT=1 is set only by the writer's bd runner.
    let line = wait_for_line(
        &s.bd_log,
        "|1|--sandbox update ov-3 --add-label overseer:S2",
    )
    .await;
    assert_eq!(
        line,
        format!(
            "{}|1|--sandbox update ov-3 --add-label overseer:S2",
            s.beads_dir.display()
        )
    );
}

#[tokio::test]
async fn bead_label_failure_becomes_a_notice() {
    let s = stub_sources("label-fail", false);
    write_script(
        &s.dir.join("bin/bd"),
        &format!(
            "if [ \"$1\" = list ]; then cat '{FIXTURES}/bd-list.json'; exit 0; fi\n\
             echo 'database is locked' >&2; exit 1\n"
        ),
    );
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    loop {
        if let Frame::Event(Event::WorkChanged(v)) = c.recv().await.unwrap() {
            if let Some(n) = v.notices.iter().find(|n| n.slot == 2) {
                assert!(
                    n.text.starts_with("could not label ov-3 in beads: ")
                        && n.text.contains("database is locked"),
                    "{n:?}"
                );
                break;
            }
        }
    }
    // The assignment stands.
    assert_eq!(item(&c.work().await, "ov-3").owner, Some(2));
}

#[tokio::test]
async fn assignments_survive_restart_before_any_refresh() {
    let s = stub_sources("restart", false);
    let socket = temp_socket();
    let d = start_daemon_cfg(socket, s.env(), s.settings()).await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 3, false, false).await, Response::Ok);
    drop(c);
    let socket = shutdown(d).await;

    // Now both sources hang, so nothing is read before the list is asked for.
    let hung = stub_sources("restart-hung", true);
    let d = start_daemon_cfg(socket, hung.env(), hung.settings()).await;
    let mut c = Client::connect(&d.socket).await;
    let v = timeout(Duration::from_secs(1), c.work())
        .await
        .expect("list answered while sources hang");
    let it = item(&v, "DEMO-12");
    assert_eq!(it.owner, Some(3));
    assert!(!it.in_list);
}

#[tokio::test]
async fn missing_jira_program_reports_status_and_beads_still_load() {
    let s = stub_sources("nojira", false);
    let mut settings = s.settings();
    settings.jira_command = vec!["no-such-jira-xyz".into(), "{jql}".into()];
    let d = start_daemon_cfg(temp_socket(), s.env(), settings).await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.refresh().await;
    let jira = source(&v, "jira");
    assert!(!jira.ok, "{jira:?}");
    assert_eq!(
        jira.message.as_deref(),
        Some("no-such-jira-xyz not found: set jira_site")
    );
    let beads = source(&v, "beads");
    assert!(beads.ok && beads.count == 4, "{beads:?}");
    // Beads still group under ticket nodes made from their own keys.
    assert_eq!(item(&v, "ov-1").parent.as_deref(), Some("DEMO-12"));
    assert_eq!(item(&v, "DEMO-12").status, "unknown");
}

#[tokio::test]
async fn bad_settings_are_reported_not_fatal() {
    let s = stub_sources("badcfg", false);
    let mut settings = s.settings();
    settings.jira_command = vec![];
    settings.ticket_pattern = "[DEMO".into();
    settings.beads_dir = s.dir.join("no-such-beads");
    let d = start_daemon_cfg(temp_socket(), s.env(), settings).await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.refresh().await;
    let jira = source(&v, "jira");
    assert!(!jira.ok);
    assert!(
        jira.message
            .as_deref()
            .unwrap_or("")
            .contains("jira_command"),
        "{jira:?}"
    );
    let beads = source(&v, "beads");
    assert!(!beads.ok);
    let msg = beads.message.as_deref().unwrap_or("");
    assert!(
        msg.contains("no-such-beads") && msg.contains("not found"),
        "{msg}"
    );
    assert!(msg.contains("bad ticket_pattern"), "{msg}");
    // Still serving.
    assert_eq!(c.list().await.len(), 7);

    // A bad pattern alone: beads load, ungrouped.
    let mut settings = s.settings();
    settings.ticket_pattern = "[DEMO".into();
    let d2 = start_daemon_cfg(temp_socket(), s.env(), settings).await;
    let mut c = Client::connect(&d2.socket).await;
    let v = c.refresh().await;
    assert!(source(&v, "beads").ok);
    assert!(v
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Bead)
        .all(|i| i.parent.is_none()));
    drop(d);
}

#[tokio::test]
async fn malformed_bead_list_lands_in_the_status() {
    let s = stub_sources("badbd", false);
    write_script(&s.dir.join("bin/bd"), "echo '[{\"title\":\"no id\"}]'\n");
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.refresh().await;
    let beads = source(&v, "beads");
    assert!(!beads.ok);
    assert!(
        beads
            .message
            .as_deref()
            .unwrap_or("")
            .contains("without an id"),
        "{beads:?}"
    );
    assert!(source(&v, "jira").ok);
}

#[tokio::test]
async fn hanging_source_does_not_block_list_slots() {
    let s = stub_sources("hang", true);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    // A refresh is in flight (the poll at start, and this one).
    c.seq += 1;
    let seq = c.seq;
    c.send(Frame::Request {
        seq,
        req: Request::RefreshWorkItems,
    })
    .await;
    sleep(Duration::from_millis(100)).await;
    let slots = timeout(Duration::from_secs(1), c.list())
        .await
        .expect("ListSlots answered within 1 s");
    assert_eq!(slots.len(), 7);
    timeout(Duration::from_secs(1), c.work())
        .await
        .expect("ListWorkItems answered within 1 s");
    let mut other = Client::connect(&d.socket).await;
    timeout(Duration::from_secs(1), other.list())
        .await
        .expect("another client is answered too");
}

/// Several clients race for the same item, round after round on a
/// multi-thread runtime; each round exactly one may win. A decision and its
/// write that were not under one lock would let two through now and then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_assigns_one_wins() {
    const CLIENTS: u8 = 4;
    const ROUNDS: usize = 10;
    const KEYS: [&str; 5] = ["DEMO-12", "DEMO-40", "DEMO-7", "DEMO-30", "ov-3"];
    let s = stub_sources("race", false);
    let d = s.daemon().await;
    Client::connect(&d.socket).await.refresh().await;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(CLIENTS as usize));
    let mut tasks = Vec::new();
    for slot in 1..=CLIENTS {
        let mut c = Client::connect(&d.socket).await;
        let barrier = barrier.clone();
        // No asserts in here: a panicking client would leave the others
        // waiting at the barrier. Everything is checked after the join.
        tasks.push(tokio::spawn(async move {
            let mut got = Vec::new();
            for _ in 0..ROUNDS {
                for key in KEYS {
                    barrier.wait().await;
                    let r = c.assign(key, slot, false, false).await;
                    barrier.wait().await;
                    // The winner frees it for the next round.
                    if r == Response::Ok {
                        c.request(Request::Release { key: key.into() }).await;
                    }
                    got.push(r);
                }
            }
            got
        }));
    }
    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    for round in 0..ROUNDS * KEYS.len() {
        let key = KEYS[round % KEYS.len()];
        let here: Vec<_> = results.iter().map(|r| &r[round]).collect();
        let wins = here.iter().filter(|r| ***r == Response::Ok).count();
        assert_eq!(wins, 1, "contest {round} ({key}): {here:?}");
        for r in here.iter().filter(|r| ***r != Response::Ok) {
            assert!(
                matches!(r, Response::Error { message }
                    if message.starts_with(&format!("{key} is owned by S"))),
                "{key}: {r:?}"
            );
        }
    }
}

/// True while `pid` runs (a zombie counts as gone).
fn alive(pid: &str) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

#[tokio::test]
async fn shutdown_stops_hung_sources_and_requested_refreshes() {
    let s = stub_sources("hang-stop", true);
    let pids = s.dir.join("pids");
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    // A requested refresh queues behind the hung polls.
    c.seq += 1;
    let seq = c.seq;
    c.send(Frame::Request {
        seq,
        req: Request::RefreshWorkItems,
    })
    .await;
    wait_for_log(&pids, 2).await;
    drop(c);
    shutdown(d).await;
    // Had the refresh outlived the daemon it would start new stubs now.
    sleep(Duration::from_millis(500)).await;
    let all = std::fs::read_to_string(&pids).unwrap();
    let running: Vec<_> = all.lines().filter(|p| alive(p)).collect();
    assert!(running.is_empty(), "still running: {running:?} of {all:?}");
}

#[tokio::test]
async fn kickoff_request_returns_text() {
    let s = stub_sources("kickoff", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    // Nothing assigned yet.
    assert_eq!(
        c.request(Request::Kickoff { slot: 3 }).await,
        Response::Error {
            message: "S3 owns no work items".into()
        }
    );
    assert_eq!(c.assign("DEMO-12", 3, false, false).await, Response::Ok);
    let text = match c.request(Request::Kickoff { slot: 3 }).await {
        Response::Text { text } => text,
        other => panic!("unexpected {other:?}"),
    };
    assert!(text.starts_with("You are S3."), "{text}");
    assert!(
        text.contains("- DEMO-12 (") && text.contains("): Widget wiring"),
        "{text}"
    );
    assert!(text.contains("DEMO-12-widget"), "{text}");
    // The template is written for Demo to edit.
    assert!(d.state_dir.join("roles/assignment.md").is_file());
}

/// `bd list` stops at 50 rows unless asked for all of them.
#[tokio::test]
async fn bead_list_asks_for_every_row() {
    let s = stub_sources("limit", false);
    write_script(
        &s.dir.join("bin/bd"),
        &format!(
            "if [ \"$*\" = 'list --json --limit 0' ]; then cat '{FIXTURES}/bd-list.json'; exit 0; fi\n\
             echo \"want --limit 0, got: $*\" >&2; exit 1\n"
        ),
    );
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.refresh().await;
    let beads = source(&v, "beads");
    assert!(beads.ok && beads.count == 4, "{beads:?}");
}

#[tokio::test]
async fn kickoff_for_an_invalid_slot_is_refused() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(
        c.request(Request::Kickoff { slot: 9 }).await,
        Response::Error {
            message: "invalid slot id 9".into()
        }
    );
}

#[tokio::test]
async fn bead_kickoff_names_its_tickets_folder() {
    let s = stub_sources("kickoff-bead", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-1", 4, false, false).await, Response::Ok);
    let text = match c.request(Request::Kickoff { slot: 4 }).await {
        Response::Text { text } => text,
        other => panic!("unexpected {other:?}"),
    };
    let folder = s.dir.join("brain/Sprints/sprint-1/DEMO-12-widget");
    assert!(
        text.contains(&format!(
            "Ticket folders in the notes folder: {}",
            folder.display()
        )),
        "{text}"
    );
}

/// Moving a bead whose ticket a third slot owns asks first, like a fresh
/// assign, and tells both the ticket's owner and the old owner.
#[tokio::test]
async fn moving_a_bead_under_an_owned_ticket_needs_confirm() {
    let s = stub_sources("move-warn", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    assert_eq!(c.assign("ov-1", 2, true, false).await, Response::Ok);
    assert_eq!(
        c.assign("ov-1", 3, false, true).await,
        Response::NeedsConfirm {
            message: "This bead is under DEMO-12, owned by S1. Assign to S3 anyway?".into()
        }
    );
    assert_eq!(item(&c.work().await, "ov-1").owner, Some(2));
    assert_eq!(c.assign("ov-1", 3, true, true).await, Response::Ok);
    let v = c.work().await;
    assert_eq!(item(&v, "ov-1").owner, Some(3));
    let texts: Vec<_> = v
        .notices
        .iter()
        .map(|n| (n.slot, n.text.as_str()))
        .collect();
    assert!(
        texts.contains(&(1, "S3 took ov-1, which overlaps your work")),
        "{texts:?}"
    );
    assert!(texts.contains(&(2, "ov-1 was moved to S3")), "{texts:?}");
    wait_for_line(
        &s.bd_log,
        "|update ov-1 --add-label overseer:S3 --remove-label overseer:S2",
    )
    .await;
}

/// A release right before a shutdown still reaches `bd`, even when `bd` is
/// slow, as long as it finishes within the drain time.
#[tokio::test]
async fn shutdown_waits_for_queued_labels() {
    let s = stub_sources("drain", false);
    write_script(
        &s.dir.join("bin/bd"),
        &format!(
            "if [ \"$1\" = list ]; then cat '{FIXTURES}/bd-list.json'; exit 0; fi\n\
             sleep 1\nprintf '%s\\n' \"$*\" >> '{}'\n",
            s.bd_log.display()
        ),
    );
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    assert_eq!(
        c.request(Request::Release { key: "ov-3".into() }).await,
        Response::Ok
    );
    drop(c);
    shutdown(d).await;
    let log = std::fs::read_to_string(&s.bd_log).unwrap_or_default();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        [
            "update ov-3 --add-label overseer:S2",
            "update ov-3 --remove-label overseer:S2"
        ],
        "{log}"
    );
}

/// A `bd` that hangs holds shutdown up for the drain time only.
#[tokio::test]
async fn shutdown_gives_up_on_a_hung_label() {
    let s = stub_sources("drain-hung", false);
    write_script(
        &s.dir.join("bin/bd"),
        &format!(
            "if [ \"$1\" = list ]; then cat '{FIXTURES}/bd-list.json'; exit 0; fi\n\
             echo $$ >> '{}'\nexec sleep 30\n",
            s.dir.join("pids").display()
        ),
    );
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    wait_for_log(&s.dir.join("pids"), 1).await;
    drop(c);
    let started = std::time::Instant::now();
    shutdown(d).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(6), "shutdown took {took:?}");
    let pids = std::fs::read_to_string(s.dir.join("pids")).unwrap();
    let running: Vec<_> = pids.lines().filter(|p| alive(p)).collect();
    assert!(running.is_empty(), "still running: {running:?}");
}

// ---- Locks ----

/// The test patterns (plus the defaults): writes that need no lookups.
const LOCK_TARGETS: &str = r#"
[[pattern]]
name = "demo deploy"
command = '^demo-deploy\s+(?P<app>\S+)'
target = "deploy:demo/{app}"

[[pattern]]
name = "demo push"
command = '^demo-push\b'
target = "repo:demo-api:main"
"#;

fn lock_patterns() -> Vec<Pattern> {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ovs-targets-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("targets.toml");
    std::fs::write(&path, LOCK_TARGETS).unwrap();
    let (patterns, err) = load_patterns(&path);
    assert!(err.is_none(), "{err:?}");
    let _ = std::fs::remove_dir_all(&dir);
    patterns
}

async fn lock_daemon() -> Daemon {
    lock_daemon_at(temp_socket()).await
}

async fn lock_daemon_at(socket: PathBuf) -> Daemon {
    start_daemon_full(
        socket,
        overseer_daemon::EnvSource::Inherit,
        offline_settings(),
        lock_patterns(),
    )
    .await
}

fn bash(slot: u8, tool_use_id: &str, command: &str) -> Request {
    Request::CheckBash(BashCheck {
        slot,
        session_id: None,
        tool_use_id: Some(tool_use_id.into()),
        command: command.into(),
        cwd: Some(PathBuf::from("/tmp")),
        env: vec![("ARGOCD_SERVER".into(), "uat".into())],
    })
}

fn post_tool_use(slot: u8, tool_use_id: &str) -> HookEvent {
    HookEvent {
        tool: Some("Bash".into()),
        tool_use_id: Some(tool_use_id.into()),
        ..hook(slot, HookKind::PostToolUse)
    }
}

fn claim_target(slot: u8, target: &str, item: Option<&str>) -> Request {
    Request::ClaimTarget {
        slot,
        target: target.into(),
        reason: None,
        item: item.map(String::from),
    }
}

/// `(target, slot, kind)` of every claim, by target.
fn holds(v: &LockView) -> Vec<(String, u8, ClaimKind)> {
    v.claims
        .iter()
        .map(|c| (c.target.clone(), c.slot, c.kind))
        .collect()
}

/// `(target, slot)` of every wait, in queue order.
fn queued(v: &LockView) -> Vec<(String, u8)> {
    v.waits.iter().map(|w| (w.target.clone(), w.slot)).collect()
}

fn pending(v: &LockView) -> Vec<(u8, String)> {
    v.relays
        .iter()
        .filter(|r| r.state == RelayState::Pending)
        .map(|r| (r.to, r.text.clone()))
        .collect()
}

fn t(s: &str) -> String {
    s.to_string()
}

impl Client {
    /// The deny reason, if any.
    async fn check(&mut self, slot: u8, tool_use_id: &str, command: &str) -> Option<String> {
        match self.request(bash(slot, tool_use_id, command)).await {
            Response::Verdict { deny, .. } => deny,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn locks(&mut self) -> LockView {
        match self.request(Request::ListLocks).await {
            Response::Locks(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Polls the lock view until `done` holds.
    async fn locks_until(&mut self, done: impl Fn(&LockView) -> bool) -> LockView {
        for _ in 0..250 {
            let v = self.locks().await;
            if done(&v) {
                return v;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("locks never matched: {:?}", self.locks().await);
    }
}

#[tokio::test]
async fn check_bash_claims_a_free_target_and_post_tool_use_releases_it() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("deploy:demo/api"), 1, ClaimKind::Command)]);
    // Clients hear about it.
    loop {
        if let Frame::Event(Event::LocksChanged(v)) = c.recv().await.unwrap() {
            if !v.claims.is_empty() {
                break;
            }
        }
    }
    // Another command's PostToolUse leaves it; its own releases it.
    c.hook(post_tool_use(1, "tu-other")).await;
    assert_eq!(c.locks().await.claims.len(), 1);
    c.hook(post_tool_use(1, "tu-1")).await;
    assert!(c.locks().await.claims.is_empty());
}

#[tokio::test]
async fn check_bash_denies_a_held_target_and_queues() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let target = "repo:demo-api:main";
    assert_eq!(
        c.request(claim_target(1, target, Some("DEMO-33"))).await,
        Response::Text {
            text: t("You hold repo:demo-api:main.")
        }
    );
    assert_eq!(
        c.request(claim_target(1, target, None)).await,
        Response::Text {
            text: t("You already hold repo:demo-api:main.")
        }
    );
    let since = c.locks().await.claims[0].since;
    let at = overseer_daemon::locks::local_hhmm(since);
    let deny = c.check(2, "tu-1", "demo-push").await;
    assert_eq!(
        deny,
        Some(format!("Overseer: repo:demo-api:main is held by S1 since {at} for DEMO-33. You are in its queue and Overseer will tell you here when you hold it. Do not run this again until then."))
    );
    let v = c.locks().await;
    assert_eq!(queued(&v), [(t(target), 2)]);
    assert_eq!(holds(&v), [(t(target), 1, ClaimKind::Claim)]);
    // A claim behind it is told its place.
    assert_eq!(
        c.request(claim_target(3, target, None)).await,
        Response::Queued {
            message: format!("repo:demo-api:main is held by S1 since {at} for DEMO-33. You are number 2 in the queue; Overseer will tell you here when you hold it.")
        }
    );
    // Bad requests are refused.
    assert!(matches!(
        c.request(claim_target(1, "nonsense", None)).await,
        Response::Error { .. }
    ));
    assert!(matches!(
        c.request(claim_target(9, target, None)).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn compound_command_with_one_held_target_claims_nothing() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.request(claim_target(1, "deploy:demo/a", None)).await,
        Response::Text { .. }
    ));
    let deny = c
        .check(2, "tu-1", "demo-deploy b && demo-deploy a")
        .await
        .expect("denied");
    assert!(deny.contains("deploy:demo/a is held by S1"), "{deny}");
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("deploy:demo/a"), 1, ClaimKind::Claim)]);
    assert_eq!(queued(&v), [(t("deploy:demo/a"), 2)]);
}

#[tokio::test]
async fn unmatched_command_is_allowed_without_records() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for cmd in [
        "git status; ls -la",
        "argocd app get demo-api",
        "git push --dry-run",
    ] {
        assert_eq!(c.check(1, "tu-1", cmd).await, None, "{cmd}");
    }
    let v = c.locks().await;
    assert!(v.claims.is_empty() && v.waits.is_empty() && v.relays.is_empty());
}

#[tokio::test]
async fn release_grants_the_waiter_and_queues_a_relay() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    assert!(c.check(2, "tu-2", "demo-deploy api").await.is_some());
    c.hook(post_tool_use(1, "tu-1")).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("deploy:demo/api"), 2, ClaimKind::Grant)]);
    assert!(v.waits.is_empty());
    assert_eq!(
        pending(&v),
        [(2, t("S1 has released deploy:demo/api. You now hold it."))]
    );
    // The grant is used by S2's next matching command, then released.
    assert_eq!(c.check(2, "tu-3", "demo-deploy api").await, None);
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("deploy:demo/api"), 2, ClaimKind::Command)]);
    c.hook(post_tool_use(2, "tu-3")).await;
    assert!(c.locks().await.claims.is_empty());

    // An explicit release hands on too.
    c.request(claim_target(1, "custom:z", None)).await;
    c.request(claim_target(3, "custom:z", None)).await;
    assert_eq!(
        c.request(Request::ReleaseTarget {
            slot: 1,
            target: t("custom:z")
        })
        .await,
        Response::Text {
            text: t("Released custom:z. S3 holds it now.")
        }
    );
    assert_eq!(
        holds(&c.locks().await),
        [(t("custom:z"), 3, ClaimKind::Claim)]
    );
    // Demo was shown S1 holding it; S3 holds it now, so nothing goes.
    assert_eq!(
        c.request(Request::ForceRelease {
            target: t("custom:z"),
            holder: Some(1),
        })
        .await,
        Response::Error {
            message: t("custom:z is now held by S3; nothing released.")
        }
    );
    assert_eq!(
        holds(&c.locks().await),
        [(t("custom:z"), 3, ClaimKind::Claim)]
    );
    assert_eq!(
        c.request(Request::ForceRelease {
            target: t("custom:z"),
            holder: Some(3),
        })
        .await,
        Response::Text {
            text: t("Released custom:z.")
        }
    );
    assert_eq!(
        c.request(Request::ForceRelease {
            target: t("custom:z"),
            holder: None,
        })
        .await,
        Response::Error {
            message: t("custom:z is not held")
        }
    );
}

#[tokio::test]
async fn pin_survives_post_tool_use_and_unpin_releases_it() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let app = "argo:uat/demo-api";
    let pin = "argocd app set demo-api --revision abc123";
    assert_eq!(c.check(1, "tu-1", pin).await, None);
    c.hook(post_tool_use(1, "tu-1")).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(app), 1, ClaimKind::Pin)]);
    assert_eq!(v.claims[0].pin_revision.as_deref(), Some("abc123"));
    // A sync by its holder keeps the pin.
    assert_eq!(c.check(1, "tu-2", "argocd app sync demo-api").await, None);
    c.hook(post_tool_use(1, "tu-2")).await;
    assert_eq!(holds(&c.locks().await), [(t(app), 1, ClaimKind::Pin)]);
    // Anyone else waits.
    assert!(c
        .check(2, "tu-3", "argocd app sync demo-api")
        .await
        .is_some());
    // Setting it back to main ends the pin once that command is done.
    let unpin = "argocd app set demo-api --revision main";
    assert_eq!(c.check(1, "tu-4", unpin).await, None);
    assert_eq!(holds(&c.locks().await), [(t(app), 1, ClaimKind::Command)]);
    c.hook(post_tool_use(1, "tu-4")).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(app), 2, ClaimKind::Grant)]);
    assert_eq!(
        pending(&v),
        [(
            2,
            t("S1 has released argo:uat/demo-api (back on main). You now hold it.")
        )]
    );
}

#[tokio::test]
async fn granted_pin_survives_post_tool_use_and_stop() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let app = "argo:uat/demo-api";
    let unpin = "argocd app set demo-api --revision main";
    assert_eq!(
        c.check(1, "tu-1", "argocd app set demo-api --revision abc123")
            .await,
        None
    );
    c.hook(post_tool_use(1, "tu-1")).await;
    let pin = "argocd app set demo-api --revision def456";
    assert!(c.check(2, "tu-2", pin).await.is_some());
    assert_eq!(c.check(1, "tu-3", unpin).await, None);
    c.hook(post_tool_use(1, "tu-3")).await;
    assert_eq!(holds(&c.locks().await), [(t(app), 2, ClaimKind::Grant)]);

    // The granted slot reruns its pin: the grant becomes that pin.
    assert_eq!(c.check(2, "tu-4", pin).await, None);
    c.hook(post_tool_use(2, "tu-4")).await;
    c.hook(hook(2, HookKind::Stop)).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(app), 2, ClaimKind::Pin)]);
    assert_eq!(v.claims[0].pin_revision.as_deref(), Some("def456"));

    // An unpin ends it and hands it on.
    assert!(c
        .check(3, "tu-5", "argocd app sync demo-api")
        .await
        .is_some());
    assert_eq!(c.check(2, "tu-6", unpin).await, None);
    c.hook(post_tool_use(2, "tu-6")).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(app), 3, ClaimKind::Grant)]);
    assert!(pending(&v).contains(&(
        3,
        t("S2 has released argo:uat/demo-api (back on main). You now hold it.")
    )));
}

#[tokio::test]
async fn held_claim_that_pins_records_the_revision_and_stays_a_claim() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let app = "argo:uat/demo-api";
    c.request(claim_target(1, app, None)).await;
    let pin = "argocd app set demo-api --revision abc123";
    assert_eq!(c.check(1, "tu-1", pin).await, None);
    c.hook(post_tool_use(1, "tu-1")).await;
    c.hook(hook(1, HookKind::Stop)).await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(app), 1, ClaimKind::Claim)]);
    assert_eq!(v.claims[0].pin_revision.as_deref(), Some("abc123"));
}

#[tokio::test]
async fn stop_releases_command_claims() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    c.request(claim_target(1, "custom:kept", None)).await;
    c.hook(hook(1, HookKind::Stop)).await;
    assert_eq!(
        holds(&c.locks().await),
        [(t("custom:kept"), 1, ClaimKind::Claim)]
    );
}

#[tokio::test]
async fn holder_exit_hands_on_and_waiter_exit_leaves_the_queue() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [1, 2, 3] {
        assert_eq!(c.start(id).await, Response::Ok);
    }
    let (cmd, app) = ("deploy:demo/api", "argo:uat/demo-api");
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    let pin = "argocd app set demo-api --revision abc123";
    assert_eq!(c.check(1, "tu-2", pin).await, None);
    c.hook(post_tool_use(1, "tu-2")).await;
    let both = "demo-deploy api && argocd app sync demo-api";
    assert!(c.check(2, "tu-3", both).await.is_some());
    assert!(c.check(3, "tu-4", "demo-deploy api").await.is_some());
    assert_eq!(
        queued(&c.locks().await),
        [(t(cmd), 2), (t(app), 2), (t(cmd), 3)]
    );

    assert_eq!(c.request(Request::StopSlot { id: 3 }).await, Response::Ok);
    let v = c.locks_until(|v| v.waiting_on(3).is_empty()).await;
    assert_eq!(queued(&v), [(t(cmd), 2), (t(app), 2)]);
    assert_eq!(
        holds(&v),
        [(t(app), 1, ClaimKind::Pin), (t(cmd), 1, ClaimKind::Command)]
    );

    assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
    let v = c
        .locks_until(|v| v.claims.iter().any(|c| c.slot == 2))
        .await;
    assert_eq!(
        holds(&v),
        [(t(app), 1, ClaimKind::Pin), (t(cmd), 2, ClaimKind::Grant)]
    );
    assert_eq!(queued(&v), [(t(app), 2)]);
    assert!(v.waiting_on(3).is_empty());
    assert_eq!(
        pending(&v),
        [(2, t("S1 has released deploy:demo/api. You now hold it."))]
    );
}

#[tokio::test]
async fn releasing_a_work_item_releases_its_claims() {
    let s = stub_sources("lockitem", false);
    let d = start_daemon_full(temp_socket(), s.env(), s.settings(), lock_patterns()).await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("DEMO-12", 1, false, false).await, Response::Ok);
    // S1 owns one item, so its claims are for it.
    c.request(claim_target(1, "custom:x", None)).await;
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    c.request(claim_target(2, "custom:x", None)).await;
    let v = c.locks().await;
    assert!(
        v.claims
            .iter()
            .all(|c| c.item.as_deref() == Some("DEMO-12")),
        "{v:?}"
    );
    assert_eq!(
        c.request(Request::Release { key: t("DEMO-12") }).await,
        Response::Ok
    );
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("custom:x"), 2, ClaimKind::Claim)]);
    assert_eq!(
        pending(&v),
        [(2, t("S1 has released custom:x. You now hold it."))]
    );

    // A move takes the item's claims away from the old owner.
    assert_eq!(c.assign("DEMO-40", 3, false, false).await, Response::Ok);
    c.request(claim_target(3, "custom:y", Some("DEMO-40")))
        .await;
    assert_eq!(c.assign("DEMO-40", 4, false, true).await, Response::Ok);
    let v = c.locks().await;
    assert!(v.claims.iter().all(|c| c.target != "custom:y"), "{v:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_claims_one_wins() {
    let d = lock_daemon().await;
    let mut a = Client::connect(&d.socket).await;
    let mut b = Client::connect(&d.socket).await;
    let (ra, rb) = tokio::join!(
        a.request(claim_target(1, "custom:race", None)),
        b.request(claim_target(2, "custom:race", None)),
    );
    let mut got = [ra, rb];
    got.sort_by_key(|r| matches!(r, Response::Queued { .. }));
    assert!(matches!(&got[0], Response::Text { text } if text == "You hold custom:race."));
    assert!(matches!(&got[1], Response::Queued { .. }), "{got:?}");
    let v = a.locks().await;
    assert_eq!(v.claims.len(), 1);
    assert_eq!(v.waits.len(), 1);
    assert_ne!(v.claims[0].slot, v.waits[0].slot);
}

#[tokio::test]
async fn locks_survive_restart() {
    let stub = box_stub("locks-restart");
    let socket = temp_socket();
    let start = |socket| start_daemon_full(socket, stub.env(), offline_settings(), lock_patterns());
    let d = start(socket).await;
    let mut c = Client::connect(&d.socket).await;
    // The shutdown kills S1's session; that exit must not drop its claim,
    // its wait or its pending relay, since S1 can be resumed.
    c.start_stub(1, &stub).await;
    c.hook(hook(1, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    c.request(claim_target(2, "custom:a", Some("DEMO-12")))
        .await;
    c.request(claim_target(1, "custom:a", None)).await;
    c.request(claim_target(1, "custom:b", None)).await;
    c.request(claim_target(4, "custom:b", None)).await;
    c.request(Request::ReleaseTarget {
        slot: 1,
        target: t("custom:b"),
    })
    .await;
    assert_eq!(c.relay(None, 1, "hello").await, queued_for(1));
    let before = c.locks().await;
    assert_eq!(before.claims.len(), 3);
    assert_eq!(before.waits.len(), 1);
    assert_eq!(pending(&before).len(), 2);
    drop(c);
    let socket = shutdown(d).await;
    let d = start(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.list().await[1].state,
        SlotState::Resumable { .. }
    ));
    let after = c.locks().await;
    assert_eq!(after.claims, before.claims);
    assert_eq!(after.waits, before.waits);
    // S4 never ran, so the handoff relay to it is dropped at the restart.
    assert_eq!(
        relay_states(&after),
        [
            (1, t("hello"), RelayState::Pending),
            (
                4,
                t("S1 has released custom:b. You now hold it."),
                RelayState::Dropped
            ),
        ]
    );
}

#[tokio::test]
async fn slow_resolution_allows_and_records_nothing() {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("ovs-slowgit-{}-{n}", std::process::id()));
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ran = dir.join("ran");
    let git = bin.join("git");
    write_script(
        &git,
        &format!(
            "[ \"$1\" = --warm ] && exit 0\n: > '{}'\nexec sleep 5\n",
            ran.display()
        ),
    );
    // macOS can hold the first exec of a new executable for over a second
    // while it assesses it, which would eat the whole resolution window and
    // get the stub killed before it writes `ran`. Pay that cost here.
    let warm = std::process::Command::new(&git).arg("--warm").status();
    assert!(warm.unwrap().success());
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = overseer_daemon::EnvSource::InheritWith(vec![("PATH".into(), path)]);
    let d = start_daemon_full(temp_socket(), env, offline_settings(), lock_patterns()).await;
    let mut c = Client::connect(&d.socket).await;
    let start = std::time::Instant::now();
    assert_eq!(c.check(1, "tu-1", "git push").await, None);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "took {took:?}");
    assert!(ran.exists(), "the stub git was never asked");
    let v = c.locks().await;
    assert!(v.claims.is_empty() && v.waits.is_empty(), "{v:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

impl Client {
    async fn relay(&mut self, from: Option<u8>, to: u8, text: &str) -> Response {
        self.request(Request::SendRelay {
            from,
            to,
            text: text.into(),
        })
        .await
    }
}

fn queued_for(slot: u8) -> Response {
    Response::Text {
        text: format!("Queued for S{slot}. It will be typed in when S{slot} is idle."),
    }
}

/// Marks every pending relay to `to` delivered, as the courier will.
fn deliver_all(d: &Daemon, to: u8, v: &LockView) {
    let ledger = overseer_daemon::ledger::Ledger::open(&d.state_dir.join("overseer.db")).unwrap();
    let ids: Vec<i64> = v
        .relays
        .iter()
        .filter(|r| r.to == to && r.state == RelayState::Pending)
        .map(|r| r.id)
        .collect();
    ledger.mark_relays_delivered(&ids, 100).unwrap();
}

fn is_error(r: &Response, text: &str) -> bool {
    matches!(r, Response::Error { message } if message == text)
}

#[tokio::test]
async fn jonathan_and_s0_can_send_to_anyone() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [2, 3] {
        assert_eq!(c.start(id).await, Response::Ok);
    }
    assert_eq!(c.relay(None, 3, "hello").await, queued_for(3));
    assert_eq!(c.relay(Some(0), 2, "status?").await, queued_for(2));
    let v = c.locks().await;
    let mine: Vec<_> = v
        .relays
        .iter()
        .map(|r| (r.from, r.to, r.text.as_str()))
        .collect();
    assert!(mine.contains(&(Sender::You, 3, "hello")), "{mine:?}");
    assert!(
        mine.contains(&(Sender::Slot { slot: 0 }, 2, "status?")),
        "{mine:?}"
    );
    assert!(is_error(
        &c.relay(None, 3, "  ").await,
        "the message is empty"
    ));
    assert!(matches!(
        c.relay(None, 3, &"x".repeat(4001)).await,
        Response::Error { .. }
    ));
    assert!(matches!(
        c.relay(None, 99, "hi").await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn worker_answers_s0_and_keeps_one_message_waiting() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [0, 2] {
        assert_eq!(c.start(id).await, Response::Ok);
    }
    assert_eq!(c.relay(Some(0), 2, "status?").await, queued_for(2));
    let v = c.locks().await;
    deliver_all(&d, 2, &v);
    assert_eq!(c.relay(Some(2), 0, "on it").await, queued_for(0));
    let v = c.locks().await;
    let answer = v.relays.iter().find(|r| r.text == "on it").unwrap();
    // The answer is still waiting for S0, so a second message is refused.
    assert!(is_error(
        &c.relay(Some(2), 0, "and another").await,
        &format!(
            "S2 already has a message waiting for S0 (relay {}). Wait until it is \
             typed in, or drop it with drop_relay and send one message.",
            answer.id
        )
    ));
    deliver_all(&d, 0, &v);
    assert_eq!(c.relay(Some(2), 0, "and another").await, queued_for(0));
}

#[tokio::test]
async fn worker_can_start_a_message_to_s0() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [0, 2] {
        assert_eq!(c.start(id).await, Response::Ok);
    }
    assert_eq!(
        c.relay(Some(2), 0, "please resend #191").await,
        queued_for(0)
    );
    let v = c.locks().await;
    let r = v
        .relays
        .iter()
        .find(|r| r.text == "please resend #191")
        .unwrap();
    assert_eq!((r.to, r.state), (0, RelayState::Pending));
}

#[tokio::test]
async fn worker_cannot_start_a_conversation() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    for id in [0, 1, 2] {
        assert_eq!(c.start(id).await, Response::Ok);
    }
    assert!(is_error(
        &c.relay(Some(2), 1, "hi").await,
        "S2 can message S1 only to answer a message from S1. Workers may \
         message S0 at any time."
    ));
    assert!(is_error(
        &c.relay(Some(2), 2, "hi").await,
        "you cannot message yourself"
    ));
    // A relay from Demo is not a message from S1 to answer.
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    let v = c.locks().await;
    deliver_all(&d, 2, &v);
    assert!(matches!(
        c.relay(Some(2), 1, "hi").await,
        Response::Error { .. }
    ));
    assert!(c
        .locks()
        .await
        .relays
        .iter()
        .all(|r| r.from != Sender::Slot { slot: 2 }));
}

#[tokio::test]
async fn move_notice_queues_a_relay() {
    let s = stub_sources("move-relay", false);
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.start(1).await, Response::Ok);
    assert_eq!(c.assign("DEMO-40", 1, false, false).await, Response::Ok);
    assert_eq!(c.assign("DEMO-40", 2, false, true).await, Response::Ok);
    let v = c.locks_until(|v| !pending(v).is_empty()).await;
    assert_eq!(
        pending(&v),
        vec![(1, "DEMO-40 was moved to S2".to_string())]
    );
    assert_eq!(v.relays[0].from, Sender::Overseer);
    // S2 has no session, so its notice is dropped, never delivered later.
    assert_eq!(c.assign("DEMO-40", 3, false, true).await, Response::Ok);
    let v = c.locks_until(|v| v.relays.len() == 2).await;
    assert_eq!(
        relay_states(&v)[0],
        (2, t("DEMO-40 was moved to S3"), RelayState::Dropped)
    );
}

#[tokio::test]
async fn label_failure_queues_no_relay() {
    let s = stub_sources("label-fail-relay", false);
    write_script(
        &s.dir.join("bin/bd"),
        &format!(
            "if [ \"$1\" = list ]; then cat '{FIXTURES}/bd-list.json'; exit 0; fi\n\
             echo 'database is locked' >&2; exit 1\n"
        ),
    );
    let d = s.daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    assert_eq!(c.assign("ov-3", 2, false, false).await, Response::Ok);
    for _ in 0..250 {
        if c.work().await.notices.iter().any(|n| n.slot == 2) {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(c.work().await.notices.iter().any(|n| n.slot == 2));
    assert!(c.locks().await.relays.is_empty());
}

// ---- Courier ----

/// A stub `claude` for the courier: it draws Claude Code's input box (empty,
/// or holding the text in `box_file`), redraws on SIGUSR1, and logs every
/// byte it reads from the PTY to `reads`.
struct BoxStub {
    dir: PathBuf,
    bin: PathBuf,
    reads: PathBuf,
    box_file: PathBuf,
    draws: PathBuf,
}

fn box_stub(name: &str) -> BoxStub {
    box_stub_with(name, true)
}

/// `box_stub`, turning bracketed paste on only when `brackets` is set.
fn box_stub_with(name: &str, brackets: bool) -> BoxStub {
    let dir = std::env::temp_dir().join(format!("ovs-courier-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("work")).unwrap();
    let stub = BoxStub {
        bin: dir.join("claude"),
        reads: dir.join("reads.log"),
        box_file: dir.join("box.txt"),
        draws: dir.join("draws.log"),
        dir,
    };
    write_script(
        &stub.bin,
        &format!(
            r#"if [ "$1" = --session-id ] && [ -n "$STUB_SAVES" ]; then
  mkdir -p "$CLAUDE_CONFIG_DIR/projects/p" && : > "$CLAUDE_CONFIG_DIR/projects/p/$2.jsonl"
fi
stty raw -echo
exec 3<&0
cat <&3 >> '{reads}' &
reader=$!
draw() {{
  cols=$(stty size | cut -d' ' -f2)
  rule=$(awk -v n="$cols" 'BEGIN {{ for (i = 0; i < n; i++) printf "\342\224\200" }}')
  b=$(cat '{boxf}' 2>/dev/null)
  if [ "$b" = @dialog ]; then
    printf '\033[2J\033[H{mode}Bash command\r\n  kubectl apply -f demo-api.yaml\r\nDo you want to proceed?\r\n\342\235\257 1. Yes\r\n  2. No\r\n'
    echo drawn >> '{draws}'
    return
  fi
  if [ "$b" = @working ]; then
    printf '\033[2J\033[H{mode}\342\234\273 Churning\342\200\246 (4s \302\267 \342\206\223 323 tokens)\r\n\r\n%s\r\n' "$rule"
    printf '\342\235\257 \033[7mT\033[0m\033[2mry "fix the failing test"\033[0m\r\n'
    printf '%s\r\n  ? for shortcuts' "$rule"
    echo drawn >> '{draws}'
    return
  fi
  printf '\033[2J\033[H{mode}Working on DEMO-12 in demo-api\r\n\r\n%s\r\n' "$rule"
  if [ -s '{boxf}' ]; then
    printf '\342\235\257 %s\r\n' "$(cat '{boxf}')"
  else
    printf '\342\235\257 \033[7mT\033[0m\033[2mry "fix the failing test"\033[0m\r\n'
  fi
  printf '%s\r\n  ? for shortcuts' "$rule"
  echo drawn >> '{draws}'
}}
trap draw USR1
draw
i=0
while [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done
kill $reader
"#,
            reads = stub.reads.display(),
            boxf = stub.box_file.display(),
            draws = stub.draws.display(),
            mode = if brackets { "\\033[?2004h" } else { "" },
        ),
    );
    stub
}

impl BoxStub {
    fn env(&self) -> overseer_daemon::EnvSource {
        claude_env(&self.dir, true)
    }

    fn reads(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.reads).unwrap_or_default()).into_owned()
    }

    fn draws(&self) -> usize {
        std::fs::read_to_string(&self.draws)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    async fn drawn(&self, at_least: usize) {
        for _ in 0..250 {
            if self.draws() >= at_least {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("stub never drew {at_least} times");
    }

    /// Waits for the PTY to have been sent `needle`; returns all it read.
    async fn read_until(&self, needle: &str) -> String {
        for _ in 0..250 {
            let got = self.reads();
            if got.contains(needle) {
                return got;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("stub never read {needle:?}; read {:?}", self.reads());
    }

    /// Asserts nothing reaches the PTY for `secs`.
    async fn reads_nothing_for(&self, secs: u64) {
        sleep(Duration::from_secs(secs)).await;
        assert_eq!(self.reads(), "", "typed into the session");
    }

    /// Sets the input box (`None` is empty) and has the stub redraw it.
    /// `@dialog` draws a permission dialog in its place, `@working` an empty
    /// box under Claude Code's working line.
    async fn set_box(&self, text: Option<&str>, pid: u32) {
        std::fs::write(&self.box_file, text.unwrap_or("")).unwrap();
        let before = self.draws();
        // SAFETY: a plain signal to the stub's own process.
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGUSR1) }, 0);
        self.drawn(before + 1).await;
    }
}

impl Drop for BoxStub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The paste a relay of `text` arrives as, Return included.
fn pasted(text: &str) -> String {
    format!("\x1b[200~{}\x1b[201~\r", text.replace('\n', "\r"))
}

impl Client {
    /// Starts `stub` in slot `id`, waits for its first screen and returns
    /// its pid.
    async fn start_stub(&mut self, id: u8, stub: &BoxStub) -> u32 {
        let start = Request::StartSlot {
            id,
            label: format!("t{id}"),
            cwd: stub.dir.join("work"),
            command: Some(vec![stub.bin.to_string_lossy().into_owned()]),
            prompt: None,
        };
        assert_eq!(self.request(start).await, Response::Ok);
        stub.drawn(1).await;
        match self.list().await[id as usize].state {
            SlotState::Running { pid, .. } => pid,
            ref other => panic!("not running: {other:?}"),
        }
    }

    async fn notification(&mut self, slot: u8, kind: &str, message: &str) {
        self.hook(HookEvent {
            notification: Some(message.into()),
            notification_type: Some(kind.into()),
            run: None,
            ..hook(slot, HookKind::Notification)
        })
        .await;
    }

    /// Waits until `to` has a pending relay held for `reason`.
    async fn held_for(&mut self, to: u8, reason: &str) {
        self.locks_until(|v| {
            v.relays.iter().any(|r| {
                r.to == to && r.state == RelayState::Pending && r.held.as_deref() == Some(reason)
            })
        })
        .await;
    }

    /// Waits until `to` has no pending relay left.
    async fn all_delivered(&mut self, to: u8) -> LockView {
        self.locks_until(|v| {
            v.relays
                .iter()
                .filter(|r| r.to == to)
                .all(|r| r.state == RelayState::Delivered && r.held.is_none())
        })
        .await
    }
}

const HELLO: &str = "Message from Demo via Overseer: hello";

#[tokio::test]
async fn idle_slot_gets_the_relay_with_bracketed_paste_then_enter() {
    let stub = box_stub("idle");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::SessionStart)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    let got = stub.read_until(&pasted(HELLO)).await;
    assert_eq!(got, pasted(HELLO));
    let v = c.all_delivered(2).await;
    assert!(v.relays[0].delivered_at.is_some());
    // Still idle, nothing more to send: nothing more is typed.
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(stub.reads(), pasted(HELLO));
}

#[tokio::test]
async fn working_slot_waits_until_stop() {
    let stub = box_stub("working");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    // No hook yet: the courier cannot know the session is ready.
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "no activity reported yet").await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    c.held_for(2, "session is working").await;
    stub.reads_nothing_for(2).await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

/// A slot that reads as working (its Stop lost) but has shown the empty box
/// and no working line for a while is idle: the relay goes (#58). Under the
/// working line it keeps waiting.
#[tokio::test]
async fn working_slot_with_an_idle_screen_gets_the_relay() {
    let stub = box_stub("quiet");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    stub.set_box(Some("@working"), pid).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "session is working").await;
    // The working line is up: well past the quiet period, still nothing.
    stub.reads_nothing_for(12).await;
    // The turn ends but its Stop never arrives.
    stub.set_box(None, pid).await;
    stub.reads_nothing_for(7).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

/// A relay only just queued stays for the courier: a tool reply takes
/// relays only once they have waited (#58). A slot with no session gets
/// nothing either way.
#[tokio::test]
async fn a_fresh_relay_is_not_taken_into_a_tool_reply() {
    let stub = box_stub("fresh");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    stub.set_box(Some("@working"), pid).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    for slot in [2, 4] {
        assert_eq!(
            c.request(Request::TakeStaleRelays { slot }).await,
            Response::Text {
                text: String::new()
            }
        );
    }
    let v = c.locks().await;
    assert_eq!(v.relays[0].state, RelayState::Pending);
}

#[tokio::test]
async fn permission_prompt_never_gets_a_relay() {
    let stub = box_stub("permission");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    stub.set_box(Some("@dialog"), pid).await;
    c.notification(
        2,
        "permission_prompt",
        "Claude needs your permission to use Bash",
    )
    .await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "waiting at a prompt for Demo").await;
    stub.reads_nothing_for(3).await;
    let v = c.locks().await;
    assert_eq!(
        v.relays[0].held.as_deref(),
        Some("waiting at a prompt for Demo")
    );
    assert_eq!(v.relays[0].state, RelayState::Pending);
    // Answered Yes: the tool runs under the working line, still no hook.
    stub.set_box(Some("@working"), pid).await;
    stub.reads_nothing_for(3).await;
    stub.set_box(None, pid).await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

/// Answering No ends the turn with no `Stop` hook (F6): once the empty box
/// is back with no working line, the relay goes.
#[tokio::test]
async fn prompt_answered_no_gets_the_relay() {
    let stub = box_stub("answered-no");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    stub.set_box(Some("@dialog"), pid).await;
    c.notification(
        2,
        "permission_prompt",
        "Claude needs your permission to use Bash",
    )
    .await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "waiting at a prompt for Demo").await;
    stub.reads_nothing_for(2).await;
    stub.set_box(None, pid).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

#[tokio::test]
async fn idle_input_wait_gets_the_relay() {
    let stub = box_stub("idle-wait");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "session is working").await;
    c.notification(2, "idle_prompt", "Claude is waiting for your input")
        .await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

#[tokio::test]
async fn typed_input_box_waits_until_empty() {
    let stub = box_stub("typed");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    stub.set_box(Some("half a draft for demo-api"), pid).await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.held_for(2, "input box has text").await;
    stub.reads_nothing_for(2).await;
    // Demo clears his draft; the next look finds the box empty.
    stub.set_box(None, pid).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(2).await;
}

#[tokio::test]
async fn two_pending_relays_go_in_one_paste() {
    let stub = box_stub("two");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(Some(0), 2, "status?").await, queued_for(2));
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.locks_until(|v| {
        v.relays
            .iter()
            .filter(|r| r.held.as_deref() == Some("session is working"))
            .count()
            == 2
    })
    .await;
    c.hook(hook(2, HookKind::Stop)).await;
    let both = format!(
        "Message from S0 via Overseer: status?\n(You can answer once with notify_session.)\n\n{HELLO}"
    );
    assert_eq!(stub.read_until(&pasted(&both)).await, pasted(&both));
    let v = c.all_delivered(2).await;
    assert_eq!(v.relays.len(), 2);
    // Delivered, so S2 may now answer S0 once.
    assert_eq!(c.start(0).await, Response::Ok);
    assert_eq!(c.relay(Some(2), 0, "on it").await, queued_for(0));
}

impl Client {
    async fn drop_relays(&mut self, from: Option<u8>, id: Option<i64>, to: Option<u8>) -> Response {
        self.request(Request::DropRelays { from, id, to }).await
    }
}

fn text(t: &str) -> Response {
    Response::Text { text: t.into() }
}

#[tokio::test]
async fn a_dropped_relay_is_never_typed_and_the_rest_still_go() {
    let stub = box_stub("drop-one");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(None, 2, "stale news").await, queued_for(2));
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    let v = c.locks().await;
    let stale = v.relays.iter().find(|r| r.text == "stale news").unwrap().id;
    assert_eq!(
        c.drop_relays(None, Some(stale), None).await,
        text(&format!("Dropped relay {stale}."))
    );
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    let v = c
        .locks_until(|v| v.relays.iter().any(|r| r.state == RelayState::Delivered))
        .await;
    let dropped = v.relays.iter().find(|r| r.id == stale).unwrap();
    assert_eq!(dropped.state, RelayState::Dropped);
    assert_eq!(dropped.drop_reason.as_deref(), Some("dropped by you"));
    // Delivered now, so it cannot be dropped, and the answer says why.
    let hello = v.relays.iter().find(|r| r.text == "hello").unwrap().id;
    assert!(
        is_error(
            &c.drop_relays(None, Some(hello), None).await,
            &format!("relay {hello} was already delivered, so it cannot be dropped")
        ),
        "a delivered relay was dropped"
    );
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(stub.reads(), pasted(HELLO));
}

const NOW_HOLD: &str = "S1 has released custom:a. You now hold it.";

/// S1 hands custom:a to S2 while S2 works, so the notice waits.
async fn hand_custom_a_to_busy_s2(c: &mut Client, stub: &BoxStub) {
    c.start_stub(2, stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    c.request(claim_target(1, "custom:a", None)).await;
    assert!(matches!(
        c.request(claim_target(2, "custom:a", None)).await,
        Response::Queued { .. }
    ));
    c.request(Request::ReleaseTarget {
        slot: 1,
        target: t("custom:a"),
    })
    .await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("custom:a"), 2, ClaimKind::Claim)]);
    let notice = v.relays.iter().find(|r| r.text == NOW_HOLD).unwrap();
    assert_eq!(
        notice.kind,
        RelayKind::Lock {
            target: t("custom:a")
        }
    );
}

#[tokio::test]
async fn a_notice_for_a_target_still_held_goes_in_the_same_paste() {
    let stub = box_stub("notice-held");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    hand_custom_a_to_busy_s2(&mut c, &stub).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.hook(hook(2, HookKind::Stop)).await;
    let both = pasted(&format!("{NOW_HOLD}\n\n{HELLO}"));
    assert_eq!(stub.read_until(&both).await, both);
    let v = c
        .locks_until(|v| v.relays.iter().all(|r| r.state == RelayState::Delivered))
        .await;
    assert!(v.relays.iter().all(|r| r.drop_reason.is_none()), "{v:?}");
}

#[tokio::test]
async fn a_notice_for_a_target_since_released_is_dropped_not_typed() {
    let stub = box_stub("notice-gone");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    hand_custom_a_to_busy_s2(&mut c, &stub).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    c.request(Request::ReleaseTarget {
        slot: 2,
        target: t("custom:a"),
    })
    .await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    let v = c
        .locks_until(|v| v.relays.iter().any(|r| r.state == RelayState::Delivered))
        .await;
    let notice = v.relays.iter().find(|r| r.text == NOW_HOLD).unwrap();
    assert_eq!(notice.state, RelayState::Dropped);
    assert_eq!(
        notice.drop_reason.as_deref(),
        Some("no longer holds custom:a")
    );
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(stub.reads(), pasted(HELLO));
}

#[tokio::test]
async fn nothing_is_pasted_when_every_notice_is_stale() {
    let stub = box_stub("notice-only");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    hand_custom_a_to_busy_s2(&mut c, &stub).await;
    c.request(Request::ReleaseTarget {
        slot: 2,
        target: t("custom:a"),
    })
    .await;
    c.hook(hook(2, HookKind::Stop)).await;
    let v = c
        .locks_until(|v| v.relays.iter().all(|r| r.state == RelayState::Dropped))
        .await;
    assert_eq!(
        v.relays[0].drop_reason.as_deref(),
        Some("no longer holds custom:a")
    );
    assert!(v.relays[0].held.is_none(), "{v:?}");
    stub.reads_nothing_for(2).await;
}

#[tokio::test]
async fn dropping_a_lock_notice_by_hand_hands_the_target_on() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    c.request(claim_target(1, "custom:a", None)).await;
    c.request(claim_target(2, "custom:a", None)).await;
    c.request(claim_target(3, "custom:a", None)).await;
    c.request(Request::ReleaseTarget {
        slot: 1,
        target: t("custom:a"),
    })
    .await;
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("custom:a"), 2, ClaimKind::Claim)]);
    let notice = v.relays.iter().find(|r| r.to == 2).unwrap().id;
    assert_eq!(
        c.drop_relays(None, Some(notice), None).await,
        text(&format!("Dropped relay {notice}."))
    );
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t("custom:a"), 3, ClaimKind::Claim)]);
    let states = relay_states(&v);
    assert!(
        states.contains(&(
            3,
            t("S2 has released custom:a. You now hold it."),
            RelayState::Pending
        )),
        "{states:?}"
    );
    let dropped = v.relays.iter().find(|r| r.id == notice).unwrap();
    assert_eq!(dropped.drop_reason.as_deref(), Some("dropped by you"));
    // With no one waiting, dropping S3's notice frees the target.
    assert_eq!(
        c.drop_relays(None, None, Some(3)).await,
        text("Dropped 1 relay to S3.")
    );
    assert!(c.locks().await.claims.is_empty());
}

/// S2 runs its deploy on the grant before the notice reaches it; dropping
/// the notice then must not take the target from it.
#[tokio::test]
async fn dropping_the_notice_of_a_grant_in_use_keeps_the_hold() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let api = "deploy:demo/api";
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    assert!(c.check(2, "tu-2", "demo-deploy api").await.is_some());
    assert!(c.check(3, "tu-3", "demo-deploy api").await.is_some());
    c.hook(post_tool_use(1, "tu-1")).await;
    assert_eq!(holds(&c.locks().await), [(t(api), 2, ClaimKind::Grant)]);
    assert_eq!(c.check(2, "tu-4", "demo-deploy api").await, None);
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(api), 2, ClaimKind::Command)]);
    let notice = v.relays.iter().find(|r| r.to == 2).unwrap().id;
    assert_eq!(
        c.drop_relays(None, None, Some(2)).await,
        text("Dropped 1 relay to S2.")
    );
    let v = c.locks().await;
    assert_eq!(holds(&v), [(t(api), 2, ClaimKind::Command)]);
    assert_eq!(queued(&v), [(t(api), 3)]);
    let dropped = v.relays.iter().find(|r| r.id == notice).unwrap();
    assert_eq!(dropped.state, RelayState::Dropped);
    assert!(v.relays.iter().all(|r| r.to != 3), "{v:?}");
}

#[tokio::test]
async fn drop_every_relay_to_a_slot_says_how_many() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    assert_eq!(c.start(0).await, Response::Ok);
    assert_eq!(c.relay(Some(0), 2, "status?").await, queued_for(2));
    assert_eq!(c.relay(None, 2, "one").await, queued_for(2));
    assert_eq!(c.relay(None, 2, "two").await, queued_for(2));
    // S0 drops only its own.
    assert_eq!(
        c.drop_relays(Some(0), None, Some(2)).await,
        text("Dropped 1 relay you sent to S2.")
    );
    assert_eq!(
        c.drop_relays(None, None, Some(2)).await,
        text("Dropped 2 relays to S2.")
    );
    assert_eq!(
        c.drop_relays(None, None, Some(2)).await,
        text("Dropped 0 relays: none to S2 were pending.")
    );
    let reasons: Vec<_> = c
        .locks()
        .await
        .relays
        .iter()
        .map(|r| (r.text.clone(), r.drop_reason.clone()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("two".to_string(), Some("dropped by you".to_string())),
            ("one".to_string(), Some("dropped by you".to_string())),
            ("status?".to_string(), Some("dropped by S0".to_string())),
        ]
    );
    assert!(is_error(
        &c.drop_relays(None, Some(1), Some(2)).await,
        "give a relay id or a slot, not both"
    ));
    assert!(is_error(
        &c.drop_relays(None, None, None).await,
        "give a relay id or a slot to drop relays to"
    ));
}

#[tokio::test]
async fn pending_relay_delivers_after_restart_and_resume() {
    let stub = box_stub("restart");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &stub).await;
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    assert_eq!(c.relay(None, 3, "hello").await, queued_for(3));
    c.held_for(3, "session is working").await;
    drop(c);

    let socket = shutdown(d).await;
    let draws = stub.draws();
    let d = start_daemon_with(socket, stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.list().await[3].state,
        SlotState::Resumable { .. }
    ));
    c.held_for(3, "slot is not running").await;
    assert_eq!(c.request(Request::ResumeSlot { id: 3 }).await, Response::Ok);
    stub.drawn(draws + 1).await;
    c.held_for(3, "no activity reported yet").await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    assert_eq!(stub.read_until(&pasted(HELLO)).await, pasted(HELLO));
    c.all_delivered(3).await;
}

#[tokio::test]
async fn multi_line_relay_waits_without_bracketed_paste() {
    let stub = box_stub_with("no-brackets", false);
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::Stop)).await;
    assert_eq!(
        c.relay(None, 2, "first line\nsecond line").await,
        queued_for(2)
    );
    c.held_for(2, "bracketed paste is off").await;
    stub.reads_nothing_for(2).await;
    let v = c.locks().await;
    assert_eq!(v.relays[0].state, RelayState::Pending);
    assert_eq!(v.relays[0].held.as_deref(), Some("bracketed paste is off"));
}

#[tokio::test]
async fn one_line_relay_is_typed_without_bracketed_paste() {
    let stub = box_stub_with("no-brackets-one", false);
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::Stop)).await;
    // The escape is stripped, never typed as a key.
    assert_eq!(c.relay(None, 2, "hel\x1blo").await, queued_for(2));
    let want = format!("{HELLO}\r");
    assert_eq!(stub.read_until(&want).await, want);
    c.all_delivered(2).await;
}

/// A reply from the board goes into the session the pane showed, as a
/// paste and Return; one made in another session is refused untyped, and
/// Stop types Esc at a working session only.
#[tokio::test]
async fn a_board_reply_and_stop_reach_the_shown_session() {
    let stub = box_stub("board-reply");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    let pid = c.start_stub(2, &stub).await;
    c.hook(HookEvent {
        session_id: Some("demo-session".into()),
        ..hook(2, HookKind::SessionStart)
    })
    .await;
    let reply = |session: &str, text: &str| Request::Reply {
        slot: 2,
        session: session.into(),
        prompt: None,
        text: text.into(),
    };
    assert_eq!(
        c.request(reply("demo-other", "hello")).await,
        Response::Error {
            message: "S2 moved on, not sent".into()
        }
    );
    assert_eq!(
        c.request(reply("demo-session", "hello")).await,
        Response::Ok
    );
    assert_eq!(stub.read_until(&pasted("hello")).await, pasted("hello"));
    // At rest, a stray Stop types nothing.
    assert_eq!(
        c.request(Request::Interrupt { slot: 2 }).await,
        Response::Error {
            message: "S2 is not working, not sent".into()
        }
    );
    stub.set_box(Some("@working"), pid).await;
    assert_eq!(
        c.request(Request::Interrupt { slot: 2 }).await,
        Response::Ok
    );
    let want = format!("{}\x1b", pasted("hello"));
    assert_eq!(stub.read_until(&want).await, want);
    assert_eq!(
        c.request(Request::Interrupt { slot: 3 }).await,
        Response::Error {
            message: "S3 is not running, not sent".into()
        }
    );
}

/// A relay queued while the board replies to the same slot waits for the
/// reply to be typed whole, then goes in a paste of its own.
#[tokio::test]
async fn a_relay_and_a_board_reply_at_once_go_in_whole_one_after_the_other() {
    let stub = box_stub("board-and-relay");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(HookEvent {
        session_id: Some("demo-session".into()),
        ..hook(2, HookKind::SessionStart)
    })
    .await;
    // The reply goes first and is not waited for; the relay follows at once.
    c.seq += 1;
    let reply_seq = c.seq;
    c.send(Frame::Request {
        seq: reply_seq,
        req: Request::Reply {
            slot: 2,
            session: "demo-session".into(),
            prompt: None,
            text: "from the board".into(),
        },
    })
    .await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    let both = format!("{}{}", pasted("from the board"), pasted(HELLO));
    assert_eq!(stub.read_until(&both).await, both);
    c.all_delivered(2).await;
    let replied = loop {
        match c.recv().await.expect("connection closed") {
            Frame::Response { seq, resp } if seq == reply_seq => break resp,
            _ => {}
        }
    };
    assert_eq!(replied, Response::Ok);
}

// Session end: a slot's waits, unused grants and pending relays belong to
// the session in it and go when that session ends, however it ends.

/// `(to, text, state)` of every relay, newest first.
fn relay_states(v: &LockView) -> Vec<(u8, String, RelayState)> {
    v.relays
        .iter()
        .map(|r| (r.to, r.text.clone(), r.state))
        .collect()
}

impl Client {
    /// Waits until slot `id` reads as exited.
    async fn exited(&mut self, id: u8) {
        for _ in 0..250 {
            if matches!(
                self.list().await[id as usize].state,
                SlotState::Exited { .. }
            ) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("S{id} never exited");
    }
}

#[tokio::test]
async fn stop_then_start_at_once_starts_clean() {
    let stub = box_stub("stop-start");
    let d = start_daemon_full(
        temp_socket(),
        stub.env(),
        offline_settings(),
        lock_patterns(),
    )
    .await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &stub).await;
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    c.request(claim_target(1, "custom:a", None)).await;
    assert!(matches!(
        c.request(claim_target(3, "custom:a", None)).await,
        Response::Queued { .. }
    ));
    assert_eq!(c.relay(None, 3, "hello").await, queued_for(3));
    c.held_for(3, "session is working").await;

    assert_eq!(c.request(Request::StopSlot { id: 3 }).await, Response::Ok);
    c.exited(3).await;
    let draws = stub.draws();
    let start = Request::StartSlot {
        id: 3,
        label: "t3".into(),
        cwd: stub.dir.join("work"),
        command: Some(vec![stub.bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    // Settled by the start itself, whatever the old exit event does.
    let v = c.locks().await;
    assert!(v.waits.is_empty(), "{v:?}");
    assert_eq!(
        relay_states(&v),
        [(3, t("hello"), RelayState::Dropped)],
        "{v:?}"
    );
    stub.drawn(draws + 1).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    // The new session is idle with an empty box, and S1's release finds no
    // one waiting: nothing is typed in.
    assert_eq!(
        c.request(Request::ReleaseTarget {
            slot: 1,
            target: t("custom:a")
        })
        .await,
        Response::Text {
            text: t("Released custom:a.")
        }
    );
    stub.reads_nothing_for(2).await;
    assert!(pending(&c.locks().await).is_empty());
}

#[tokio::test]
async fn declining_a_resumable_slot_hands_its_grant_on() {
    let stub = box_stub("decline");
    let socket = temp_socket();
    let start = |socket| start_daemon_full(socket, stub.env(), offline_settings(), lock_patterns());
    let d = start(socket).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::UserPromptSubmit)).await;
    let api = "deploy:demo/api";
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    assert!(c.check(2, "tu-2", "demo-deploy api").await.is_some());
    c.request(claim_target(4, "custom:b", None)).await;
    c.request(claim_target(2, "custom:b", None)).await;
    c.hook(post_tool_use(1, "tu-1")).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    let v = c.locks().await;
    assert_eq!(
        holds(&v),
        [
            (t("custom:b"), 4, ClaimKind::Claim),
            (t(api), 2, ClaimKind::Grant)
        ]
    );
    assert_eq!(queued(&v), [(t("custom:b"), 2)]);
    drop(c);

    let socket = shutdown(d).await;
    let d = start(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(
        c.list().await[2].state,
        SlotState::Resumable { .. }
    ));
    // The resumable session keeps all of it.
    let v = c.locks().await;
    assert_eq!(holds(&v)[1], (t(api), 2, ClaimKind::Grant));
    assert_eq!(queued(&v), [(t("custom:b"), 2)]);
    assert!(matches!(
        c.request(claim_target(5, api, None)).await,
        Response::Queued { .. }
    ));

    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    let v = c.locks().await;
    assert_eq!(
        holds(&v),
        [
            (t("custom:b"), 4, ClaimKind::Claim),
            (t(api), 5, ClaimKind::Claim)
        ]
    );
    assert!(v.waits.is_empty(), "{v:?}");
    let states = relay_states(&v);
    assert!(
        states.contains(&(
            5,
            t("S2 has released deploy:demo/api. You now hold it."),
            RelayState::Pending
        )),
        "{states:?}"
    );
    assert!(
        states.contains(&(2, t("hello"), RelayState::Dropped)),
        "{states:?}"
    );
    assert!(
        states.contains(&(
            2,
            t("S1 has released deploy:demo/api. You now hold it."),
            RelayState::Dropped
        )),
        "{states:?}"
    );
}

#[tokio::test]
async fn restart_ends_the_sessions_that_cannot_resume() {
    let socket = temp_socket();
    let d = lock_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    // S1 runs a command that is not claude, so it cannot be resumed.
    assert_eq!(c.start(1).await, Response::Ok);
    assert_eq!(c.check(1, "tu-1", "demo-deploy api").await, None);
    c.request(claim_target(1, "custom:a", None)).await;
    c.request(claim_target(2, "custom:b", None)).await;
    c.request(claim_target(1, "custom:b", None)).await;
    drop(c);
    let socket = shutdown(d).await;
    let d = lock_daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    assert!(matches!(c.list().await[1].state, SlotState::Exited { .. }));
    let v = c.locks().await;
    // The command claim and the wait went with the session; tool claims
    // stay until released.
    assert_eq!(
        holds(&v),
        [
            (t("custom:a"), 1, ClaimKind::Claim),
            (t("custom:b"), 2, ClaimKind::Claim)
        ]
    );
    assert!(v.waits.is_empty(), "{v:?}");
}

#[tokio::test]
async fn send_to_a_slot_with_no_session_is_refused() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert!(is_error(
        &c.relay(None, 4, "hello").await,
        "S4 has no session to message."
    ));
    assert!(is_error(
        &c.relay(Some(0), 4, "status?").await,
        "S4 has no session to message."
    ));
    assert_eq!(c.start(4).await, Response::Ok);
    assert_eq!(c.relay(None, 4, "hello").await, queued_for(4));
    assert_eq!(c.request(Request::StopSlot { id: 4 }).await, Response::Ok);
    c.exited(4).await;
    let v = c
        .locks_until(|v| v.relays.iter().all(|r| r.state == RelayState::Dropped))
        .await;
    assert_eq!(relay_states(&v), [(4, t("hello"), RelayState::Dropped)]);
    assert!(is_error(
        &c.relay(None, 4, "again").await,
        "S4 has no session to message."
    ));
}

#[tokio::test]
async fn notice_for_a_holder_with_no_session_is_queued_dropped() {
    let d = lock_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    // S3 never ran; its tool claim stays until released.
    c.request(claim_target(3, "custom:z", None)).await;
    assert_eq!(
        c.request(Request::ForceRelease {
            target: t("custom:z"),
            holder: None,
        })
        .await,
        Response::Text {
            text: t("Released custom:z.")
        }
    );
    let v = c.locks().await;
    assert_eq!(
        relay_states(&v),
        [(
            3,
            t("Demo released custom:z, which you held."),
            RelayState::Dropped
        )]
    );
    assert!(v.relays[0].dropped_at.is_some());
}

#[tokio::test]
async fn relay_right_after_a_delivery_says_why_it_waits() {
    let stub = box_stub("cooldown");
    let d = start_daemon_with(temp_socket(), stub.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &stub).await;
    c.hook(hook(2, HookKind::SessionStart)).await;
    assert_eq!(c.relay(None, 2, "hello").await, queued_for(2));
    stub.read_until(&pasted(HELLO)).await;
    c.all_delivered(2).await;
    // No hook since: the session has not reacted to the first paste yet.
    assert_eq!(c.relay(None, 2, "and the tests").await, queued_for(2));
    c.held_for(2, "just delivered, waiting for the session")
        .await;
}

/// A throwaway git vault and a daemon with the 2ndBrain writer `on` or off.
/// Nothing under the real home is touched: the vault, `CURRENT_SESSION.md`
/// and the state folder are all under the temp dir.
async fn brain_daemon(on: bool) -> (Daemon, PathBuf) {
    let socket = temp_socket();
    let base = socket.parent().unwrap().to_path_buf();
    let vault = base.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    let git = |args: &[&str]| {
        let o = std::process::Command::new("git")
            .args(args)
            .current_dir(&vault)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
    };
    git(&["init", "-b", "main"]);
    let vault = vault.canonicalize().unwrap();
    let settings = overseer_daemon::Config {
        brain_writer: on,
        brain_dir: vault.clone(),
        current_session: base.join("home/.claude/CURRENT_SESSION.md"),
        push: false,
        backup_mins: 0,
        sync_command: vec![],
        ..offline_settings()
    };
    let d = start_daemon_cfg(socket, overseer_daemon::EnvSource::Inherit, settings).await;
    (d, vault)
}

fn write_check(slot: u8, tool: &str, path: PathBuf) -> Request {
    Request::CheckWrite(overseer_proto::WriteCheck {
        slot,
        tool: tool.into(),
        paths: vec![path],
        cwd: None,
    })
}

fn verdict(resp: Response) -> (Option<String>, Option<String>) {
    match resp {
        Response::Verdict { deny, rewrite } => (deny, rewrite),
        other => panic!("unexpected {other:?}"),
    }
}

const JOURNAL: &str = "06-Daily/2026/11-November/2026-11-13-journal.md";
const JOURNAL_DENY: &str = "06-Daily/2026/11-November/2026-11-13-journal.md is a shared notes file. Use append_journal for the journal or edit_shared_file for an exact replacement, or with an empty old_text to create a new file.";

#[tokio::test]
async fn vault_write_checks_deny_shared_files_and_git_and_rewrite_bd() {
    let (d, vault) = brain_daemon(true).await;
    let mut c = Client::connect(&d.socket).await;
    for tool in ["Edit", "Write", "MultiEdit"] {
        let r = c.request(write_check(1, tool, vault.join(JOURNAL))).await;
        assert_eq!(verdict(r), (Some(JOURNAL_DENY.to_string()), None), "{tool}");
    }
    // A free file is allowed.
    let r = c
        .request(write_check(1, "Write", vault.join("free.md")))
        .await;
    assert_eq!(verdict(r), (None, None));
    // A Bash redirect into the journal is the same write.
    let cmd = format!("echo x >> {}/{JOURNAL}", vault.display());
    let r = c.request(bash_in(1, &cmd, "/tmp")).await;
    assert_eq!(verdict(r), (Some(JOURNAL_DENY.to_string()), None));
    // Reading it is never blocked.
    let cmd = format!("cat {}/{JOURNAL} | grep x", vault.display());
    let r = c.request(bash_in(1, &cmd, "/tmp")).await;
    assert_eq!(verdict(r), (None, None));
    // Git in the vault, and a recursive delete over shared files.
    let cmd = format!("git -C {} push", vault.display());
    let (deny, _) = verdict(c.request(bash_in(1, &cmd, "/tmp")).await);
    assert_eq!(
        deny.as_deref(),
        Some("use the commit_2ndbrain tool; Overseer commits and pushes the notes folder")
    );
    let cmd = format!("git -C {} log", vault.display());
    assert_eq!(
        verdict(c.request(bash_in(1, &cmd, "/tmp")).await),
        (None, None)
    );
    std::fs::create_dir_all(vault.join("06-Daily")).unwrap();
    let cmd = format!("rm -rf {}/06-Daily", vault.display());
    let (deny, _) = verdict(c.request(bash_in(1, &cmd, "/tmp")).await);
    assert!(deny.unwrap().contains("holds shared notes files"));
    // bd writes are rewritten, compound ones denied, reads untouched.
    let (deny, rewrite) = verdict(c.request(bash_in(1, "bd close ov-3", "/tmp")).await);
    assert_eq!(deny, None);
    // The daemon names the binary by its absolute path (hook_program).
    assert_eq!(rewrite.as_deref(), Some("/bin/true ctl bd -- close ov-3"));
    let (deny, rewrite) = verdict(
        c.request(bash_in(1, "bd close ov-3 && git push", "/tmp"))
            .await,
    );
    assert_eq!(
        deny.as_deref(),
        Some("Overseer: run bd writes on their own, without $(...), backticks, redirects or env prefixes, so the daemon can run them under the notes folder lock")
    );
    assert_eq!(rewrite, None);
    assert_eq!(
        verdict(c.request(bash_in(1, "bd ready --json", "/tmp")).await),
        (None, None)
    );
}

#[tokio::test]
async fn fresh_start_clears_the_slots_section_before_answering() {
    let (d, vault) = brain_daemon(true).await;
    let cs = vault
        .parent()
        .unwrap()
        .join("home/.claude/CURRENT_SESSION.md");
    let mut c = Client::connect(&d.socket).await;
    let r = c
        .request(Request::UpdateCurrentSession {
            slot: 2,
            text: "old work on DEMO-12".into(),
        })
        .await;
    assert_eq!(r, Response::Ok);
    assert!(std::fs::read_to_string(&cs).unwrap().contains("old work"));
    assert_eq!(c.start(2).await, Response::Ok);
    // Read at once: a session's first update cannot be cleared after this.
    let file = std::fs::read_to_string(&cs).unwrap();
    assert!(!file.contains("old work"), "{file}");
}

#[tokio::test]
async fn writer_off_allows_everything() {
    let (d, vault) = brain_daemon(false).await;
    let mut c = Client::connect(&d.socket).await;
    let r = c.request(write_check(1, "Edit", vault.join(JOURNAL))).await;
    assert_eq!(verdict(r), (None, None));
    for cmd in [
        format!("echo x >> {}/{JOURNAL}", vault.display()),
        format!("git -C {} push", vault.display()),
        format!("rm -rf {}/06-Daily", vault.display()),
        "bd close ov-3".to_string(),
        "bd close ov-3 && git push".to_string(),
    ] {
        let r = c.request(bash_in(1, &cmd, "/tmp")).await;
        assert_eq!(verdict(r), (None, None), "{cmd}");
    }
}

fn bash_in(slot: u8, command: &str, cwd: &str) -> Request {
    Request::CheckBash(BashCheck {
        slot,
        session_id: None,
        tool_use_id: Some("tu-w".into()),
        command: command.into(),
        cwd: Some(PathBuf::from(cwd)),
        env: vec![],
    })
}

impl Client {
    async fn board(&mut self) -> BoardView {
        match self.request(Request::GetBoard).await {
            Response::Board(b) => b,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn coord(&mut self) -> CoordView {
        match self.request(Request::CoordStatus).await {
            Response::Coord(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn set_summary(&mut self, from: Option<u8>, text: &str) -> Response {
        self.request(Request::SetBoardSummary {
            from,
            text: text.into(),
        })
        .await
    }

    async fn ask_status(&mut self, from: Option<u8>, slot: u8) -> Response {
        self.request(Request::RequestStatus { from, slot }).await
    }

    async fn report(&mut self, slot: u8, text: &str) -> Response {
        self.request(Request::ReportProgress {
            slot,
            text: text.into(),
            step: None,
            step_state: None,
        })
        .await
    }

    /// The next `CoordChanged` event.
    async fn coord_event(&mut self) -> CoordView {
        loop {
            if let Frame::Event(Event::CoordChanged(v)) =
                self.recv().await.expect("connection closed")
            {
                return v;
            }
        }
    }
}

#[tokio::test]
async fn summary_from_s0_shows_on_the_board() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.board().await.coord.summary, None);
    let resp = c
        .set_summary(Some(0), "Two lanes \u{2014} both green")
        .await;
    assert_eq!(resp, Response::Ok);
    let event = c.coord_event().await;
    assert_eq!(event.summary.unwrap().text, "Two lanes - both green");
    let board = c.board().await;
    assert_eq!(board.coord.summary.unwrap().text, "Two lanes - both green");
    assert_eq!(board.slots.len(), 7);
    // Demo, through ctl, may set it too.
    assert_eq!(c.set_summary(None, "  Quiet  ").await, Response::Ok);
    assert_eq!(c.coord().await.summary.unwrap().text, "Quiet");
}

#[tokio::test]
async fn summary_from_a_worker_is_refused() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c.set_summary(Some(3), "take over").await;
    assert!(
        is_error(&resp, "only the coordinator (S0) can set the board summary"),
        "{resp:?}"
    );
    assert_eq!(c.coord().await.summary, None);
}

#[tokio::test]
async fn summary_limits() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c.set_summary(Some(0), "  ").await;
    assert!(is_error(&resp, "the summary is empty"), "{resp:?}");
    let resp = c.set_summary(Some(0), &"x".repeat(2001)).await;
    assert!(
        is_error(&resp, "the summary is longer than 2000 characters"),
        "{resp:?}"
    );
    assert_eq!(
        c.set_summary(Some(0), &"x".repeat(2000)).await,
        Response::Ok
    );
    let resp = c.report(3, "").await;
    assert!(is_error(&resp, "the report is empty"), "{resp:?}");
}

#[tokio::test]
async fn status_request_relays_and_the_answer_comes_back() {
    let (s0, s3) = (box_stub("status-s0"), box_stub("status-s3"));
    let d = start_daemon_with(temp_socket(), s0.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(0, &s0).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(0, HookKind::SessionStart)).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    let resp = c.ask_status(Some(0), 3).await;
    assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
    let ask = "Overseer: S0 asks for a short status. Answer with the report_progress tool in two or three lines.";
    assert_eq!(s3.read_until(&pasted(ask)).await, pasted(ask));
    assert_eq!(c.coord().await.status_asked.len(), 1);
    assert_eq!(c.report(3, "Tests pass, PR next").await, Response::Ok);
    let reply = "Overseer: S3 reports: Tests pass, PR next";
    assert_eq!(s0.read_until(&pasted(reply)).await, pasted(reply));
    let coord = c.coord().await;
    assert!(coord.status_asked.is_empty(), "{:?}", coord.status_asked);
    let report = coord.reports_for(3).next().unwrap();
    assert_eq!(report.kind, ReportKind::Report);
    assert_eq!(report.text, "Tests pass, PR next");
}

#[tokio::test]
async fn second_status_request_sends_one_relay() {
    let (s0, s3) = (box_stub("again-s0"), box_stub("again-s3"));
    let d = start_daemon_with(temp_socket(), s0.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    assert!(matches!(c.ask_status(None, 3).await, Response::Text { .. }));
    let asked = c.coord().await.status_asked[0].1;
    let hhmm = overseer_daemon::locks::local_hhmm(asked);
    let resp = c.ask_status(Some(0), 3).await;
    assert_eq!(
        resp,
        Response::Text {
            text: format!("already asked S3 at {hhmm}")
        }
    );
    let to_s3 = c
        .locks()
        .await
        .relays
        .into_iter()
        .filter(|r| r.to == 3)
        .count();
    assert_eq!(to_s3, 1);
    // A worker may not ask.
    let resp = c.ask_status(Some(2), 3).await;
    assert!(
        is_error(&resp, "only the coordinator (S0) can ask for a status"),
        "{resp:?}"
    );
    drop(s0);
}

#[tokio::test]
async fn asking_all_asks_each_running_slot_and_answers_skip_s0() {
    let (s0, s1, s4) = (box_stub("all-s0"), box_stub("all-s1"), box_stub("all-s4"));
    let d = start_daemon_with(temp_socket(), s0.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(0, &s0).await;
    c.start_stub(1, &s1).await;
    c.start_stub(4, &s4).await;
    for slot in [0, 1, 4] {
        c.hook(hook(slot, HookKind::SessionStart)).await;
    }
    assert_eq!(
        c.request(Request::RequestStatusAll).await,
        Response::Text {
            text: "Asked S1 and S4 for a status.".into()
        }
    );
    let ask = "Overseer: The user asks for a short status. Answer with the report_progress tool in two or three lines.";
    assert_eq!(s1.read_until(&pasted(ask)).await, pasted(ask));
    assert_eq!(s4.read_until(&pasted(ask)).await, pasted(ask));
    let coord = c.coord().await;
    assert!(coord.status_round.is_some());
    let asked: Vec<_> = coord.status_asked.iter().map(|(s, _)| *s).collect();
    assert_eq!(asked, vec![1, 4]);
    // The user's round is answered on the board, not in S0.
    assert_eq!(c.report(1, "doing: demo-api tests").await, Response::Ok);
    // S0 asking too makes the answer S0's.
    assert!(matches!(
        c.ask_status(Some(0), 4).await,
        Response::Text { .. }
    ));
    assert_eq!(c.report(4, "next: open the PR").await, Response::Ok);
    let reply = "Overseer: S4 reports: next: open the PR";
    assert_eq!(s0.read_until(&pasted(reply)).await, pasted(reply));
    let to_s0: Vec<_> = c
        .locks()
        .await
        .relays
        .into_iter()
        .filter(|r| r.to == 0)
        .map(|r| r.text)
        .collect();
    assert_eq!(to_s0, vec!["S4 reports: next: open the PR".to_string()]);
    assert!(c.coord().await.status_asked.is_empty());
}

#[tokio::test]
async fn asking_all_with_no_slot_running() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c.request(Request::RequestStatusAll).await;
    assert!(is_error(&resp, "No slot is running."), "{resp:?}");
    assert_eq!(c.coord().await.status_round, None);
}

#[tokio::test]
async fn a_status_request_goes_when_the_session_ends() {
    let s3 = box_stub("status-gone-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    assert!(matches!(
        c.ask_status(Some(0), 3).await,
        Response::Text { .. }
    ));
    assert_eq!(c.coord().await.status_asked.len(), 1);
    assert_eq!(c.request(Request::StopSlot { id: 3 }).await, Response::Ok);
    c.exited_event(3).await;
    let mut cleared = false;
    for _ in 0..40 {
        if c.coord().await.status_asked.is_empty() {
            cleared = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(cleared, "status asked still shown after S3 exited");
}

impl Client {
    async fn ask_approval(&mut self, slot: u8, title: &str, draft: &str) -> Response {
        self.request(Request::RequestApproval {
            slot,
            title: title.into(),
            kind: String::new(),
            draft: draft.into(),
            target: String::new(),
            notify: String::new(),
            commands: vec![],
        })
        .await
    }

    /// `ask_approval` for an outward action: a Jira comment on DEMO-12.
    async fn ask_outward(&mut self, slot: u8, draft: &str, command: &str) -> Response {
        self.request(Request::RequestApproval {
            slot,
            title: "Comment on DEMO-12".into(),
            kind: "comment".into(),
            draft: draft.into(),
            target: "DEMO-12 comment".into(),
            notify: "watchers of DEMO-12".into(),
            commands: vec![command.into()],
        })
        .await
    }

    async fn decide(&mut self, id: i64, decision: ApprovalDecision) -> Response {
        self.request(Request::DecideApproval { id, decision }).await
    }
}

#[tokio::test]
async fn approvals_show_on_the_board_and_each_answer_reaches_its_slot() {
    let (s2, s3) = (box_stub("approval-s2"), box_stub("approval-s3"));
    let d = start_daemon_with(temp_socket(), s2.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(2, &s2).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(2, HookKind::SessionStart)).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    let resp = c
        .ask_approval(3, "comment on DEMO-12", "Fixed in demo-api.")
        .await;
    assert_eq!(
        resp,
        Response::Text {
            text: "approval #1 is on the board; wait for the answer".into()
        }
    );
    assert!(matches!(
        c.ask_approval(2, "merge demo-api", "Merge PR 4.").await,
        Response::Text { .. }
    ));
    assert!(matches!(
        c.ask_approval(3, "deploy demo-api", "Deploy to example.test.")
            .await,
        Response::Text { .. }
    ));
    let pending = c.coord().await.approvals;
    let ids: Vec<i64> = pending.iter().map(|a| a.id).collect();
    assert_eq!(ids, vec![1, 2, 3]);
    assert_eq!(pending[0].kind, "write");
    assert_eq!(pending[0].slot, 3);

    assert_eq!(c.decide(1, ApprovalDecision::Approve).await, Response::Ok);
    let go = "Overseer: Approved: comment on DEMO-12 (#1). Go ahead.";
    assert_eq!(s3.read_until(&pasted(go)).await, pasted(go));
    assert_eq!(c.decide(2, ApprovalDecision::Skip).await, Response::Ok);
    let skip = "Overseer: Skipped: merge demo-api (#2). Do not do it.";
    assert_eq!(s2.read_until(&pasted(skip)).await, pasted(skip));
    let edit = ApprovalDecision::Edit {
        text: "Deploy to staging.example.test.".into(),
    };
    assert_eq!(c.decide(3, edit).await, Response::Ok);
    let to_s3: Vec<String> = c
        .locks()
        .await
        .relays
        .into_iter()
        .filter(|r| r.to == 3)
        .map(|r| r.text)
        .collect();
    assert!(
        to_s3.iter().any(|t| t
            == "Approved with changes: deploy demo-api (#3). Use this text instead:\nDeploy to staging.example.test."),
        "{to_s3:?}"
    );
    assert!(c.coord().await.approvals.is_empty());
    // Once only, and only known ids.
    let resp = c.decide(1, ApprovalDecision::Skip).await;
    assert!(is_error(&resp, "no approval #1 is waiting"), "{resp:?}");
    let resp = c.decide(42, ApprovalDecision::Approve).await;
    assert!(is_error(&resp, "no approval #42 is waiting"), "{resp:?}");
}

const COMMENT_CMD: &str = "acli jira workitem comment create --key DEMO-12 --body-file {text_file}";

#[tokio::test]
async fn approved_commands_come_back_filled() {
    let s3 = box_stub("approval-filled-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    assert!(matches!(
        c.ask_outward(3, "Fixed.", COMMENT_CMD).await,
        Response::Text { .. }
    ));
    let pending = c.coord().await.approvals;
    assert_eq!(pending[0].target, "DEMO-12 comment");
    assert_eq!(pending[0].notify, "watchers of DEMO-12");
    assert_eq!(pending[0].commands, [COMMENT_CMD]);
    assert_eq!(c.decide(1, ApprovalDecision::Approve).await, Response::Ok);
    let got = s3.read_until("Run exactly this, once:").await;
    assert!(got.contains("--body-file '"), "{got:?}");
    assert!(got.contains("approvals/1.txt'"), "{got:?}");
}

/// The not-approved refusal the guard gives an outward action (#242).
const NOT_APPROVED_START: &str = "This is an outward action. Put it on the board";

impl Client {
    async fn permission(&mut self, slot: u8, command: &str) -> bool {
        let req = Request::AnswerPermission {
            slot,
            tool: "Bash".into(),
            input: serde_json::json!({"command": command}),
            cwd: Some(PathBuf::from("/tmp")),
        };
        match self.request(req).await {
            Response::Permission { allow } => allow,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// The approved command the relay to `slot` names, once it is typed in.
    async fn delivered_command(&mut self, slot: u8) -> String {
        let v = self
            .locks_until(|v| {
                v.relays.iter().any(|r| {
                    r.to == slot && r.delivered_at.is_some() && r.text.contains("Run exactly")
                })
            })
            .await;
        let relay = v
            .relays
            .iter()
            .find(|r| r.to == slot && r.text.contains("Run exactly"))
            .unwrap();
        relay.text.lines().last().unwrap().to_string()
    }
}

#[tokio::test]
async fn approve_check_and_permission_through_the_socket() {
    let s3 = box_stub("approval-pass-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    c.ask_outward(3, "Fixed.", COMMENT_CMD).await;
    assert_eq!(c.decide(1, ApprovalDecision::Approve).await, Response::Ok);
    let command = c.delivered_command(3).await;
    assert!(command.ends_with("approvals/1.txt'"), "{command}");
    assert_eq!(c.check(3, "tu-1", &command).await, None);
    assert!(c.permission(3, &command).await);
    c.hook(post_tool_use(3, "tu-1")).await;
    let deny = c.check(3, "tu-2", &command).await.unwrap();
    assert!(deny.starts_with(NOT_APPROVED_START), "{deny}");
    assert!(!c.permission(3, &command).await);
    let reports = c.coord().await.reports;
    assert!(
        reports
            .iter()
            .any(|r| r.slot == 3 && r.text == "Ran approved #1: DEMO-12 comment"),
        "{reports:?}"
    );
}

#[tokio::test]
async fn unapproved_and_skipped_are_denied() {
    let s3 = box_stub("approval-nopass-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    let raw = "acli jira workitem comment create --key DEMO-12 --body-file x";
    let deny = c.check(3, "tu-1", raw).await.unwrap();
    assert!(deny.starts_with(NOT_APPROVED_START), "{deny}");
    // Reads are never touched.
    assert_eq!(
        c.check(3, "tu-2", "acli jira workitem view DEMO-12").await,
        None
    );
    c.ask_outward(3, "Fixed.", COMMENT_CMD).await;
    assert_eq!(c.decide(1, ApprovalDecision::Skip).await, Response::Ok);
    let skip = "Overseer: Skipped: Comment on DEMO-12 (#1). Do not do it.";
    s3.read_until(&pasted(skip)).await;
    let deny = c.check(3, "tu-3", raw).await.unwrap();
    assert!(deny.starts_with(NOT_APPROVED_START), "{deny}");
    assert!(!c.permission(3, raw).await);
}

#[tokio::test]
async fn approval_limits() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c.ask_approval(9, "t", "d").await;
    assert!(is_error(&resp, "invalid slot id 9"), "{resp:?}");
    let resp = c.ask_approval(3, " ", "d").await;
    assert!(is_error(&resp, "the title is empty"), "{resp:?}");
    let resp = c.ask_approval(3, &"x".repeat(201), "d").await;
    assert!(
        is_error(&resp, "the title is longer than 200 characters"),
        "{resp:?}"
    );
    let resp = c.ask_approval(3, "t", &"x".repeat(4001)).await;
    assert!(
        is_error(&resp, "the draft is longer than 4000 characters"),
        "{resp:?}"
    );
    assert!(c.coord().await.approvals.is_empty());
}

#[tokio::test]
async fn approvals_go_when_the_session_ends() {
    let s3 = box_stub("approval-gone-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    assert!(matches!(
        c.ask_approval(3, "comment on DEMO-12", "Done.").await,
        Response::Text { .. }
    ));
    assert_eq!(c.coord().await.approvals.len(), 1);
    assert_eq!(c.request(Request::StopSlot { id: 3 }).await, Response::Ok);
    c.exited_event(3).await;
    let mut cleared = false;
    for _ in 0..40 {
        if c.coord().await.approvals.is_empty() {
            cleared = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(cleared, "approval still shown after S3 exited");
    let resp = c.decide(1, ApprovalDecision::Approve).await;
    assert!(is_error(&resp, "no approval #1 is waiting"), "{resp:?}");
}

// ---- Asks (#244) ----

impl Client {
    async fn ask_s0(&mut self, slot: u8, question: &str) -> Response {
        self.request(Request::AskS0 {
            slot,
            question: question.into(),
            kind: AskKind::Approach,
            blocking: true,
            item: Some("DEMO-12".into()),
        })
        .await
    }

    async fn answer_ask(&mut self, id: i64, reply: AskReply) -> Response {
        self.request(Request::AnswerAsk { id, reply }).await
    }
}

#[tokio::test]
async fn ask_answer_through_the_socket() {
    let (s0, s3) = (box_stub("ask-s0"), box_stub("ask-s3"));
    let d = start_daemon_with(temp_socket(), s0.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(0, &s0).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(0, HookKind::SessionStart)).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    assert_eq!(
        c.ask_s0(3, "Which retry?").await,
        Response::Text {
            text: "ask #1 is with S0; the answer will be typed in here".into()
        }
    );
    s0.read_until("Overseer: S3 asks (ask #1").await;
    let resp = c
        .request(Request::AnswerSlot {
            from: Some(0),
            ask: 1,
            answer: "Use backoff.".into(),
            source: "ticket description".into(),
        })
        .await;
    assert_eq!(resp, Response::Ok);
    s3.read_until("Overseer: S0 answers ask #1:").await;
    let asks = c.board().await.coord.asks;
    assert_eq!(asks[0].state, AskState::Answered);
    assert_eq!(asks[0].answer.as_deref(), Some("Use backoff."));
}

#[tokio::test]
async fn escalation_answered_by_the_user() {
    let s3 = box_stub("escalate-s3");
    let d = start_daemon_with(temp_socket(), s3.env()).await;
    let mut c = Client::connect(&d.socket).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    let resp = c.ask_s0(3, "Which retry?").await;
    assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
    let asks = c.coord().await.asks;
    assert_eq!(asks[0].state, AskState::Escalated);
    s3.read_until("Overseer: ask #1 is with the user.").await;
    let resp = c.answer_ask(1, AskReply::GoWithYours).await;
    assert!(is_error(&resp, "ask #1 has no default"), "{resp:?}");
    let reply = AskReply::Answer {
        text: "Use backoff.".into(),
    };
    assert_eq!(c.answer_ask(1, reply.clone()).await, Response::Ok);
    // Typed in once S3 is idle again; here it is queued for it.
    let to_s3: Vec<String> = c
        .locks()
        .await
        .relays
        .into_iter()
        .filter(|r| r.to == 3)
        .map(|r| r.text)
        .collect();
    assert!(
        to_s3.contains(&"The user answers ask #1: Use backoff.".to_string()),
        "{to_s3:?}"
    );
    let resp = c.answer_ask(1, reply).await;
    assert!(is_error(&resp, "ask #1 is not waiting"), "{resp:?}");
    assert_eq!(c.coord().await.asks[0].state, AskState::Settled);
}

#[tokio::test]
async fn status_of_a_stopped_slot_is_refused() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    let resp = c.ask_status(Some(0), 3).await;
    assert!(is_error(&resp, "S3 is not running"), "{resp:?}");
    assert!(c.coord().await.status_asked.is_empty());
}

#[tokio::test]
async fn timeline_records_state_changes() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(3).await, Response::Ok);
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    c.hook(hook(3, HookKind::Stop)).await;
    let mut texts = Vec::new();
    for _ in 0..250 {
        let coord = c.coord().await;
        let mut rows: Vec<_> = coord.reports_for(3).collect();
        rows.reverse();
        texts = rows.iter().map(|r| r.text.clone()).collect();
        if texts.len() >= 3 {
            assert!(rows.iter().all(|r| r.kind == ReportKind::State));
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(texts, ["started", "working", "idle"]);
}

/// A daemon whose default command is a stub `claude` that logs each start,
/// over stub work sources and a throwaway git repo `demo-api`.
struct PlanRig {
    s: Sources,
    repo: PathBuf,
    worktrees: PathBuf,
    work5: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl PlanRig {
    fn new(name: &str) -> PlanRig {
        let s = stub_sources(&format!("plan-{name}"), false);
        let (bin, log) = stub_claude(&s.dir.join("stub"));
        let repo = s.dir.join("repos/demo-api");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
        let worktrees = s.dir.join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();
        let work5 = s.dir.join("work5");
        std::fs::create_dir_all(&work5).unwrap();
        PlanRig {
            repo,
            worktrees: worktrees.canonicalize().unwrap(),
            work5: work5.canonicalize().unwrap(),
            s,
            bin,
            log,
        }
    }

    fn worktree(&self) -> PathBuf {
        self.worktrees.join("demo-api-DEMO-12")
    }

    async fn daemon_at(&self, socket: PathBuf) -> Daemon {
        self.daemon_with(socket, |_| {}).await
    }

    async fn daemon_with(
        &self,
        socket: PathBuf,
        adjust: impl FnOnce(&mut overseer_daemon::Config),
    ) -> Daemon {
        let state_dir = socket.parent().unwrap().join("state");
        let mut settings = overseer_daemon::Config {
            worktree_root: self.worktrees.clone(),
            current_session: self.s.dir.join("CURRENT_SESSION.md"),
            ..self.s.settings()
        };
        adjust(&mut settings);
        let cfg = DaemonConfig {
            socket: socket.clone(),
            default_command: vec![self.bin.to_string_lossy().into_owned()],
            env: self.s.env(),
            state_dir: state_dir.clone(),
            files: overseer_daemon::SettingsFiles::in_dir(&state_dir),
            hook_program: PathBuf::from("/bin/true"),
            holder_program: Some(HOLDER.into()),
            settings,
            patterns: default_patterns(),
        };
        let task = tokio::spawn(run(cfg));
        for _ in 0..100 {
            if UnixStream::connect(&socket).await.is_ok() {
                return Daemon {
                    socket,
                    state_dir,
                    task,
                    keep: false,
                };
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon did not come up");
    }

    /// A daemon and a client that has loaded the work items.
    async fn start(&self) -> (Daemon, Client) {
        let d = self.daemon_at(temp_socket()).await;
        let mut c = Client::connect(&d.socket).await;
        c.refresh().await;
        (d, c)
    }

    /// Everything the stub `claude` logged.
    fn calls(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// How many sessions the default command started.
    fn starts(&self) -> usize {
        self.calls().matches("|--session-id").count()
    }

    fn slot4(&self) -> PlanSlot {
        PlanSlot {
            slot: 4,
            label: String::new(),
            items: vec!["DEMO-12".into()],
            moves: vec![],
            targets: vec![PlanTarget {
                target: "repo:demo-api:main".into(),
                reason: Some("merge".into()),
            }],
            worktree: Some(PlanWorktree {
                repo: self.repo.clone(),
                ticket: "DEMO-12".into(),
            }),
            cwd: None,
            kickoff: "Start with the parser.".into(),
            rules: vec![],
        }
    }

    fn slot3(&self) -> PlanSlot {
        PlanSlot {
            slot: 3,
            label: String::new(),
            items: vec!["ov-4".into()],
            moves: vec![],
            targets: vec![],
            worktree: None,
            cwd: None,
            kickoff: "Pick this up next.".into(),
            rules: vec![],
        }
    }

    fn slot5(&self) -> PlanSlot {
        PlanSlot {
            slot: 5,
            label: "lane five".into(),
            items: vec![],
            moves: vec![],
            targets: vec![],
            worktree: None,
            cwd: Some(self.work5.clone()),
            kickoff: "Look at the logs.".into(),
            rules: vec![],
        }
    }
}

fn plan_of(slots: Vec<PlanSlot>) -> Plan {
    Plan {
        summary: "Two lanes".into(),
        slots,
    }
}

impl Client {
    async fn propose(&mut self, from: Option<u8>, plan: Plan) -> Response {
        self.request(Request::ProposePlan { from, plan }).await
    }

    async fn approve(&mut self, id: i64, plan: Plan) -> Response {
        self.request(Request::DecidePlan {
            id,
            from: None,
            decision: PlanDecision::Approve { plan },
        })
        .await
    }

    async fn reject(&mut self, id: i64, reason: &str) -> Response {
        self.request(Request::DecidePlan {
            id,
            from: None,
            decision: PlanDecision::Reject {
                reason: reason.into(),
            },
        })
        .await
    }

    async fn plan_record(&mut self, id: i64) -> overseer_proto::PlanRecord {
        self.coord()
            .await
            .plans
            .into_iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("no plan {id}"))
    }
}

/// S0 and S3 running as stubs that draw Claude's input box, both idle.
async fn live_s0_and_s3(c: &mut Client, name: &str) -> (BoxStub, BoxStub) {
    let (s0, s3) = (
        box_stub(&format!("{name}-s0")),
        box_stub(&format!("{name}-s3")),
    );
    c.start_stub(0, &s0).await;
    c.start_stub(3, &s3).await;
    c.hook(hook(0, HookKind::SessionStart)).await;
    c.hook(hook(3, HookKind::SessionStart)).await;
    (s0, s3)
}

#[tokio::test]
async fn propose_from_a_worker_is_refused() {
    let rig = PlanRig::new("worker");
    let (_d, mut c) = rig.start().await;
    let resp = c.propose(Some(3), plan_of(vec![rig.slot4()])).await;
    assert!(
        is_error(&resp, "only the coordinator (S0) can propose a plan"),
        "{resp:?}"
    );
    assert!(c.coord().await.plans.is_empty());
}

#[tokio::test]
async fn proposed_plan_is_pending_and_announced() {
    let rig = PlanRig::new("announce");
    let (_d, mut c) = rig.start().await;
    // S2 owns the ticket, so a bead under it is a warning, not a refusal.
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    let mut s4 = rig.slot4();
    s4.items = vec!["ov-1".into()];
    let resp = c.propose(Some(0), plan_of(vec![s4])).await;
    assert_eq!(
        resp,
        Response::Text {
            text: "Plan 1 is waiting for Demo.".into()
        }
    );
    let event = c.coord_event().await;
    assert_eq!(event.plans.len(), 1);
    assert_eq!(event.plans[0].state, PlanState::Pending);
    assert_eq!(
        event.plans[0].warnings,
        vec!["This bead is under DEMO-12, owned by S2. Assign to S4 anyway?".to_string()]
    );
    assert_eq!(event.pending_plan().unwrap().id, 1);
}

#[tokio::test]
async fn new_plan_supersedes_the_old() {
    let rig = PlanRig::new("supersede");
    let (_d, mut c) = rig.start().await;
    let first = c.propose(None, plan_of(vec![rig.slot4()])).await;
    assert_eq!(
        first,
        Response::Text {
            text: "Plan 1 is waiting for Demo.".into()
        }
    );
    let second = c.propose(Some(0), plan_of(vec![rig.slot5()])).await;
    match second {
        Response::Text { text } => assert!(
            text == "Plan 2 is waiting for Demo. It replaces plan 1.",
            "{text}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(c.plan_record(1).await.state, PlanState::Superseded);
    assert_eq!(c.plan_record(2).await.state, PlanState::Pending);
}

#[tokio::test]
async fn approve_runs_every_step() {
    let rig = PlanRig::new("approve");
    let (_d, mut c) = rig.start().await;
    let (s0, s3) = live_s0_and_s3(&mut c, "approve").await;
    let plan = plan_of(vec![rig.slot4(), rig.slot3()]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    let resp = c.approve(1, plan).await;
    let text = match resp {
        Response::Text { text } => text,
        other => panic!("{other:?}"),
    };
    let wt = rig.worktree();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "S3: assigned ov-4".to_string(),
            "S3: kickoff queued".to_string(),
            "S4: assigned DEMO-12".to_string(),
            format!("S4: worktree {} created", wt.display()),
            "S4: holds repo:demo-api:main".to_string(),
            format!("S4: started in {}", wt.display()),
        ]
    );

    let work = c.work().await;
    assert_eq!(item(&work, "DEMO-12").owner, Some(4));
    assert_eq!(item(&work, "ov-4").owner, Some(3));
    let locks = c.locks().await;
    assert!(
        holds(&locks).contains(&("repo:demo-api:main".to_string(), 4, ClaimKind::Claim)),
        "{:?}",
        holds(&locks)
    );
    assert!(wt.is_dir());

    rig.starts_reach(1).await;
    let calls = rig.calls();
    assert!(calls.starts_with(&format!("{}|", wt.display())), "{calls}");
    let prompt = calls.split_once(" -- ").unwrap().1;
    assert!(prompt.contains("DEMO-12"), "{prompt}");
    assert!(prompt.contains(&wt.display().to_string()), "{prompt}");
    assert!(prompt.contains("Start with the parser."), "{prompt}");
    assert!(
        prompt.contains("You hold these targets: repo:demo-api:main"),
        "{prompt}"
    );

    s3.read_until("Pick this up next.").await;
    let told = s0.read_until("Demo approved plan 1.").await;
    assert!(told.contains("S4: holds repo:demo-api:main"), "{told}");
    assert!(told.contains("S3: kickoff queued"), "{told}");

    let record = c.plan_record(1).await;
    assert_eq!(record.state, PlanState::Approved);
    assert!(!record.edited);
    assert_eq!(record.outcome, lines);
}

/// Plan 2's kickoff replaces plan 1's while S3 is too busy to have had it.
#[tokio::test]
async fn a_newer_plans_kickoff_replaces_the_pending_one() {
    let rig = PlanRig::new("replace-kickoff");
    let (_d, mut c) = rig.start().await;
    let (_s0, s3) = live_s0_and_s3(&mut c, "replace-kickoff").await;
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    let first = plan_of(vec![rig.slot3()]);
    assert!(matches!(
        c.propose(Some(0), first.clone()).await,
        Response::Text { .. }
    ));
    assert!(matches!(c.approve(1, first).await, Response::Text { .. }));
    let mut later = rig.slot3();
    later.kickoff = "Drop that, look at the logs.".into();
    let second = plan_of(vec![later]);
    // S3's kickoff is not done yet, so no new entry for it (#244).
    match c.propose(Some(0), second.clone()).await {
        Response::Error { message } => assert_eq!(
            message,
            "S3 has a kickoff in progress; it must finish (or the slot be stopped) before a new plan entry"
        ),
        other => panic!("{other:?}"),
    }
    // S0 cancels it, and S3 can take the new entry.
    let cancelled = c
        .request(Request::CancelKickoff {
            from: Some(0),
            slot: 3,
        })
        .await;
    assert!(matches!(cancelled, Response::Text { .. }), "{cancelled:?}");
    assert!(matches!(
        c.propose(Some(0), second.clone()).await,
        Response::Text { .. }
    ));
    assert!(matches!(c.approve(2, second).await, Response::Text { .. }));
    let v = c.locks().await;
    let mut to_s3: Vec<_> = v
        .relays
        .iter()
        .filter(|r| r.to == 3 && r.kind != RelayKind::Note)
        .map(|r| (r.id, r.kind.clone(), r.state, r.drop_reason.clone()))
        .collect();
    to_s3.sort_by_key(|r| r.0);
    let to_s3: Vec<_> = to_s3.into_iter().map(|(_, k, s, d)| (k, s, d)).collect();
    // Each plan's brief, then its kickoff steps on their own.
    let dropped = (
        RelayKind::Kickoff { plan: 1 },
        RelayState::Dropped,
        Some("replaced by plan 2's kickoff".to_string()),
    );
    let pending = (RelayKind::Kickoff { plan: 2 }, RelayState::Pending, None);
    assert_eq!(
        to_s3,
        vec![dropped.clone(), dropped, pending.clone(), pending]
    );
    // Only plan 2's kickoff is typed in once S3 is idle.
    c.hook(hook(3, HookKind::Stop)).await;
    let got = s3.read_until("Drop that, look at the logs.").await;
    assert!(!got.contains("Pick this up next."), "{got}");
}

#[tokio::test]
async fn go_through_the_socket() {
    let rig = PlanRig::new("go-socket");
    let (_d, mut c) = rig.start().await;
    let (_s0, s3) = live_s0_and_s3(&mut c, "go-socket").await;
    c.hook(hook(3, HookKind::UserPromptSubmit)).await;
    let mut entry = rig.slot4();
    entry.slot = 3;
    entry.targets = vec![];
    let p = plan_of(vec![entry]);
    assert!(matches!(
        c.propose(Some(0), p.clone()).await,
        Response::Text { .. }
    ));
    assert!(matches!(c.approve(1, p).await, Response::Text { .. }));
    let k = c.coord().await.kickoffs;
    assert_eq!(k[0].item, "DEMO-12");
    // S0 is running, so it was asked for outside context.
    let ask = k[0].context_ask.expect("a context ask");
    assert_eq!(c.coord().await.asks[0].id, ask);
    let resp = c
        .request(Request::RequestGo {
            slot: 3,
            plan: "Fix the parser.".into(),
            checks: vec![],
            approvals: vec![],
            targets: vec![],
            split: None,
            move_commands: vec![
                "acli jira workitem transition --key DEMO-12 --status \"In Progress\"".into(),
            ],
            move_comment: String::new(),
        })
        .await;
    assert_eq!(
        resp,
        Response::Text {
            text: "The kickoff for DEMO-12 is on the board; wait for go.".into()
        }
    );
    // The move shows on the card, not in the approval list.
    let v = c.coord().await;
    assert!(v.approvals.is_empty());
    assert!(v.kickoffs[0].move_approval.is_some());
    let resp = c
        .request(Request::DecideKickoff {
            slot: 3,
            decision: overseer_proto::KickoffDecision::Go,
        })
        .await;
    assert_eq!(resp, Response::Ok);
    c.hook(hook(3, HookKind::Stop)).await;
    let got = s3.read_until("Go on DEMO-12.").await;
    assert!(got.contains("Run exactly this, once:"), "{got}");
    assert_eq!(
        c.coord().await.kickoffs[0].state,
        overseer_proto::KickoffState::Go
    );
}

#[tokio::test]
async fn approve_with_edits_says_so() {
    let rig = PlanRig::new("edits");
    let (_d, mut c) = rig.start().await;
    let (s0, s3) = live_s0_and_s3(&mut c, "edits").await;
    let proposed = plan_of(vec![rig.slot4(), rig.slot3()]);
    assert!(matches!(
        c.propose(Some(0), proposed).await,
        Response::Text { .. }
    ));
    let edited = plan_of(vec![rig.slot4()]);
    let resp = c.approve(1, edited.clone()).await;
    assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
    s0.read_until("Demo approved plan 1 with edits.").await;
    let record = c.plan_record(1).await;
    assert!(record.edited);
    assert_eq!(record.plan, edited);
    // Only S4 ran: S3 got no kickoff and ov-4 has no owner.
    rig.starts_reach(1).await;
    assert_eq!(rig.starts(), 1);
    assert_eq!(item(&c.work().await, "ov-4").owner, None);
    s3.reads_nothing_for(1).await;
}

#[tokio::test]
async fn approve_moves_an_item_another_slot_owns() {
    let rig = PlanRig::new("moves");
    let (_d, mut c) = rig.start().await;
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    let mut s5 = rig.slot5();
    s5.moves = vec!["DEMO-12".into()];
    let plan = plan_of(vec![s5]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    assert_eq!(
        c.plan_record(1).await.warnings,
        ["DEMO-12 moves S2 -> S5".to_string()]
    );
    let text = match c.approve(1, plan).await {
        Response::Text { text } => text,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text.lines().next(),
        Some("S5: assigned DEMO-12 (moved from S2)"),
        "{text}"
    );
    assert_eq!(item(&c.work().await, "DEMO-12").owner, Some(5));
}

#[tokio::test]
async fn approval_revalidates() {
    let rig = PlanRig::new("revalidate");
    let (_d, mut c) = rig.start().await;
    let plan = plan_of(vec![rig.slot4()]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    // Demo assigns the ticket by hand before approving.
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    let resp = c.approve(1, plan).await;
    assert_eq!(
        resp,
        Response::Error {
            message: "DEMO-12 is owned by S2".into()
        }
    );
    assert_eq!(c.plan_record(1).await.state, PlanState::Pending);
    assert!(matches!(c.list().await[4].state, SlotState::Empty));
    assert_eq!(rig.starts(), 0);
    assert!(!rig.worktree().exists());
}

#[tokio::test]
async fn second_approval_is_refused() {
    let rig = PlanRig::new("twice");
    let (d, mut c1) = rig.start().await;
    let mut c2 = Client::connect(&d.socket).await;
    let plan = plan_of(vec![rig.slot4()]);
    assert!(matches!(
        c1.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    let (a, b) = tokio::join!(c1.approve(1, plan.clone()), c2.approve(1, plan));
    let (oks, errs): (Vec<_>, Vec<_>) = [a, b]
        .into_iter()
        .partition(|r| matches!(r, Response::Text { .. }));
    assert_eq!(oks.len(), 1, "{oks:?} {errs:?}");
    assert_eq!(
        errs,
        [Response::Error {
            message: "plan 1 is no longer pending".into()
        }]
    );
    rig.starts_reach(1).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.starts(), 1);
}

impl PlanRig {
    async fn starts_reach(&self, n: usize) {
        for _ in 0..100 {
            if self.starts() >= n {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("stub started {} times, wanted {n}", self.starts());
    }
}

#[tokio::test]
async fn a_failing_slot_does_not_stop_the_others() {
    let rig = PlanRig::new("failing");
    let (_d, mut c) = rig.start().await;
    // A plain folder where S4's worktree would go.
    std::fs::create_dir_all(rig.worktree()).unwrap();
    let plan = plan_of(vec![rig.slot4(), rig.slot5()]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    let text = match c.approve(1, plan).await {
        Response::Text { text } => text,
        other => panic!("{other:?}"),
    };
    let wt = rig.worktree();
    let failed = format!(
        "S4: worktree {0} failed: {0} exists and is not a worktree of {1}; the rest of S4's plan was skipped",
        wt.display(),
        rig.repo.display()
    );
    assert!(text.lines().any(|l| l == failed), "{text}");
    assert!(
        text.lines()
            .any(|l| l == format!("S5: started in {}", rig.work5.display())),
        "{text}"
    );
    // S4 stopped after its items; S5 started.
    assert!(matches!(c.list().await[4].state, SlotState::Empty));
    rig.starts_reach(1).await;
    assert!(rig
        .calls()
        .starts_with(&format!("{}|", rig.work5.display())));
    assert_eq!(c.locks().await.claims.len(), 0);
}

#[tokio::test]
async fn reject_tells_s0() {
    let rig = PlanRig::new("reject");
    let (_d, mut c) = rig.start().await;
    let (s0, _s3) = live_s0_and_s3(&mut c, "reject").await;
    assert!(matches!(
        c.propose(Some(0), plan_of(vec![rig.slot4()])).await,
        Response::Text { .. }
    ));
    assert_eq!(c.reject(1, "not today").await, Response::Ok);
    s0.read_until("Demo rejected plan 1: not today").await;
    assert_eq!(c.plan_record(1).await.state, PlanState::Rejected);
    assert_eq!(rig.starts(), 0);
    // A decided plan cannot be decided again.
    let resp = c.reject(1, "").await;
    assert!(is_error(&resp, "plan 1 is no longer pending"), "{resp:?}");
}

#[tokio::test]
async fn decide_from_a_slot_is_refused() {
    let rig = PlanRig::new("slotdecide");
    let (_d, mut c) = rig.start().await;
    let plan = plan_of(vec![rig.slot4()]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    for decision in [
        PlanDecision::Approve { plan: plan.clone() },
        PlanDecision::Reject {
            reason: String::new(),
        },
    ] {
        let resp = c
            .request(Request::DecidePlan {
                id: 1,
                from: Some(0),
                decision,
            })
            .await;
        assert!(
            is_error(&resp, "only Demo can approve or reject a plan"),
            "{resp:?}"
        );
    }
    assert_eq!(c.plan_record(1).await.state, PlanState::Pending);
    assert_eq!(rig.starts(), 0);
}

#[tokio::test]
async fn pending_plan_survives_a_restart_and_approved_never_reruns() {
    let rig = PlanRig::new("restart");
    let (d, mut c) = rig.start().await;
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    let mut s4 = rig.slot4();
    s4.items = vec!["ov-1".into()];
    let plan = plan_of(vec![s4]);
    assert!(matches!(
        c.propose(Some(0), plan.clone()).await,
        Response::Text { .. }
    ));
    let warnings = c.plan_record(1).await.warnings;
    assert_eq!(warnings.len(), 1);
    drop(c);

    let socket = shutdown(d).await;
    let d = rig.daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    let record = c.plan_record(1).await;
    assert_eq!(record.state, PlanState::Pending);
    assert_eq!(record.warnings, warnings);
    c.refresh().await;
    let resp = c.approve(1, plan).await;
    assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
    rig.starts_reach(1).await;
    drop(c);

    let socket = shutdown(d).await;
    let d = rig.daemon_at(socket).await;
    let mut c = Client::connect(&d.socket).await;
    let record = c.plan_record(1).await;
    assert_eq!(record.state, PlanState::Approved);
    assert!(!record.outcome.is_empty());
    sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.starts(), 1);
    let resp = c.approve(1, plan_of(vec![rig.slot4()])).await;
    assert!(is_error(&resp, "plan 1 is no longer pending"), "{resp:?}");
}

async fn kickoff_text_of(c: &mut Client, slot: u8) -> String {
    match c.request(Request::Kickoff { slot }).await {
        Response::Text { text } => text,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn manual_kickoff_names_targets_and_current_session() {
    let rig = PlanRig::new("manual-kickoff");
    let (_d, mut c) = rig.start().await;
    assert_eq!(c.assign("DEMO-12", 3, false, false).await, Response::Ok);
    assert!(matches!(
        c.request(claim_target(3, "repo:demo-api:main", None)).await,
        Response::Ok | Response::Text { .. }
    ));
    let text = kickoff_text_of(&mut c, 3).await;
    assert!(text.contains("DEMO-12"), "{text}");
    assert!(
        text.contains("You hold these targets: repo:demo-api:main"),
        "{text}"
    );
    assert!(text.contains("Keep your section of"), "{text}");
    assert!(
        text.contains(&rig.s.dir.join("CURRENT_SESSION.md").display().to_string()),
        "{text}"
    );
}

/// A slot working in a folder under `worktree_root` is told to work there; a
/// slot working anywhere else is not.
#[tokio::test]
async fn manual_kickoff_names_the_worktree_only_under_the_root() {
    let rig = PlanRig::new("manual-kickoff-wt");
    let (_d, mut c) = rig.start().await;
    let wt = rig.worktrees.join("demo-api-DEMO-12");
    std::fs::create_dir_all(&wt).unwrap();
    assert_eq!(c.assign("DEMO-12", 3, false, false).await, Response::Ok);
    let start = |cwd: PathBuf| Request::StartSlot {
        id: 3,
        label: "t3".into(),
        cwd,
        command: None,
        prompt: None,
    };
    assert_eq!(c.request(start(rig.work5.clone())).await, Response::Ok);
    let text = kickoff_text_of(&mut c, 3).await;
    assert!(!text.contains("Work in "), "{text}");
    assert_eq!(c.request(Request::StopSlot { id: 3 }).await, Response::Ok);
    // StopSlot answers before the process has gone; a start before the exit
    // event can find the slot still running.
    c.exited_event(3).await;
    // The ended session released its item; the next one is assigned afresh.
    let mut released = false;
    for _ in 0..40 {
        if item(&c.work().await, "DEMO-12").owner.is_none() {
            released = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(released, "DEMO-12 still owned after S3 exited");
    assert_eq!(c.assign("DEMO-12", 3, false, false).await, Response::Ok);
    assert_eq!(c.request(start(wt.clone())).await, Response::Ok);
    let text = kickoff_text_of(&mut c, 3).await;
    assert!(
        text.contains(&format!("Work in {}.", wt.display())),
        "{text}"
    );
}

/// The plan view re-checks an edited plan: dropping the slot a warning is
/// about drops the warning, and a plan with nothing left is refused.
#[tokio::test]
async fn check_plan_recomputes_warnings_for_an_edited_plan() {
    let rig = PlanRig::new("check");
    let (_d, mut c) = rig.start().await;
    assert_eq!(c.assign("DEMO-12", 2, false, false).await, Response::Ok);
    let mut s4 = rig.slot4();
    s4.items = vec!["ov-1".into()];
    let check = |plan: Plan| Request::CheckPlan { plan };
    assert_eq!(
        c.request(check(plan_of(vec![s4, rig.slot5()]))).await,
        Response::PlanCheck {
            warnings: vec![
                "This bead is under DEMO-12, owned by S2. Assign to S4 anyway?".to_string()
            ],
            refusal: None,
        }
    );
    assert_eq!(
        c.request(check(plan_of(vec![rig.slot5()]))).await,
        Response::PlanCheck {
            warnings: vec![],
            refusal: None,
        }
    );
    assert_eq!(
        c.request(check(plan_of(vec![]))).await,
        Response::PlanCheck {
            warnings: vec![],
            refusal: Some("the plan has no slots".into()),
        }
    );
    // Checking records nothing.
    assert!(c.coord().await.plans.is_empty());
}

#[tokio::test]
async fn a_refused_notes_folder_puts_a_notice_on_the_board() {
    // The default notes folder already holds someone else's files.
    let notes = tempfile::tempdir().unwrap();
    std::fs::write(notes.path().join("README.md"), "not notes\n").unwrap();
    let settings = overseer_daemon::Config {
        brain_dir: notes.path().to_path_buf(),
        notes_owned: true,
        brain_writer: true,
        ..offline_settings()
    };
    let socket = temp_socket();
    let d = start_daemon_cfg(
        socket.clone(),
        overseer_daemon::EnvSource::Inherit,
        settings.clone(),
    )
    .await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.work().await;
    let for_s0: Vec<_> = v.notices.iter().filter(|n| n.slot == 0).collect();
    assert_eq!(for_s0.len(), 1, "{:?}", v.notices);
    let text = &for_s0[0].text;
    assert!(text.contains(&notes.path().display().to_string()), "{text}");
    assert!(text.contains("no .overseer-notes marker"), "{text}");
    assert!(text.contains("set notes_dir"), "{text}");
    assert!(!notes.path().join(".overseer-notes").exists());
    assert!(!notes.path().join(".git").exists());
    drop(c);
    drop(d);
    // A restart with the folder still refused does not stack a second copy.
    let d = start_daemon_cfg(socket, overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    let v = c.work().await;
    assert_eq!(v.notices.iter().filter(|n| n.slot == 0).count(), 1);
}

#[tokio::test]
async fn an_ended_session_gets_its_logs_checked_and_its_times_recorded() {
    // An empty folder Overseer owns: it becomes a git vault at start.
    let notes = tempfile::tempdir().unwrap();
    let settings = overseer_daemon::Config {
        brain_dir: notes.path().to_path_buf(),
        notes_owned: true,
        brain_writer: true,
        backup_mins: 0,
        push: false,
        current_session: notes.path().join("home/.claude/CURRENT_SESSION.md"),
        session_log_min_mins: 0,
        ..offline_settings()
    };
    let d = start_daemon_cfg(temp_socket(), overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    // The session writes a log with no outcome or highlights.
    let day = overseer_daemon::brain::paths::local_date(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
    );
    let name = format!(
        "{:04}-{:02}-{:02}-s2-demo-lane",
        day.year, day.month, day.day
    );
    let log = notes.path().join(format!("Sessions/{name}.md"));
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(
        &log,
        "---\noutcome: null\nhighlights: []\n---\n# DEMO-12 demo lane\n\n**Time**: 08:00 - 08:05\n",
    )
    .unwrap();
    // S0 has a session, so the relay to it is kept.
    assert_eq!(c.start(0).await, Response::Ok);
    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    let text = loop {
        if let Frame::Event(Event::WorkChanged(v)) = c.recv().await.unwrap() {
            if let Some(n) = v.notices.iter().find(|n| n.slot == 2) {
                break n.text.clone();
            }
        }
    };
    assert!(text.starts_with("Session log check for S2 ("), "{text}");
    assert!(
        text.contains(&format!("{name}.md has no outcome or highlights")),
        "{text}"
    );
    let runs_rel = format!(
        "Sessions/Runs/{:04}-{:02}-{:02}-runs.jsonl",
        day.year, day.month, day.day
    );
    assert!(
        text.contains(&format!("The real times are in {runs_rel}.")),
        "{text}"
    );
    // The same text went to S0 as a relay from Overseer.
    let locks = c.locks().await;
    assert!(
        locks
            .relays
            .iter()
            .any(|r| r.to == 0 && r.from == Sender::Overseer && r.text == text),
        "{:?}",
        locks.relays
    );
    // The run's real times are recorded and committed.
    let runs = notes.path().join(&runs_rel);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let line = loop {
        let logged = std::process::Command::new("git")
            .args(["log", "--format=%s", "-1", "--", &runs_rel])
            .current_dir(notes.path())
            .output()
            .unwrap();
        if String::from_utf8_lossy(&logged.stdout).trim() == "S2 run times" {
            break std::fs::read_to_string(&runs).unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no commit of the run times"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let row: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(row["slot"], "S2");
    assert_eq!(row["logs"], serde_json::json!([name]));
    assert!(row["ended"].as_i64().unwrap() >= row["started"].as_i64().unwrap());
}

#[tokio::test]
async fn a_clear_ends_a_stretch_records_it_and_asks_for_a_part_log() {
    let notes = tempfile::tempdir().unwrap();
    let settings = overseer_daemon::Config {
        brain_dir: notes.path().to_path_buf(),
        notes_owned: true,
        brain_writer: true,
        backup_mins: 0,
        push: false,
        current_session: notes.path().join("home/.claude/CURRENT_SESSION.md"),
        session_log_min_mins: 0,
        ..offline_settings()
    };
    let d = start_daemon_cfg(temp_socket(), overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let in_transcript = |kind, id: &str| HookEvent {
        session_id: Some(id.into()),
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart, "demo-transcript-a"))
        .await;
    c.hook(in_transcript(
        HookKind::UserPromptSubmit,
        "demo-transcript-a",
    ))
    .await;
    c.hook(in_transcript(HookKind::Stop, "demo-transcript-a"))
        .await;
    // `/clear`: the same session starts a new transcript.
    c.hook(in_transcript(HookKind::SessionStart, "demo-transcript-b"))
        .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let relay = loop {
        let locks = c.locks().await;
        if let Some(r) = locks
            .relays
            .iter()
            .find(|r| r.to == 2 && r.from == Sender::Overseer && r.text.contains("was cleared"))
        {
            break r.text.clone();
        }
        assert!(std::time::Instant::now() < deadline, "{:?}", locks.relays);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        relay.starts_with("S2 was cleared after work from "),
        "{relay}"
    );
    assert!(relay.contains("write a new session log"), "{relay}");
    assert!(relay.contains("Leave the Time lines of earlier logs as they are."));
    // The stretch is recorded as the slot's activity.
    let day = overseer_daemon::brain::paths::local_date(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64,
    );
    let runs_rel = format!(
        "Sessions/Runs/{:04}-{:02}-{:02}-runs.jsonl",
        day.year, day.month, day.day
    );
    let line = loop {
        let logged = std::process::Command::new("git")
            .args(["log", "--format=%s", "-1", "--", &runs_rel])
            .current_dir(notes.path())
            .output()
            .unwrap();
        if String::from_utf8_lossy(&logged.stdout).trim() == "S2 activity" {
            break std::fs::read_to_string(notes.path().join(&runs_rel)).unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no commit of the activity"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let row: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(row["kind"], "activity");
    assert_eq!(row["slot"], "S2");
    assert_eq!(row["session"], "demo-transcript-a");
    assert!(row["ended"].as_i64().unwrap() >= row["started"].as_i64().unwrap());
}

#[tokio::test]
async fn ended_sessions_are_saved_as_transcripts_and_a_missing_journal_entry_is_written() {
    let notes = tempfile::tempdir().unwrap();
    let jsonl = tempfile::tempdir().unwrap();
    let settings = overseer_daemon::Config {
        brain_dir: notes.path().to_path_buf(),
        notes_owned: true,
        brain_writer: true,
        backup_mins: 0,
        push: false,
        current_session: notes.path().join("home/.claude/CURRENT_SESSION.md"),
        session_log_min_mins: 0,
        ..offline_settings()
    };
    let d = start_daemon_cfg(temp_socket(), overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(0).await, Response::Ok);
    assert_eq!(c.start(2).await, Response::Ok);
    let record = |text: &str| {
        format!(
            "{{\"type\":\"user\",\"timestamp\":\"2026-12-10T09:00:00Z\",\"message\":{{\"content\":\"{text}\"}}}}\n"
        )
    };
    let path_a = jsonl.path().join("demo-transcript-a.jsonl");
    let path_b = jsonl.path().join("demo-transcript-b.jsonl");
    std::fs::write(&path_a, record("first prompt for DEMO-12")).unwrap();
    std::fs::write(&path_b, record("second prompt after the clear")).unwrap();
    let in_transcript = |kind, id: &str, path: &std::path::Path| HookEvent {
        session_id: Some(id.into()),
        transcript_path: Some(path.to_string_lossy().into_owned()),
        ..hook(2, kind)
    };
    for kind in [
        HookKind::SessionStart,
        HookKind::UserPromptSubmit,
        HookKind::Stop,
    ] {
        c.hook(in_transcript(kind, "demo-transcript-a", &path_a))
            .await;
    }
    ledger_until(
        &d.state_dir,
        "the first transcript",
        |l| l.transcript(2).unwrap(),
        |t| t.is_some(),
    )
    .await;
    // `/clear`: a new transcript in the same session.
    for kind in [
        HookKind::SessionStart,
        HookKind::UserPromptSubmit,
        HookKind::Stop,
    ] {
        c.hook(in_transcript(kind, "demo-transcript-b", &path_b))
            .await;
    }
    assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
    let day = overseer_daemon::brain::paths::local_date(now_secs());
    let folder = format!(
        "Sessions/{:04}/{:02}-{}",
        day.year, day.month, day.month_name
    );
    let stem = format!(
        "{folder}/{:04}-{:02}-{:02}-s2-t2-transcript",
        day.year, day.month, day.day
    );
    let committed = |rel: &str| {
        let out = std::process::Command::new("git")
            .args(["log", "--format=%s", "-1", "--", rel])
            .current_dir(notes.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let journal_rel = overseer_daemon::brain::paths::fill_template(
        &overseer_daemon::Config::default().journal_path,
        now_secs(),
        0,
        "",
    );
    loop {
        let done = committed(&format!("{stem}-part2.md")) == "S2 transcript"
            && std::fs::read_to_string(notes.path().join(&journal_rel))
                .is_ok_and(|j| j.contains("(written by Overseer)"));
        if done {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "transcripts or journal entry missing"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The cleared transcript and the last one, each in its own file.
    assert_eq!(committed(&format!("{stem}.md")), "S2 transcript");
    let first = std::fs::read_to_string(notes.path().join(format!("{stem}.md"))).unwrap();
    assert!(
        first.starts_with("---\ntype: session-transcript\nslot: S2\n"),
        "{first}"
    );
    assert!(first.contains("first prompt for DEMO-12"), "{first}");
    assert!(!first.contains("second prompt"), "{first}");
    let second = std::fs::read_to_string(notes.path().join(format!("{stem}-part2.md"))).unwrap();
    assert!(second.contains("second prompt after the clear"), "{second}");
    // S2 wrote no journal entry, so Overseer wrote one that links both.
    let journal = std::fs::read_to_string(notes.path().join(&journal_rel)).unwrap();
    assert!(
        journal.contains("S2 wrote no journal entry during this session"),
        "{journal}"
    );
    assert!(
        journal.contains(&format!("[[{stem}]], [[{stem}-part2]]")),
        "{journal}"
    );
    // The slot's card and S0 are told.
    let notice_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let v = c.work().await;
        let locks = c.locks().await;
        let noticed = v
            .notices
            .iter()
            .any(|n| n.slot == 2 && n.text.starts_with("Journal check for S2"));
        let relayed = locks
            .relays
            .iter()
            .any(|r| r.to == 0 && r.text.starts_with("Journal check for S2"));
        if noticed && relayed {
            break;
        }
        assert!(
            std::time::Instant::now() < notice_deadline,
            "{:?}",
            v.notices
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// What `read` gets from the daemon's ledger in `state_dir`, polled until
/// `done` holds for it.
async fn ledger_until<T: std::fmt::Debug>(
    state_dir: &std::path::Path,
    what: &str,
    read: impl Fn(&overseer_daemon::ledger::Ledger) -> T,
    done: impl Fn(&T) -> bool,
) -> T {
    let ledger = overseer_daemon::ledger::Ledger::open(&state_dir.join("overseer.db")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let got = read(&ledger);
        if done(&got) {
            return got;
        }
        assert!(std::time::Instant::now() < deadline, "{what}: {got:?}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn stretch_rows_are_written_as_work_happens() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let in_transcript = |kind, id: &str| HookEvent {
        session_id: Some(id.into()),
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart, "demo-transcript-a"))
        .await;
    c.hook(in_transcript(
        HookKind::UserPromptSubmit,
        "demo-transcript-a",
    ))
    .await;
    let rows = ledger_until(
        &d.state_dir,
        "a running stretch row",
        |l| l.stretches_since(0).unwrap(),
        |r| !r.is_empty(),
    )
    .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].slot, rows[0].session.as_str()),
        (2, "demo-transcript-a")
    );
    assert_eq!(rows[0].ended, None);
    // `/clear`: the stretch before it ends; the new one has no work yet.
    c.hook(in_transcript(HookKind::SessionStart, "demo-transcript-b"))
        .await;
    let rows = ledger_until(
        &d.state_dir,
        "the stretch ended",
        |l| l.stretches_since(0).unwrap(),
        |r| r.iter().any(|s| s.ended.is_some()),
    )
    .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].session, "demo-transcript-a");
    assert!(rows[0].ended.unwrap() >= rows[0].last, "{rows:?}");
}

#[tokio::test]
async fn idle_waits_are_written_as_they_happen() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let in_transcript = |kind| HookEvent {
        session_id: Some("demo-transcript-a".into()),
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart)).await;
    c.hook(in_transcript(HookKind::UserPromptSubmit)).await;
    c.hook(in_transcript(HookKind::Stop)).await;
    c.hook(HookEvent {
        notification_type: Some("idle_prompt".into()),
        ..in_transcript(HookKind::Notification)
    })
    .await;
    let waits = ledger_until(
        &d.state_dir,
        "an open wait",
        |l| l.waits_since(0).unwrap(),
        |w| !w.is_empty(),
    )
    .await;
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert_eq!(
        (waits[0].slot, waits[0].session.as_str()),
        (2, "demo-transcript-a")
    );
    assert_eq!(waits[0].end, None);
    // The next prompt ends the wait.
    c.hook(in_transcript(HookKind::UserPromptSubmit)).await;
    let waits = ledger_until(
        &d.state_dir,
        "the wait closed",
        |l| l.waits_since(0).unwrap(),
        |w| w.iter().all(|x| x.end.is_some()),
    )
    .await;
    assert_eq!(waits.len(), 1, "{waits:?}");
    assert!(waits[0].end.unwrap() >= waits[0].start, "{waits:?}");
}

#[tokio::test]
async fn sessions_start_without_the_api_tokens() {
    let dir = std::env::temp_dir().join(format!("ovs-tokens-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("env.log");
    let bin = dir.join("show-env");
    write_script(
        &bin,
        &format!(
            "env > '{tmp}'; mv '{tmp}' '{log}'; exec cat",
            tmp = dir.join("env.tmp").display(),
            log = log.display()
        ),
    );
    let env = overseer_daemon::EnvSource::InheritWith(vec![
        ("ATLASSIAN_API_TOKEN".into(), "demo-jira-secret".into()),
        ("BITBUCKET_API_TOKEN".into(), "demo-bb-secret".into()),
        ("DEMO_KEPT".into(), "yes".into()),
    ]);
    let d = start_daemon_with(temp_socket(), env).await;
    let mut c = Client::connect(&d.socket).await;
    let start = Request::StartSlot {
        id: 4,
        label: "env".into(),
        cwd: dir.clone(),
        command: Some(vec![bin.to_string_lossy().into_owned()]),
        prompt: None,
    };
    assert_eq!(c.request(start).await, Response::Ok);
    let lines = wait_for_log(&log, 1).await;
    assert!(lines.iter().any(|l| l == "DEMO_KEPT=yes"), "{lines:?}");
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("ATLASSIAN_API_TOKEN=") || l.starts_with("BITBUCKET_API_TOKEN=")),
        "{lines:?}"
    );
}

/// Held sessions across a daemon restart (#62): the first daemon stops
/// through its shutdown path and a second one starts on the same state dir
/// and socket.
mod restart {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    use overseer_daemon::holder::{exit_path, pid_path, socket_path, PidFile};

    /// Past the daemon's own give-up time for a redraw.
    const REDRAW_WAIT: Duration = Duration::from_secs(30);

    /// The sessions a stopped daemon left running; ends them when dropped,
    /// so a failing test leaves nothing behind.
    struct Down {
        socket: PathBuf,
        state_dir: PathBuf,
    }

    impl Drop for Down {
        fn drop(&mut self) {
            end_holders(&self.state_dir);
        }
    }

    /// Stops `d` with the shutdown request, leaving its held sessions
    /// running. launchd's SIGTERM takes the same path in the daemon; the
    /// CLI tests send that signal to a daemon process.
    async fn stop_keeping(mut d: Daemon) -> Down {
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.request(Request::Shutdown).await, Response::Ok);
        timeout(WAIT, &mut d.task)
            .await
            .expect("run returned")
            .unwrap()
            .unwrap();
        d.keep = true;
        Down {
            socket: d.socket.clone(),
            state_dir: d.state_dir.clone(),
        }
    }

    /// Waits for a daemon that was sent `StopAll` (or `Shutdown`) to stop,
    /// leaving whatever still runs.
    async fn await_stopped(mut d: Daemon) -> Down {
        timeout(WAIT, &mut d.task)
            .await
            .expect("the daemon did not stop")
            .unwrap()
            .unwrap();
        d.keep = true;
        Down {
            socket: d.socket.clone(),
            state_dir: d.state_dir.clone(),
        }
    }

    /// The test's own folder, beside the state dir.
    fn dir_of(d: &Daemon) -> PathBuf {
        d.state_dir.parent().unwrap().to_path_buf()
    }

    async fn until(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < within, "timed out waiting for {what}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn pid_alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the pid exists.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// `fake-claude.sh` with `args`.
    fn fake(args: &[&str]) -> Vec<String> {
        std::iter::once(SCRIPT)
            .chain(args.iter().copied())
            .map(String::from)
            .collect()
    }

    /// The fake in its box mode: it draws Claude Code's input box at start
    /// and on every resize, logging each draw to `<dir>/draws`.
    fn boxed(dir: &Path) -> Vec<String> {
        fake(&["box", &dir.to_string_lossy()])
    }

    fn draws(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("draws"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    impl Client {
        async fn start_cmd(&mut self, id: u8, command: Vec<String>) {
            let start = Request::StartSlot {
                id,
                label: format!("t{id}"),
                cwd: PathBuf::from("/tmp"),
                command: Some(command),
                prompt: None,
            };
            assert_eq!(self.request(start).await, Response::Ok);
        }

        async fn type_line(&mut self, id: u8, line: &str) {
            self.send(Frame::Input {
                id,
                data: Bytes::from(format!("{line}\r")),
            })
            .await;
        }

        /// Attaches to `id` and returns the snapshot.
        async fn snapshot(&mut self, id: u8) -> Vec<u8> {
            assert_eq!(self.request(Request::Attach { id }).await, Response::Ok);
            loop {
                match self.recv().await.expect("connection closed") {
                    Frame::Output { id: i, data } if i == id => return data.to_vec(),
                    Frame::Event(_) => {}
                    other => panic!("expected snapshot, got {other:?}"),
                }
            }
        }

        /// Waits until every relay to `to` is delivered. Longer than
        /// `all_delivered`: the redraw a restart asks for, and the quiet
        /// after it, take a while on a loaded machine.
        async fn delivered_after_redraw(&mut self, to: u8) {
            let start = Instant::now();
            loop {
                let v = self.locks().await;
                let mine = || v.relays.iter().filter(|r| r.to == to);
                if mine().all(|r| r.state == RelayState::Delivered) {
                    return;
                }
                assert!(start.elapsed() < REDRAW_WAIT, "never delivered: {v:?}");
                sleep(Duration::from_millis(20)).await;
            }
        }

        async fn relay_state(&mut self, to: u8) -> (RelayState, Option<String>) {
            let v = self.locks().await;
            let r = v.relays.iter().find(|r| r.to == to).expect("relay listed");
            (r.state, r.held.clone())
        }
    }

    fn running_pid(info: &SlotInfo) -> u32 {
        match info.state {
            SlotState::Running { pid, .. } => pid,
            ref other => panic!("S{} not running: {other:?}", info.id),
        }
    }

    #[tokio::test]
    async fn a_held_session_survives_a_restart() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        c.type_line(1, "before").await;
        c.output_until(1, "ECHO:before").await;
        let pid = running_pid(&c.list().await[1]);
        drop(c);

        let down = stop_keeping(d).await;
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert!(info.held);
        let snap = String::from_utf8_lossy(&c.snapshot(1).await).into_owned();
        assert!(snap.contains("ECHO:before"), "{snap:?}");
        c.type_line(1, "after").await;
        c.output_until(1, "ECHO:after").await;
    }

    #[tokio::test]
    async fn restart_continues_the_running_stretch() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        c.hook(HookEvent {
            session_id: Some("demo-transcript-a".into()),
            ..hook(1, HookKind::SessionStart)
        })
        .await;
        drop(c);

        let down = stop_keeping(d).await;
        // What the last daemon stored: S1's stretch, still running; one of
        // S3, whose session is gone, with a wait left open; and a stretch
        // from over a week ago.
        let now = now_secs();
        let ledger =
            overseer_daemon::ledger::Ledger::open(&down.state_dir.join("overseer.db")).unwrap();
        ledger
            .put_stretch(1, "demo-transcript-a", now - 600, now - 300)
            .unwrap();
        ledger
            .put_stretch(3, "demo-transcript-c", now - 900, now - 800)
            .unwrap();
        ledger.open_wait(3, "demo-transcript-c", now - 850).unwrap();
        ledger
            .put_stretch(
                4,
                "demo-transcript-d",
                now - 8 * 86400,
                now - 8 * 86400 + 60,
            )
            .unwrap();
        drop(ledger);
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        c.hook(hook(1, HookKind::UserPromptSubmit)).await;
        let rows = ledger_until(
            &d.state_dir,
            "S1's stretch extended",
            |l| l.stretches_since(0).unwrap(),
            |r| r.iter().any(|s| s.slot == 1 && s.last >= now),
        )
        .await;
        let s1: Vec<_> = rows.iter().filter(|s| s.slot == 1).collect();
        assert_eq!(s1.len(), 1, "{rows:?}");
        assert_eq!(s1[0].first, now - 600);
        assert_eq!(s1[0].ended, None);
        // S3's stretch ended where its work did; the old one is gone.
        let s3 = rows.iter().find(|s| s.slot == 3).expect("S3 row");
        assert_eq!(s3.ended, Some(now - 800));
        assert!(!rows.iter().any(|s| s.slot == 4), "{rows:?}");
        let waits = ledger_until(
            &d.state_dir,
            "S3's wait closed",
            |l| l.waits_since(0).unwrap(),
            |w| w.iter().all(|x| x.end.is_some()),
        )
        .await;
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(waits[0].end.unwrap() >= now, "{waits:?}");
    }

    #[tokio::test]
    async fn a_hook_sent_while_down_is_applied_after_restart() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        let run_cmd = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo \"RUN=[$OVERSEER_RUN]\"; exec cat".to_string(),
        ];
        c.start_cmd(1, run_cmd).await;
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        let out = c.output_until(1, "]").await;
        let at = out.find("RUN=[").expect("run printed") + 5;
        let run = out[at..at + out[at..].find(']').unwrap()].to_string();
        assert!(!run.is_empty());
        c.hook(hook(1, HookKind::SessionStart)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        drop(c);

        let down = stop_keeping(d).await;
        // What `overseer hook` leaves when it finds no daemon.
        let mut working = hook(1, HookKind::UserPromptSubmit);
        working.run = Some(run);
        overseer_proto::spool::append(&down.state_dir, &working).unwrap();
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Working);
        assert!(
            !down
                .state_dir
                .join(overseer_proto::spool::SPOOL_FILE)
                .exists(),
            "spool not taken"
        );
    }

    #[tokio::test]
    async fn output_while_down_is_shown_after_restart() {
        let d = start_daemon().await;
        let go = dir_of(&d).join("go");
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        c.type_line(1, &format!("later {}", go.display())).await;
        sleep(Duration::from_millis(200)).await;
        drop(c);

        let down = stop_keeping(d).await;
        std::fs::write(&go, "").unwrap();
        let done = go.with_extension("done");
        until("the marker", WAIT, || done.exists()).await;
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let snap = String::from_utf8_lossy(&c.snapshot(1).await).into_owned();
        assert!(snap.contains("DOWN-MARK"), "{snap:?}");
    }

    #[tokio::test]
    async fn exit_while_down_shows_the_code() {
        let d = start_daemon().await;
        let go = dir_of(&d).join("go");
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        c.type_line(1, &format!("exitwhen {} 7", go.display()))
            .await;
        sleep(Duration::from_millis(200)).await;
        drop(c);

        let down = stop_keeping(d).await;
        std::fs::write(&go, "").unwrap();
        let (exit, pid) = (exit_path(&down.state_dir, 1), pid_path(&down.state_dir, 1));
        until("the holder to end", WAIT, || exit.exists() && !pid.exists()).await;
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert!(
            matches!(info.state, SlotState::Exited { code: Some(7), .. }),
            "{info:?}"
        );
        assert!(!exit.exists(), "exit file left behind");
        assert!(live_slots(&d).is_empty(), "exit not recorded");
        assert_eq!(c.start(1).await, Response::Ok);
        assert!(matches!(c.list().await[1].state, SlotState::Running { .. }));
    }

    #[tokio::test]
    async fn stop_all_ends_sessions_but_keeps_them_resumable() {
        let d0 = start_daemon().await;
        let dir = dir_of(&d0).join("claude");
        drop(d0);
        let (bin, log) = stub_claude(&dir);
        let d = start_daemon_with(temp_socket(), claude_env(&dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        for id in [1, 2] {
            c.start_cmd(id, vec![bin.to_string_lossy().into_owned()])
                .await;
        }
        wait_for_log(&log, 2).await;
        let slots = c.list().await;
        let pids = [running_pid(&slots[1]), running_pid(&slots[2])];
        let down = Down {
            socket: d.socket.clone(),
            state_dir: d.state_dir.clone(),
        };

        assert_eq!(c.request(Request::StopAll).await, Response::Ok);
        for pid in pids {
            until("the child to end", WAIT, || !pid_alive(pid)).await;
        }
        // Holders have gone, leaving no exit file to read as exited.
        for id in [1, 2] {
            let (exit, pid) = (
                exit_path(&down.state_dir, id),
                pid_path(&down.state_dir, id),
            );
            until("the holder to end", WAIT, || !pid.exists()).await;
            assert!(!exit.exists(), "exit file left for S{id}");
        }
        drop(c);

        let down2 = await_stopped(d).await;
        let d = start_daemon_with(down2.socket.clone(), claude_env(&dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        let slots = c.list().await;
        for id in [1, 2] {
            assert!(
                matches!(&slots[id].state, SlotState::Resumable { .. }),
                "{:?}",
                slots[id]
            );
        }
        drop(down);
    }

    #[tokio::test]
    async fn killed_holder_falls_back_to_resumable() {
        let d0 = start_daemon().await;
        let dir = dir_of(&d0).join("claude");
        drop(d0);
        let (bin, log) = stub_claude(&dir);
        let d = start_daemon_with(temp_socket(), claude_env(&dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        c.start_cmd(1, vec![bin.to_string_lossy().into_owned()])
            .await;
        let first = wait_for_log(&log, 1).await;
        let session_id = arg_after(&first[0], "--session-id").unwrap();
        drop(c);

        let down = stop_keeping(d).await;
        let p: PidFile =
            serde_json::from_slice(&std::fs::read(pid_path(&down.state_dir, 1)).unwrap()).unwrap();
        // SAFETY: a plain signal to this test's own holder.
        unsafe { libc::kill(p.holder as i32, libc::SIGKILL) };
        until("the holder to go", WAIT, || !pid_alive(p.holder)).await;
        let d = start_daemon_with(down.socket.clone(), claude_env(&dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert!(
            matches!(&info.state, SlotState::Resumable { session_id: s, .. } if *s == session_id),
            "{info:?}"
        );
        assert!(
            !socket_path(&down.state_dir, 1).exists(),
            "dead socket kept"
        );
    }

    #[tokio::test]
    async fn activity_survives_a_restart() {
        let d = start_daemon().await;
        let dir = dir_of(&d);
        let mut c = Client::connect(&d.socket).await;
        c.start_cmd(1, boxed(&dir)).await;
        until("the first draw", WAIT, || draws(&dir) >= 1).await;
        c.hook(hook(1, HookKind::SessionStart)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        drop(c);

        let down = stop_keeping(d).await;
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        assert_eq!(c.relay(None, 1, "hello").await, queued_for(1));
        c.delivered_after_redraw(1).await;
        c.output_until(1, &format!("ECHO:\x1b[200~{HELLO}")).await;
    }

    #[tokio::test]
    async fn no_relay_before_the_redraw() {
        let d = start_daemon().await;
        let dir = dir_of(&d);
        let mut c = Client::connect(&d.socket).await;
        c.start_cmd(1, boxed(&dir)).await;
        until("the first draw", WAIT, || draws(&dir) >= 1).await;
        c.hook(hook(1, HookKind::SessionStart)).await;
        drop(c);

        let down = stop_keeping(d).await;
        let started = Instant::now();
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        assert_eq!(c.relay(None, 1, "hello").await, queued_for(1));
        c.held_for(1, "screen is being redrawn").await;
        let half = Duration::from_millis(500);
        sleep(half.saturating_sub(started.elapsed())).await;
        assert_eq!(
            c.relay_state(1).await,
            (RelayState::Pending, Some("screen is being redrawn".into()))
        );
        // The gate opens once the redraw is over.
        c.delivered_after_redraw(1).await;
    }

    #[tokio::test]
    async fn a_burst_bigger_than_the_ring_still_converges() {
        let d = start_daemon().await;
        let dir = dir_of(&d);
        let go = dir.join("go");
        let mut c = Client::connect(&d.socket).await;
        c.start_cmd(1, boxed(&dir)).await;
        until("the first draw", WAIT, || draws(&dir) >= 1).await;
        c.hook(hook(1, HookKind::SessionStart)).await;
        c.type_line(1, &format!("burstwhen {}", go.display())).await;
        let seen = go.with_extension("seen");
        until("the fake to read the burst line", WAIT, || seen.exists()).await;
        drop(c);

        let down = stop_keeping(d).await;
        let before = draws(&dir);
        std::fs::write(&go, "").unwrap();
        let done = go.with_extension("done");
        until("the burst", WAIT * 6, || done.exists()).await;
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        // The redraw the restart asks for lands; the screen then converges
        // on the box, however many echoes of the redraw follow.
        until("the redraw", WAIT, || draws(&dir) > before).await;
        let started = Instant::now();
        loop {
            // A fresh client each time: a snapshot is the first output
            // after an attach, never live output from an earlier one.
            let mut v = Client::connect(&d.socket).await;
            let info = v.list().await.remove(1);
            let (cols, rows) = (info.cols as usize, info.rows as usize);
            let snap = v.snapshot(1).await;
            let mut term = overseer_term::TermBridge::new(cols, rows, 0);
            term.feed(&snap);
            let screen = term.snapshot();
            let row = |r: usize| -> String {
                screen.cells[r * cols..(r + 1) * cols]
                    .iter()
                    .map(|c| c.ch)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            };
            let rule = "\u{2500}".repeat(cols);
            let want = [
                "DRAWN".to_string(),
                String::new(),
                rule.clone(),
                "\u{276f}".to_string(),
                rule,
                "  ? for shortcuts".to_string(),
            ];
            let got: Vec<String> = (0..rows).map(row).collect();
            let rest_empty = got[want.len()..].iter().all(String::is_empty);
            if got[..want.len()] == want[..] && rest_empty {
                break;
            }
            if started.elapsed() > REDRAW_WAIT {
                assert_eq!(got[..want.len()], want[..], "{got:#?}");
                assert!(rest_empty, "{got:#?}");
            }
            sleep(Duration::from_millis(100)).await;
        }
        // The courier reads the daemon's own screen: it finds the box.
        assert_eq!(c.relay(None, 1, "hello").await, queued_for(1));
        c.delivered_after_redraw(1).await;
    }

    /// Stands in for a holder that is alive but never greets: an idle test
    /// holder (a holder by name, so its pid file is trusted) and a `sleep`
    /// as its child, each leading its own process group, named by its pid
    /// file, and a listener on its socket that accepts and says nothing.
    struct MuteHolder {
        holder: std::process::Child,
        child: std::process::Child,
        pid_file: PathBuf,
        /// Connections the daemon has opened and then closed.
        closed: std::sync::Arc<AtomicU32>,
    }

    impl MuteHolder {
        fn new(state_dir: &Path, slot: u8) -> MuteHolder {
            use std::os::unix::fs::DirBuilderExt;
            use std::os::unix::process::CommandExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(overseer_daemon::holder::holders_dir(state_dir))
                .unwrap();
            let run = |program: &str, arg: &str| {
                std::process::Command::new(program)
                    .arg(arg)
                    .process_group(0)
                    .spawn()
                    .unwrap()
            };
            let (holder, child) = (run(HOLDER, "idle"), run("/bin/sleep", "60"));
            let pid_file = pid_path(state_dir, slot);
            let pid = PidFile {
                holder: holder.id(),
                child: child.id(),
                version: overseer_daemon::holder::HOLDER_PROTOCOL,
                holder_start: None,
                child_start: None,
            };
            std::fs::write(&pid_file, serde_json::to_vec(&pid).unwrap()).unwrap();
            let listener =
                std::os::unix::net::UnixListener::bind(socket_path(state_dir, slot)).unwrap();
            let closed = std::sync::Arc::new(AtomicU32::new(0));
            let seen = closed.clone();
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut conn) = conn else { return };
                    let seen = seen.clone();
                    std::thread::spawn(move || {
                        use std::io::Read;
                        let mut buf = [0u8; 1024];
                        while matches!(conn.read(&mut buf), Ok(n) if n > 0) {}
                        seen.fetch_add(1, Ordering::SeqCst);
                    });
                }
            });
            MuteHolder {
                holder,
                child,
                pid_file,
                closed,
            }
        }

        fn ended(&mut self) -> bool {
            self.holder.try_wait().unwrap().is_some() && self.child.try_wait().unwrap().is_some()
        }
    }

    impl Drop for MuteHolder {
        fn drop(&mut self) {
            // Gone before anything reads the pid file again: its pids may
            // be reused once reaped.
            let _ = std::fs::remove_file(&self.pid_file);
            let _ = self.holder.kill();
            let _ = self.child.kill();
            let _ = self.holder.wait();
            let _ = self.child.wait();
        }
    }

    #[tokio::test]
    async fn a_holder_that_never_greets_keeps_a_card_stop_can_end() {
        let socket = temp_socket();
        let state_dir = socket.parent().unwrap().join("state");
        let mut mute = MuteHolder::new(&state_dir, 1);
        let child = mute.child.id();
        let d = start_daemon_at(socket).await;
        // The daemon gives up on the hello and starts serving.
        let closed = mute.closed.clone();
        until("the attach to time out", WAIT * 3, || {
            closed.load(Ordering::SeqCst) >= 1
        })
        .await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), child, "{info:?}");
        assert!(info.held, "{info:?}");
        // A new session there would take the live holder's socket.
        assert!(matches!(c.start(1).await, Response::Error { .. }));
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        until("the session to end", WAIT, || mute.ended()).await;
        let info = c.list().await.remove(1);
        assert!(!matches!(info.state, SlotState::Running { .. }), "{info:?}");
        // Reaped, and its pid file gone, before the daemon guard looks.
        drop(mute);
    }

    #[tokio::test]
    async fn stop_all_stops_the_daemon_after_answering() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        assert_eq!(c.request(Request::StopAll).await, Response::Ok);
        let down = await_stopped(d).await;
        assert!(tokio::net::UnixStream::connect(&down.socket).await.is_err());
    }

    #[tokio::test]
    async fn stop_all_that_cannot_end_a_session_says_so_and_leaves_its_files() {
        let socket = temp_socket();
        let state_dir = socket.parent().unwrap().join("state");
        let mute = MuteHolder::new(&state_dir, 1);
        let d = start_daemon_at(socket).await;
        let closed = mute.closed.clone();
        until("the attach to time out", WAIT * 3, || {
            closed.load(Ordering::SeqCst) >= 1
        })
        .await;
        let mut c = Client::connect(&d.socket).await;
        // Killed but not reaped: alive to a signal check, not identifiable.
        // SAFETY: a plain signal to this test's own process.
        unsafe { libc::kill(mute.holder.id() as i32, libc::SIGKILL) };
        sleep(Duration::from_millis(200)).await;
        let Response::Error { message } = c.request(Request::StopAll).await else {
            panic!("StopAll answered Ok for a session it could not end");
        };
        assert!(message.contains("S1"), "{message}");
        assert!(mute.pid_file.exists(), "pid file removed");
        let down = await_stopped(d).await;
        assert!(pid_path(&down.state_dir, 1).exists());
        drop(mute);
    }

    #[tokio::test]
    async fn an_unreachable_holder_that_dies_frees_its_slot() {
        let socket = temp_socket();
        let state_dir = socket.parent().unwrap().join("state");
        let mut mute = MuteHolder::new(&state_dir, 1);
        let d = start_daemon_at(socket).await;
        let closed = mute.closed.clone();
        until("the attach to time out", WAIT * 3, || {
            closed.load(Ordering::SeqCst) >= 1
        })
        .await;
        let mut c = Client::connect(&d.socket).await;
        let mut w = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert!(matches!(info.state, SlotState::Running { .. }), "{info:?}");
        // The holder dies on its own, with no Stop.
        mute.holder.kill().unwrap();
        mute.holder.wait().unwrap();
        let info = tokio::time::timeout(WAIT * 3, w.exited_event(1))
            .await
            .expect("no SlotChanged when the holder died");
        assert!(!info.held, "{info:?}");
        let listed = c.list().await.remove(1);
        assert_eq!(listed.state, info.state, "a stable exit time");
        // The slot takes a new session.
        c.start_cmd(1, fake(&[])).await;
        let info = c.list().await.remove(1);
        assert!(matches!(info.state, SlotState::Running { .. }), "{info:?}");
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
        drop(mute);
    }

    /// What an attach to an older build's session answers.
    const OLDER: &str = "this session runs on an older Overseer build; stop it to use the slot";

    /// A process this test started; killed and reaped when dropped, so a
    /// failing test leaves nothing behind.
    struct Reap(std::process::Child);

    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The test holder as an older build would run it: it announces
    /// protocol 99. Started by hand for `slot` in `state_dir`, running
    /// `argv`.
    fn start_old_holder(program: &Path, state_dir: &Path, slot: u8, argv: Vec<String>) -> Reap {
        use std::io::Write;
        let spec = overseer_daemon::pty::SpawnSpec {
            slot,
            label: "demo".into(),
            cwd: PathBuf::from("/tmp"),
            argv,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cols: 80,
            rows: 24,
            run: "demo-old".into(),
        };
        let mut proc = std::process::Command::new(program)
            .arg("hold")
            .arg(state_dir)
            .env("OVERSEER_TEST_HOLDER_VERSION", "99")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = proc.stdin.take().unwrap();
        stdin
            .write_all(&serde_json::to_vec(&spec).unwrap())
            .unwrap();
        drop(stdin);
        Reap(proc)
    }

    /// An older build's session in S2: a claude stub started by a first
    /// daemon, whose holder is then swapped for an older build's running
    /// the fake, and a second daemon started over it.
    struct OlderSession {
        // Dropped in this order: the daemon, then the holder, then the
        // guard that ends whatever is left.
        d: Daemon,
        old: Reap,
        _down: Down,
        pids: PidFile,
        session_id: String,
        /// The claude stub's folder, for [`claude_env`].
        claude_dir: PathBuf,
    }

    async fn older_session() -> OlderSession {
        older_session_from(None).await
    }

    /// [`older_session`]; with `Some(replace)`, the old holder runs from a
    /// copy of the test holder that an install then removes and, with
    /// `replace`, puts another file in place of.
    async fn older_session_from(removed: Option<bool>) -> OlderSession {
        let d0 = start_daemon().await;
        let dir = dir_of(&d0).join("claude");
        drop(d0);
        let (bin, log) = stub_claude(&dir);
        let d = start_daemon_with(temp_socket(), claude_env(&dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        c.start_cmd(2, vec![bin.to_string_lossy().into_owned()])
            .await;
        let first = wait_for_log(&log, 1).await;
        let session_id = arg_after(&first[0], "--session-id").unwrap();
        drop(c);

        let down = stop_keeping(d).await;
        // The session goes on under an older build's holder.
        end_holders(&down.state_dir);
        let program = if removed.is_some() {
            let bin = dir.join("overseer-test-holder");
            std::fs::copy(HOLDER, &bin).unwrap();
            bin
        } else {
            PathBuf::from(HOLDER)
        };
        let old = start_old_holder(&program, &down.state_dir, 2, fake(&[]));
        let pid = pid_path(&down.state_dir, 2);
        until("the old holder's pid file", WAIT, || pid.exists()).await;
        if let Some(replace) = removed {
            std::fs::remove_file(&program).unwrap();
            if replace {
                std::fs::copy("/bin/echo", &program).unwrap();
            }
        }
        let pids: PidFile = serde_json::from_slice(&std::fs::read(&pid).unwrap()).unwrap();
        assert_eq!(pids.version, 99);
        let d = start_daemon_with(down.socket.clone(), claude_env(&dir, true)).await;
        OlderSession {
            d,
            old,
            _down: down,
            pids,
            session_id,
            claude_dir: dir,
        }
    }

    #[tokio::test]
    async fn an_older_build_session_is_kept_and_can_be_stopped() {
        let o = older_session().await;
        let mut c = Client::connect(&o.d.socket).await;
        let info = c.list().await.remove(2);
        assert_eq!(running_pid(&info), o.pids.child, "{info:?}");
        assert!(info.label.ends_with(" (older build)"), "{info:?}");
        assert!(info.held, "{info:?}");
        assert!(matches!(c.start(2).await, Response::Error { .. }));
        assert_eq!(
            c.request(Request::Attach { id: 2 }).await,
            Response::Error {
                message: OLDER.into()
            }
        );
        assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
        until("the child to end", Duration::from_secs(3), || {
            !pid_alive(o.pids.child)
        })
        .await;
        let info = c.list().await.remove(2);
        assert!(
            matches!(&info.state, SlotState::Resumable { session_id: s, .. } if *s == o.session_id),
            "{info:?}"
        );
        assert_eq!(info.label, "t2", "{info:?}");
    }

    #[tokio::test]
    async fn an_older_build_holder_that_dies_frees_its_slot() {
        let mut o = older_session().await;
        let mut c = Client::connect(&o.d.socket).await;
        let mut w = Client::connect(&o.d.socket).await;
        assert!(matches!(c.list().await[2].state, SlotState::Running { .. }));
        // The holder dies on its own, with no Stop; reaped, as launchd
        // would reap an orphan.
        o.old.0.kill().unwrap();
        o.old.0.wait().unwrap();
        let info = tokio::time::timeout(WAIT * 3, w.exited_event(2))
            .await
            .expect("no SlotChanged when the holder died");
        assert!(!info.held, "{info:?}");
        c.start_cmd(2, fake(&[])).await;
        assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
        c.exited_event(2).await;
    }

    /// After a reboot, a pid file's holder pid can belong to a new process
    /// that runs a holder's binary (the GUI, or a daemon). Its start time
    /// gives it away: the files are cleared, nothing is signalled, and the
    /// slot takes a new session at once.
    #[tokio::test]
    async fn a_stale_pid_file_naming_a_reused_holder_pid_is_cleared() {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::process::CommandExt;
        let socket = temp_socket();
        let state_dir = socket.parent().unwrap().join("state");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(overseer_daemon::holder::holders_dir(&state_dir))
            .unwrap();
        let mut other = Reap(
            std::process::Command::new(HOLDER)
                .arg("idle")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let id = other.0.id();
        let start = overseer_daemon::holder::process_start(id).unwrap();
        let (pid, sock) = (pid_path(&state_dir, 1), socket_path(&state_dir, 1));
        let stale = PidFile {
            holder: id,
            child: id,
            version: overseer_daemon::holder::HOLDER_PROTOCOL,
            holder_start: Some(start + 1),
            child_start: Some(start + 1),
        };
        std::fs::write(&pid, serde_json::to_vec(&stale).unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let d = start_daemon_at(socket).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert!(!matches!(info.state, SlotState::Running { .. }), "{info:?}");
        until("the stale files to go", WAIT, || {
            !pid.exists() && !sock.exists()
        })
        .await;
        c.start_cmd(1, fake(&[])).await;
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
        assert!(
            other.0.try_wait().unwrap().is_none(),
            "the other process was signalled"
        );
    }

    #[tokio::test]
    async fn a_stale_pid_file_never_signals_another_process() {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::process::CommandExt;
        let socket = temp_socket();
        let state_dir = socket.parent().unwrap().join("state");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(overseer_daemon::holder::holders_dir(&state_dir))
            .unwrap();
        // Some other process now has the pid the file names, and leads its
        // own process group as a holder's child would.
        let mut other = Reap(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let (pid, sock) = (pid_path(&state_dir, 1), socket_path(&state_dir, 1));
        let stale = PidFile {
            holder: other.0.id(),
            child: other.0.id(),
            version: overseer_daemon::holder::HOLDER_PROTOCOL,
            holder_start: None,
            child_start: None,
        };
        std::fs::write(&pid, serde_json::to_vec(&stale).unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let d = start_daemon_at(socket).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert!(!matches!(info.state, SlotState::Running { .. }), "{info:?}");
        until("the stale files to go", WAIT, || {
            !pid.exists() && !sock.exists()
        })
        .await;
        assert!(
            other.0.try_wait().unwrap().is_none(),
            "the other process was signalled"
        );
        // The slot takes a new session at once.
        c.start_cmd(1, fake(&[])).await;
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
        assert!(
            other.0.try_wait().unwrap().is_none(),
            "the other process was signalled"
        );
    }

    /// A held session whose holder's binary an install removed (and with
    /// `replace`, put another file in its place, as `bundle.sh` does)
    /// survives a restart: the new daemon attaches it.
    async fn a_session_outlives_its_holder_binary(replace: bool) {
        let socket = temp_socket();
        let bin = socket.parent().unwrap().join("overseer-test-holder");
        std::fs::copy(HOLDER, &bin).unwrap();
        let d = start_daemon_holder(
            socket,
            overseer_daemon::EnvSource::Inherit,
            offline_settings(),
            default_patterns(),
            bin.clone(),
        )
        .await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        c.type_line(1, "before").await;
        c.output_until(1, "ECHO:before").await;
        let pid = running_pid(&c.list().await[1]);
        drop(c);

        let down = stop_keeping(d).await;
        std::fs::remove_file(&bin).unwrap();
        if replace {
            std::fs::copy("/bin/echo", &bin).unwrap();
        }
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert!(info.held, "{info:?}");
        assert!(pid_path(&down.state_dir, 1).exists(), "pid file removed");
        let snap = String::from_utf8_lossy(&c.snapshot(1).await).into_owned();
        assert!(snap.contains("ECHO:before"), "{snap:?}");
        // Still running a while later: nothing took it for dead.
        sleep(Duration::from_millis(1500)).await;
        assert_eq!(running_pid(&c.list().await[1]), pid);
        assert!(matches!(c.start(1).await, Response::Error { .. }));
    }

    #[tokio::test]
    async fn a_session_outlives_its_replaced_holder_binary() {
        a_session_outlives_its_holder_binary(true).await;
    }

    #[tokio::test]
    async fn a_session_outlives_its_removed_holder_binary() {
        a_session_outlives_its_holder_binary(false).await;
    }

    #[tokio::test]
    async fn a_stopped_older_build_session_is_still_resumable_after_a_restart() {
        let o = older_session().await;
        let mut c = Client::connect(&o.d.socket).await;
        assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
        let state_dir = o.d.state_dir.clone();
        let (exit, pid) = (exit_path(&state_dir, 2), pid_path(&state_dir, 2));
        // The old holder has gone and no exit file of its is left.
        until("the old holder to end", WAIT * 2, || {
            !pid.exists() && !exit.exists()
        })
        .await;
        sleep(Duration::from_millis(500)).await;
        assert!(!exit.exists(), "exit file left behind");
        drop(c);
        let OlderSession {
            d,
            old,
            _down,
            session_id,
            claude_dir,
            ..
        } = o;
        drop(old);
        let down = stop_keeping(d).await;
        let d = start_daemon_with(down.socket.clone(), claude_env(&claude_dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(2);
        assert!(
            matches!(&info.state, SlotState::Resumable { session_id: s, .. } if *s == session_id),
            "{info:?}"
        );
        drop(_down);
    }

    #[tokio::test]
    async fn a_stop_all_older_build_session_is_still_resumable_after_a_restart() {
        let o = older_session().await;
        let mut c = Client::connect(&o.d.socket).await;
        assert_eq!(c.request(Request::StopAll).await, Response::Ok);
        let state_dir = o.d.state_dir.clone();
        let (exit, pid) = (exit_path(&state_dir, 2), pid_path(&state_dir, 2));
        // The old holder has gone and no exit file of its is left.
        until("the old holder to end", WAIT * 2, || {
            !pid.exists() && !exit.exists()
        })
        .await;
        sleep(Duration::from_millis(500)).await;
        assert!(!exit.exists(), "exit file left behind");
        drop(c);
        let OlderSession {
            d,
            old,
            _down,
            session_id,
            claude_dir,
            ..
        } = o;
        drop(old);
        let down = await_stopped(d).await;
        let d = start_daemon_with(down.socket.clone(), claude_env(&claude_dir, true)).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(2);
        assert!(
            matches!(&info.state, SlotState::Resumable { session_id: s, .. } if *s == session_id),
            "{info:?}"
        );
        drop(_down);
    }

    #[tokio::test]
    async fn an_older_build_session_whose_binary_was_replaced_keeps_its_card() {
        older_session_keeps_its_card(true).await;
    }

    #[tokio::test]
    async fn an_older_build_session_whose_binary_was_removed_keeps_its_card() {
        older_session_keeps_its_card(false).await;
    }

    async fn older_session_keeps_its_card(replace: bool) {
        let o = older_session_from(Some(replace)).await;
        let mut c = Client::connect(&o.d.socket).await;
        let info = c.list().await.remove(2);
        assert_eq!(running_pid(&info), o.pids.child, "{info:?}");
        assert!(info.label.ends_with(" (older build)"), "{info:?}");
        // Past a few holder watches: still running, still refusing.
        sleep(Duration::from_millis(2500)).await;
        let info = c.list().await.remove(2);
        assert_eq!(running_pid(&info), o.pids.child, "{info:?}");
        assert!(matches!(c.start(2).await, Response::Error { .. }));
        assert!(pid_path(&o.d.state_dir, 2).exists(), "pid file removed");
        assert_eq!(c.request(Request::StopSlot { id: 2 }).await, Response::Ok);
        until("the child to end", Duration::from_secs(3), || {
            !pid_alive(o.pids.child)
        })
        .await;
    }

    /// Once a daemon starts to stop, a hook finds no daemon (and spools its
    /// event) rather than connecting to one that will never answer: the
    /// socket is gone before the daemon lets go of its sessions. The
    /// activity file's temporary name is made a FIFO, so shutdown blocks in
    /// saving S1's activity until the test reads it: a window as long as
    /// the test needs to look into.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_during_shutdown_finds_no_daemon() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        c.hook(hook(1, HookKind::SessionStart)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        let saved = overseer_daemon::holder::activity_path(&d.state_dir, 1);
        let mut fifo = saved.into_os_string();
        fifo.push(".tmp");
        let fifo = PathBuf::from(fifo);
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        assert_eq!(c.request(Request::Shutdown).await, Response::Ok);
        let daemon_socket = d.socket.clone();
        let reachable = tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_millis(500));
            let reachable = std::os::unix::net::UnixStream::connect(&daemon_socket).is_ok();
            // Lets the shutdown go on.
            let _ = std::fs::read(&fifo);
            reachable
        })
        .await
        .unwrap();
        drop(c);
        let _down = await_stopped(d).await;
        assert!(
            !reachable,
            "a hook could still connect while the daemon let go of its sessions"
        );
    }

    /// The activity file is written as the activity changes, not only at
    /// shutdown, so a daemon that is killed outright keeps it too.
    #[tokio::test]
    async fn activity_is_saved_as_it_changes() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let path = overseer_daemon::holder::activity_path(&d.state_dir, 1);
        assert!(!path.exists(), "activity saved before any was reported");
        c.hook(hook(1, HookKind::SessionStart)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        let saved: overseer_proto::Activity =
            serde_json::from_slice(&std::fs::read(&path).expect("activity not saved")).unwrap();
        assert_eq!(saved.kind, ActivityKind::Idle);
        c.hook(hook(1, HookKind::UserPromptSubmit)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Working);
        let saved: overseer_proto::Activity =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.kind, ActivityKind::Working);
    }

    /// A live holder whose socket refuses connections at restore (its file
    /// replaced by a dead socket) keeps its card and its files: the daemon
    /// never takes a live holder for gone.
    #[tokio::test]
    async fn a_live_holder_whose_socket_refuses_keeps_its_card() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pid = running_pid(&c.list().await[1]);
        drop(c);
        let down = stop_keeping(d).await;
        let sock = socket_path(&down.state_dir, 1);
        std::fs::remove_file(&sock).unwrap();
        // Bound and closed: the file stays and connects are refused.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());

        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert!(info.held, "{info:?}");
        assert!(pid_path(&down.state_dir, 1).exists(), "pid file removed");
        assert!(sock.exists(), "socket of a live holder removed");
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
    }

    /// A live holder that a daemon could not attach keeps the activity the
    /// daemon before saved for it, through another restart: the daemon that
    /// attaches it at last starts from that activity.
    #[tokio::test]
    async fn an_unattached_placeholder_keeps_its_activity_across_a_restart() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pid = running_pid(&c.list().await[1]);
        c.hook(hook(1, HookKind::SessionStart)).await;
        assert_eq!(activity_of(&c.list().await[1]).kind, ActivityKind::Idle);
        drop(c);
        let down = stop_keeping(d).await;

        // The next daemon cannot reach the holder: its socket refuses.
        let sock = socket_path(&down.state_dir, 1);
        let aside = down.state_dir.parent().unwrap().join("r1.sock");
        std::fs::rename(&sock, &aside).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        drop(c);
        let down2 = stop_keeping(d).await;
        let saved = overseer_daemon::holder::activity_path(&down.state_dir, 1);
        assert!(saved.exists(), "the placeholder's activity was lost");

        // The one after reaches it again, and its activity with it.
        std::fs::rename(&aside, &sock).unwrap();
        let d = start_daemon_at(down.socket.clone()).await;
        let mut c = Client::connect(&d.socket).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert_eq!(activity_of(&info).kind, ActivityKind::Idle);
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
        drop(down2);
    }

    /// Past the daemon's quick tries at attaching a lost holder again
    /// (about 4.2s of pauses).
    const PAST_RETRIES: Duration = Duration::from_secs(5);

    /// Takes slot `id`'s holder connection from the daemon `d` and keeps the
    /// holder out of its reach: the holder's socket is moved aside and a
    /// dead one put in its place, so every try at attaching it again is
    /// refused while the holder lives. Returns where the real socket went.
    fn lose_connection(d: &Daemon, id: u8) -> PathBuf {
        use overseer_daemon::holder::{read_frame, write_frame, Frame as Held, HOLDER_PROTOCOL};
        let sock = socket_path(&d.state_dir, id);
        let aside = dir_of(d).join(format!("r{id}.sock"));
        std::fs::rename(&sock, &aside).unwrap();
        // Bound and closed: the file stays and connects are refused.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let mut other = std::os::unix::net::UnixStream::connect(&aside).unwrap();
        other.set_read_timeout(Some(WAIT)).unwrap();
        write_frame(
            &mut other,
            &Held::DaemonHello {
                version: HOLDER_PROTOCOL,
            },
        )
        .unwrap();
        // Greeted: the daemon's connection has been replaced.
        assert!(matches!(read_frame(&mut other), Ok(Some(Held::Hello(_)))));
        aside
    }

    fn pid_file_of(d: &Daemon, id: u8) -> PidFile {
        serde_json::from_slice(&std::fs::read(pid_path(&d.state_dir, id)).unwrap()).unwrap()
    }

    /// The slots the ledger in `state_dir` still has as live.
    fn live_in(state_dir: &Path) -> Vec<u8> {
        let ledger = overseer_daemon::ledger::Ledger::open(&state_dir.join("overseer.db")).unwrap();
        let rows = ledger.live_at_shutdown().unwrap();
        rows.iter().map(|r| r.slot).collect()
    }

    /// A lost slot whose quick retries ran out keeps trying, slowly: once
    /// its holder can be reached again, it is attached again.
    #[tokio::test]
    async fn a_lost_slot_past_its_retries_is_attached_again_later() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pid = running_pid(&c.list().await[1]);
        let aside = lose_connection(&d, 1);
        sleep(PAST_RETRIES).await;
        assert_eq!(running_pid(&c.list().await[1]), pid);

        let mut w = Client::connect(&d.socket).await;
        std::fs::rename(&aside, socket_path(&d.state_dir, 1)).unwrap();
        let info = timeout(WAIT, w.next_change(1))
            .await
            .expect("never attached again");
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        c.type_line(1, "again").await;
        c.output_until(1, "ECHO:again").await;
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
    }

    /// Stop ends a lost slot by pid: its holder and child go, its card
    /// ends and its exit is recorded.
    #[tokio::test]
    async fn stop_ends_a_lost_slot_past_its_retries() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pids = pid_file_of(&d, 1);
        lose_connection(&d, 1);
        sleep(PAST_RETRIES).await;
        assert_eq!(running_pid(&c.list().await[1]), pids.child);

        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
        until("the child and holder to end", WAIT, || {
            !pid_alive(pids.child) && !pid_alive(pids.holder)
        })
        .await;
        assert!(live_slots(&d).is_empty(), "exit not recorded");
        let info = c.list().await.remove(1);
        assert!(!matches!(info.state, SlotState::Running { .. }), "{info:?}");
    }

    /// Stop-all ends a lost slot by pid too, keeping its session live in
    /// the ledger and leaving no exit file to read as an exit.
    #[tokio::test]
    async fn stop_all_ends_a_lost_slot_past_its_retries() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pids = pid_file_of(&d, 1);
        lose_connection(&d, 1);
        sleep(PAST_RETRIES).await;
        assert_eq!(running_pid(&c.list().await[1]), pids.child);

        assert_eq!(c.request(Request::StopAll).await, Response::Ok);
        until("the child and holder to end", WAIT, || {
            !pid_alive(pids.child) && !pid_alive(pids.holder)
        })
        .await;
        drop(c);
        let down = await_stopped(d).await;
        assert!(!exit_path(&down.state_dir, 1).exists(), "exit file left");
        assert!(!pid_path(&down.state_dir, 1).exists(), "pid file left");
        assert_eq!(live_in(&down.state_dir), vec![1], "exit recorded");
    }

    /// A lost slot whose holder cannot be identified is never signalled:
    /// Stop and stop-all refuse, and it keeps running.
    #[tokio::test]
    async fn a_lost_slot_whose_holder_is_unknown_is_not_signalled() {
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pids = pid_file_of(&d, 1);
        lose_connection(&d, 1);
        sleep(PAST_RETRIES).await;

        // Killed but not reaped: alive to a signal check, not identifiable.
        let mut zombie = Reap(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        );
        // SAFETY: a plain signal to this test's own child.
        unsafe { libc::kill(zombie.0.id() as i32, libc::SIGKILL) };
        sleep(Duration::from_millis(200)).await;
        let path = pid_path(&d.state_dir, 1);
        let real = std::fs::read(&path).unwrap();
        let unknown = PidFile {
            holder: zombie.0.id(),
            holder_start: None,
            ..pids.clone()
        };
        std::fs::write(&path, serde_json::to_vec(&unknown).unwrap()).unwrap();

        let Response::Error { message } = c.request(Request::StopSlot { id: 1 }).await else {
            panic!("Stop answered Ok for a holder it cannot confirm");
        };
        assert!(message.contains("cannot confirm"), "{message}");
        let Response::Error { message } = c.request(Request::StopAll).await else {
            panic!("StopAll answered Ok for a holder it cannot confirm");
        };
        assert!(message.contains("S1"), "{message}");
        sleep(Duration::from_millis(500)).await;
        assert!(pid_alive(pids.holder), "the holder was signalled");
        assert!(pid_alive(pids.child), "the child was signalled");
        std::fs::write(&path, real).unwrap();
        drop(c);
        let _down = await_stopped(d).await;
        let _ = zombie.0.wait();
    }

    /// Another client taking a live holder's connection does not end the
    /// session: the slot never reads as exited, and the daemon attaches the
    /// holder again once it is free.
    #[tokio::test]
    async fn a_lost_connection_to_a_live_holder_is_attached_again() {
        use overseer_daemon::holder::{read_frame, write_frame, Frame as Held, HOLDER_PROTOCOL};
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        let pid = running_pid(&c.list().await[1]);
        let mut w = Client::connect(&d.socket).await;

        let sock = socket_path(&d.state_dir, 1);
        let mut other = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        other.set_read_timeout(Some(WAIT)).unwrap();
        write_frame(
            &mut other,
            &Held::DaemonHello {
                version: HOLDER_PROTOCOL,
            },
        )
        .unwrap();
        assert!(matches!(read_frame(&mut other), Ok(Some(Held::Hello(_)))));
        // The daemon's connection is gone now; the slot still runs.
        sleep(Duration::from_millis(300)).await;
        let info = c.list().await.remove(1);
        assert_eq!(running_pid(&info), pid, "{info:?}");
        drop(other);

        // Attached again: a SlotChanged for S1 that is not an exit.
        let info = timeout(WAIT * 3, async {
            loop {
                match w.recv().await.expect("connection closed") {
                    Frame::Event(Event::SlotChanged(info)) if info.id == 1 => return info,
                    _ => {}
                }
            }
        })
        .await
        .expect("never attached again");
        assert_eq!(running_pid(&info), pid, "{info:?}");
        assert!(info.held, "{info:?}");
        assert_eq!(c.request(Request::Attach { id: 1 }).await, Response::Ok);
        c.type_line(1, "again").await;
        c.output_until(1, "ECHO:again").await;
        assert_eq!(c.request(Request::StopSlot { id: 1 }).await, Response::Ok);
        c.exited_event(1).await;
    }

    /// The local `HH:MM` of unix seconds `t`.
    fn hhmm_at(t: i64) -> String {
        let mins = overseer_daemon::session_logs::local_minutes(t).1;
        overseer_daemon::session_logs::hhmm(mins)
    }

    /// The daemon's timeline, asked for until its row for `slot` has a
    /// stretch that passes `done`.
    async fn timeline_until(
        c: &mut Client,
        slot: u8,
        done: impl Fn(&overseer_proto::DayStretch) -> bool,
    ) -> overseer_proto::DayView {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let v = match c.request(Request::Timeline).await {
                Response::Timeline(v) => v,
                other => panic!("unexpected {other:?}"),
            };
            let row = v.rows.iter().find(|r| r.slot == slot);
            if row.is_some_and(|r| r.stretches.iter().any(&done)) {
                return v;
            }
            assert!(Instant::now() < deadline, "{v:?}");
            sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn log_written_later_turns_unlogged_to_logged() {
        use overseer_proto::SpanKind;
        let d = start_daemon().await;
        let mut c = Client::connect(&d.socket).await;
        assert_eq!(c.start(1).await, Response::Ok);
        c.hook(HookEvent {
            session_id: Some("demo-transcript-a".into()),
            ..hook(1, HookKind::SessionStart)
        })
        .await;
        drop(c);
        let down = stop_keeping(d).await;
        // S1 has been at work half an hour, and its log so far has only a start.
        let now = now_secs();
        let first = (now - 1800).max(overseer_daemon::session_logs::local_day_start(now));
        let ledger =
            overseer_daemon::ledger::Ledger::open(&down.state_dir.join("overseer.db")).unwrap();
        ledger
            .put_stretch(1, "demo-transcript-a", first, now - 60)
            .unwrap();
        drop(ledger);
        let notes = tempfile::tempdir().unwrap();
        let day = overseer_daemon::brain::paths::local_date(now);
        let log = notes.path().join(format!(
            "Sessions/{:04}-{:02}-{:02}-s1-demo-lane.md",
            day.year, day.month, day.day
        ));
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let start = hhmm_at(first);
        std::fs::write(&log, format!("# DEMO-7 demo lane\n\n**Time**: {start}\n")).unwrap();
        let settings = overseer_daemon::Config {
            brain_dir: notes.path().to_path_buf(),
            ..offline_settings()
        };
        let d = start_daemon_cfg(
            down.socket.clone(),
            overseer_daemon::EnvSource::Inherit,
            settings,
        )
        .await;
        let mut c = Client::connect(&d.socket).await;
        c.hook(HookEvent {
            session_id: Some("demo-transcript-a".into()),
            ..hook(1, HookKind::UserPromptSubmit)
        })
        .await;
        let v = timeline_until(&mut c, 1, |s| s.running && s.last >= now).await;
        let s = &v.rows.iter().find(|r| r.slot == 1).unwrap().stretches[0];
        assert!(
            s.spans.iter().all(|sp| sp.kind != SpanKind::Gap),
            "{:?}",
            s.spans
        );
        assert!(
            s.spans.iter().any(|sp| sp.kind == SpanKind::Logged),
            "{:?}",
            s.spans
        );
        // The log gets its end, then a `/clear` ends the stretch.
        let end = hhmm_at((now_secs() + 120).min(day_end(now)));
        std::fs::write(
            &log,
            format!("# DEMO-7 demo lane\n\n**Time**: {start} - {end}\n"),
        )
        .unwrap();
        c.hook(HookEvent {
            session_id: Some("demo-transcript-b".into()),
            ..hook(1, HookKind::SessionStart)
        })
        .await;
        let v = timeline_until(&mut c, 1, |s| {
            s.session == "demo-transcript-a" && !s.running
        })
        .await;
        let s = v.rows.iter().find(|r| r.slot == 1).unwrap();
        let s = s
            .stretches
            .iter()
            .find(|s| s.session == "demo-transcript-a")
            .unwrap();
        assert_eq!(s.first, first);
        assert!(
            s.spans
                .iter()
                .all(|sp| matches!(sp.kind, SpanKind::Logged | SpanKind::Short)),
            "{:?}",
            s.spans
        );
        assert!(
            s.spans.iter().any(|sp| sp.kind == SpanKind::Logged),
            "{:?}",
            s.spans
        );
        assert_eq!(s.logs, vec![log.file_stem().unwrap().to_string_lossy()]);
        drop(down);
    }

    /// The last minute of `t`'s local day, in unix seconds.
    fn day_end(t: i64) -> i64 {
        overseer_daemon::session_logs::local_day_start(t) + 86_400 - 60
    }
}

#[tokio::test]
async fn attention_lists_a_slot_that_needs_you_and_announces_it() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    match c.request(Request::Attention).await {
        Response::Attention(v) => assert!(v.items.is_empty()),
        other => panic!("unexpected {other:?}"),
    }

    let mut note = hook(2, HookKind::Notification);
    note.notification = Some("needs permission".into());
    c.hook(note).await;
    let announced = loop {
        match c.recv().await.expect("connection closed") {
            Frame::Event(Event::AttentionChanged(v)) if !v.items.is_empty() => break v,
            _ => {}
        }
    };
    assert_eq!(announced.items.len(), 1);
    assert_eq!(
        announced.items[0].kind,
        overseer_proto::AttentionKind::NeedsYou
    );
    assert_eq!(announced.items[0].slot, Some(2));
    match c.request(Request::Attention).await {
        Response::Attention(v) => assert_eq!(v, announced),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn dismissing_an_attention_row_marks_it_and_announces_the_list() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let mut note = hook(2, HookKind::Notification);
    note.notification = Some("needs permission".into());
    c.hook(note).await;
    let row = loop {
        match c.recv().await.expect("connection closed") {
            Frame::Event(Event::AttentionChanged(v)) if !v.items.is_empty() => {
                break v.items[0].clone()
            }
            _ => {}
        }
    };
    assert!(!row.dismissed);

    // A dismissal for another occurrence (an older since) hides nothing.
    assert_eq!(
        c.request(Request::DismissAttention {
            key: row.key.clone(),
            since: row.since - 1,
            text: row.text.clone(),
        })
        .await,
        Response::Ok
    );
    match c.request(Request::Attention).await {
        Response::Attention(v) => {
            assert!(!v.items[0].dismissed);
            assert_eq!(v.count(), 1);
        }
        other => panic!("unexpected {other:?}"),
    }

    assert_eq!(
        c.request(Request::DismissAttention {
            key: row.key.clone(),
            since: row.since,
            text: row.text.clone(),
        })
        .await,
        Response::Ok
    );
    let announced = loop {
        match c.recv().await.expect("connection closed") {
            Frame::Event(Event::AttentionChanged(v)) if v.items.iter().any(|i| i.dismissed) => {
                break v
            }
            _ => {}
        }
    };
    assert_eq!(announced.items.len(), 1);
    assert_eq!(announced.items[0].key, row.key);
    assert_eq!(announced.count(), 0);
    match c.request(Request::Attention).await {
        Response::Attention(v) => {
            assert!(v.items[0].dismissed);
            assert_eq!(v.count(), 0);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn timeline_request_answers_today() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let in_transcript = |kind| HookEvent {
        session_id: Some("demo-transcript-a".into()),
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart)).await;
    c.hook(in_transcript(HookKind::UserPromptSubmit)).await;
    let day = overseer_daemon::brain::paths::local_date(now_secs());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let v = loop {
        match c.request(Request::Timeline).await {
            Response::Timeline(v) if !v.rows.is_empty() => break v,
            Response::Timeline(v) => {
                assert!(std::time::Instant::now() < deadline, "{v:?}")
            }
            other => panic!("unexpected {other:?}"),
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        v.day,
        format!("{:04}-{:02}-{:02}", day.year, day.month, day.day)
    );
    assert_eq!(v.rows.len(), 1, "{v:?}");
    assert_eq!(v.rows[0].slot, 2);
    assert_eq!(v.rows[0].stretches.len(), 1, "{v:?}");
    assert_eq!(v.rows[0].stretches[0].session, "demo-transcript-a");
    assert!(v.rows[0].stretches[0].running);
}

#[tokio::test]
async fn timeline_changed_is_sent_when_a_stretch_starts() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let in_transcript = |kind| HookEvent {
        session_id: Some("demo-transcript-a".into()),
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart)).await;
    c.hook(in_transcript(HookKind::UserPromptSubmit)).await;
    let announced = timeout(WAIT * 2, async {
        loop {
            match c.recv().await.expect("connection closed") {
                Frame::Event(Event::TimelineChanged(v)) if !v.rows.is_empty() => return v,
                _ => {}
            }
        }
    })
    .await
    .expect("no timeline event");
    assert_eq!(announced.rows.len(), 1, "{announced:?}");
    assert_eq!(announced.rows[0].slot, 2);
    match c.request(Request::Timeline).await {
        Response::Timeline(v) => assert_eq!(v.rows, announced.rows),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_hooked_transcript_is_followed_and_answered() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo-session.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"fix DEMO-1\"}}\n",
    )
    .unwrap();
    let in_transcript = |slot, kind| HookEvent {
        session_id: Some("demo-session".into()),
        transcript_path: Some(path.to_string_lossy().into_owned()),
        agent_type: None,
        remark: None,
        agent_transcript: None,
        interrupt_source: None,
        start_source: None,
        reason: None,
        ..hook(slot, kind)
    };
    c.hook(in_transcript(2, HookKind::SessionStart)).await;
    let announced = timeout(WAIT * 2, async {
        loop {
            match c.recv().await.expect("connection closed") {
                Frame::Event(Event::ConversationChanged(v)) if v.slot == 2 => return v,
                _ => {}
            }
        }
    })
    .await
    .expect("no conversation event");
    assert_eq!(announced.entries_from, 0);
    assert_eq!(announced.entries.len(), 1);
    assert_eq!(announced.session, "demo-session");
    match c.request(Request::Conversation { slot: 2 }).await {
        Response::Conversation(v) => assert_eq!(v, announced),
        other => panic!("unexpected {other:?}"),
    }
    // A slot that is not running does not follow its hooks.
    c.hook(in_transcript(4, HookKind::SessionStart)).await;
    match c.request(Request::Conversation { slot: 4 }).await {
        Response::Conversation(v) => assert!(v.entries.is_empty() && v.session.is_empty()),
        other => panic!("unexpected {other:?}"),
    }
    assert!(matches!(
        c.request(Request::Conversation { slot: 99 }).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn a_slots_edits_make_a_card_until_it_is_marked_seen() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let card = |r| match r {
        Response::Reentry(card) => card,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(card(c.request(Request::Reentry { slot: 2 }).await), None);
    c.hook(HookEvent {
        tool: Some("Edit".into()),
        detail: Some("/w/demo/charts/demo-api/values-uat.yaml".into()),
        ..hook(2, HookKind::PostToolUse)
    })
    .await;
    c.hook(HookEvent {
        tool: Some("Edit".into()),
        detail: Some("/w/demo/charts/demo-api/values-prod.yaml".into()),
        ..hook(2, HookKind::PostToolUse)
    })
    .await;
    // The two edits come in one announce, after the hooks were answered.
    let announced = timeout(WAIT * 2, async {
        loop {
            if let Frame::Event(Event::ReentryChanged(card)) =
                c.recv().await.expect("connection closed")
            {
                return card;
            }
        }
    })
    .await
    .expect("no reentry event");
    assert_eq!(
        announced.edited,
        [
            "charts/demo-api/values-uat.yaml",
            "charts/demo-api/values-prod.yaml"
        ]
    );
    assert_eq!(
        card(c.request(Request::Reentry { slot: 2 }).await),
        Some(announced)
    );
    assert_eq!(c.request(Request::MarkSeen { slot: 2 }).await, Response::Ok);
    assert_eq!(card(c.request(Request::Reentry { slot: 2 }).await), None);
    assert!(matches!(
        c.request(Request::Reentry { slot: 99 }).await,
        Response::Error { .. }
    ));
}

#[tokio::test]
async fn a_side_agents_last_words_reach_the_card() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    c.hook(HookEvent {
        agent_id: Some("ag-1".into()),
        agent_type: Some("reviewer".into()),
        remark: Some("prod limit below p99 on Mondays".into()),
        ..hook(2, HookKind::SubagentStop)
    })
    .await;
    let announced = timeout(WAIT * 2, async {
        loop {
            if let Frame::Event(Event::ReentryChanged(card)) =
                c.recv().await.expect("connection closed")
            {
                return card;
            }
        }
    })
    .await
    .expect("no reentry event");
    assert_eq!(announced.remarks.len(), 1);
    assert_eq!(announced.remarks[0].agent, "reviewer");
    assert_eq!(announced.remarks[0].text, "prod limit below p99 on Mondays");
    assert!(announced.edited.is_empty() && announced.ran.is_empty());
}

/// A prompt answered No (or Esc) fires no hook; the interrupt the transcript
/// records is what takes the slot off Needs you (#123).
#[tokio::test]
async fn an_interrupt_in_the_transcript_answers_needs_you() {
    let d = start_daemon().await;
    let mut c = Client::connect(&d.socket).await;
    assert_eq!(c.start(2).await, Response::Ok);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo-session.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"fix DEMO-1\"}}\n",
    )
    .unwrap();
    let in_transcript = |kind| HookEvent {
        session_id: Some("demo-session".into()),
        transcript_path: Some(path.to_string_lossy().into_owned()),
        agent_type: None,
        remark: None,
        agent_transcript: None,
        interrupt_source: None,
        start_source: None,
        reason: None,
        ..hook(2, kind)
    };
    c.hook(in_transcript(HookKind::SessionStart)).await;
    c.hook(in_transcript(HookKind::UserPromptSubmit)).await;
    let mut note = in_transcript(HookKind::Notification);
    note.notification = Some("Claude needs your permission".into());
    c.hook(note).await;
    let asked = loop {
        let info = c.next_change(2).await;
        if info.activity.as_ref().map(|a| a.kind) == Some(ActivityKind::NeedsYou) {
            break info;
        }
    };
    assert_eq!(activity_of(&asked).kind, ActivityKind::NeedsYou);

    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(
        &mut f,
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"[Request interrupted by user]\"}]}}\n",
    )
    .unwrap();
    let answered = timeout(WAIT * 2, async {
        loop {
            let info = c.next_change(2).await;
            if info.activity.as_ref().map(|a| a.kind) != Some(ActivityKind::NeedsYou) {
                return info;
            }
        }
    })
    .await
    .expect("still needs you after the interrupt");
    assert_eq!(activity_of(&answered).kind, ActivityKind::Idle);
    assert_eq!(c.list().await[2].activity, answered.activity);
}

/// A rig whose `pr_repos` is its `demo-api`, the repo a dropped ticket
/// starts in. The PR source runs a command that lists nothing.
async fn drop_rig(name: &str) -> (PlanRig, Daemon, Client) {
    let rig = PlanRig::new(name);
    let repo = rig.repo.clone();
    let d = rig
        .daemon_with(temp_socket(), move |c| {
            c.pr_repos = vec![repo];
            c.pr_command = vec!["/usr/bin/true".into()];
        })
        .await;
    let mut c = Client::connect(&d.socket).await;
    c.refresh().await;
    (rig, d, c)
}

fn draft_of(resp: Response) -> overseer_proto::StartDraft {
    match resp {
        Response::StartDraft(d) => d,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_dropped_ticket_starts_in_its_own_worktree() {
    let (rig, _d, mut c) = drop_rig("drop").await;
    let draft = draft_of(
        c.request(Request::PrepareStart {
            slot: 4,
            key: "DEMO-12".into(),
            repo: None,
        })
        .await,
    );
    let wt = rig.worktrees.join("demo-api-demo-12-widget-wiring");
    assert_eq!(draft.slot, 4);
    assert_eq!(draft.title, "Widget wiring");
    assert_eq!(draft.repos, std::slice::from_ref(&rig.repo));
    assert_eq!(draft.repo, rig.repo);
    assert_eq!(draft.branch, "demo-12-widget-wiring");
    assert_eq!(draft.worktree, wt);
    assert!(draft.brief.starts_with("You are S4."), "{}", draft.brief);
    assert!(draft.brief.contains("DEMO-12"), "{}", draft.brief);
    assert!(
        draft.brief.contains(&wt.display().to_string()),
        "{}",
        draft.brief
    );
    assert!(
        draft.brief.contains("/prep-backlog DEMO-12"),
        "{}",
        draft.brief
    );
    assert!(draft.brief.contains("request_go"), "{}", draft.brief);
    // A draft changes nothing.
    assert!(!wt.exists());
    assert_eq!(item(&c.work().await, "DEMO-12").owner, None);

    let resp = c
        .request(Request::StartTicket {
            slot: 4,
            key: "DEMO-12".into(),
            repo: draft.repo.clone(),
            branch: draft.branch.clone(),
        })
        .await;
    let text = match resp {
        Response::Text { text } => text,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "S4: assigned DEMO-12".to_string(),
            format!("S4: worktree {} created", wt.display()),
            format!("S4: started in {}", wt.display()),
        ]
    );
    assert_eq!(item(&c.work().await, "DEMO-12").owner, Some(4));
    rig.starts_reach(1).await;
    let prompt = rig.calls();
    let prompt = prompt.split_once(" -- ").unwrap().1;
    assert!(prompt.contains("/prep-backlog DEMO-12"), "{prompt}");
    assert!(prompt.contains("no context ask"), "{prompt}");

    // S4 is busy now: another drop on it is refused with what it runs.
    match c
        .request(Request::PrepareStart {
            slot: 4,
            key: "DEMO-7".into(),
            repo: None,
        })
        .await
    {
        Response::Error { message } => assert_eq!(message, "S4 is running DEMO-12"),
        other => panic!("{other:?}"),
    }
    // The branch is taken, so the next draft for DEMO-12 elsewhere gets a
    // suffix; DEMO-12 is S4's, so it is refused all the same.
    match c
        .request(Request::PrepareStart {
            slot: 5,
            key: "DEMO-12".into(),
            repo: None,
        })
        .await
    {
        Response::Error { message } => assert!(message.contains("S4"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_dropped_ticket_starts_a_kickoff() {
    let (rig, _d, mut c) = drop_rig("drop-kickoff").await;
    let draft = draft_of(
        c.request(Request::PrepareStart {
            slot: 3,
            key: "DEMO-12".into(),
            repo: None,
        })
        .await,
    );
    let resp = c
        .request(Request::StartTicket {
            slot: 3,
            key: "DEMO-12".into(),
            repo: draft.repo.clone(),
            branch: draft.branch.clone(),
        })
        .await;
    assert!(matches!(resp, Response::Text { .. }), "{resp:?}");
    let k = c.coord().await.kickoffs;
    assert_eq!(k.len(), 1);
    assert_eq!(k[0].slot, 3);
    assert_eq!(k[0].item, "DEMO-12");
    assert_eq!(k[0].step, 1);
    assert_eq!(k[0].state, overseer_proto::KickoffState::Running);
    assert_eq!(k[0].branch, draft.branch);
    assert_eq!(k[0].path.as_ref(), Some(&draft.worktree));
    // Nothing in the worktree can be pushed before go: it is on no branch.
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(&draft.worktree)
        .args(["symbolic-ref", "-q", "HEAD"])
        .status()
        .unwrap();
    assert!(!head.success());
    // S0 is not running, so no context ask was filed.
    assert_eq!(k[0].context_ask, None);
    assert!(c.coord().await.asks.is_empty());
    // The slot reports its steps.
    rig.starts_reach(1).await;
    let resp = c
        .request(Request::ReportProgress {
            slot: 3,
            text: "prep".into(),
            step: Some(3),
            step_state: Some(overseer_proto::StepState::Doing),
        })
        .await;
    assert_eq!(resp, Response::Ok);
    assert_eq!(c.coord().await.kickoffs[0].step, 3);
}

#[tokio::test]
async fn a_drop_gets_a_free_branch_and_refuses_s0_and_unknown_tickets() {
    let (rig, _d, mut c) = drop_rig("drop-free").await;
    // DEMO-7 has no title, so its branch is the key alone; that one and
    // the worktree folder for `-2` are taken.
    git_in(&rig.repo, &["branch", "demo-7"]);
    std::fs::create_dir_all(rig.worktrees.join("demo-api-demo-7-2")).unwrap();
    let resp = c
        .request(Request::PrepareStart {
            slot: 2,
            key: "DEMO-7".into(),
            repo: None,
        })
        .await;
    let draft = draft_of(resp);
    assert_eq!(draft.branch, "demo-7-3");
    assert_eq!(draft.worktree, rig.worktrees.join("demo-api-demo-7-3"));

    for (slot, key, want) in [
        (
            0,
            "DEMO-7",
            "S0 is the coordinator; drop a ticket on S1 to S6",
        ),
        (2, "DEMO-999", "DEMO-999 is not on the board"),
    ] {
        match c
            .request(Request::PrepareStart {
                slot,
                key: key.into(),
                repo: None,
            })
            .await
        {
            Response::Error { message } => assert_eq!(message, want),
            other => panic!("{other:?}"),
        }
    }
    // A repo that is not offered is refused at start.
    match c
        .request(Request::StartTicket {
            slot: 2,
            key: "DEMO-7".into(),
            repo: rig.work5.clone(),
            branch: "demo-7".into(),
        })
        .await
    {
        Response::Error { message } => {
            assert!(message.contains("is not one of the repos"), "{message}")
        }
        other => panic!("{other:?}"),
    }
}

/// Writes the demo end-of-day scripts into `notes`: the index one leaves an
/// `indexed` file, the split one writes a fixed split to its `--out` arg.
fn demo_eod_scripts(notes: &std::path::Path) {
    let tools = notes.join("Claude/tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(tools.join("demo-index.sh"), "touch indexed\n").unwrap();
    std::fs::write(
        tools.join("demo-split.sh"),
        r#"out=""; date=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--out" ]; then out="$2"; fi
  if [ "$1" = "--date" ]; then date="$2"; fi
  shift
done
cat > "$out" <<JSON
{"date": "$date", "target_hours": 7.5,
 "epics": [{"key": "DEMO-9", "summary": "Demo epic", "hours": 5.0},
           {"key": "DEMO-8", "summary": "Demo BAU", "hours": 2.5}],
 "derivation": {"sessions": [], "unknown_times": [], "bad_times": [],
   "ticket_minutes": {"DEMO-1": 120.0, "DEMO-2": 60.0},
   "ticket_epic": {"DEMO-1": "DEMO-9", "DEMO-2": "DEMO-8"},
   "fit": "gap 4.50h to BAU DEMO-8"}}
JSON
"#,
    )
    .unwrap();
}

#[tokio::test]
async fn end_of_day_runs_the_scripts_and_saves() {
    let notes = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    demo_eod_scripts(notes.path());
    let alloc = out.path().join("alloc/{yyyy}-{mm}-{dd}.json");
    let settings = overseer_daemon::Config {
        brain_dir: notes.path().to_path_buf(),
        eod_index_command: vec!["sh".into(), "Claude/tools/demo-index.sh".into()],
        eod_split_command: [
            "sh",
            "Claude/tools/demo-split.sh",
            "--date",
            "{date}",
            "--out",
            "{out}",
        ]
        .map(String::from)
        .to_vec(),
        eod_allocation_file: alloc.display().to_string(),
        ..offline_settings()
    };
    let d = start_daemon_cfg(temp_socket(), overseer_daemon::EnvSource::Inherit, settings).await;
    let mut c = Client::connect(&d.socket).await;
    let draft = match c
        .request(Request::EndOfDay {
            target_quarters: None,
        })
        .await
    {
        Response::EndOfDay(d) => d,
        other => panic!("{other:?}"),
    };
    assert!(notes.path().join("indexed").exists());
    assert!(draft.split_ok, "{:?}", draft.problems);
    assert_eq!(draft.target_quarters, 30);
    assert!(!draft.target_fixed);
    let keys: Vec<_> = draft
        .epics
        .iter()
        .map(|e| (e.key.as_str(), e.quarters))
        .collect();
    assert_eq!(keys, vec![("DEMO-9", 20), ("DEMO-8", 10)]);
    let hours: Vec<(String, u32)> = draft
        .epics
        .iter()
        .map(|e| (e.key.clone(), e.quarters))
        .collect();
    let saved = c
        .request(Request::SaveDay {
            id: draft.id,
            hours: hours.clone(),
            replace: false,
        })
        .await;
    let Response::DaySaved {
        time_log,
        allocation: Some(allocation),
        push: Some(push),
    } = saved
    else {
        panic!("{saved:?}");
    };
    let note = std::path::PathBuf::from(&time_log);
    assert!(note.starts_with(notes.path()), "{time_log}");
    assert!(std::fs::read_to_string(&note)
        .unwrap()
        .contains(&format!("# Time log {}", draft.day)));
    let a: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&allocation).unwrap()).unwrap();
    assert_eq!(a["epics"][0]["key"], "DEMO-9");
    assert_eq!(a["epics"][0]["hours"], 5.0);
    assert_eq!(a["epics"][1]["hours"], 2.5);
    assert!(push.starts_with("jc push "), "{push}");
    // A second save finds the files and asks first.
    let again = c
        .request(Request::SaveDay {
            id: draft.id,
            hours,
            replace: false,
        })
        .await;
    assert!(
        matches!(&again, Response::DayExists { paths } if paths.len() == 2),
        "{again:?}"
    );
}
