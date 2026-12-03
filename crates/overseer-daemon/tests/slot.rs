use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use overseer_daemon::slot::Slot;
use tokio::sync::broadcast;
use tokio::time::timeout;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fake-claude.sh");

fn spawn_script(id: u8) -> (Slot, broadcast::Receiver<Bytes>) {
    let (tx, rx) = broadcast::channel(1024);
    let slot = Slot::spawn(
        id,
        "test".into(),
        Path::new("/tmp"),
        &[SCRIPT.to_string()],
        80,
        24,
        tx,
    )
    .unwrap();
    (slot, rx)
}

/// Collect broadcast output until `needle` appears or `dur` elapses.
async fn collect_until(rx: &mut broadcast::Receiver<Bytes>, needle: &str, dur: Duration) -> String {
    let mut acc = String::new();
    let _ = timeout(dur, async {
        loop {
            match rx.recv().await {
                Ok(b) => {
                    acc.push_str(&String::from_utf8_lossy(&b));
                    if acc.contains(needle) {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .await;
    acc
}

#[tokio::test]
async fn slot_echoes_input() {
    let (slot, mut rx) = spawn_script(0);
    let out = collect_until(&mut rx, "READY", Duration::from_secs(2)).await;
    assert!(out.contains("READY"), "got {out:?}");
    slot.write(b"hi\r").unwrap();
    let out = collect_until(&mut rx, "ECHO:hi", Duration::from_secs(2)).await;
    assert!(out.contains("ECHO:hi"), "got {out:?}");
    slot.kill();
}

#[tokio::test]
async fn slot_reports_exit_code() {
    let (slot, _rx) = spawn_script(1);
    slot.write(b"quit\r").unwrap();
    let code = timeout(Duration::from_secs(2), slot.wait_exit())
        .await
        .unwrap();
    assert_eq!(code, Some(3));
    // Late callers still get the code.
    assert_eq!(slot.wait_exit().await, Some(3));
}

#[tokio::test]
async fn slot_sets_env() {
    let (tx, mut rx) = broadcast::channel(1024);
    let slot = Slot::spawn(
        4,
        "env".into(),
        Path::new("/tmp"),
        &[
            "/bin/sh".into(),
            "-c".into(),
            "echo \"$OVERSEER_SLOT run=$OVERSEER_RUN.\"".into(),
        ],
        80,
        24,
        tx,
    )
    .unwrap();
    let want = format!("S4 run={}.", slot.run());
    let out = collect_until(&mut rx, &want, Duration::from_secs(2)).await;
    assert!(out.contains(&want), "got {out:?}");
}

#[tokio::test]
async fn ring_caps_flood() {
    let (slot, mut rx) = spawn_script(2);
    let drain = tokio::spawn(async move {
        while !matches!(rx.recv().await, Err(broadcast::error::RecvError::Closed)) {}
    });
    slot.write(b"flood\r").unwrap();
    let code = timeout(Duration::from_secs(20), slot.wait_exit())
        .await
        .unwrap();
    assert_eq!(code, Some(0));
    // Let the reader thread finish pushing the tail.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let snap = slot.snapshot();
    assert!(snap.len() <= 4 * 1024 * 1024, "len {}", snap.len());
    let tail = String::from_utf8_lossy(&snap[snap.len().saturating_sub(64)..]).into_owned();
    assert!(tail.contains("FLOOD-END"), "tail {tail:?}");
    drain.abort();
}

#[tokio::test]
async fn attach_mid_stream_has_no_gap_or_duplicate() {
    let (tx, _keep) = broadcast::channel(65536);
    drop(_keep);
    // ~3.4 MB of numbered lines, under the 4 MiB ring so nothing wraps.
    let slot = Slot::spawn(
        5,
        "seq".into(),
        Path::new("/tmp"),
        &[
            "/usr/bin/awk".into(),
            "BEGIN { for (i = 0; i < 500000; i++) print i }".into(),
        ],
        80,
        24,
        tx,
    )
    .unwrap();
    // Attach as soon as some output exists, i.e. mid-stream.
    let (snap, rx) = loop {
        let (snap, rx) = slot.attach();
        if !snap.is_empty() {
            break (snap, rx);
        }
        tokio::task::yield_now().await;
    };
    let mut rx = rx.expect("stream still open");
    let mut all = snap;
    timeout(Duration::from_secs(20), async {
        loop {
            match rx.recv().await {
                Ok(b) => all.extend_from_slice(&b),
                Err(broadcast::error::RecvError::Lagged(n)) => panic!("lagged {n}"),
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .await
    .unwrap();
    let text = String::from_utf8(all).unwrap();
    let mut expect = 0u32;
    for line in text.lines() {
        assert_eq!(
            line.trim().parse::<u32>().unwrap(),
            expect,
            "seam at {expect}"
        );
        expect += 1;
    }
    assert_eq!(expect, 500000);
}

/// A receiver that lags (here, behind a two-chunk channel) loses chunks;
/// `catch_up` from its stream position fills the gap from the ring and
/// hands over a receiver that continues right after, so the bytes it ends
/// up with are exactly the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catch_up_fills_a_lag_gap_from_the_ring() {
    use overseer_daemon::slot::CatchUp;
    let (tx, _keep) = broadcast::channel(2);
    let slot = Slot::spawn(
        7,
        "test".into(),
        Path::new("/tmp"),
        &[
            "/usr/bin/awk".into(),
            "BEGIN { for (i = 0; i < 200000; i++) print i }".into(),
        ],
        80,
        24,
        tx,
    )
    .unwrap();
    drop(_keep);
    let (mut all, mut pos, rx) = slot.attach_at();
    let mut rx = rx.expect("stream still open");
    let mut lags = 0;
    timeout(Duration::from_secs(20), async {
        loop {
            match rx.recv().await {
                Ok(b) => {
                    pos += b.len() as u64;
                    all.extend_from_slice(&b);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    lags += 1;
                    let (missed, end, next) = slot.catch_up(pos);
                    match missed {
                        CatchUp::Missed(bytes) => all.extend_from_slice(&bytes),
                        CatchUp::Resync(_) => panic!("the ring still holds the gap"),
                    }
                    pos = end;
                    match next {
                        Some(next) => rx = next,
                        None => break,
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
            // Give the reader thread a head start so the channel overflows.
            if lags == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    })
    .await
    .unwrap();
    assert!(lags > 0, "the receiver never lagged");
    let text = String::from_utf8(all).unwrap();
    let mut expect = 0u32;
    for line in text.lines() {
        assert_eq!(
            line.trim().parse::<u32>().unwrap(),
            expect,
            "gap or duplicate"
        );
        expect += 1;
    }
    assert_eq!(expect, 200000);
}

/// Claude Code redraws only the cells that change, so the input box's rules
/// are drawn once. After 4 MiB of later output the ring no longer holds
/// them, and replaying it loses the box (#21). The slot's live screen keeps
/// it.
#[tokio::test]
async fn the_live_screen_keeps_the_box_after_the_ring_wraps() {
    use overseer_daemon::relay::screen::{input_box, screen_of, InputBox};
    let (tx, _keep) = broadcast::channel(16);
    // The box once, then ~5 MB of updates to row 1 only, then DONE on row 2.
    let script = r#"BEGIN {
        rule = ""; for (i = 0; i < 80; i++) rule = rule "─";
        x = ""; for (i = 0; i < 80; i++) x = x "x";
        printf "\033[2J\033[10;1H%s\033[11;1H❯ \033[12;1H%s", rule, rule;
        for (i = 0; i < 60000; i++) printf "\033[1;1H%s", x;
        printf "\033[2;1HDONE";
        fflush();
        system("sleep 30");
    }"#;
    let slot = Slot::spawn(
        6,
        "wrap".into(),
        Path::new("/tmp"),
        &["/usr/bin/awk".into(), script.into()],
        80,
        24,
        tx,
    )
    .unwrap();
    let snap = timeout(Duration::from_secs(30), async {
        loop {
            let (snap, _) = slot.screen();
            let row2: String = snap.cells[snap.cols..2 * snap.cols]
                .iter()
                .map(|c| c.ch)
                .collect();
            if row2.starts_with("DONE") {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the script finished drawing");
    assert_eq!(input_box(&snap), InputBox::Empty);
    // The ring has wrapped: a replay of it no longer finds the box.
    let (bytes, _) = slot.attach();
    let (replayed, _) = screen_of(&bytes, 80, 24);
    assert_eq!(input_box(&replayed), InputBox::NotFound);
    slot.kill();
}

#[tokio::test]
async fn the_osc_7501_probe_is_answered_at_once() {
    // The program asks, then reads its reply back as hex. Nothing attached
    // answers anything, so the reply can only come from the PTY's reader.
    let script = r"stty raw -echo; printf '\033]7501;?\033\\'; head -c 10 | od -An -tx1; echo DONE";
    let (tx, mut rx) = broadcast::channel(1024);
    let slot = Slot::spawn(
        5,
        "test".into(),
        Path::new("/tmp"),
        &["/bin/sh".to_string(), "-c".to_string(), script.to_string()],
        80,
        24,
        tx,
    )
    .unwrap();
    let out = collect_until(&mut rx, "DONE", Duration::from_secs(5)).await;
    let hex: String = out.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    assert!(hex.contains("1b5d373530313b3f1b5c"), "got {out:?}");
    slot.kill();
}
