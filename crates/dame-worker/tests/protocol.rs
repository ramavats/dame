//! What happens when something other than `dm` talks to the worker.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use dame_core::{Engine, EngineConfig, MemorySecretStore};
use dame_worker::{Client, Reply, Request, Settings, serve};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn start(dir: &Path) {
    let engine = Engine::open(dir, EngineConfig::default(), MemorySecretStore::default()).unwrap();
    let path = dir.to_path_buf();
    tokio::spawn(async move {
        serve(
            &path,
            engine,
            Duration::from_secs(60),
            std::future::pending(),
        )
        .await
    });
    while Client::connect(dir).await.unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Send raw bytes and return the lines that come back until it hangs up or goes quiet.
async fn say(dir: &Path, bytes: &[u8]) -> Vec<String> {
    let (from, mut to) = UnixStream::connect(dir.join("worker.sock"))
        .await
        .unwrap()
        .into_split();
    // It may hang up before reading everything.
    let _ = to.write_all(bytes).await;
    let mut lines = BufReader::new(from).lines();
    let mut got = Vec::new();
    while let Ok(Ok(Some(l))) =
        tokio::time::timeout(Duration::from_millis(500), lines.next_line()).await
    {
        got.push(l);
    }
    got
}

#[tokio::test]
async fn bad_messages_do_no_harm() {
    let dir = TempDir::new().unwrap();
    start(dir.path()).await;
    let socket = std::fs::metadata(dir.path().join("worker.sock")).unwrap();
    assert_eq!(socket.permissions().mode() & 0o777, 0o600);

    assert!(say(dir.path(), b"GET / HTTP/1.1\r\n\r\n").await.is_empty());
    let got = say(dir.path(), b"\"list\"\n").await;
    assert!(got[0].contains("another version"), "{got:?}");
    let got = say(dir.path(), b"{\"hello\":{\"version\":999}}\n\"list\"\n").await;
    assert!(got[0].contains("about"), "{got:?}");
    assert!(got[1].contains("another version"), "{got:?}");
    let got = say(
        dir.path(),
        b"{\"hello\":{\"version\":2}}\n{\"dance\":1}\n\"list\"\n",
    )
    .await;
    assert!(got[1].contains("bad request"), "{got:?}");
    assert!(got[2].contains("items"), "{got:?}");
    // Too long, so it must hang up instead of collecting it all.
    assert!(say(dir.path(), &vec![b'a'; 3_000_000]).await.is_empty());

    let mut client = Client::connect(dir.path()).await.unwrap().unwrap();
    let reply = client.request(&Request::List).await.unwrap();
    assert!(matches!(reply, Reply::Items(i) if i.is_empty()));
}

#[tokio::test]
async fn connections_are_limited_but_recover() {
    let dir = TempDir::new().unwrap();
    start(dir.path()).await;
    let mut open = Vec::new();
    while let Some(c) = Client::connect(dir.path()).await.unwrap() {
        open.push(c);
        assert!(open.len() <= 64);
    }
    assert!(open.len() >= 63);
    open.clear();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(Client::connect(dir.path()).await.unwrap().is_some());
}

#[tokio::test]
async fn settings_can_be_read_and_a_limit_removed() {
    let dir = TempDir::new().unwrap();
    start(dir.path()).await;
    let mut client = Client::connect(dir.path()).await.unwrap().unwrap();
    let mut limit = async |rate_limit| {
        let change = Settings {
            rate_limit,
            ..Default::default()
        };
        client.request(&Request::Configure(change)).await.unwrap();
        match client.request(&Request::Settings).await.unwrap() {
            Reply::Settings(s) => {
                assert_eq!((s.max_active, s.max_segments), (Some(3), Some(4)));
                s.rate_limit
            }
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(limit(Some(5_000_000)).await, Some(5_000_000));
    assert_eq!(limit(None).await, Some(5_000_000));
    assert_eq!(limit(Some(0)).await, Some(0));
}
