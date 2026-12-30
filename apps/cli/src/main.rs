use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use dame_core::{Engine, EngineConfig, NewDownload, OsSecretStore, Priority, Status, View, redact};
use dame_worker::{Client, Item, LOG_FILE, Link, Reply, Request, Settings};

use tracing_subscriber::filter::LevelFilter;

type AnyError = Box<dyn std::error::Error>;

/// Download files reliably, in the background if you like.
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
    /// Download one or more URLs and show the progress. Ctrl-C pauses
    Get {
        #[command(flatten)]
        new: New,
        #[command(flatten)]
        limits: Limits,
    },
    /// Download URLs in the background. You can close the terminal
    Add {
        #[command(flatten)]
        new: New,
        /// Don't download yet; start later with `dm resume`
        #[arg(long)]
        paused: bool,
    },
    /// Download everything in the queue and show the progress. Ctrl-C stops it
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
    /// Pause a download
    Pause {
        /// ID, or the start of one
        #[arg(required_unless_present = "all")]
        id: Option<String>,
        /// Pause everything that is downloading or in the queue
        #[arg(long, conflicts_with = "id")]
        all: bool,
    },
    /// Continue a paused, failed or interrupted download
    Resume {
        /// ID, or the start of one
        id: String,
        /// Continue in the background instead of showing the progress
        #[arg(short, long)]
        background: bool,
        /// Use this link from now on, if the old one has expired. It must lead to the same file
        #[arg(long)]
        url: Option<String>,
        /// Drop the data downloaded so far, for a link to a different file
        #[arg(long, requires = "url")]
        start_over: bool,
        #[command(flatten)]
        headers: Headers,
        #[command(flatten)]
        limits: Limits,
    },
    /// List downloads
    List,
    /// Show one download in detail
    Show { id: String },
    /// Cancel a download
    Cancel {
        id: String,
        /// Also delete the data downloaded so far
        #[arg(long)]
        delete_partial: bool,
    },
    /// Take downloads off the list. Finished files are not deleted
    Remove {
        /// Completed or cancelled ones; partial data of cancelled ones is deleted
        #[arg(required_unless_present = "finished")]
        ids: Vec<String>,
        /// Remove everything that is completed
        #[arg(long, conflicts_with = "ids")]
        finished: bool,
    },
    /// Show whether downloads are running in the background
    Status,
    /// Stop all downloads and the background worker. `dm run` continues them
    Stop,
    /// Used by dm itself: the background worker
    #[command(hide = true)]
    Worker {
        /// Seconds to stay around when there is nothing to do
        #[arg(long, env = "DM_WORKER_IDLE", default_value_t = 10.0)]
        idle: f64,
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

/// These apply to everything the background worker does, until it ends.
#[derive(clap::Args)]
struct Limits {
    /// Downloads to run at once [default: 3]
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Downloads to run at once from the same host [default: 2]
    #[arg(long)]
    per_host: Option<usize>,
    /// Connections per download, for large files on servers that support it [default: 4]
    #[arg(short, long)]
    segments: Option<usize>,
    /// Retries in a row after temporary failures [default: 5]
    #[arg(long)]
    retries: Option<u32>,
    /// Total speed limit per second, such as 500K or 2.5M, or "none"
    #[arg(short, long, value_parser = parse_total_rate)]
    limit: Option<u64>,
}

impl From<Limits> for Settings {
    fn from(l: Limits) -> Self {
        Settings {
            max_active: l.jobs,
            max_per_host: l.per_host,
            max_segments: l.segments,
            max_retries: l.retries,
            rate_limit: l.limit,
        }
    }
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
    // The worker sets up its own, which goes to a file.
    if !matches!(cli.command, Command::Worker { .. }) {
        let level = match cli.verbose {
            0 => LevelFilter::OFF,
            1 => LevelFilter::INFO,
            _ => LevelFilter::DEBUG,
        };
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_max_level(level)
            .init();
    }
    let result = dame_core::runtime()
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
        .or_else(|| Some(dirs::data_local_dir()?.join("dame")))
        .ok_or("cannot find a data folder; pass --data-dir")?;
    // The worker runs in another folder, so it needs the full path.
    let data_dir = std::path::absolute(data_dir)?;
    let link = || Link::open(&data_dir, || open_engine(&data_dir));
    match cli.command {
        Command::Get { new, limits } => {
            let mut signal = StopSignal::install()?;
            let new = new.read(false)?;
            let mut worker = start_worker(&data_dir, limits.into()).await?;
            let added = add(&mut worker, new).await?;
            match &added[..] {
                [item] => follow_one(&mut worker, &item.id, &mut signal).await,
                _ => {
                    let ids = added.into_iter().map(|i| i.id).collect();
                    follow_all(worker, ids, &mut signal).await
                }
            }
        }
        Command::Add { new, paused } => {
            let new = new.read(paused)?;
            let added = if paused {
                add(&mut link().await?, new).await?
            } else {
                add(
                    &mut start_worker(&data_dir, Settings::default()).await?,
                    new,
                )
                .await?
            };
            for i in &added {
                println!("Added {}  {}", &i.id[..8], i.filename);
                if let Some(n) = &i.notice {
                    eprintln!("note: {n}");
                }
            }
            if paused {
                println!("Start with: dm resume <id>");
            } else {
                println!("Downloading in the background. See progress with: dm list");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Run { limits } => {
            let mut signal = StopSignal::install()?;
            let mut worker = start_worker(&data_dir, limits.into()).await?;
            let ids = items(worker.request(&Request::StartQueued).await?)?;
            if ids.is_empty() {
                println!("The queue is empty");
                return Ok(ExitCode::SUCCESS);
            }
            let ids = ids.into_iter().map(|i| i.id).collect();
            follow_all(worker, ids, &mut signal).await
        }
        Command::Limit { id, rate } => {
            let rate = match rate.as_str() {
                "none" => None,
                r => Some(parse_rate(r)?),
            };
            let i = item(
                link()
                    .await?
                    .request(Request::SetRateLimit { id, rate })
                    .await?,
            )?;
            println!("{}: {}", i.filename, limit_text(i.rate_limit));
            Ok(ExitCode::SUCCESS)
        }
        Command::Priority { id, level } => {
            let priority = level.into();
            let i = item(
                link()
                    .await?
                    .request(Request::SetPriority { id, priority })
                    .await?,
            )?;
            println!("{} now has {} priority", i.filename, i.priority.as_str());
            Ok(ExitCode::SUCCESS)
        }
        Command::Pause { id, .. } => {
            let mut link = link().await?;
            let paused = match id {
                Some(id) => vec![item(link.request(Request::Pause { id }).await?)?],
                None => items(link.request(Request::PauseAll).await?)?,
            };
            if paused.is_empty() {
                println!("Nothing to pause");
            }
            for i in paused {
                let short = &i.id[..8];
                match i.status {
                    Status::Paused => {
                        println!("Paused {short}  {} at {}", i.filename, size(i.downloaded))
                    }
                    s => return Err(format!("{short} is {}, not running", s.as_str()).into()),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Resume {
            id,
            background,
            url,
            start_over,
            headers,
            limits,
        } => {
            let mut signal = StopSignal::install()?;
            let mut headers = headers.read()?;
            // Before a worker is started for nothing.
            let id = find(&data_dir, &id).await?.id;
            let mut worker = start_worker(&data_dir, limits.into()).await?;
            if let Some(url) = url {
                let i = item(worker.request(&Request::Find { id: id.clone() }).await?)?;
                if i.running {
                    let short = &id[..8];
                    return Err(format!("{short} is running; pause it to change its link").into());
                }
                let request = Request::SetUrl {
                    id: id.clone(),
                    url,
                    // Stored along with the link, so not needed again below.
                    headers: std::mem::take(&mut headers),
                    start_over,
                };
                let i = item(worker.request(&request).await?)?;
                if let Some(n) = &i.notice {
                    eprintln!("note: {n}");
                }
            }
            let i = item(worker.request(&Request::Start { id, headers }).await?)?;
            if background {
                println!("Continuing {}  {}", &i.id[..8], i.filename);
                return Ok(ExitCode::SUCCESS);
            }
            follow_one(&mut worker, &i.id, &mut signal).await
        }
        Command::List => {
            for i in list(&data_dir).await? {
                let speed = match i.running && i.status == Status::Downloading {
                    true => format!("{}/s", size(i.speed)),
                    false => String::new(),
                };
                // Nobody saw it happen in the background.
                let error = match (i.status, &i.error) {
                    (Status::Failed, Some(e)) => format!("  ({e})"),
                    _ => String::new(),
                };
                println!(
                    "{}  {:<11}  {:>21}  {:>4}  {:>10}  {}{error}",
                    &i.id[..8],
                    i.status.as_str(),
                    amount(i.downloaded, i.total),
                    percent(&i).map_or(String::new(), |p| format!("{p}%")),
                    speed,
                    i.filename
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Remove { mut ids, finished } => {
            let mut link = link().await?;
            if finished {
                let mut all = items(link.request(Request::List).await?)?;
                all.retain(|i| i.status == Status::Completed);
                ids = all.into_iter().map(|i| i.id).collect();
            }
            let removed = items(link.request(Request::Remove { ids }).await?)?;
            match &removed[..] {
                [] => println!("Nothing to remove"),
                [i] => println!("Removed {} from the list", i.filename),
                all => println!("Removed {} downloads from the list", all.len()),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Status => {
            match Client::connect(&data_dir).await? {
                None => println!("Nothing is running in the background"),
                Some(mut worker) => {
                    println!("The worker is running (process {})", worker.about().pid);
                    let all = items(worker.request(&Request::List).await?)?;
                    let count = |f: &dyn Fn(&Item) -> bool| all.iter().filter(|i| f(i)).count();
                    println!(
                        "{} active, {} waiting, {}/s",
                        count(&|i| i.running && i.status.is_active()),
                        count(&|i| i.running && !i.status.is_active()),
                        size(all.iter().map(|i| i.speed).sum())
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Stop => {
            match Client::connect(&data_dir).await? {
                None => println!("Nothing is running in the background"),
                Some(worker) => {
                    worker.stop().await?;
                    println!("Stopped. Continue with: dm run");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Worker { idle } => {
            let idle = Duration::try_from_secs_f64(idle)?;
            Ok(run_worker(&data_dir, idle).await)
        }
        Command::Show { id } => {
            let mut connections = Vec::new();
            let i = match Client::connect(&data_dir).await? {
                Some(mut worker) => match worker.request(&Request::Inspect { id }).await? {
                    Reply::Details(d) => {
                        connections = d.connections;
                        d.item
                    }
                    _ => return Err(UNEXPECTED.into()),
                },
                None => find(&data_dir, &id).await?,
            };
            println!("ID:       {}", i.id);
            println!("Status:   {}", i.status.as_str());
            println!("URL:      {}", redact(&i.url));
            println!("File:     {}", i.path.display());
            println!("Progress: {}", amount(i.downloaded, i.total));
            let speeds: Vec<_> = connections.iter().filter(|c| c.open).collect();
            if !speeds.is_empty() {
                let each: Vec<_> = speeds
                    .iter()
                    .map(|c| format!("{}/s", size(c.speed)))
                    .collect();
                println!("Now:      {}/s ({})", size(i.speed), each.join(" + "));
            }
            println!("Priority: {}", i.priority.as_str());
            println!("Limit:    {}", limit_text(i.rate_limit));
            println!(
                "Checksum: {}",
                match (i.has_checksum, i.status) {
                    (true, Status::Completed) => "verified",
                    (true, _) => "will be checked",
                    (false, _) => "not verified (none given)",
                }
            );
            if let Some(n) = &i.notice {
                println!("Note:     {n}");
            }
            if let Some(e) = &i.error {
                println!("Error:    {e}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Cancel { id, delete_partial } => {
            let request = Request::Cancel { id, delete_partial };
            let i = item(link().await?.request(request).await?)?;
            println!("Cancelled {}", i.filename);
            if i.part_path.exists() {
                println!("Partial data kept at {}", i.part_path.display());
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn open_engine(data_dir: &Path) -> dame_core::Result<Engine> {
    Engine::open(data_dir, EngineConfig::default(), OsSecretStore::default())
}

/// The background process. Nobody sees its output, so problems go to a file.
async fn run_worker(data_dir: &Path, idle: Duration) -> ExitCode {
    dame_worker::detach();
    // Opened first: a second worker must not touch the log of the one that is running.
    let start = Instant::now();
    let engine = loop {
        match open_engine(data_dir) {
            Err(dame_core::Error::AlreadyRunning(_)) => {
                // Either another worker was faster, or an old one is still ending.
                if matches!(Client::connect(data_dir).await, Ok(Some(_))) {
                    return ExitCode::SUCCESS;
                }
                if start.elapsed() > Duration::from_secs(10) {
                    return ExitCode::FAILURE;
                }
            }
            other => break other,
        }
    };
    if let Ok(log) = std::fs::File::create(data_dir.join(LOG_FILE)) {
        tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(log))
            .with_ansi(false)
            .with_max_level(LevelFilter::INFO)
            .init();
    }
    let result = async {
        let mut signal = StopSignal::install()?;
        dame_worker::serve(
            data_dir,
            engine?,
            idle,
            async move { signal.received().await },
        )
        .await?;
        Ok::<_, AnyError>(())
    };
    match result.await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Connect to the background worker, starting it if necessary.
async fn start_worker(data_dir: &Path, settings: Settings) -> Result<Client, AnyError> {
    let mut worker = Client::connect_or_spawn(data_dir, &std::env::current_exe()?).await?;
    if settings != Settings::default() {
        worker.request(&Request::Configure(settings)).await?;
    }
    Ok(worker)
}

/// Works without a worker, and doesn't start one.
async fn list(data_dir: &Path) -> Result<Vec<Item>, AnyError> {
    if let Some(mut worker) = Client::connect(data_dir).await? {
        return items(worker.request(&Request::List).await?);
    }
    Ok(match View::open(data_dir)? {
        Some(v) => v.list()?.into_iter().map(Item::from).collect(),
        None => Vec::new(),
    })
}

async fn find(data_dir: &Path, id: &str) -> Result<Item, AnyError> {
    if let Some(mut worker) = Client::connect(data_dir).await? {
        return item(worker.request(&Request::Find { id: id.into() }).await?);
    }
    match View::open(data_dir)? {
        Some(v) => Ok(v.find(id)?.into()),
        None => Err(dame_core::Error::NotFound(id.into()).into()),
    }
}

const UNEXPECTED: &str = "unexpected answer from the background worker";

fn item(reply: Reply) -> Result<Item, AnyError> {
    match reply {
        Reply::Item(i) => Ok(i),
        _ => Err(UNEXPECTED.into()),
    }
}

fn items(reply: Reply) -> Result<Vec<Item>, AnyError> {
    match reply {
        Reply::Items(i) => Ok(i),
        _ => Err(UNEXPECTED.into()),
    }
}

impl New {
    fn read(self, paused: bool) -> Result<Vec<NewDownload>, AnyError> {
        // The worker runs in another folder.
        let dir = std::path::absolute(&self.dir)?;
        if self.urls.len() > 1 && (self.name.is_some() || self.sha256.is_some()) {
            return Err("--name and --sha256 only work with a single URL".into());
        }
        let headers = self.headers.read()?;
        Ok(self
            .urls
            .into_iter()
            .map(|url| NewDownload {
                url,
                dest_dir: dir.clone(),
                filename: self.name.clone(),
                sha256: self.sha256.clone(),
                headers: headers.clone(),
                priority: self.priority.into(),
                paused,
            })
            .collect())
    }
}

trait Ask {
    async fn ask(&mut self, request: Request) -> dame_worker::Result<Reply>;
}

impl Ask for Client {
    async fn ask(&mut self, request: Request) -> dame_worker::Result<Reply> {
        self.request(&request).await
    }
}

impl Ask for Link {
    async fn ask(&mut self, request: Request) -> dame_worker::Result<Reply> {
        self.request(request).await
    }
}

async fn add(to: &mut impl Ask, new: Vec<NewDownload>) -> Result<Vec<Item>, AnyError> {
    let mut added = Vec::new();
    for n in new {
        let url = redact(&n.url);
        let reply = to.ask(Request::Add(n)).await.map_err(|e| {
            let before = match added.len() {
                0 => String::new(),
                n => format!(" ({n} before it were added)"),
            };
            format!("{url}: {e}{before}")
        })?;
        added.push(item(reply)?);
    }
    Ok(added)
}

/// Show progress until the download ends. Ctrl-C pauses it.
async fn follow_one(
    worker: &mut Client,
    id: &str,
    signal: &mut StopSignal,
) -> Result<ExitCode, AnyError> {
    let short = &id[..8];
    let tty = std::io::stderr().is_terminal();
    let mut stopping = false;
    let i = loop {
        let i = wait(worker, &[id.into()], signal, &mut stopping)
            .await
            .map_err(|e| format!("{e}\nContinue with: dm resume {short}"))?
            .remove(0);
        if tty {
            eprint!("\r\x1b[K");
        }
        if !i.running {
            break i;
        }
        if stopping {
            let paused = worker.request(&Request::Pause { id: id.into() }).await;
            match paused {
                Ok(reply) => break item(reply)?,
                // It ended just before. Ask again how.
                Err(dame_worker::Error::Refused(_)) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if tty {
            draw(&i);
        }
    };
    if let Some(n) = &i.notice {
        eprintln!("note: {n}");
    }
    match i.status {
        Status::Completed => {
            println!("{}", saved(&i));
            Ok(ExitCode::SUCCESS)
        }
        Status::Failed => {
            eprintln!("error: {}", i.error.as_deref().unwrap_or("unknown"));
            eprintln!("{} kept. Retry with: dm resume {short}", size(i.downloaded));
            Ok(ExitCode::FAILURE)
        }
        Status::Cancelled => {
            println!("Cancelled");
            Ok(ExitCode::from(130))
        }
        // Paused, or back in the queue because the worker was told to stop.
        _ => {
            println!(
                "Paused at {}. Continue with: dm resume {short}",
                size(i.downloaded)
            );
            Ok(ExitCode::from(130))
        }
    }
}

/// The state of these downloads, a moment later or as soon as one ends.
/// A request must not be abandoned halfway, so Ctrl-C is only noted here.
async fn wait(
    worker: &mut Client,
    ids: &[String],
    signal: &mut StopSignal,
    stopping: &mut bool,
) -> Result<Vec<Item>, AnyError> {
    let ids = ids.to_vec();
    let request = Request::Wait { ids, ms: 250 };
    let mut reply = std::pin::pin!(worker.request(&request));
    loop {
        tokio::select! {
            reply = &mut reply => return items(reply?),
            _ = signal.received(), if !*stopping => *stopping = true,
        }
    }
}

fn saved(d: &Item) -> String {
    let check = if d.has_checksum {
        ", checksum verified"
    } else {
        ""
    };
    format!("Saved {} ({}{check})", d.path.display(), size(d.downloaded))
}

/// Show many downloads, printing each as it ends. Ctrl-C stops the worker and
/// leaves the rest in the queue.
async fn follow_all(
    mut worker: Client,
    ids: Vec<String>,
    signal: &mut StopSignal,
) -> Result<ExitCode, AnyError> {
    let total = ids.len();
    let mut open = ids;
    let (mut done, mut failed, mut stopped) = (0, 0, 0);
    let tty = std::io::stderr().is_terminal();
    let mut stopping = false;
    while !open.is_empty() {
        let now = wait(&mut worker, &open, signal, &mut stopping)
            .await
            .map_err(|e| format!("{e}\nContinue with: dm run"))?;
        if tty {
            eprint!("\r\x1b[K");
        }
        for i in now.iter().filter(|i| !i.running) {
            open.retain(|id| *id != i.id);
            match i.status {
                Status::Completed => {
                    done += 1;
                    println!("{}", saved(i));
                    if let Some(n) = &i.notice {
                        eprintln!("note: {}: {n}", i.filename);
                    }
                }
                Status::Failed => {
                    failed += 1;
                    let error = i.error.as_deref().unwrap_or("unknown");
                    eprintln!("error: {}  {}: {error}", &i.id[..8], i.filename);
                }
                _ => stopped += 1,
            }
        }
        if stopping && !open.is_empty() {
            stopped += open.len();
            worker.stop().await?;
            break;
        }
        if tty {
            let count = |s| now.iter().filter(|i| i.running && i.status == s).count();
            eprint!(
                "{done}/{total} done  {} active  {} waiting  {} retrying  {}/s",
                count(Status::Downloading) + count(Status::Verifying),
                count(Status::Queued),
                count(Status::Retrying),
                size(now.iter().map(|i| i.speed).sum())
            );
            let _ = std::io::stderr().flush();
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

fn percent(i: &Item) -> Option<u64> {
    i.total.filter(|t| *t > 0).map(|t| i.downloaded * 100 / t)
}

fn draw(i: &Item) {
    if let (Some(wait), Some(error)) = (i.retry_in, &i.error) {
        let error: String = error.chars().take(50).collect();
        eprint!("retrying in {wait}s: {error}");
        let _ = std::io::stderr().flush();
        return;
    }
    // Kept short: a wrapped line cannot be redrawn in place.
    let name: String = i.filename.chars().take(24).collect();
    if i.status == Status::Queued {
        eprint!("{name}  waiting for other downloads");
        let _ = std::io::stderr().flush();
        return;
    }
    let percent = percent(i).map_or(String::new(), |p| format!("{p:>3}%  "));
    let eta = match i.total {
        Some(t) if i.speed > 0 && i.status == Status::Downloading => {
            let s = t.saturating_sub(i.downloaded) / i.speed;
            format!("  {}:{:02} left", s / 60, s % 60)
        }
        _ => String::new(),
    };
    eprint!(
        "{name}  {percent}{}  {}/s{eta}",
        amount(i.downloaded, i.total),
        size(i.speed)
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

/// For the total limit, zero removes it.
fn parse_total_rate(text: &str) -> Result<u64, String> {
    match text {
        "none" => Ok(0),
        rate => parse_rate(rate),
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
