//! Runs the real binary, including killing it mid-download.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use test_server::{Reply, TestServer};

fn dm(state: &TempDir, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dm"));
    c.arg("--data-dir").arg(state.path()).args(args);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Never touch the developer's real credential store.
    c.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
    c
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn data() -> Vec<u8> {
    (0..4_000_000u32)
        .map(|i| i.wrapping_mul(2654435761).to_be_bytes()[0])
        .collect()
}

/// About 5 seconds for the first request, instant for later ones.
async fn slow_then_fast() -> TestServer {
    TestServer::start(|req, i| Reply {
        delay: (i == 0).then_some(Duration::from_millis(20)),
        ..Reply::file(req, &data(), "\"v1\"")
    })
    .await
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn listing(state: &TempDir) -> String {
    text(&dm(state, &["list"]).output().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn sigkill_then_resume() {
    let server = slow_then_fast().await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let mut child = dm(&state, &["get", &server.url("/f.bin"), "-d", dir])
        .spawn()
        .unwrap();
    // Wait for a checkpoint (every 2 s) and for the listing to work alongside it.
    wait_for(|| {
        let l = listing(&state);
        l.contains("downloading") && !l.contains(" 0 B /")
    });
    let busy = dm(&state, &["cancel", "x"]).output().unwrap();
    assert!(text(&busy).contains("already owns the engine"));
    child.kill().unwrap();
    child.wait().unwrap();

    let list = listing(&state);
    assert!(list.contains("queued"), "{list}");
    assert!(!dest.path().join("f.bin").exists());
    let id = &list[..8];
    let out = dm(&state, &["resume", id]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(std::fs::read(dest.path().join("f.bin")).unwrap() == data());
    assert!(server.requests()[1].range_start().unwrap() > 0);
    assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
}

// Windows has no way to send Ctrl-C to just one process.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_pauses() {
    let server = slow_then_fast().await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let child = dm(&state, &["get", &server.url("/f.bin"), "-d", dir])
        .spawn()
        .unwrap();
    wait_for(|| listing(&state).contains("downloading"));
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    assert!(text(&out).contains("dm resume"));
    let id = listing(&state)[..8].to_string();
    assert!(dm(&state, &["resume", &id]).status().unwrap().success());
    assert!(std::fs::read(dest.path().join("f.bin")).unwrap() == data());
}

// Elsewhere this would use the real credential store.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn headers_work_without_a_credential_store() {
    let server = TestServer::start(|req, _| match req.header("x-key") {
        Some("k") => Reply::file(req, b"ok", "\"v\""),
        _ => Reply::new(401, ""),
    })
    .await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let url = server.url("/f?token=hush-hush");
    let out = dm(&state, &["get", &url, "-d", dir, "-H", "X-Key: k"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let id = listing(&state)[..8].to_string();
    let shown = text(&dm(&state, &["show", &id]).output().unwrap());
    assert!(
        !shown.contains("hush") && shown.contains("completed"),
        "{shown}"
    );
}

// Windows has no way to send Ctrl-C to just one process.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn queue_survives_ctrl_c_and_reports_failures() {
    let server = TestServer::start(|req, i| match req.path.as_str() {
        "/missing" => Reply::new(404, ""),
        _ => Reply {
            stall_after: (i < 2).then_some(100_000),
            ..Reply::file(req, &data(), "\"v\"")
        },
    })
    .await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let (a, b, c) = (server.url("/a"), server.url("/b"), server.url("/c"));
    let added = dm(&state, &["add", &a, &b, &c, "-d", dir])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", text(&added));

    let child = dm(&state, &["run"]).spawn().unwrap();
    wait_for(|| listing(&state).matches("downloading").count() == 2);
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    assert_eq!(listing(&state).matches("queued").count(), 3);

    let missing = server.url("/missing");
    dm(&state, &["add", &missing, "-d", dir]).status().unwrap();
    let out = dm(&state, &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let shown = text(&out);
    assert!(
        shown.contains("3 saved, 1 failed, 0 still queued"),
        "{shown}"
    );
    for f in ["a", "b", "c"] {
        assert!(std::fs::read(dest.path().join(f)).unwrap() == data());
    }
    let out = dm(&state, &["run"]).output().unwrap();
    assert!(text(&out).contains("queue is empty"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sigkill_with_several_connections() {
    // Large enough to be split with the default settings.
    let big: Vec<u8> = data().repeat(10);
    let body = big.clone();
    let killed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fast = killed.clone();
    let server = TestServer::start(move |req, _| Reply {
        // Before the kill, every connection hangs partway through its piece.
        stall_after: (!fast.load(std::sync::atomic::Ordering::SeqCst)).then_some(3_000_000),
        delay: (!fast.load(std::sync::atomic::Ordering::SeqCst))
            .then_some(Duration::from_millis(12)),
        ..Reply::file(req, &body, "\"v\"")
    })
    .await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let mut child = dm(&state, &["get", &server.url("/f"), "-d", dir])
        .spawn()
        .unwrap();
    wait_for(|| {
        let l = listing(&state);
        l.contains("downloading") && !l.contains(" 0 B /")
    });
    child.kill().unwrap();
    child.wait().unwrap();
    killed.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(server.requests().len() >= 4);

    let out = dm(&state, &["run"]).output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert!(std::fs::read(dest.path().join("f")).unwrap() == big);
    let resumed = &server.requests()[4..];
    assert!(
        resumed
            .iter()
            .all(|r| r.range_start().is_some_and(|n| n > 0))
    );
}
