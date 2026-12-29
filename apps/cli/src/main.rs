use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use download_core::{
    Control, Download, Engine, EngineConfig, Handle, NewDownload, OsSecretStore, Priority,
    Progress, Status, View, redact,
};

use tracing_subscriber::filter::LevelFilter;

type AnyError = Box<dyn std::error::Error>;

/// Download files reliably. Press Ctrl-C to pause a transfer.
#[derive(Parser)]
#[command(name = "dm", version)]
struct Cli {
    /// Where the download list is kept
    #[arg(long, env = "DM_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,
    /// Print diagnostics (-vv for more)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Download one or more URLs now
    Get {
        #[command(flatten)]
        new: New,
        #[command(flatten)]
        limits: Limits,
    },
    /// Put URLs in the queue without downloading them yet
    Add {
        #[command(flatten)]
        new: New,
    },
    /// Download everything in the queue
    Run {
        #[command(flatten)]
        limits: Limits,
    },
    /// Limit the speed of one download, now and when it is resumed
    Limit {
        id: String,
        /// Per second, such as 500K or 2.5M, or "none"
        rate: String,
    },
    /// Change the priority of a download
    Priority {
        id: String,
        #[arg(value_enum)]
        level: Level,
    },
    /// Continue a paused, failed or interrupted download
    Resume {
        /// ID, or the start of one
        id: String,
        #[command(flatten)]
        headers: Headers,
        #[command(flatten)]
        limits: Limits,
    },
    /// List downloads
    List,
    /// Show one download in detail
    Show { id: String },
    /// Cancel a download that is not running
    Cancel {
        id: String,
        /// Also delete the data downloaded so far
        #[arg(long)]
        delete_partial: bool,
    },
}

#[derive(clap::Args)]
struct New {
    #[arg(required = true)]
    urls: Vec<String>,
    /// Folder to save into
    #[arg(short, long, default_value = ".")]
    dir: PathBuf,
    /// File name to use instead of the server's (one URL only)
    #[arg(short = 'o', long)]
    name: Option<String>,
    /// Expected SHA-256; the download only completes if it matches (one URL only)
    #[arg(long)]
    sha256: Option<String>,
    #[arg(short, long, value_enum, default_value = "normal")]
    priority: Level,
    #[command(flatten)]
    headers: Headers,
}

