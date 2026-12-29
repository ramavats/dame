//! A small HTTP/1.1 server whose responses can be made to misbehave.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct Request {
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Start of a `Range: bytes=N-` header.
    pub fn range_start(&self) -> Option<usize> {
        self.header("range")?
            .strip_prefix("bytes=")?
            .strip_suffix('-')?
            .parse()
            .ok()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub chunked: bool,
    /// Drop the connection after this many body bytes.
    pub cut_after: Option<usize>,
    /// Stop sending, but stay connected, after this many body bytes.
    pub stall_after: Option<usize>,
    /// Pause between 16 KiB pieces.
    pub delay: Option<Duration>,
    /// Send no Content-Length.
    pub no_length: bool,
}

impl Reply {
    pub fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Reply {
            status,
            body: body.into(),
            ..Default::default()
        }
    }

    pub fn with(mut self, name: &str, value: impl ToString) -> Self {
        self.headers.push((name.into(), value.to_string()));
        self
    }

    /// Behave like a correct file server with an ETag.
    pub fn file(req: &Request, data: &[u8], etag: &str) -> Self {
        let matches = req.header("if-range").is_none_or(|v| v == etag);
        match req.range_start() {
            Some(n) if matches && n < data.len() => Reply::new(206, &data[n..]).with(
                "Content-Range",
                format!("bytes {n}-{}/{}", data.len() - 1, data.len()),
            ),
            Some(_) if matches => Reply::new(416, ""),
            _ => Reply::new(200, data),
        }
        .with("ETag", etag)
        .with("Accept-Ranges", "bytes")
    }
}

type Handler = dyn Fn(&Request, usize) -> Reply + Send + Sync;

pub struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    /// `handler` receives each request and its index.
    pub async fn start(handler: impl Fn(&Request, usize) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let log = requests.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, handler.clone(), log.clone()));
            }
        });
        TestServer {
            addr,
            requests,
            task,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    stream: TcpStream,
    handler: Arc<Handler>,
    log: Arc<Mutex<Vec<Request>>>,
) -> Option<()> {
    let (read, mut out) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let path = lines
        .next_line()
        .await
        .ok()??
        .split(' ')
        .nth(1)?
        .to_string();
    let mut headers = Vec::new();
    while let Some(line) = lines.next_line().await.ok()?.filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(':')?;
        headers.push((k.to_string(), v.trim().to_string()));
    }
    let req = Request { path, headers };
    let index = {
        let mut log = log.lock().unwrap();
        log.push(req.clone());
        log.len() - 1
    };
    let reply = handler(&req, index);

    let mut head = format!("HTTP/1.1 {} Test\r\nConnection: close\r\n", reply.status);
    if reply.chunked {
        head += "Transfer-Encoding: chunked\r\n";
    } else if !reply.no_length {
        head += &format!("Content-Length: {}\r\n", reply.body.len());
    }
    for (k, v) in &reply.headers {
        head += &format!("{k}: {v}\r\n");
    }
    out.write_all((head + "\r\n").as_bytes()).await.ok()?;

    let limit = reply.cut_after.or(reply.stall_after);
    let body = &reply.body[..limit.unwrap_or(reply.body.len()).min(reply.body.len())];
    for piece in body.chunks(16 * 1024) {
        if reply.chunked {
            out.write_all(format!("{:x}\r\n", piece.len()).as_bytes())
                .await
                .ok()?;
        }
        out.write_all(piece).await.ok()?;
        if reply.chunked {
            out.write_all(b"\r\n").await.ok()?;
        }
        if let Some(d) = reply.delay {
            tokio::time::sleep(d).await;
        }
    }
    if reply.stall_after.is_some() {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    if reply.chunked && reply.cut_after.is_none() {
        out.write_all(b"0\r\n\r\n").await.ok()?;
    }
    out.shutdown().await.ok()
}
