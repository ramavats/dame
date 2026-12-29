//! Measures the engine's speed, and its memory use against fixed budgets.
//!
//! The server, the engine and the baseline client each run in their own process,
//! so that memory and CPU figures cover only the part being measured.

use std::error::Error;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use download_core::{Engine, EngineConfig, MemorySecretStore, NewDownload, Status};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const MB: u64 = 1_000_000;
const IDLE_BUDGET_MB: f64 = 15.0;
const ACTIVE_BUDGET_MB: f64 = 40.0;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["serve"] => serve().map(|()| true),
        ["idle", dir] => idle(dir.as_ref()).map(|()| true),
        ["baseline", dir, url] => baseline(dir.as_ref(), url).map(|()| true),
        ["engine", dir, segments, ref urls @ ..] => {
            engine(dir.as_ref(), segments, urls).map(|()| true)
        }
        [] => suite(1000),
        [mb] if mb.parse::<u64>().is_ok() => suite(mb.parse().unwrap_or(1000)),
        _ => Err("usage: benchmarks [size of the large file in MB]".into()),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Run everything. Returns false if a memory budget was exceeded.
fn suite(size: u64) -> Result<bool> {
    if cfg!(debug_assertions) {
        return Err("build with --release; debug figures mean nothing".into());
    }
    let mut server = Server::start()?;
    let host = server.host.clone();
    let url = |mb: u64, rate_mb: u64, n: u64| format!("http://{host}/{}/{rate_mb}/{n}", mb * MB);

    println!(
        "{} {}, {} CPUs, large file {size} MB\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism()?
    );
    println!(
        "{:<34}{:>8}{:>10}{:>8}{:>11}",
        "", "seconds", "MB/s", "CPU s", "peak MB"
    );
    let mut ok = true;
    let mut case = |name: &str, total: u64, budget: Option<f64>, args: &[String]| -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut full = vec![args[0].clone(), path(dir.path())?];
        full.extend_from_slice(&args[1..]);
        let m = Measured::run(&full)?;
        let speed = match total {
            0 => "-".into(),
            t => format!("{:.0}", t as f64 / m.seconds),
        };
        let over = matches!((m.peak_mb, budget), (Some(p), Some(b)) if p > b);
        ok &= !over;
        println!(
            "{name:<34}{:>8.2}{speed:>10}{:>8}{:>11}{}",
            m.seconds,
            show(m.cpu),
            show(m.peak_mb),
            if over { "  OVER BUDGET" } else { "" }
        );
        Ok(())
    };
    let engine = |segments: u32, urls: Vec<String>| {
        let mut args = vec!["engine".to_string(), segments.to_string()];
        args.extend(urls);
        args
    };
    let active = Some(ACTIVE_BUDGET_MB);

    case("idle engine", 0, Some(IDLE_BUDGET_MB), &["idle".into()])?;
    let baseline = ["baseline".into(), url(size, 0, 0)];
    case("baseline client", size, None, &baseline)?;
    case(
        "one file, 1 connection",
        size,
        active,
        &engine(1, vec![url(size, 0, 0)]),
    )?;
    case(
        "one file, 4 connections",
        size,
        active,
        &engine(4, vec![url(size, 0, 0)]),
    )?;
    let five = (0..5).map(|n| url(size / 5, 0, n)).collect();
    case(
        "five files, 3 at once",
        size / 5 * 5,
        active,
        &engine(4, five),
    )?;
    let queue = (0..100).map(|n| url(1, 0, n)).collect();
    case("queue of 100 files of 1 MB", 100, active, &engine(4, queue))?;
    let slow = || vec![url(100, 25, 0)];
    case("25 MB/s per connection, 1", 100, active, &engine(1, slow()))?;
    case("25 MB/s per connection, 4", 100, active, &engine(4, slow()))?;
    server.child.kill()?;

    println!("\nBudgets: idle {IDLE_BUDGET_MB} MB, active {ACTIVE_BUDGET_MB} MB.");
    Ok(ok)
}

fn path(p: &Path) -> Result<String> {
    Ok(p.to_str().ok_or("path is not Unicode")?.into())
}

fn show(value: Option<f64>) -> String {
    value.map_or("n/a".into(), |v| format!("{v:.1}"))
}

struct Measured {
    seconds: f64,
    cpu: Option<f64>,
    peak_mb: Option<f64>,
}

impl Measured {
    /// Children print their own figures, since those are gone once they exit.
    fn run(args: &[String]) -> Result<Self> {
        let out = Command::new(std::env::current_exe()?)
            .args(args)
            .stderr(Stdio::inherit())
            .output()?;
        if !out.status.success() {
            return Err(format!("'{}' failed", args[0]).into());
        }
        let text = String::from_utf8(out.stdout)?;
        let mut figures = text.split_whitespace().map(|v| v.parse::<f64>().ok());
        Ok(Measured {
            seconds: figures.next().flatten().ok_or("no figures")?,
            cpu: figures.next().flatten(),
            peak_mb: figures.next().flatten(),
        })
    }