#[derive(clap::Args)]
struct Limits {
    /// Downloads to run at once
    #[arg(short, long, default_value_t = EngineConfig::default().max_active)]
    jobs: usize,
    /// Downloads to run at once from the same host
    #[arg(long, default_value_t = EngineConfig::default().max_per_host)]
    per_host: usize,
    /// Connections per download, for large files on servers that support it
    #[arg(short, long, default_value_t = EngineConfig::default().max_segments)]
    segments: usize,
    /// Retries in a row after temporary failures
    #[arg(long, default_value_t = EngineConfig::default().max_retries)]
    retries: u32,
    /// Total speed limit per second, such as 500K or 2.5M
    #[arg(short, long, value_parser = parse_rate)]
    limit: Option<u64>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Level {
    Low,
    Normal,
    High,
}

impl From<Level> for Priority {
    fn from(l: Level) -> Self {
        match l {
            Level::Low => Priority::Low,
            Level::Normal => Priority::Normal,
            Level::High => Priority::High,
        }
    }
}

#[derive(clap::Args)]
struct Headers {
    /// Extra request header, "Name: value". Visible to other local users; see --header-file
    #[arg(short = 'H', long = "header")]
    header: Vec<String>,
    /// Read headers from a file, one per line
    #[arg(long)]
    header_file: Option<PathBuf>,
}

impl Headers {
    fn read(self) -> Result<Vec<(String, String)>, AnyError> {
        let mut lines = self.header;
        if let Some(path) = self.header_file {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            lines.extend(
                text.lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(Into::into),
            );
        }
        lines
            .iter()
            .map(|l| {
                let (k, v) = l
                    .split_once(':')
                    .ok_or("headers must look like \"Name: value\"")?;
                Ok((k.trim().to_string(), v.trim().to_string()))
            })
            .collect()
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => LevelFilter::OFF,
        1 => LevelFilter::INFO,
        _ => LevelFilter::DEBUG,
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(level)
        .init();
    let result = download_core::runtime()
        .map_err(AnyError::from)
        .and_then(|runtime| runtime.block_on(run(cli)));
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode, AnyError> {
    let data_dir = cli
        .data_dir
        .or_else(|| Some(dirs::data_local_dir()?.join("download-manager")))
        .ok_or("cannot find a data folder; pass --data-dir")?;
    let open_with = |config| Engine::open(&data_dir, config, OsSecretStore::default());
    let open = || open_with(EngineConfig::default());
    let open_limited = |l: Limits| {
        open_with(EngineConfig {
            max_active: l.jobs,
            max_per_host: l.per_host,
            max_retries: l.retries,
            rate_limit: l.limit,
            max_segments: l.segments,
            ..Default::default()
        })
    };
    match cli.command {
        Command::Get { new, limits } => {
            let mut signal = StopSignal::install()?;
            let new = new.read()?;
            let engine = open_limited(limits)?;
            let added = add(&engine, new).await?;
            if let [d] = &added[..] {
                return transfer(&engine, &d.id, vec![], &mut signal).await;
            }
            let mut started = Vec::new();
            for d in added {
                let handle = engine.start(&d.id, vec![]).await;
                started.push((d, handle));
            }
            transfer_all(started, &mut signal).await
        }
        Command::Add { new } => {
            let new = new.read()?;
            for d in add(&open()?, new).await? {
                println!("Queued {}  {}", &d.id[..8], d.filename);
                if let Some(n) = &d.notice {
                    eprintln!("note: {n}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Run { limits } => {
            let mut signal = StopSignal::install()?;
            let engine = open_limited(limits)?;
            let started = engine.start_queued().await?;
            if started.is_empty() {
                println!("The queue is empty");
                return Ok(ExitCode::SUCCESS);
            }
            transfer_all(started, &mut signal).await
        }
        Command::Limit { id, rate } => {
            let rate = match rate.as_str() {
                "none" => None,
                r => Some(parse_rate(r)?),
            };
            let d = open()?.set_rate_limit(&id, rate)?;
            println!("{}: {}", d.filename, limit_text(d.rate_limit));
            Ok(ExitCode::SUCCESS)
        }
        Command::Priority { id, level } => {
            let d = open()?.set_priority(&id, level.into())?;
            println!("{} now has {} priority", d.filename, d.priority.as_str());
            Ok(ExitCode::SUCCESS)
        }
        Command::Resume {
            id,
            headers,
            limits,
        } => {
            let mut signal = StopSignal::install()?;
            let headers = headers.read()?;
            let engine = open_limited(limits)?;
            let id = engine.find(&id)?.id;
            transfer(&engine, &id, headers, &mut signal).await
        }
        Command::List => {
            if let Some(view) = View::open(&data_dir)? {
                for d in view.list()? {
                    println!(
                        "{}  {:<11}  {:>21}  {}",
                        &d.id[..8],
                        d.status.as_str(),
                        amount(d.committed_len, d.expected_len),
                        d.filename
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Show { id } => {
            let d = view(&data_dir, &id)?;
            println!("ID:       {}", d.id);
            println!("Status:   {}", d.status.as_str());
            println!("URL:      {}", redact(&d.url));
            println!("File:     {}", d.path().display());
            println!("Progress: {}", amount(d.committed_len, d.expected_len));
            println!("Priority: {}", d.priority.as_str());
            println!("Speed:    {}", limit_text(d.rate_limit));
            println!(
                "Checksum: {}",
                match (&d.sha256, d.status) {
                    (Some(_), Status::Completed) => "verified",
                    (Some(_), _) => "will be checked",
                    (None, _) => "not verified (none given)",
                }
            );
            if let Some(n) = &d.notice {
                println!("Note:     {n}");
            }
            if let Some(e) = &d.error {
                println!("Error:    {e}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Cancel { id, delete_partial } => {
            let d = open()?.cancel(&id, delete_partial).await?;
            println!("Cancelled {}", d.filename);
            if d.part_path().exists() {
                println!("Partial data kept at {}", d.part_path().display());
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

impl New {
    fn read(self) -> Result<Vec<NewDownload>, AnyError> {
        if self.urls.len() > 1 && (self.name.is_some() || self.sha256.is_some()) {
            return Err("--name and --sha256 only work with a single URL".into());
        }
        let headers = self.headers.read()?;
        Ok(self
            .urls
            .into_iter()
            .map(|url| NewDownload {
                url,
                dest_dir: self.dir.clone(),
                filename: self.name.clone(),
                sha256: self.sha256.clone(),
                headers: headers.clone(),
                priority: self.priority.into(),
            })
            .collect())
    }
}

async fn add(engine: &Engine, new: Vec<NewDownload>) -> Result<Vec<Download>, AnyError> {
    let mut added = Vec::new();
    for n in new {
        let url = redact(&n.url);
        let d = engine.add(n).await.map_err(|e| {
            let before = match added.len() {
                0 => String::new(),
                n => format!(" ({n} before it stay queued)"),
            };
            format!("{url}: {e}{before}")
        })?;
        added.push(d);
    }
    Ok(added)
}

fn view(data_dir: &Path, id: &str) -> Result<Download, AnyError> {
    match View::open(data_dir)? {
        Some(v) => Ok(v.find(id)?),
        None => Err(download_core::Error::NotFound(id.into()).into()),
    }
}

async fn transfer(
    engine: &Engine,
    id: &str,
    headers: Vec<(String, String)>,
    signal: &mut StopSignal,
) -> Result<ExitCode, AnyError> {
    let mut handle = engine.start(id, headers).await?;
    let result = watch(&mut handle, signal).await;
    let short = &id[..8];
    let d = match result {
        Ok(d) => d,
        Err(e) => {
            let kept = engine.find(id)?.committed_len;
            eprintln!("error: {e}");
            eprintln!("{} kept. Retry with: dm resume {short}", size(kept));
            return Ok(ExitCode::FAILURE);
        }
    };
    if let Some(n) = &d.notice {
        eprintln!("note: {n}");
    }
    if d.status == Status::Completed {
        println!("{}", saved(&d));
        Ok(ExitCode::SUCCESS)
    } else {
        println!(
            "Paused at {}. Continue with: dm resume {short}",
            size(d.committed_len)
        );
        Ok(ExitCode::from(130))
    }
}

fn saved(d: &Download) -> String {
    let check = if d.sha256.is_some() {
        ", checksum verified"
    } else {
        ""
    };
    format!(
        "Saved {} ({}{check})",
        d.path().display(),
        size(d.committed_len)
    )
}

/// Run many downloads, printing each as it ends. Ctrl-C leaves the rest in the queue.
async fn transfer_all(
    started: Vec<(Download, download_core::Result<Handle>)>,
    signal: &mut StopSignal,
) -> Result<ExitCode, AnyError> {
    let total = started.len();
    let mut controls: Vec<Control> = Vec::new();
    let mut progress = Vec::new();
    let mut tasks = tokio::task::JoinSet::new();
    let (mut done, mut failed, mut stopped) = (0, 0, 0);
    for (d, handle) in started {
        match handle {
            Ok(mut h) => {
                controls.push(h.control());
                progress.push(h.progress());
                tasks.spawn(async move { (d, h.wait().await) });
            }
            Err(e) => {
                failed += 1;
                eprintln!("error: {}  {}: {e}", &d.id[..8], d.filename);
            }
        }
    }

    let tty = std::io::stderr().is_terminal();
    let clear = || {
        if tty {
            eprint!("\r\x1b[K");
        }
    };
    let received = |p: &[tokio::sync::watch::Receiver<Progress>]| -> u64 {
        p.iter().map(|p| p.borrow().downloaded).sum()
    };
    let mut last = received(&progress);
    let mut speed = 0.0;
    let period = Duration::from_millis(500);
    let mut tick = tokio::time::interval(period);
    let mut stopping = false;
    loop {
        tokio::select! {
            next = tasks.join_next() => {
                let Some(next) = next else { break };
                let (d, result) = next?;
                clear();
                match result {
                    Ok(d) if d.status == Status::Completed => {
                        done += 1;
                        println!("{}", saved(&d));
                        if let Some(n) = &d.notice {
                            eprintln!("note: {}: {n}", d.filename);
                        }
                    }
                    Ok(_) => stopped += 1,
                    Err(e) => {
                        failed += 1;
                        eprintln!("error: {}  {}: {e}", &d.id[..8], d.filename);
                    }
                }
            }
            _ = signal.received(), if !stopping => {
                stopping = true;
                controls.iter().for_each(Control::requeue);
            }
            _ = tick.tick(), if tty => {
                let now = received(&progress);
                let rate = now.saturating_sub(last) as f64 / period.as_secs_f64();
                speed = speed * 0.7 + rate * 0.3;
                last = now;
                let count = |s| progress.iter().filter(|p| p.borrow().status == s).count();
                eprint!(
                    "\r\x1b[K{done}/{total} done  {} active  {} waiting  {} retrying  {}/s",
                    count(Status::Downloading) + count(Status::Verifying),
                    count(Status::Queued),
                    count(Status::Retrying),
                    size(speed as u64)
                );
                let _ = std::io::stderr().flush();
            }
        }
    }
    println!("{done} saved, {failed} failed, {stopped} still queued");
    if stopped > 0 {
        println!("Continue with: dm run");
    }
    if failed > 0 {
        println!("Retry failed ones with: dm resume <id>");
    }
    Ok(match (failed, stopped) {
        (0, 0) => ExitCode::SUCCESS,
        (0, _) => ExitCode::from(130),
        _ => ExitCode::FAILURE,
    })
}

/// Show progress until the download ends, turning Ctrl-C into a pause.
async fn watch(handle: &mut Handle, signal: &mut StopSignal) -> download_core::Result<Download> {
    let progress = handle.progress();
    let tty = std::io::stderr().is_terminal();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let start = Instant::now();
    let mut first = None;
    let mut stopping = false;
    loop {
        tokio::select! {
            result = handle.wait() => {
                if tty {
                    eprint!("\r\x1b[K");
                }
                return result;
            }
            _ = signal.received(), if !stopping => {
                stopping = true;
                handle.control().pause();
            }
            _ = tick.tick(), if tty => {
                let p = progress.borrow().clone();
                let base = *first.get_or_insert(p.downloaded);
                let speed = p.downloaded.saturating_sub(base) as f64
                    / start.elapsed().as_secs_f64().max(0.001);
                draw(&p, speed);
            }
        }
    }
}

fn draw(p: &Progress, speed: f64) {
    if let (Some(at), Some(error)) = (p.retry_at, &p.error) {
        let wait = at.saturating_duration_since(Instant::now()).as_secs();
        let error: String = error.chars().take(50).collect();
        eprint!("\r\x1b[Kretrying in {wait}s: {error}");
        let _ = std::io::stderr().flush();
        return;
    }
    let percent = match p.total {
        Some(t) if t > 0 => format!("{:>3}%  ", p.downloaded * 100 / t),
        _ => String::new(),
    };
    let eta = match p.total {
        Some(t) if speed > 0.0 && p.status == Status::Downloading => {
            let s = (t.saturating_sub(p.downloaded) as f64 / speed) as u64;
            format!("  {}:{:02} left", s / 60, s % 60)
        }
        _ => String::new(),
    };
    // Kept short: a wrapped line cannot be redrawn in place.
    let name: String = p.filename.chars().take(24).collect();
    eprint!(
        "\r\x1b[K{name}  {percent}{}  {}/s{eta}",
        amount(p.downloaded, p.total),
        size(speed as u64)
    );
    let _ = std::io::stderr().flush();
}

/// Ctrl-C, or SIGTERM on Unix.
///
/// Created before any work starts. From then on a signal is remembered until
/// `received` is called, instead of killing the process or getting lost.
struct StopSignal {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

impl StopSignal {
    #[cfg(unix)]
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(StopSignal {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    #[cfg(windows)]
    fn install() -> std::io::Result<Self> {
        Ok(StopSignal {
            interrupt: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn received(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(windows)]
        self.interrupt.recv().await;
    }
}

fn limit_text(rate: Option<u64>) -> String {
    rate.map_or("no limit".into(), |r| format!("at most {}/s", size(r)))
}

/// Decimal units, the same as in the output.
fn parse_rate(text: &str) -> Result<u64, String> {
    let split = text
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    let (number, unit) = text.split_at(split);
    let factor = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => 1.0,
        "K" | "KB" => 1e3,
        "M" | "MB" => 1e6,
        "G" | "GB" => 1e9,
        _ => return Err(format!("unknown unit '{unit}'; use K, M or G")),
    };
    match number.parse::<f64>() {
        Ok(n) if n.is_finite() && n * factor >= 1.0 => Ok((n * factor) as u64),
        _ => Err("expected a speed such as 500K or 2.5M".into()),
    }
}

fn amount(done: u64, total: Option<u64>) -> String {
    match total {
        Some(t) => format!("{} / {}", size(done), size(t)),
        None => format!("{} / ?", size(done)),
    }
}

fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1000.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1000.0;
    }
    format!("{n:.1} TB")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates() {
        for (text, want) in [
            ("500K", 500_000),
            ("2.5M", 2_500_000),
            ("1gb", 1_000_000_000),
            ("9", 9),
        ] {
            assert_eq!(parse_rate(text), Ok(want), "{text}");
        }
        for text in ["", "0", "-1M", "fast", "5X", "NaN", "inf", "K", "0.1"] {
            assert!(parse_rate(text).is_err(), "{text}");
        }
    }
}
