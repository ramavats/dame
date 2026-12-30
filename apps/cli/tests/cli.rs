//! Runs the real binary, including killing it mid-download.

use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use dame_core::View;
use tempfile::TempDir;
use test_server::{Reply, TestServer};

/// A data directory whose worker ends with the test, even if that fails.
struct State(TempDir);

impl State {
    fn new() -> Self {
        State(TempDir::new().unwrap())
    }

    fn path(&self) -> &std::path::Path {
        self.0.path()
    }

    /// What is safely on disk, unlike the live progress in the listing.
    fn committed(&self) -> u64 {
        match View::open(self.path()).unwrap() {
            Some(v) => v.list().unwrap().iter().map(|d| d.committed_len).sum(),
            None => 0,
        }
    }

    fn kill_worker(&self) {
        let status = text(&dm(self, &["status"]).output().unwrap());
        let pid: String = status
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(char::is_ascii_digit)
            .collect();
        let (kill, args) = match cfg!(windows) {
            true => ("taskkill", ["/F", "/PID", &pid]),
            false => ("kill", ["-s", "KILL", &pid]),
        };
        let out = Command::new(kill).args(args).output().unwrap();
        assert!(out.status.success(), "{status} {}", text(&out));
        wait_for(|| text(&dm(self, &["status"]).output().unwrap()).contains("Nothing"));
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = dm(self, &["stop"]).output();
    }
}

