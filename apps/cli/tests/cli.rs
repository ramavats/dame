//! Runs the real binary, including killing it mid-download.

use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use dame_core::View;
use tempfile::TempDir;
use test_server::{Reply, TestServer};

fn dm(state: &TempDir, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_dm"));
    c.arg("--data-dir").arg(state.path()).args(args);
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Never touch the developer's real credential store.
    c.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
    // Its own hidden console, so that Ctrl-C reaches only this process.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}

#[cfg(unix)]
fn press_ctrl_c(child: &Child) {
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
}

/// Windows sends Ctrl-C to a console, so a helper has to join the child's console first.
#[cfg(windows)]
fn press_ctrl_c(child: &Child) {
    let script = r#"
        $k = Add-Type -PassThru -Namespace W -Name K -MemberDefinition '
            [DllImport("kernel32.dll")] public static extern bool FreeConsole();
            [DllImport("kernel32.dll")] public static extern bool AttachConsole(uint pid);
            [DllImport("kernel32.dll")] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
            [DllImport("kernel32.dll")] public static extern bool GenerateConsoleCtrlEvent(uint key, uint group);'
        [void]$k::FreeConsole()
        if (-not $k::AttachConsole(CHILD)) { exit 3 }
        [void]$k::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
        if (-not $k::GenerateConsoleCtrlEvent(0, 0)) { exit 4 }
        exit 0"#
        .replace("CHILD", &child.id().to_string());
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?} {}", out.status, text(&out));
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

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_pauses() {
    // Hangs partway until Ctrl-C has worked, however long that takes to arrive.
    let paused = Arc::new(AtomicBool::new(false));
    let go = paused.clone();
    let server = TestServer::start(move |req, _| Reply {
        stall_after: (!go.load(SeqCst)).then_some(100_000),
        ..Reply::file(req, &data(), "\"v1\"")
    })
    .await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let child = dm(&state, &["get", &server.url("/f.bin"), "-d", dir])
        .spawn()
        .unwrap();
    wait_for(|| listing(&state).contains("downloading"));
    press_ctrl_c(&child);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    assert!(text(&out).contains("dm resume"));
    paused.store(true, SeqCst);
    let id = listing(&state)[..8].to_string();
    assert!(dm(&state, &["resume", &id]).status().unwrap().success());
    assert!(std::fs::read(dest.path().join("f.bin")).unwrap() == data());
}

/// Whether the credential store has headers for this download.
#[cfg(target_os = "macos")]
fn is_saved(id: &str) -> bool {
    // Reading what another program saved makes macOS ask the user. Looking it up doesn't.
    let found = Command::new("security")
        .args(["find-generic-password", "-s", "dame", "-a", id])
        .output();
    found.unwrap().status.success()
}

#[cfg(not(target_os = "macos"))]
fn is_saved(id: &str) -> bool {
    use dame_core::{OsSecretStore, SecretStore};
    // The store blocks, which async threads don't allow.
    let look = || OsSecretStore::default().get(id).is_some();
    std::thread::scope(|s| s.spawn(look).join().unwrap())
}

/// Queue in one process and download in another, so the headers must have been saved.
/// CI runs this on every system. It cleans up after itself.
#[ignore = "uses the real credential store"]
#[tokio::test(flavor = "multi_thread")]
async fn headers_are_saved_in_the_real_credential_store() {
    // Longer than Windows could hold as UTF-16.
    let token = "s3cret".repeat(300);
    let expected = token.clone();
    let server = TestServer::start(move |req, _| match req.header("x-key") {
        Some(k) if k == expected => Reply::file(req, b"ok", "\"v\""),
        _ => Reply::new(401, ""),
    })
    .await;
    let (state, dest) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let real = |args: &[&str]| {
        let mut c = dm(&state, args);
        match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(bus) => c.env("DBUS_SESSION_BUS_ADDRESS", bus),
            Err(_) => c.env_remove("DBUS_SESSION_BUS_ADDRESS"),
        };
        c.output().unwrap()
    };
    let (url, header) = (server.url("/f"), format!("X-Key: {token}"));

    let added = real(&["add", &url, "-d", dir, "-H", &header]);
    assert!(added.status.success(), "{}", text(&added));
    assert!(!text(&added).contains("memory only"), "{}", text(&added));
    for file in std::fs::read_dir(state.path()).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap_or_default();
        assert!(!bytes.windows(12).any(|w| w == b"s3crets3cret"));
    }
    let view = View::open(state.path()).unwrap().unwrap();
    let id = view.list().unwrap()[0].id.clone();
    assert!(is_saved(&id));

    let ran = real(&["run"]);
    assert!(ran.status.success(), "{}", text(&ran));
    assert_eq!(std::fs::read(dest.path().join("f")).unwrap(), b"ok");
    assert!(!is_saved(&id), "headers outlived the download");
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

#[tokio::test(flavor = "multi_thread")]
async fn queue_survives_ctrl_c_and_reports_failures() {
    let stopped = Arc::new(AtomicBool::new(false));
    let go = stopped.clone();
    let server = TestServer::start(move |req, _| match req.path.as_str() {
        "/missing" => Reply::new(404, ""),
        _ => Reply {
            stall_after: (!go.load(SeqCst)).then_some(100_000),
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
    press_ctrl_c(&child);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    stopped.store(true, SeqCst);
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
    let killed = Arc::new(AtomicBool::new(false));
    let fast = killed.clone();
    let server = TestServer::start(move |req, _| Reply {
        // Before the kill, every connection hangs partway through its piece.
        stall_after: (!fast.load(SeqCst)).then_some(3_000_000),
        delay: (!fast.load(SeqCst)).then_some(Duration::from_millis(12)),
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
    killed.store(true, SeqCst);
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
