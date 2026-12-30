use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dame_core::*;
use tempfile::TempDir;
use test_server::{Reply, TestServer};

const LEN: usize = 1_000_000;

fn data(seed: u8) -> Vec<u8> {
    (0..LEN)
        .map(|i| (i as u32).wrapping_mul(2654435761).to_be_bytes()[0] ^ seed)
        .collect()
}

/// SHA-256 of `data(0)`, computed with another tool so that the engine is not
/// checked against itself.
const SHA: &str = "720875c71138e974da5bb2d9013c11784bb46523debb9f5b5c13364e223bef3c";

struct Env {
    state: TempDir,
    dest: TempDir,
}

impl Env {
    fn new() -> Self {
        Env {
            state: TempDir::new().unwrap(),
            dest: TempDir::new().unwrap(),
        }
    }

    /// Without retries, so tests see each failure.
    fn engine(&self) -> Engine {
        self.engine_with(|_| {})
    }

    fn engine_with(&self, change: impl FnOnce(&mut EngineConfig)) -> Engine {
        let mut config = EngineConfig {
            max_retries: 0,
            retry_delay: Duration::from_millis(20),
            read_timeout: Duration::from_secs(20),
            checkpoint_bytes: 64 * 1024,
            ..Default::default()
        };
        change(&mut config);
        Engine::open(self.state.path(), config, MemorySecretStore::default()).unwrap()
    }