fn ok(state: &State, args: &[&str]) -> String {
    let out = dm(state, args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", text(&out));
    text(&out)
}

fn dm(state: &State, args: &[&str]) -> Command {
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

fn listing(state: &State) -> String {
    text(&dm(state, &["list"]).output().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn sigkill_then_resume() {
    let server = slow_then_fast().await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    ok(&state, &["add", &server.url("/f.bin"), "-d", dir]);
    wait_for(|| state.committed() > 0);
    assert!(listing(&state).contains("downloading"));
    state.kill_worker();

    let list = listing(&state);
    assert!(list.contains("queued"), "{list}");
    assert!(!dest.path().join("f.bin").exists());
    ok(&state, &["resume", &list[..8]]);
    assert!(std::fs::read(dest.path().join("f.bin")).unwrap() == data());
    assert!(server.requests()[1].range_start().unwrap() > 0);
    assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 1);
}

/// Half of the file, then nothing more until `go` is set.
async fn stalling(go: &Arc<AtomicBool>) -> TestServer {
    let go = go.clone();
    TestServer::start(move |req, _| Reply {
        stall_after: (!go.load(SeqCst)).then_some(2_000_000),
        ..Reply::file(req, &data(), "\"v1\"")
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_in_the_background() {
    let go = Arc::new(AtomicBool::new(false));
    let server = stalling(&go).await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let urls = [server.url("/a"), server.url("/b"), server.url("/c")];

    // `output` waits until every copy of the pipe is closed, so this would hang
    // if the worker had inherited it.
    ok(&state, &["add", &urls[0], &urls[1], &urls[2], "-d", dir]);
    wait_for(|| listing(&state).matches("2.0 MB / 4.0 MB").count() == 2);
    assert!(ok(&state, &["status"]).contains("2 active, 1 waiting"));

    // Commands reach running downloads and waiting ones.
    let list = listing(&state);
    let id = |n: usize| list.lines().nth(n).unwrap()[..8].to_string();
    ok(&state, &["pause", &id(0)]);
    // The third one takes the free place, and has data on disk once it shows.
    wait_for(|| listing(&state).matches("2.0 MB / 4.0 MB").count() == 3);
    assert!(listing(&state).lines().next().unwrap().contains("paused"));
    ok(&state, &["cancel", &id(1), "--delete-partial"]);
    assert!(listing(&state).contains("cancelled"));
    ok(&state, &["limit", &id(2), "50M"]);
    ok(&state, &["pause", "--all"]);
    assert_eq!(listing(&state).matches("paused").count(), 2);
    assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 2);

    go.store(true, SeqCst);
    ok(&state, &["resume", "--background", &id(0)]);
    ok(&state, &["resume", &id(2)]);
    wait_for(|| listing(&state).matches("completed").count() == 2);
    for f in ["a", "c"] {
        assert!(std::fs::read(dest.path().join(f)).unwrap() == data());
    }
    assert!(!dest.path().join("b").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn survives_the_command_that_started_it_and_then_ends() {
    let go = Arc::new(AtomicBool::new(false));
    let server = stalling(&go).await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let mut get = dm(&state, &["get", &server.url("/f"), "-d", dir])
        .env("DM_WORKER_IDLE", "0.5")
        .spawn()
        .unwrap();
    wait_for(|| listing(&state).contains("2.0 MB"));
    get.kill().unwrap();
    get.wait().unwrap();
    assert!(listing(&state).contains("downloading"));
    // Neither a stopped download nor a worker that ends may lose anything.
    ok(&state, &["stop"]);
    assert!(listing(&state).contains("queued"));
    go.store(true, SeqCst);

    let out = dm(&state, &["run"])
        .env("DM_WORKER_IDLE", "0.5")
        .output()
        .unwrap();
    assert!(text(&out).contains("1 saved, 0 failed"), "{}", text(&out));
    assert!(std::fs::read(dest.path().join("f")).unwrap() == data());
    assert!(server.requests()[1].range_start().unwrap() > 0);
    wait_for(|| ok(&state, &["status"]).contains("Nothing"));
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_at_the_same_time_share_one_worker() {
    let server = TestServer::start(|req, _| Reply::file(req, b"hello", "\"v\"")).await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let children: Vec<_> = (0..6)
        .map(|n| {
            let url = server.url(&format!("/{n}"));
            dm(&state, &["get", &url, "-d", dir]).spawn().unwrap()
        })
        .collect();
    for c in children {
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(listing(&state).matches("completed").count(), 6);
    assert_eq!(server.requests().len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn small_changes_need_no_worker() {
    let server = TestServer::start(|req, _| Reply::file(req, b"hello", "\"v\"")).await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    ok(&state, &["add", "--paused", &server.url("/f"), "-d", dir]);
    let id = listing(&state)[..8].to_string();
    ok(&state, &["priority", &id, "high"]);
    ok(&state, &["limit", &id, "1M"]);
    assert!(ok(&state, &["show", &id]).contains("paused"));
    assert!(ok(&state, &["status"]).contains("Nothing"));
    assert!(server.requests().is_empty());
    assert!(ok(&state, &["run"]).contains("queue is empty"));
    ok(&state, &["resume", &id]);
    let out = dm(&state, &["pause", &id]).output().unwrap();
    assert!(!out.status.success() && text(&out).contains("already completed"));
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
    let (state, dest) = (State::new(), TempDir::new().unwrap());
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
    let (state, dest) = (State::new(), TempDir::new().unwrap());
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

    let added = real(&["add", "--paused", &url, "-d", dir, "-H", &header]);
    assert!(added.status.success(), "{}", text(&added));
    assert!(!text(&added).contains("memory only"), "{}", text(&added));
    for file in std::fs::read_dir(state.path()).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap_or_default();
        assert!(!bytes.windows(12).any(|w| w == b"s3crets3cret"));
    }
    let view = View::open(state.path()).unwrap().unwrap();
    let id = view.list().unwrap()[0].id.clone();
    assert!(is_saved(&id));

    let ran = real(&["resume", &id]);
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
    let (state, dest) = (State::new(), TempDir::new().unwrap());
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
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let (a, b, c) = (server.url("/a"), server.url("/b"), server.url("/c"));
    let missing = server.url("/missing");
    let added = dm(&state, &["add", &a, &b, &c, &missing, "-d", dir])
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", text(&added));

    let child = dm(&state, &["run"]).spawn().unwrap();
    wait_for(|| listing(&state).matches("downloading").count() == 2);
    press_ctrl_c(&child);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", text(&out));
    stopped.store(true, SeqCst);
    assert_eq!(listing(&state).matches("queued").count(), 4);

    let out = dm(&state, &["run"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let shown = text(&out);
    assert!(
        shown.contains("3 saved, 1 failed, 0 still queued"),
        "{shown}"
    );
    assert!(listing(&state).contains("missing  (server returned HTTP 404)"));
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
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    ok(&state, &["add", &server.url("/f"), "-d", dir]);
    wait_for(|| state.committed() > 0);
    state.kill_worker();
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

/// The old link works for half of the file and then expires.
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_link_can_be_replaced() {
    let server = TestServer::start(|req, i| match (req.path.as_str(), i) {
        ("/f.bin?t=1", 0) => Reply {
            cut_after: Some(2_000_000),
            ..Reply::file(req, &data(), "\"v1\"")
        },
        ("/f.bin?t=2", _) => Reply::file(req, &data(), "\"v1\""),
        ("/login", _) => Reply::new(200, "<html>"),
        _ => Reply::new(403, ""),
    })
    .await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    let out = dm(&state, &["get", &server.url("/f.bin?t=1"), "-d", dir])
        .output()
        .unwrap();
    assert!(text(&out).contains("403"), "{}", text(&out));
    let had = state.committed();
    assert!(had > 0);
    let id = listing(&state)[..8].to_string();
    assert!(text(&dm(&state, &["remove", &id]).output().unwrap()).contains("cancel it first"));

    let resume = |link: &str| {
        let url = server.url(link);
        text(
            &dm(&state, &["resume", &id, "--url", &url])
                .output()
                .unwrap(),
        )
    };
    let wrong = resume("/login");
    assert!(wrong.contains("nothing was lost"), "{wrong}");
    assert_eq!(state.committed(), had);
    let right = resume("/f.bin?t=2");
    assert!(right.contains("Saved"), "{right}");
    assert!(std::fs::read(dest.path().join("f.bin")).unwrap() == data());

    assert!(ok(&state, &["remove", "--finished"]).contains("f.bin"));
    assert_eq!(listing(&state), "");
    assert!(ok(&state, &["remove", "--finished"]).contains("Nothing"));
    assert!(dest.path().join("f.bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn show_lists_the_speed_of_each_connection() {
    // Large enough for two connections, and slow enough to look at.
    let body: Arc<Vec<u8>> = Arc::new(vec![7; 12_000_000]);
    let server = TestServer::start(move |req, _| Reply {
        delay: Some(Duration::from_millis(10)),
        ..Reply::file(req, &body, "\"v\"")
    })
    .await;
    let (state, dest) = (State::new(), TempDir::new().unwrap());
    let dir = dest.path().to_str().unwrap();
    ok(&state, &["add", &server.url("/f.bin"), "-d", dir]);
    let id = listing(&state)[..8].to_string();
    wait_for(|| {
        let shown = ok(&state, &["show", &id]);
        shown.contains("/s + ") && !shown.contains("0 B/s")
    });
}