    fn report(start: Instant) {
        let seconds = start.elapsed().as_secs_f64();
        let text = |v: Option<f64>| v.map_or("n/a".into(), |v| v.to_string());
        println!("{seconds} {} {}", text(cpu_seconds()), text(peak_mb()));
    }
}

/// Linux only; other systems show n/a.
fn peak_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?;
    let kib: f64 = line.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kib * 1024.0 / MB as f64)
}

fn cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the program name, which may itself contain spaces.
    let fields: Vec<_> = stat.rsplit_once(") ")?.1.split(' ').collect();
    let ticks: f64 = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    Some(ticks / 100.0)
}

fn idle(dir: &Path) -> Result<()> {
    download_core::runtime()?.block_on(async {
        let engine = Engine::open(dir, EngineConfig::default(), MemorySecretStore::default())?;
        let start = Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        Measured::report(start);
        drop(engine);
        Ok(())
    })
}

fn engine(dir: &Path, segments: &str, urls: &[&str]) -> Result<()> {
    let config = EngineConfig {
        max_segments: segments.parse()?,
        max_per_host: EngineConfig::default().max_active,
        ..Default::default()
    };
    download_core::runtime()?.block_on(async {
        let engine = Engine::open(&dir.join("state"), config, MemorySecretStore::default())?;
        let start = Instant::now();
        for url in urls {
            engine
                .add(NewDownload {
                    url: url.to_string(),
                    dest_dir: dir.into(),
                    ..Default::default()
                })
                .await?;
        }
        for (_, handle) in engine.start_queued().await? {
            let d = handle?.wait().await?;
            if d.status != Status::Completed || d.notice.is_some() {
                return Err(format!("unexpected result: {d:?}").into());
            }
        }
        Measured::report(start);
        Ok(())
    })
}

/// The least a client can do: one stream to one file, flushed at the end.
fn baseline(dir: &Path, url: &str) -> Result<()> {
    let start = Instant::now();
    let rest = url.strip_prefix("http://").ok_or("bad URL")?;
    let (host, path) = rest.split_once('/').ok_or("bad URL")?;
    let mut stream = TcpStream::connect(host)?;
    write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while reader.read_line(&mut line)? > 2 {
        line.clear();
    }
    let mut file = File::create(dir.join("file"))?;
    let mut buf = vec![0; 256 * 1024];
    loop {
        match reader.read(&mut buf)? {
            0 => break,
            n => file.write_all(&buf[..n])?,
        }
    }
    file.sync_data()?;
    Measured::report(start);
    Ok(())
}

struct Server {
    child: Child,
    host: String,
}

impl Server {
    fn start() -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("serve")
            .stdout(Stdio::piped())
            .spawn()?;
        let mut host = String::new();
        BufReader::new(child.stdout.take().ok_or("no output")?).read_line(&mut host)?;
        Ok(Server {
            child,
            host: host.trim().into(),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Serves `/<bytes>/<MB per second per connection, 0 for unlimited>/<any name>`.
fn serve() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    println!("{}", listener.local_addr()?);
    for stream in listener.incoming().flatten() {
        // An error only means that the client hung up.
        std::thread::spawn(move || answer(stream).ok());
    }
    Ok(())
}

fn answer(mut stream: TcpStream) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut offset = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? <= 2 {
            break;
        }
        let line = line.trim().to_ascii_lowercase();
        if let Some(range) = line.strip_prefix("range: bytes=") {
            offset = range.trim_end_matches('-').parse()?;
        }
    }
    let mut parts = first.split(['/', ' ']).skip(2);
    let mut number = || -> Result<u64> { Ok(parts.next().ok_or("bad path")?.parse()?) };
    let (len, rate) = (number()?, number()? * MB);
    let mut left: u64 = len - offset;
    let status = match offset {
        0 => "200 OK".into(),
        n => format!(
            "206 Partial Content\r\nContent-Range: bytes {n}-{}/{len}",
            len - 1
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nETag: \"x\"\r\nContent-Length: {left}\r\nConnection: close\r\n\r\n"
    )?;
    let block = vec![0x5a; 256 * 1024];
    let (start, mut sent) = (Instant::now(), 0);
    while left > 0 {
        let n = left.min(block.len() as u64);
        stream.write_all(&block[..n as usize])?;
        left -= n;
        sent += n;
        if rate > 0 {
            let due = Duration::from_secs_f64(sent as f64 / rate as f64);
            std::thread::sleep(due.saturating_sub(start.elapsed()));
        }
    }
    Ok(())
}