    fn new_download(&self, url: String) -> NewDownload {
        NewDownload {
            url,
            dest_dir: self.dest.path().into(),
            ..Default::default()
        }
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.dest.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

async fn run(engine: &Engine, id: &str) -> Result<Download> {
    engine.start(id, vec![]).await?.wait().await
}

fn assert_content(d: &Download, want: &[u8]) {
    assert_eq!(d.status, Status::Completed);
    assert!(std::fs::read(d.path()).unwrap() == want, "content differs");
}

/// First request drops the connection partway; later ones use `reply`.
async fn interrupted(
    first: impl Fn(Reply) -> Reply + Send + Sync + 'static,
    later: impl Fn(&test_server::Request) -> Reply + Send + Sync + 'static,
) -> (Env, Engine, TestServer, Download) {
    let server = TestServer::start(move |req, i| {
        if i == 0 {
            first(Reply {
                cut_after: Some(400_000),
                ..Reply::file(req, &data(0), "\"v1\"")
            })
        } else {
            later(req)
        }
    })
    .await;
    let env = Env::new();
    let engine = env.engine();
    let d = engine
        .add(env.new_download(server.url("/file.bin")))
        .await
        .unwrap();
    let err = run(&engine, &d.id).await.unwrap_err();
    assert!(matches!(err, Error::Network(_)), "{err}");
    let d = engine.find(&d.id).unwrap();
    assert_eq!(d.status, Status::Failed);
    assert!(
        !d.path().exists(),
        "incomplete file must not get its final name"
    );
    (env, engine, server, d)
}

#[tokio::test]
async fn downloads_a_file_and_checks_its_checksum() {
    let server = TestServer::start(|req, _| Reply::file(req, &data(0), "\"v1\"")).await;
    let env = Env::new();
    let engine = env.engine();
    let mut new = env.new_download(server.url("/a%20file.bin?token=s3cret"));
    new.sha256 = Some(SHA.to_uppercase());
    let d = engine.add(new).await.unwrap();
    let d = run(&engine, &d.id).await.unwrap();
    assert_content(&d, &data(0));
    assert_eq!(env.files(), ["a file.bin"]);
    assert_eq!(
        server.requests()[0].header("accept-encoding"),
        Some("identity")
    );
    assert!(matches!(
        run(&engine, &d.id).await,
        Err(Error::AlreadyCompleted(_))
    ));
}

#[tokio::test]
async fn checksum_mismatch_never_completes_and_retry_fetches_again() {
    let server =
        TestServer::start(|req, i| Reply::file(req, &data(if i == 0 { 9 } else { 0 }), "\"v\""))
            .await;
    let env = Env::new();
    let engine = env.engine();
    let mut new = env.new_download(server.url("/f.bin"));
    new.sha256 = Some(SHA.into());
    let d = engine.add(new).await.unwrap();
    assert!(matches!(
        run(&engine, &d.id).await,
        Err(Error::ChecksumMismatch { .. })
    ));
    assert!(!env.dest.path().join("f.bin").exists());
    assert_content(&run(&engine, &d.id).await.unwrap(), &data(0));
}

#[tokio::test]
async fn resumes_after_a_dropped_connection() {
    let (env, engine, server, d) =
        interrupted(|r| r, |req| Reply::file(req, &data(0), "\"v1\"")).await;
    assert!(d.committed_len > 0);
    let done = run(&engine, &d.id).await.unwrap();
    assert_content(&done, &data(0));
    assert_eq!(done.notice, None);
    let resume = &server.requests()[1];
    assert_eq!(resume.range_start(), Some(d.committed_len as usize));
    assert_eq!(resume.header("if-range"), Some("\"v1\""));
    assert_eq!(env.files(), ["file.bin"]);
}

/// Each case would silently corrupt the file if the reply were appended.
#[tokio::test]
async fn bad_resume_replies_restart_cleanly() {
    type Later = fn(&test_server::Request) -> Reply;
    let cases: [(&str, Later); 8] = [
        ("content changed", |r| Reply::file(r, &data(1), "\"v2\"")),
        ("ranges unsupported", |_| Reply::new(200, data(1))),
        ("wrong offset", |r| match r.range_start() {
            Some(n) => Reply::new(206, &data(7)[n..])
                .with("Content-Range", format!("bytes 0-{}/{LEN}", LEN - n - 1)),
            None => Reply::new(200, data(1)),
        }),
        ("different total", |r| match r.range_start() {
            Some(n) => Reply::new(206, &data(7)[n..]).with(
                "Content-Range",
                format!("bytes {n}-{}/{}", LEN - 1, LEN + 5),
            ),
            None => Reply::new(200, data(1)),
        }),
        ("no content-range", |r| match r.range_start() {
            Some(n) => Reply::new(206, &data(7)[n..]),
            None => Reply::new(200, data(1)),
        }),
        ("different etag on 206", |r| match r.range_start() {
            Some(n) => Reply::new(206, &data(7)[n..])
                .with("Content-Range", format!("bytes {n}-{}/{LEN}", LEN - 1))
                .with("ETag", "\"v2\""),
            None => Reply::new(200, data(1)),
        }),
        ("compressed 206", |r| match r.range_start() {
            Some(n) => Reply::new(206, &data(7)[n..])
                .with("Content-Range", format!("bytes {n}-{}/{LEN}", LEN - 1))
                .with("Content-Encoding", "gzip"),
            None => Reply::new(200, data(1)),
        }),
        ("416", |r| match r.range_start() {
            Some(_) => Reply::new(416, ""),
            None => Reply::new(200, data(1)),
        }),
    ];
    for (name, later) in cases {
        let (_env, engine, _server, d) = interrupted(|r| r, later).await;
        let done = run(&engine, &d.id).await.expect(name);
        assert_content(&done, &data(1));
        let notice = done.notice.expect(name);
        assert!(notice.contains("restarted"), "{name}: {notice}");
    }
}

#[tokio::test]
async fn no_validator_or_compressed_means_no_resume() {
    let weak = |mut r: Reply| {
        r.headers.retain(|(k, _)| k != "ETag");
        r.with("ETag", "W/\"v1\"")
    };
    let gzip = |r: Reply| r.with("Content-Encoding", "gzip");
    for first in [weak as fn(Reply) -> Reply, gzip] {
        let (_env, engine, server, d) =
            interrupted(first, |req| Reply::file(req, &data(1), "\"v1\"")).await;
        let done = run(&engine, &d.id).await.unwrap();
        assert_content(&done, &data(1));
        assert_eq!(server.requests()[1].range_start(), None);
        assert!(done.notice.unwrap().contains("restarted"));
    }
}

#[tokio::test]
async fn failed_retry_keeps_partial_data() {
    let broken = Arc::new(AtomicBool::new(true));
    let flag = broken.clone();
    // The resume reply is unusable and the full request after it fails too.
    let (_env, engine, _server, d) = interrupted(
        |r| r,
        move |req| match (flag.load(Ordering::SeqCst), req.range_start()) {
            (true, Some(_)) => Reply::new(206, "junk"),
            (true, None) => Reply::new(503, ""),
            _ => Reply::file(req, &data(0), "\"v1\""),
        },
    )
    .await;
    assert!(matches!(
        run(&engine, &d.id).await,
        Err(Error::HttpStatus { status: 503, .. })
    ));
    let after = engine.find(&d.id).unwrap();
    assert_eq!(after.committed_len, d.committed_len);
    assert_eq!(after.validator, d.validator);

    broken.store(false, Ordering::SeqCst);
    let done = run(&engine, &d.id).await.unwrap();
    assert_content(&done, &data(0));
    assert_eq!(done.notice, None);
}

#[tokio::test]
async fn damaged_partial_file_is_not_reused() {
    let (_env, engine, server, d) =
        interrupted(|r| r, |req| Reply::file(req, &data(0), "\"v1\"")).await;
    std::fs::write(d.part_path(), b"short").unwrap();
    let done = run(&engine, &d.id).await.unwrap();
    assert_content(&done, &data(0));
    assert_eq!(server.requests()[1].range_start(), None);
}

#[tokio::test]
async fn unconfirmed_tail_is_discarded() {
    let (_env, engine, server, d) =
        interrupted(|r| r, |req| Reply::file(req, &data(0), "\"v1\"")).await;
    // A crash can leave bytes past the last checkpoint that never fully reached the disk.
    let mut part = std::fs::read(d.part_path()).unwrap();
    part.extend([0u8; 5000]);
    std::fs::write(d.part_path(), part).unwrap();
    assert_content(&run(&engine, &d.id).await.unwrap(), &data(0));
    assert_eq!(
        server.requests()[1].range_start(),
        Some(d.committed_len as usize)
    );
}

#[tokio::test]
async fn pause_reopen_resume() {
    let server = TestServer::start(|req, i| Reply {
        delay: (i == 0).then_some(Duration::from_millis(20)),
        ..Reply::file(req, &data(0), "\"v1\"")
    })
    .await;
    let env = Env::new();
    let engine = env.engine();
    let d = engine
        .add(env.new_download(server.url("/f.bin")))
        .await
        .unwrap();
    let mut handle = engine.start(&d.id, vec![]).await.unwrap();
    assert!(matches!(
        engine.start(&d.id, vec![]).await,
        Err(Error::AlreadyActive(_))
    ));
    let mut progress = handle.progress();
    progress.wait_for(|p| p.downloaded > 100_000).await.unwrap();
    handle.control().pause();
    let paused = handle.wait().await.unwrap();
    assert_eq!(paused.status, Status::Paused);
    assert!(paused.committed_len > 100_000 && paused.committed_len < LEN as u64);
    drop((handle, engine));

    let engine = env.engine();
    assert_content(&run(&engine, &d.id).await.unwrap(), &data(0));
    assert_eq!(
        server.requests()[1].range_start(),
        Some(paused.committed_len as usize)
    );
}

#[tokio::test]
async fn cancel_keeps_or_deletes_partial_data_as_asked() {
    let (env, engine, _server, d) = interrupted(|r| r, |_| Reply::new(500, "")).await;
    let c = engine.cancel(&d.id[..8], false).await.unwrap();
    assert_eq!(c.status, Status::Cancelled);
    assert_eq!(env.files().len(), 1);
    engine.cancel(&d.id, true).await.unwrap();
    assert!(env.files().is_empty());
}

#[tokio::test]
async fn unknown_length() {
    let env = Env::new();
    let engine = env.engine();
    let server = TestServer::start(|req, _| match req.path.as_str() {
        "/chunked" => Reply {
            chunked: true,
            ..Reply::new(200, data(0))
        },
        "/chunked-cut" => Reply {
            chunked: true,
            cut_after: Some(400_000),
            ..Reply::new(200, data(0))
        },
        _ => Reply {
            no_length: true,
            ..Reply::new(200, data(0))
        },
    })
    .await;
    let get = async |path| {
        let d = engine
            .add(env.new_download(server.url(path)))
            .await
            .unwrap();
        run(&engine, &d.id).await
    };
    let d = get("/chunked").await.unwrap();
    assert_content(&d, &data(0));
    assert_eq!(d.notice, None);
    assert!(matches!(get("/chunked-cut").await, Err(Error::Network(_))));
    // Without framing a dropped connection looks like the end, so say so.
    let d = get("/until-close").await.unwrap();
    assert_content(&d, &data(0));
    assert!(d.notice.unwrap().contains("could not be confirmed"));
}

#[tokio::test]
async fn empty_file_and_http_errors() {
    let env = Env::new();
    let engine = env.engine();
    let server = TestServer::start(|req, _| match req.path.as_str() {
        "/empty" => Reply::new(200, ""),
        _ => Reply::new(404, "not here"),
    })
    .await;
    let d = engine
        .add(env.new_download(server.url("/empty")))
        .await
        .unwrap();
    assert_content(&run(&engine, &d.id).await.unwrap(), b"");
    let d = engine
        .add(env.new_download(server.url("/missing")))
        .await
        .unwrap();
    assert!(matches!(
        run(&engine, &d.id).await,
        Err(Error::HttpStatus { status: 404, .. })
    ));
    assert_eq!(env.files(), ["empty"]);
}

#[tokio::test]
async fn stalled_server_times_out() {
    let (env, engine, server, _) = interrupted(
        |r| r,
        |req| Reply {
            stall_after: Some(1000),
            ..Reply::file(req, &data(0), "\"v1\"")
        },
    )
    .await;
    let id = engine.list().unwrap()[0].id.clone();
    drop(engine);
    let engine = env.engine_with(|c| c.read_timeout = Duration::from_millis(500));
    let result = tokio::time::timeout(Duration::from_secs(5), run(&engine, &id)).await;
    assert!(matches!(result.unwrap(), Err(Error::Network(_))));
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn existing_files_are_never_overwritten() {
    let server = TestServer::start(|req, _| {
        Reply::file(req, &data(0), "\"v\"").with(
            "Content-Disposition",
            "attachment; filename=\"../../r.pdf\"",
        )
    })
    .await;
    let env = Env::new();
    let engine = env.engine();
    std::fs::write(env.dest.path().join("r.pdf"), b"mine").unwrap();
    for _ in 0..2 {
        let d = engine
            .add(env.new_download(server.url("/x")))
            .await
            .unwrap();
        run(&engine, &d.id).await.unwrap();
    }
    assert_eq!(env.files(), ["r (1).pdf", "r (2).pdf", "r.pdf"]);
    assert_eq!(
        std::fs::read(env.dest.path().join("r.pdf")).unwrap(),
        b"mine"
    );
}

#[tokio::test]
async fn custom_headers_do_not_cross_origins_or_reach_the_database() {
    let other = TestServer::start(|req, _| Reply::file(req, &data(0), "\"v\"")).await;
    let target = other.url("/f.bin");
    let first = TestServer::start(move |req, _| match req.path.as_str() {
        "/start" => Reply::new(302, "").with("Location", "/same"),
        _ => Reply::new(302, "").with("Location", &target),
    })
    .await;
    let env = Env::new();
    let engine = env.engine();
    let mut new = env.new_download(first.url("/start").replace("//", "//bob:hunter2@"));
    new.headers = vec![("X-Api-Key".into(), "topsecret".into())];
    let d = engine.add(new).await.unwrap();
    assert!(d.notice.as_ref().unwrap().contains("memory only"));
    run(&engine, &d.id).await.unwrap();

    for r in first.requests() {
        assert_eq!(r.header("x-api-key"), Some("topsecret"));
        assert_eq!(r.header("authorization"), Some("Basic Ym9iOmh1bnRlcjI="));
    }
    assert_eq!(first.requests().len(), 2);
    let r = &other.requests()[0];
    assert_eq!(
        (r.header("x-api-key"), r.header("authorization")),
        (None, None)
    );

    // Windows does not let anyone read the files while the engine has them locked.
    drop(engine);
    for f in std::fs::read_dir(env.state.path()).unwrap() {
        let bytes = std::fs::read(f.unwrap().path()).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("topsecret") && !text.contains("hunter2"));
    }
}

#[tokio::test]
async fn lost_credentials_are_asked_for_again() {
    let server = TestServer::start(|req, _| match req.header("x-key") {
        Some("k") => Reply::file(req, &data(0), "\"v\""),
        _ => Reply::new(401, ""),
    })
    .await;
    let env = Env::new();
    let mut new = env.new_download(server.url("/f"));
    let headers = vec![("X-Key".to_string(), "k".to_string())];
    new.headers = headers.clone();
    let id = env.engine().add(new).await.unwrap().id;

    let engine = env.engine();
    assert!(matches!(
        run(&engine, &id).await,
        Err(Error::CredentialsNeeded)
    ));
    let d = engine
        .start(&id, headers)
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_content(&d, &data(0));
}

#[tokio::test]
async fn one_engine_per_data_directory() {
    let env = Env::new();
    assert!(View::open(env.state.path()).unwrap().is_none());
    let engine = env.engine();
    let second = Engine::open(
        env.state.path(),
        EngineConfig::default(),
        MemorySecretStore::default(),
    );
    assert!(matches!(second, Err(Error::AlreadyRunning(_))));
    assert!(
        View::open(env.state.path())
            .unwrap()
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
    drop(engine);
    env.engine();
}

#[tokio::test]
async fn invalid_input_is_rejected() {
    let env = Env::new();
    let engine = env.engine();
    let ok = env.new_download("http://localhost/f".into());
    let bad = [
        NewDownload {
            url: "ftp://h/f".into(),
            ..ok.clone()
        },
        NewDownload {
            url: "nope".into(),
            ..ok.clone()
        },
        NewDownload {
            filename: Some("../x".into()),
            ..ok.clone()
        },
        NewDownload {
            sha256: Some("abc".into()),
            ..ok.clone()
        },
        NewDownload {
            dest_dir: Path::new("/does/not/exist").into(),
            ..ok.clone()
        },
    ];
    for new in bad {
        assert!(matches!(engine.add(new).await, Err(Error::InvalidInput(_))));
    }
    assert!(engine.list().unwrap().is_empty());
}

#[tokio::test]
async fn temporary_failures_are_retried_and_resumed() {
    let server = TestServer::start(|req, i| match i {
        0 => Reply {
            cut_after: Some(400_000),
            ..Reply::file(req, &data(0), "\"v\"")
        },
        1 => Reply::new(503, ""),
        _ => Reply::file(req, &data(0), "\"v\""),
    })
    .await;
    let env = Env::new();
    let engine = env.engine_with(|c| c.max_retries = 3);
    let d = engine
        .add(env.new_download(server.url("/f")))
        .await
        .unwrap();
    let d = run(&engine, &d.id).await.unwrap();
    assert_content(&d, &data(0));
    assert_eq!(d.error, None);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].range_start().unwrap() > 0);
}

#[tokio::test]
async fn retries_are_bounded_and_permanent_errors_are_not_retried() {
    let server = TestServer::start(|req, _| match req.path.as_str() {
        "/busy" => Reply::new(503, ""),
        // A little new data every time must not count as success.
        "/drip" => Reply {
            cut_after: Some(1000),
            ..Reply::file(req, &data(0), "\"v\"")
        },
        "/much-later" => Reply::new(429, "").with("Retry-After", 86_400),
        _ => Reply::new(404, ""),
    })
    .await;
    let env = Env::new();
    let engine = env.engine_with(|c| {
        c.max_retries = 2;
        c.retry_delay = Duration::from_millis(1);
    });
    for (path, requests) in [("/busy", 3), ("/drip", 3), ("/much-later", 1), ("/gone", 1)] {
        let d = engine
            .add(env.new_download(server.url(path)))
            .await
            .unwrap();
        assert!(run(&engine, &d.id).await.is_err());
        assert_eq!(engine.find(&d.id).unwrap().status, Status::Failed);
        let count = server.requests().iter().filter(|r| r.path == path).count();
        assert_eq!(count, requests, "{path}");
    }
}

#[tokio::test]
async fn retry_after_is_respected_and_the_wait_can_be_paused() {
    let server = TestServer::start(|req, i| match i {
        0 => Reply::new(429, "").with("Retry-After", 1),
        1 => Reply::new(503, "").with("Retry-After", 600),
        _ => Reply::file(req, &data(0), "\"v\""),
    })
    .await;
    let env = Env::new();
    let engine = env.engine_with(|c| c.max_retries = 5);
    let d = engine
        .add(env.new_download(server.url("/f")))
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let mut handle = engine.start(&d.id, vec![]).await.unwrap();
    let mut progress = handle.progress();
    let p = progress
        .wait_for(|p| {
            p.retry_at
                .is_some_and(|t| t > start + Duration::from_secs(60))
        })
        .await
        .unwrap()
        .clone();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(p.status, Status::Retrying);
    assert!(p.error.unwrap().contains("503"));
    handle.control().pause();
    assert_eq!(handle.wait().await.unwrap().status, Status::Paused);
    assert_content(&run(&engine, &d.id).await.unwrap(), &data(0));
}

#[tokio::test]
async fn queue_runs_by_priority_within_the_limit() {
    let server = TestServer::start(|req, _| Reply::file(req, b"x", "\"v\"")).await;
    let env = Env::new();
    let engine = env.engine_with(|c| c.max_active = 1);
    for (name, priority) in [
        ("/first", Priority::High),
        ("/low", Priority::Low),
        ("/normal", Priority::Normal),
        ("/high", Priority::High),
    ] {
        let mut new = env.new_download(server.url(name));
        new.priority = priority;
        engine.add(new).await.unwrap();
    }
    // Hold the only slot until everyone is waiting, so the order is certain.
    let blocker = TestServer::start(|req, _| Reply {
        delay: Some(Duration::from_millis(10)),
        ..Reply::file(req, &data(0), "\"v\"")
    })
    .await;
    let b = engine
        .add(env.new_download(blocker.url("/b")))
        .await
        .unwrap();
    let mut running = engine.start(&b.id, vec![]).await.unwrap();
    running
        .progress()
        .wait_for(|p| p.downloaded > 0)
        .await
        .unwrap();
    for (_, handle) in engine.start_queued().await.unwrap() {
        match handle {
            Ok(mut h) => {
                tokio::spawn(async move { h.wait().await.unwrap() });
            }
            Err(e) => panic!("{e}"),
        }
    }
    let low = engine.list().unwrap()[1].id.clone();
    assert!(server.requests().is_empty(), "limit exceeded");
    engine.set_priority(&low, Priority::High).unwrap();
    running.wait().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine
            .list()
            .unwrap()
            .iter()
            .any(|d| d.status != Status::Completed)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let order: Vec<_> = server.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(order, ["/first", "/low", "/high", "/normal"]);
}

#[tokio::test]
async fn a_waiting_retry_lets_others_run_and_requeue_survives_a_restart() {
    let server = TestServer::start(|req, i| match (req.path.as_str(), i) {
        ("/bad", 0) => Reply::new(503, "").with("Retry-After", 600),
        _ => Reply::file(req, &data(0), "\"v\""),
    })
    .await;
    let env = Env::new();
    let engine = env.engine_with(|c| {
        c.max_active = 1;
        c.max_retries = 5;
    });
    let bad = engine
        .add(env.new_download(server.url("/bad")))
        .await
        .unwrap();
    let good = engine
        .add(env.new_download(server.url("/good")))
        .await
        .unwrap();
    let mut handle = engine.start(&bad.id, vec![]).await.unwrap();
    handle
        .progress()
        .wait_for(|p| p.status == Status::Retrying)
        .await
        .unwrap();
    assert_content(&run(&engine, &good.id).await.unwrap(), &data(0));
    handle.control().requeue();
    assert_eq!(handle.wait().await.unwrap().status, Status::Queued);
    drop((handle, engine));

    let engine = env.engine();
    let mut started = engine.start_queued().await.unwrap();
    assert_eq!(started.len(), 1);
    let d = started[0].1.as_mut().unwrap().wait().await.unwrap();
    assert_content(&d, &data(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_the_queue_puts_the_highest_priority_first() {
    let server = TestServer::start(|req, _| Reply::file(req, b"x", "\"v\"")).await;
    let env = Env::new();
    let engine = env.engine_with(|c| c.max_active = 1);
    for i in 0..20 {
        let mut new = env.new_download(server.url(&format!("/{i}")));
        if i >= 10 {
            new.priority = Priority::High;
        }
        engine.add(new).await.unwrap();
    }
    for (_, handle) in engine.start_queued().await.unwrap() {
        handle.unwrap().wait().await.unwrap();
    }
    let order: Vec<_> = server.requests().into_iter().map(|r| r.path).collect();
    let want: Vec<_> = (10..20).chain(0..10).map(|i| format!("/{i}")).collect();
    assert_eq!(order, want);
}

fn segmented(env: &Env) -> Engine {
    env.engine_with(|c| {
        c.max_segments = 4;
        c.min_segment = 50_000;
    })
}

/// Slow enough that every connection gets to do some work.
fn slow(reply: Reply) -> Reply {
    Reply {
        delay: Some(Duration::from_millis(5)),
        ..reply
    }
}

fn offsets(server: &TestServer) -> Vec<Option<usize>> {
    server.requests().iter().map(|r| r.range_start()).collect()
}

#[tokio::test]
async fn large_files_use_several_connections() {
    let server = TestServer::start(|req, _| slow(Reply::file(req, &data(0), "\"v\""))).await;
    let env = Env::new();
    let engine = segmented(&env);
    let mut new = env.new_download(server.url("/f"));
    new.sha256 = Some(SHA.into());
    let d = engine.add(new).await.unwrap();
    let d = run(&engine, &d.id).await.unwrap();
    assert_content(&d, &data(0));
    assert_eq!(d.notice, None);
    let offsets = offsets(&server);
    assert_eq!(offsets[0], None, "starts with a normal request");
    assert!(offsets.len() >= 4, "{offsets:?}");
    assert!(offsets[1..].iter().all(|o| o.is_some_and(|n| n > 0)));
}

/// The extra connection is refused; the first one must finish the file alone.
#[tokio::test]
async fn servers_without_usable_ranges_get_a_single_stream() {
    type Extra = fn(usize) -> Reply;
    let cases: [(&str, Extra); 6] = [
        ("ignores ranges", |_| {
            Reply::new(200, data(0))
                .with("ETag", "\"v\"")
                .with("Accept-Ranges", "bytes")
        }),
        ("one connection only", |_| Reply::new(503, "")),
        ("forbids it", |_| Reply::new(403, "")),
        ("drops it", |n| Reply {
            cut_after: Some(0),
            ..Reply::new(206, &data(0)[n..])
                .with("Content-Range", format!("bytes {n}-{}/{LEN}", LEN - 1))
        }),
        ("wrong offset", |n| {
            Reply::new(206, &data(7)[n..])
                .with("Content-Range", format!("bytes 0-{}/{LEN}", LEN - n - 1))
        }),
        ("other version", |n| {
            Reply::new(206, &data(7)[n..])
                .with("Content-Range", format!("bytes {n}-{}/{LEN}", LEN - 1))
                .with("ETag", "\"w\"")
        }),
    ];
    for (name, extra) in cases {
        let server = TestServer::start(move |req, _| match req.range_start() {
            Some(n) => extra(n),
            None => slow(Reply::new(200, data(0)).with("ETag", "\"v\"")),
        })
        .await;
        let env = Env::new();
        let engine = segmented(&env);
        let d = engine
            .add(env.new_download(server.url("/f")))
            .await
            .unwrap();
        let d = run(&engine, &d.id).await.expect(name);
        assert_content(&d, &data(0));
        assert_eq!(d.notice, None, "{name}");
        // "drops it" answers correctly before failing, so more were opened.
        let limit = if name == "drops it" { 4 } else { 2 };
        assert!(
            server.requests().len() <= limit,
            "{name}: {:?}",
            offsets(&server)
        );
    }
}

#[tokio::test]
async fn resume_fetches_only_the_gaps() {
    let paused = Arc::new(AtomicBool::new(false));
    let flag = paused.clone();
    let server = TestServer::start(move |req, _| {
        let reply = Reply::file(req, &data(0), "\"v\"");
        match flag.load(Ordering::SeqCst) {
            // Everyone sends a little and then hangs, which leaves several gaps.
            false => Reply {
                stall_after: Some(50_000),
                ..reply
            },
            true => slow(reply),
        }
    })
    .await;
    let env = Env::new();
    let engine = segmented(&env);
    let d = engine
        .add(env.new_download(server.url("/f")))
        .await
        .unwrap();
    let mut handle = engine.start(&d.id, vec![]).await.unwrap();
    handle
        .progress()
        .wait_for(|p| p.downloaded == 200_000)
        .await
        .unwrap();
    handle.control().pause();
    let d = handle.wait().await.unwrap();
    assert_eq!(d.committed_len, 200_000);
    let before = offsets(&server);
    assert_eq!(before.len(), 4);
    drop((handle, engine));

    paused.store(true, Ordering::SeqCst);
    let engine = segmented(&env);
    assert_content(&run(&engine, &d.id).await.unwrap(), &data(0));
    let after = &offsets(&server)[4..];
    for start in before {
        let start = start.unwrap_or(0);
        assert!(after.contains(&Some(start + 50_000)), "{start}: {after:?}");
        let refetched = |o: &&Option<usize>| (start..start + 50_000).contains(&o.unwrap());
        assert_eq!(after.iter().find(refetched), None);
    }
}

/// Whatever the server does, the result is one version of the file, never a mix.
#[tokio::test(flavor = "multi_thread")]
async fn chaos_never_corrupts_a_file() {
    let mut all = tokio::task::JoinSet::new();
    for seed in 0..60 {
        all.spawn(async move { (seed, chaos(seed).await) });
    }
    let (mut notices, mut second_version) = (0, 0);
    while let Some(result) = all.join_next().await {
        let (_, (restarted, version)) = result.unwrap();
        notices += restarted as u32;
        second_version += (version == 2) as u32;
    }
    // Otherwise the test is not exercising what it claims to. How often each happens
    // depends on the timing of the machine.
    assert!(
        notices > 0 && second_version > 0,
        "{notices} {second_version}"
    );
}

async fn chaos(seed: u64) -> (bool, u8) {
    let random = move |i: usize, salt: u64, n: u64| {
        let x = (seed << 32 | (i as u64) << 8 | salt).wrapping_add(1);
        let x = (x ^ x >> 31).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let x = (x ^ x >> 29).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        (x ^ x >> 32) % n
    };
    let changes_at = random(0, 9, 16) as usize;
    let server = TestServer::start(move |req, i| {
        let version = if i < changes_at { 1 } else { 2 };
        let etag = format!("\"v{version}\"");
        let good = slow(Reply::file(req, &data(version), &etag));
        if i > 40 {
            return good;
        }
        let at = random(i, 2, LEN as u64) as usize;
        match random(i, 1, 10) {
            0..=3 => good,
            4..=6 => Reply {
                cut_after: Some(at),
                ..good
            },
            7 => Reply::new(503, ""),
            8 => slow(Reply::new(200, data(version)).with("ETag", etag)),
            // Data from the wrong place, honestly labelled.
            _ => slow(
                Reply::new(206, &data(version)[at..])
                    .with("Content-Range", format!("bytes {at}-{}/{LEN}", LEN - 1))
                    .with("ETag", etag),
            ),
        }
    })
    .await;
    let env = Env::new();
    let engine = || {
        env.engine_with(|c| {
            c.max_segments = 4;
            c.min_segment = 50_000;
            c.max_retries = 100;
            c.retry_delay = Duration::from_millis(1);
        })
    };
    let id = {
        let new = env.new_download(server.url("/f"));
        engine().add(new).await.unwrap().id
    };
    for round in 0.. {
        let engine = engine();
        let mut handle = engine.start(&id, vec![]).await.unwrap();
        if round < 3 {
            // Pause at a random moment and reopen everything.
            let control = handle.control();
            let after = Duration::from_millis(random(round, 3, 120));
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                control.pause();
            });
        }
        match handle.wait().await {
            Ok(d) if d.status == Status::Completed => {
                let got = std::fs::read(d.path()).unwrap();
                let version = [1, 2].into_iter().find(|v| got == data(*v));
                assert_eq!(env.files().len(), 1);
                return (
                    d.notice.is_some(),
                    version.unwrap_or_else(|| panic!("seed {seed}: mixed content")),
                );
            }
            Ok(d) => assert_eq!(d.status, Status::Paused),
            // A stray 206 for a full request is refused, not retried.
            Err(Error::BadResponse(_)) => {}
            Err(e) => panic!("seed {seed}: {e}"),
        }
    }
    unreachable!()
}

#[tokio::test]
async fn speed_limits_hold_across_connections_and_downloads() {
    let server = TestServer::start(|req, _| Reply::file(req, &data(0), "\"v\"")).await;
    let env = Env::new();
    let engine = env.engine_with(|c| {
        c.max_segments = 4;
        c.min_segment = 50_000;
        c.rate_limit = Some(4_000_000);
    });
    let mut handles = Vec::new();
    let start = std::time::Instant::now();
    for path in ["/a", "/b"] {
        let d = engine
            .add(env.new_download(server.url(path)))
            .await
            .unwrap();
        handles.push(engine.start(&d.id, vec![]).await.unwrap());
    }
    for mut h in handles {
        assert_content(&h.wait().await.unwrap(), &data(0));
    }
    // 2 MB at 4 MB/s, less a little credit.
    assert!(
        start.elapsed() >= Duration::from_millis(440),
        "{:?}",
        start.elapsed()
    );

    engine.set_total_rate_limit(None);
    let d = engine
        .add(env.new_download(server.url("/c")))
        .await
        .unwrap();
    engine.set_rate_limit(&d.id, Some(2_000_000)).unwrap();
    let start = std::time::Instant::now();
    run(&engine, &d.id).await.unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(440),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a_download_limit_is_remembered_and_can_change_while_running() {
    let server = TestServer::start(|req, _| Reply::file(req, &data(0), "\"v\"")).await;
    let env = Env::new();
    let id = {
        let engine = env.engine();
        let d = engine
            .add(env.new_download(server.url("/f")))
            .await
            .unwrap();
        assert!(engine.set_rate_limit(&d.id, Some(0)).is_err());
        engine.set_rate_limit(&d.id, Some(100_000)).unwrap();
        d.id
    };
    // At this rate it would take 10 seconds.
    let engine = env.engine();
    let mut handle = engine.start(&id, vec![]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let so_far = handle.progress().borrow().downloaded;
    assert!(so_far < 200_000, "{so_far}");
    engine.set_rate_limit(&id, None).unwrap();
    let d = handle.wait().await.unwrap();
    assert_content(&d, &data(0));
    // The running download saved its own copy; that must not undo the change.
    assert_eq!(engine.find(&id).unwrap().rate_limit, None);
}

#[tokio::test]
async fn too_large_for_the_disk_is_refused_before_writing() {
    const HUGE: u64 = 1 << 60;
    let (env, engine, server, d) = interrupted(
        |r| r,
        |_| Reply {
            no_length: true,
            ..Reply::new(200, data(1)).with("Content-Length", HUGE)
        },
    )
    .await;
    let part = std::fs::read(d.part_path()).unwrap();
    match run(&engine, &d.id).await {
        Err(e @ Error::DiskFull { needed, available }) => {
            assert!(needed > available && needed <= HUGE);
            assert!(!e.is_transient());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.requests().len(), 2);
    // The new version did not fit, so the old data is still there.
    assert_eq!(engine.find(&d.id).unwrap().committed_len, d.committed_len);
    assert!(std::fs::read(d.part_path()).unwrap() == part);
    assert_eq!(env.files().len(), 1);
}

#[tokio::test]
async fn paused_downloads_stay_out_of_the_queue() {
    let server = TestServer::start(|req, _| Reply::file(req, b"hi", "\"v\"")).await;
    let env = Env::new();
    let engine = env.engine();
    let mut new = env.new_download(server.url("/a"));
    new.paused = true;
    let a = engine.add(new).await.unwrap();
    let b = engine
        .add(env.new_download(server.url("/b")))
        .await
        .unwrap();
    assert_eq!(engine.pause(&b.id).await.unwrap().status, Status::Paused);
    assert!(engine.start_queued().await.unwrap().is_empty());

    let why = dame_core::Error::CredentialsNeeded;
    let failed = engine.fail(&a.id, &why).await.unwrap();
    assert_eq!(failed.error, Some(why.to_string()));
    let done = engine.start(&a.id, vec![]).await.unwrap().wait().await;
    assert_eq!(done.unwrap().error, None);
    assert!(engine.pause(&a.id).await.is_err());
}

/// 400 KB on disk, then the link is changed to `path` on the same server.
async fn relinked(
    later: impl Fn(&test_server::Request) -> Reply + Send + Sync + 'static,
) -> (Env, Engine, TestServer, Download) {
    let (env, engine, server, d) = interrupted(|r| r, later).await;
    let had = d.committed_len;
    assert!(had > 0);
    let url = server.url("/new?token=2");
    let d = engine.set_url(&d.id, &url, vec![], false).await.unwrap();
    assert_eq!((d.url, d.status), (url, Status::Paused));
    assert_eq!((d.committed_len, d.error), (had, None));
    let d = engine.find(&d.id).unwrap();
    (env, engine, server, d)
}

#[tokio::test]
async fn a_new_link_to_the_same_file_continues() {
    let (_env, engine, server, d) = relinked(|req| Reply::file(req, &data(0), "\"v1\"")).await;
    let done = run(&engine, &d.id).await.unwrap();
    assert_content(&done, &data(0));
    assert_eq!(done.filename, "file.bin");
    let last = server.requests().pop().unwrap();
    assert_eq!(last.path, "/new?token=2");
    assert_eq!(last.range_start(), Some(d.committed_len as usize));
}

#[tokio::test]
async fn a_new_link_to_something_else_loses_nothing() {
    type Later = fn(&test_server::Request) -> Reply;
    let cases: [(&str, Later); 6] = [
        ("a login page", |_| {
            Reply::new(200, "<html>").with("ETag", "\"p\"")
        }),
        ("another version", |req| {
            Reply::file(req, &data(1), "\"v2\"")
        }),
        ("a page without a validator", |_| Reply::new(200, "<html>")),
        ("another size, same tag", |req| {
            Reply::file(req, &data(1)[..900_000], "\"v1\"")
        }),
        // Accepted for an unchanged link, but no proof for a new one.
        ("no tag", |req| {
            let mut r = Reply::file(req, &data(1), "\"v1\"");
            r.headers.retain(|h| h.0 != "ETag");
            r
        }),
        ("no total size", |req| {
            let n = req.range_start().unwrap();
            Reply::new(206, &data(1)[n..])
                .with("Content-Range", format!("bytes {n}-{}/*", LEN - 1))
                .with("ETag", "\"v1\"")
        }),
    ];
    for (name, later) in cases {
        let (_env, engine, _server, d) = relinked(later).await;
        let part = std::fs::read(d.part_path()).unwrap();
        for _ in 0..2 {
            let err = run(&engine, &d.id).await.unwrap_err();
            assert!(matches!(err, Error::OtherFile(_)), "{name}: {err}");
        }
        assert!(std::fs::read(d.part_path()).unwrap() == part, "{name}");
        let now = engine.find(&d.id).unwrap();
        assert_eq!(now.committed_len, d.committed_len, "{name}");
        assert_eq!(now.status, Status::Failed);
    }
}

#[tokio::test]
async fn a_new_link_can_start_over() {
    let (_env, engine, server, d) = relinked(|req| Reply::file(req, &data(1), "\"v2\"")).await;
    run(&engine, &d.id).await.unwrap_err();
    let url = server.url("/other.bin");
    let d = engine.set_url(&d.id, &url, vec![], true).await.unwrap();
    assert_eq!(d.committed_len, 0);
    let d = run(&engine, &d.id).await.unwrap();
    assert_content(&d, &data(1));
    assert_eq!(d.filename, "other.bin");
    let again = engine.set_url(&d.id, &url, vec![], false).await;
    assert!(matches!(again, Err(Error::AlreadyCompleted(_))));
}

#[tokio::test]
async fn a_new_link_never_sends_old_headers_to_another_server() {
    let reply = |req: &test_server::Request, _| Reply::file(req, &data(0), "\"v\"");
    let (first, second) = (
        TestServer::start(reply).await,
        TestServer::start(reply).await,
    );
    let env = Env::new();
    let engine = env.engine();
    let headers = vec![("X-Key".to_string(), "old".to_string())];
    let add = async || {
        let mut new = env.new_download(first.url("/a"));
        new.headers = headers.clone();
        engine.add(new).await.unwrap().id
    };
    let key = |server: &TestServer| {
        let last = server.requests().pop().unwrap();
        last.header("x-key").map(str::to_string)
    };

    let id = add().await;
    engine
        .set_url(&id, &first.url("/b"), vec![], false)
        .await
        .unwrap();
    run(&engine, &id).await.unwrap();
    assert_eq!(key(&first).as_deref(), Some("old"));

    let id = add().await;
    let d = engine
        .set_url(&id, &second.url("/b"), vec![], false)
        .await
        .unwrap();
    assert!(d.notice.unwrap().contains("headers were removed"));
    run(&engine, &id).await.unwrap();
    assert_eq!(key(&second), None);

    let id = add().await;
    let new = vec![("X-Key".to_string(), "new".to_string())];
    let url = second.url("/c").replace("//", "//bob:hunter2@");
    let d = engine.set_url(&id, &url, new, false).await.unwrap();
    assert!(!d.url.contains("hunter2"));
    run(&engine, &id).await.unwrap();
    assert_eq!(key(&second).as_deref(), Some("new"));
    let last = second.requests().pop().unwrap();
    assert_eq!(last.header("authorization"), Some("Basic Ym9iOmh1bnRlcjI="));

    let id = add().await;
    let bad = engine.set_url(&id, "ftp://h/f", vec![], false).await;
    assert!(matches!(bad, Err(Error::InvalidInput(_))));
    let _handle = engine.start(&id, vec![]).await.unwrap();
    let running = engine.set_url(&id, &first.url("/d"), vec![], false).await;
    assert!(matches!(running, Err(Error::AlreadyActive(_))));
}

#[tokio::test]
async fn removing_takes_only_finished_ones_off_the_list() {
    let (env, engine, server, failed) =
        interrupted(|r| r, |req| Reply::file(req, &data(0), "\"v1\"")).await;
    let done = engine
        .add(env.new_download(server.url("/done")))
        .await
        .unwrap();
    run(&engine, &done.id).await.unwrap();

    let ids = [done.id.clone(), failed.id.clone()];
    let refused = engine.remove(&ids).await;
    assert!(matches!(refused, Err(Error::NotFinished(id)) if id == failed.id));
    assert_eq!(engine.list().unwrap().len(), 2);

    engine.cancel(&failed.id, false).await.unwrap();
    assert!(failed.part_path().exists());
    // Naming one twice, once by a prefix, is harmless.
    let ids = [&ids[0], &ids[1], &ids[0][..8]].map(String::from);
    assert_eq!(engine.remove(&ids).await.unwrap().len(), 2);
    assert!(engine.list().unwrap().is_empty());
    assert_eq!(env.files(), ["done"]);
}

#[tokio::test]
async fn activity_shows_which_connection_fetched_what() {
    let server = TestServer::start(|req, _| slow(Reply::file(req, &data(0), "\"v\""))).await;
    let env = Env::new();
    let engine = segmented(&env);
    let d = engine
        .add(env.new_download(server.url("/f")))
        .await
        .unwrap();
    let mut handle = engine.start(&d.id, vec![]).await.unwrap();
    let activity = handle.activity();
    let d = handle.wait().await.unwrap();
    assert_content(&d, &data(0));
    assert_eq!(d.ranges(), [(0, LEN as u64)]);

    let all = activity.connections();
    assert!((2..=4).contains(&all.len()), "{all:?}");
    assert!(all.iter().all(|c| !c.open && c.received > 0));
    assert_eq!(all.iter().map(|c| c.received).sum::<u64>(), LEN as u64);
    // Together the pieces cover the file, without gaps or overlaps.
    let mut pieces: Vec<_> = all.iter().flat_map(|c| c.pieces.clone()).collect();
    pieces.retain(|p| p.0 < p.1);
    pieces.sort();
    assert_eq!((pieces[0].0, pieces[pieces.len() - 1].1), (0, LEN as u64));
    assert!(pieces.windows(2).all(|w| w[0].1 == w[1].0), "{pieces:?}");
}

#[tokio::test]
async fn a_chosen_file_type_is_remembered() {
    let server = TestServer::start(|req, _| Reply::file(req, &data(0), "\"v\"")).await;
    let env = Env::new();
    let engine = env.engine();
    let d = engine
        .add(env.new_download(server.url("/film.iso")))
        .await
        .unwrap();
    assert_eq!(d.kind(), Kind::Program);
    engine.set_kind(&d.id, Some(Kind::Video)).unwrap();
    // The download saves its record many times and must not undo the choice.
    run(&engine, &d.id).await.unwrap();
    assert_eq!(engine.find(&d.id).unwrap().kind(), Kind::Video);
    assert_eq!(engine.set_kind(&d.id, None).unwrap().kind(), Kind::Program);
}
