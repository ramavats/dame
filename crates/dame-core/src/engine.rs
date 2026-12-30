use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderMap};
use reqwest::{Client, Response, StatusCode};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, spawn_blocking};

use crate::activity::Activity;
use crate::http::{self, ResumeReply};
use crate::limiter::Limiter;
use crate::queue::{Gate, Slot};
use crate::segments::Ranges;
use crate::store::{Store, now};
use crate::transfer::{self, Fetch, MEMORY_BUDGET, Opened, Split};
use crate::writer::{self, Checkpoints};
use crate::{
    Download, Error, Kind, NewDownload, Persistence, Priority, Progress, Result, SecretStore,
    Status, filename,
};

const DB_FILE: &str = "downloads.db";
const LOCK_FILE: &str = "engine.lock";
/// Chunks waiting for the disk, per download. `MEMORY_BUDGET` is the real limit;
/// this only bounds the number of very small ones.
const QUEUED_CHUNKS: usize = 256;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// A server asking for a longer wait than this counts as a failure.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);
/// New data that makes the retry count start over. Large enough that a server
/// sending a few bytes per attempt cannot cause endless requests.
const REAL_PROGRESS: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub connect_timeout: Duration,
    /// Give up when no data arrives for this long.
    pub read_timeout: Duration,
    pub checkpoint_bytes: u64,
    pub checkpoint_interval: Duration,
    /// Downloads transferring at once, in total and from one host.
    pub max_active: usize,
    pub max_per_host: usize,
    /// Bytes per second for all downloads together.
    pub rate_limit: Option<u64>,
    /// Connections one download may use, if the server supports it.
    pub max_segments: usize,
    /// Never split off less than this.
    pub min_segment: u64,
    /// Retries in a row, without real progress, before giving up.
    pub max_retries: u32,
    /// First retry delay. It doubles each time, up to a minute.
    pub retry_delay: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
            checkpoint_bytes: 64 * 1024 * 1024,
            checkpoint_interval: Duration::from_secs(2),
            max_active: 3,
            max_per_host: 2,
            rate_limit: None,
            max_segments: 4,
            min_segment: 4 * 1024 * 1024,
            max_retries: 5,
            retry_delay: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Stop {
    Pause,
    Requeue,
    Cancel,
}

impl Stop {
    fn status(self) -> Status {
        match self {
            Stop::Pause => Status::Paused,
            Stop::Requeue => Status::Queued,
            Stop::Cancel => Status::Cancelled,
        }
    }
}

/// The single owner of a data directory. A GUI, CLI or background worker embeds one.
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

struct Inner {
    store: Store,
    client: Client,
    segment_client: Client,
    secrets: Box<dyn SecretStore>,
    config: Mutex<EngineConfig>,
    /// Each active download with its own speed limit.
    active: Mutex<HashMap<String, Arc<Limiter>>>,
    limit: Arc<Limiter>,
    memory: Arc<Semaphore>,
    gate: Arc<Gate>,
    /// Held for the engine's lifetime; the OS releases it even after a crash.
    _lock: File,
}

/// Read-only access that works while another process owns the engine.
pub struct View {
    store: Store,
    engine_running: bool,
}

impl View {
    /// Returns `None` if nothing has been stored yet.
    pub fn open(data_dir: &Path) -> Result<Option<Self>> {
        let db = data_dir.join(DB_FILE);
        if !db.exists() {
            return Ok(None);
        }
        let path = data_dir.join(LOCK_FILE);
        let lock = File::open(&path).map_err(Error::file(&path))?;
        if Store::is_outdated(&db)? && lock.try_lock().is_ok() {
            Store::open(&db)?;
            lock.unlock().map_err(Error::file(&path))?;
        }
        let engine_running = matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock));
        Ok(Some(View {
            store: Store::open_read_only(&db)?,
            engine_running,
        }))
    }

    pub fn list(&self) -> Result<Vec<Download>> {
        let mut all = self.store.list()?;
        all.iter_mut().for_each(|d| self.adjust(d));
        Ok(all)
    }

    pub fn find(&self, id: &str) -> Result<Download> {
        let mut d = self.store.find(id)?;
        self.adjust(&mut d);
        Ok(d)
    }

    /// A download cannot be active if nobody owns the engine.
    fn adjust(&self, d: &mut Download) {
        if d.status.is_active() && !self.engine_running {
            d.status = Status::Queued;
            d.notice = Some("interrupted".into());
        }
    }
}

/// Stops a running download. Cheap to clone.
#[derive(Clone)]
pub struct Control(watch::Sender<Option<Stop>>);

impl Control {
    pub fn pause(&self) {
        self.0.send_replace(Some(Stop::Pause));
    }

    /// Stop for now, but stay in the queue. Meant for shutting down.
    pub fn requeue(&self) {
        self.0.send_replace(Some(Stop::Requeue));
    }

    /// Stop and mark as cancelled. The partial file stays until `Engine::cancel` removes it.
    pub fn cancel(&self) {
        self.0.send_replace(Some(Stop::Cancel));
    }
}

/// A download that is transferring or waiting its turn. Dropping the handle does not stop it.
pub struct Handle {
    control: Control,
    progress: watch::Receiver<Progress>,
    activity: Activity,
    task: JoinHandle<Result<Download>>,
}

impl Handle {
    pub fn control(&self) -> Control {
        self.control.clone()
    }

    /// Latest state only, so a slow reader never holds up the transfer.
    pub fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.clone()
    }

    pub fn activity(&self) -> Activity {
        self.activity.clone()
    }

    /// Final record: completed, paused, requeued or cancelled. Failures are returned as errors
    /// and are also saved on the record.
    pub async fn wait(&mut self) -> Result<Download> {
        (&mut self.task)
            .await
            .map_err(|e| Error::Internal(e.to_string()))?
    }
}

impl Engine {
    pub fn open(
        data_dir: &Path,
        config: EngineConfig,
        secrets: impl SecretStore,
    ) -> Result<Engine> {
        create_private_dir(data_dir)?;
        let path = data_dir.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(Error::file(&path))?;
        // Retry briefly: a `View` takes the lock for an instant to look at it.
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(Error::AlreadyRunning(data_dir.into()));
                }
                Err(TryLockError::Error(e)) => return Err(Error::file(path)(e)),
            }
        }
        let store = Store::open(&data_dir.join(DB_FILE))?;
        let interrupted = store.mark_interrupted()?;
        if interrupted > 0 {
            tracing::info!(interrupted, "found downloads interrupted by a crash");
        }
        let limit = Arc::new(Limiter::new(config.rate_limit));
        Ok(Engine(Arc::new(Inner {
            store,
            client: http::client(config.connect_timeout, config.read_timeout, false)?,
            segment_client: http::client(config.connect_timeout, config.read_timeout, true)?,
            secrets: Box::new(secrets),
            gate: Gate::new(config.max_active, config.max_per_host),
            config: Mutex::new(config),
            active: Mutex::default(),
            limit,
            memory: Arc::new(Semaphore::new(MEMORY_BUDGET)),
            _lock: lock,
        })))
    }

    pub fn list(&self) -> Result<Vec<Download>> {
        self.0.store.list()
    }

    pub fn find(&self, id: &str) -> Result<Download> {
        self.0.store.find(id)
    }

    /// Record a new download without starting it.
    pub async fn add(&self, new: NewDownload) -> Result<Download> {
        let mut url = http::parse_url(&new.url)?;
        let mut headers = new.headers;
        if let Some(value) = take_userinfo(&mut url) {
            headers.push((AUTHORIZATION.to_string(), value));
        }
        http::parse_headers(&headers)?;

        let dest_dir = std::path::absolute(&new.dest_dir).map_err(Error::file(&new.dest_dir))?;
        if !dest_dir.is_dir() {
            return Err(Error::InvalidInput(format!(
                "destination folder does not exist: {}",
                dest_dir.display()
            )));
        }
        if let Some(name) = &new.filename
            && filename::sanitize(name).as_ref() != Some(name)
        {
            return Err(Error::InvalidInput(format!(
                "'{name}' is not a portable file name"
            )));
        }
        let sha256 = new.sha256.map(|s| s.trim().to_ascii_lowercase());
        if let Some(s) = &sha256
            && (s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(Error::InvalidInput(
                "a SHA-256 checksum is 64 hexadecimal digits".into(),
            ));
        }

        let time = now();
        let mut d = Download {
            id: uuid::Uuid::new_v4().simple().to_string(),
            filename_fixed: new.filename.is_some(),
            filename: new
                .filename
                .or_else(|| filename::from_url(&url))
                .unwrap_or_else(|| "download".into()),
            url: url.into(),
            dest_dir,
            status: if new.paused {
                Status::Paused
            } else {
                Status::Queued
            },
            expected_len: None,
            committed_len: 0,
            ranges: Ranges::default(),
            validator: None,
            content_encoding: None,
            relinked: false,
            sha256,
            has_secrets: !headers.is_empty(),
            finalizing: false,
            notice: None,
            error: None,
            priority: new.priority,
            rate_limit: None,
            chosen_kind: None,
            created_at: time,
            updated_at: time,
        };
        self.blocking(move |inner| {
            if d.has_secrets {
                inner.remember(&mut d, &headers)?;
            }
            inner.store.save(&d)?;
            Ok(d)
        })
        .await
    }

    /// Start everything that is in the queue, in order. An item that cannot start,
    /// for example because its headers are gone, does not hold up the others.
    pub async fn start_queued(&self) -> Result<Vec<(Download, Result<Handle>)>> {
        let mut started = Vec::new();
        let mut queued = self.list()?;
        queued.retain(|d| d.status == Status::Queued);
        // Stable sort: equal priorities keep their queue order.
        queued.sort_by_key(|d| std::cmp::Reverse(d.priority));
        for d in queued {
            let handle = self.start(&d.id, Vec::new()).await;
            started.push((d, handle));
        }
        Ok(started)
    }

    /// Takes effect at once for downloads that are still waiting.
    pub fn set_priority(&self, id: &str, priority: Priority) -> Result<Download> {
        let mut d = self.0.store.find(id)?;
        self.0.store.set_priority(&d.id, priority)?;
        self.0.gate.set_priority(&d.id, priority);
        d.priority = priority;
        Ok(d)
    }

    /// File it under another type than its name suggests. `None` goes back to that.
    pub fn set_kind(&self, id: &str, kind: Option<Kind>) -> Result<Download> {
        let id = self.0.store.find(id)?.id;
        self.0.store.set_kind(&id, kind)?;
        self.0.store.find(&id)
    }

    pub fn config(&self) -> EngineConfig {
        self.0.config()
    }

    /// Change settings while running. Downloads that are already transferring keep
    /// their number of connections. The network timeouts cannot change.
    pub fn configure(&self, change: impl FnOnce(&mut EngineConfig)) {
        let mut config = self.0.config.lock().unwrap();
        let old_rate = config.rate_limit;
        change(&mut config);
        // Setting it again would forget what was already used of the current one.
        if config.rate_limit != old_rate {
            self.0.limit.set(config.rate_limit);
        }
        self.0
            .gate
            .set_limits(config.max_active, config.max_per_host);
    }

    /// Change the limit for all downloads together, in bytes per second.
    pub fn set_total_rate_limit(&self, rate: Option<u64>) {
        self.configure(|c| c.rate_limit = rate);
    }

    /// Change the limit of one download. It is remembered, and applies at once if
    /// the download is running.
    pub fn set_rate_limit(&self, id: &str, rate: Option<u64>) -> Result<Download> {
        if rate == Some(0) {
            return Err(Error::InvalidInput("a speed limit cannot be zero".into()));
        }
        let id = self.0.store.find(id)?.id;
        self.0.store.set_rate_limit(&id, rate)?;
        if let Some(limit) = self.0.active.lock().unwrap().get(&id) {
            limit.set(rate);
        }
        self.0.store.find(&id)
    }

    /// Start, resume or retry as soon as the limits allow. `headers` replaces the stored ones when not empty.
    pub async fn start(&self, id: &str, headers: Vec<(String, String)>) -> Result<Handle> {
        http::parse_headers(&headers)?;
        let mut d = self.0.store.find(id)?;
        if d.status == Status::Completed {
            return Err(Error::AlreadyCompleted(d.id));
        }
        let guard = ActiveGuard::new(&self.0, &d.id)?;
        // Read only now: from here on `set_rate_limit` finds the limiter itself.
        guard.limit.set(self.0.store.find(&d.id)?.rate_limit);

        let (mut d, headers) = self
            .blocking(move |inner| {
                let headers = if !headers.is_empty() {
                    d.has_secrets = true;
                    inner.remember(&mut d, &headers)?;
                    headers
                } else if d.has_secrets {
                    let json = inner.secrets.get(&d.id).ok_or(Error::CredentialsNeeded)?;
                    serde_json::from_str(&json).map_err(|_| Error::CredentialsNeeded)?
                } else {
                    Vec::new()
                };
                d.status = Status::Queued;
                d.error = None;
                inner.store.save(&d)?;
                Ok((d, http::parse_headers(&headers)?))
            })
            .await?;

        // Joined here rather than in the task, so that the order of calls counts.
        let turn = self.0.join_queue(&d)?;
        let (stop, stop_rx) = watch::channel(None);
        let (progress_tx, progress) = watch::channel(Progress::from(&d));
        let activity = Activity::default();
        let inner = self.0.clone();
        let shown = activity.clone();
        let task = tokio::spawn(async move {
            let job = Job {
                activity,
                limit: guard.limit.clone(),
                inner: inner.clone(),
                headers,
                stop: stop_rx,
                progress: Arc::new(progress_tx),
            };
            let result = job.run_with_retries(&mut d, turn).await;
            match &result {
                Ok(status) => d.status = *status,
                Err(e) => {
                    d.status = Status::Failed;
                    d.error = Some(e.to_string());
                }
            }
            job.report(&d);
            let d = spawn_blocking(move || {
                inner.store.save(&d)?;
                if d.has_secrets && matches!(d.status, Status::Completed | Status::Cancelled) {
                    inner.secrets.delete(&d.id);
                }
                Ok::<_, Error>(d)
            })
            .await
            .map_err(|e| Error::Internal(e.to_string()))??;
            drop(guard);
            result.map(|_| d)
        });
        Ok(Handle {
            control: Control(stop),
            progress,
            activity: shown,
            task,
        })
    }

    /// Take an inactive download out of the queue. Use `Control` for an active one.
    pub async fn pause(&self, id: &str) -> Result<Download> {
        self.settle(id, |d| {
            if d.status == Status::Queued {
                d.status = Status::Paused;
            }
        })
        .await
    }

    /// Record that an inactive download could not be started.
    pub async fn fail(&self, id: &str, error: &Error) -> Result<Download> {
        let error = error.to_string();
        self.settle(id, |d| {
            d.status = Status::Failed;
            d.error = Some(error);
        })
        .await
    }

    async fn settle(
        &self,
        id: &str,
        change: impl FnOnce(&mut Download) + Send + 'static,
    ) -> Result<Download> {
        let id = self.0.store.find(id)?.id;
        let guard = ActiveGuard::new(&self.0, &id)?;
        self.blocking(move |inner| {
            let _guard = guard;
            let mut d = inner.store.find(&id)?;
            if d.status == Status::Completed {
                return Err(Error::AlreadyCompleted(d.id));
            }
            change(&mut d);
            inner.store.save(&d)?;
            Ok(d)
        })
        .await
    }

    /// Cancel an inactive download, optionally deleting its partial data.
    pub async fn cancel(&self, id: &str, delete_partial: bool) -> Result<Download> {
        let mut d = self.0.store.find(id)?;
        if d.status == Status::Completed {
            return Err(Error::AlreadyCompleted(d.id));
        }
        let guard = ActiveGuard::new(&self.0, &d.id)?;
        self.blocking(move |inner| {
            let _guard = guard;
            d.status = Status::Cancelled;
            d.error = None;
            d.notice = None;
            if delete_partial {
                d.set_ranges(Ranges::default());
            }
            inner.store.save(&d)?;
            inner.secrets.delete(&d.id);
            if delete_partial {
                writer::delete_part(&d)?;
            }
            Ok(d)
        })
        .await
    }

    /// Give an inactive download another link to the same file. `headers` replaces the
    /// stored ones; if empty, those are kept only for the same server.
    ///
    /// Partial data is kept, and the download fails rather than mixing it with another
    /// file. With `start_over` it is dropped, and the link may lead to anything.
    pub async fn set_url(
        &self,
        id: &str,
        url: &str,
        mut headers: Vec<(String, String)>,
        start_over: bool,
    ) -> Result<Download> {
        let mut url = http::parse_url(url)?;
        if let Some(value) = take_userinfo(&mut url) {
            headers.push((AUTHORIZATION.to_string(), value));
        }
        http::parse_headers(&headers)?;
        let id = self.0.store.find(id)?.id;
        let guard = ActiveGuard::new(&self.0, &id)?;
        self.blocking(move |inner| {
            let _guard = guard;
            let mut d = inner.store.find(&id)?;
            if d.status == Status::Completed {
                return Err(Error::AlreadyCompleted(d.id));
            }
            let same_server = http::parse_url(&d.url)?.origin() == url.origin();
            d.url = url.into();
            if d.status != Status::Queued {
                d.status = Status::Paused;
            }
            d.notice = None;
            d.error = None;
            if start_over {
                d.forget_content();
            }
            d.relinked = !d.ranges.is_empty();
            let old_headers = d.has_secrets;
            if !headers.is_empty() {
                // At no point may a crash leave one server's headers with another's link.
                inner.secrets.delete(&d.id);
                d.has_secrets = true;
                inner.store.save(&d)?;
                inner.remember(&mut d, &headers)?;
            } else if old_headers && !same_server {
                inner.secrets.delete(&d.id);
                d.has_secrets = false;
                d.notice = Some(
                    "the new link is on another server, so the request headers were removed".into(),
                );
            }
            inner.store.save(&d)?;
            Ok(d)
        })
        .await
    }

    /// Take completed or cancelled downloads off the list. Finished files stay; partial
    /// data of cancelled ones is deleted. Changes nothing if one of them is not finished.
    pub async fn remove(&self, ids: &[String]) -> Result<Vec<Download>> {
        let ids: Result<HashSet<_>> = ids.iter().map(|id| Ok(self.0.store.find(id)?.id)).collect();
        let guards: Result<Vec<_>> = ids?
            .iter()
            .map(|id| ActiveGuard::new(&self.0, id))
            .collect();
        let guards = guards?;
        self.blocking(move |inner| {
            let mut all = Vec::new();
            for guard in &guards {
                let d = inner.store.find(&guard.id)?;
                if !matches!(d.status, Status::Completed | Status::Cancelled) {
                    return Err(Error::NotFinished(d.id));
                }
                all.push(d);
            }
            for d in &all {
                if d.status == Status::Cancelled {
                    writer::delete_part(d)?;
                }
                inner.secrets.delete(&d.id);
                inner.store.remove(&d.id)?;
            }
            Ok(all)
        })
        .await
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Inner) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.0.clone();
        spawn_blocking(move || f(&inner))
            .await
            .map_err(|e| Error::Internal(e.to_string()))?
    }
}

type Turn = tokio::sync::oneshot::Receiver<Slot>;

impl Inner {
    fn config(&self) -> EngineConfig {
        self.config.lock().unwrap().clone()
    }

    fn join_queue(&self, d: &Download) -> Result<Turn> {
        let url = http::parse_url(&d.url)?;
        self.gate
            .join(&d.id, url.host_str().unwrap_or_default(), || {
                self.store.order(&d.id)
            })
    }

    fn remember(&self, d: &mut Download, headers: &[(String, String)]) -> Result<()> {
        let json = serde_json::to_string(headers).map_err(|e| Error::Internal(e.to_string()))?;
        if self.secrets.put(&d.id, &json) == Persistence::MemoryOnly {
            d.notice = Some(
                "headers are kept in memory only; supply them again to resume after a restart"
                    .into(),
            );
        }
        Ok(())
    }
}

/// Stops the same download from running twice within this engine.
struct ActiveGuard {
    inner: Arc<Inner>,
    id: String,
    limit: Arc<Limiter>,
}

impl ActiveGuard {
    fn new(inner: &Arc<Inner>, id: &str) -> Result<Self> {
        let limit = Arc::<Limiter>::default();
        match inner.active.lock().unwrap().entry(id.into()) {
            Entry::Occupied(_) => return Err(Error::AlreadyActive(id.into())),
            Entry::Vacant(e) => e.insert(limit.clone()),
        };
        Ok(ActiveGuard {
            inner: inner.clone(),
            id: id.into(),
            limit,
        })
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.inner.active.lock().unwrap().remove(&self.id);
    }
}

struct Job {
    activity: Activity,
    limit: Arc<Limiter>,
    inner: Arc<Inner>,
    headers: HeaderMap,
    stop: watch::Receiver<Option<Stop>>,
    progress: Arc<watch::Sender<Progress>>,
}

impl Job {
    fn report(&self, d: &Download) {
        self.progress.send_replace(Progress::from(d));
    }

    async fn save(&self, d: &Download) -> Result<()> {
        self.report(d);
        let (inner, d) = (self.inner.clone(), d.clone());
        spawn_blocking(move || inner.store.save(&d))
            .await
            .map_err(|e| Error::Internal(e.to_string()))?
    }

    /// Run a network step unless the user stops the download first.
    async fn or_stop<T>(&self, step: impl Future<Output = T>) -> Result<T, Status> {
        let mut stop = self.stop.clone();
        tokio::select! {
            biased;
            Ok(s) = stop.wait_for(Option::is_some) => Err(s.map_or(Status::Paused, Stop::status)),
            v = step => Ok(v),
        }
    }

    /// Wait for a slot, transfer, and try again after temporary failures.
    async fn run_with_retries(&self, d: &mut Download, mut turn: Turn) -> Result<Status> {
        let mut failures = 0;
        let mut best = d.committed_len;
        loop {
            let slot = match self.or_stop(turn).await {
                Ok(slot) => slot.map_err(|e| Error::Internal(e.to_string()))?,
                Err(stopped) => return Ok(stopped),
            };
            d.status = Status::Downloading;
            d.error = None;
            self.save(d).await?;
            let result = self.run(d).await;
            // Others may use the slot while this download waits to retry.
            drop(slot);

            let error = match result {
                Err(e) if e.is_transient() => e,
                other => return other,
            };
            if d.committed_len >= best.saturating_add(REAL_PROGRESS) {
                best = d.committed_len;
                failures = 0;
            }
            failures += 1;
            let config = self.inner.config();
            let delay = match retry_delay(&error, failures, config.retry_delay) {
                Some(delay) if failures <= config.max_retries => delay,
                _ => return Err(error),
            };
            tracing::info!(id = %d.id, %error, ?delay, failures, "will retry");
            d.status = Status::Retrying;
            d.error = Some(error.to_string());
            self.save(d).await?;
            self.progress
                .send_modify(|p| p.retry_at = Some(Instant::now() + delay));
            let waited = self.or_stop(tokio::time::sleep(delay)).await;
            d.error = None;
            if let Err(stopped) = waited {
                return Ok(stopped);
            }
            d.status = Status::Queued;
            self.save(d).await?;
            turn = self.inner.join_queue(d)?;
        }
    }

    async fn run(&self, d: &mut Download) -> Result<Status> {
        if writer::already_finalized(d) {
            return self.verify_and_finish(d).await;
        }
        d.finalizing = false;

        if let Err(why) = writer::check_part(d) {
            restart(d, why);
        }
        let have_all = d.committed_len > 0 && d.expected_len == Some(d.committed_len);
        if !have_all {
            // Work on a copy: a failed or stopped connection must not cost the
            // user the partial data they already have.
            let mut next = d.clone();
            let opened = match self.or_stop(self.connect(&mut next)).await {
                Ok(opened) => opened?,
                Err(stopped) => return Ok(stopped),
            };
            // Bytes already on disk are either kept or freed by starting over, so
            // only the rest needs new space.
            if let Some(len) = next.expected_len {
                writer::check_space(&d.dest_dir, len.saturating_sub(d.committed_len))?;
            }
            *d = next;
            // Saved before the file is touched: if this starts over,
            // a crash can no longer mix old bytes with the new resource.
            self.save(d).await?;
            if let Some(stopped) = self.receive(d, opened).await? {
                return Ok(stopped);
            }
        }
        self.verify_and_finish(d).await
    }

    /// Get a response whose body can safely be written at the returned offset.
    async fn connect(&self, d: &mut Download) -> Result<Opened> {
        let url = http::parse_url(&d.url)?;
        let client = &self.inner.client;
        let resuming = !d.ranges.is_empty();
        let offset = d.ranges.gaps(d.expected_len).first().map_or(0, |g| g.0);

        if resuming && d.content_encoding.is_some() {
            restart(d, "compressed downloads cannot be resumed");
        } else if resuming && d.validator.is_none() {
            restart(
                d,
                "the server gives no way to check that the file is unchanged",
            );
        } else if resuming {
            let validator = d.validator.clone().unwrap_or_default();
            let resp = http::get(client, &url, &self.headers, Some((offset, &validator))).await?;
            let reply = http::check_resume(
                resp.status(),
                resp.headers(),
                offset,
                d.expected_len,
                &validator,
            )?;
            if d.relinked {
                let same = match &reply {
                    ResumeReply::Append { .. } => {
                        http::proves_same(resp.headers(), d.expected_len, &validator)
                    }
                    ResumeReply::Full(_) => offset == 0 && is_same(d, &resp),
                    ResumeReply::Restart(_) => false,
                };
                if !same {
                    // Most likely a wrong link or a login page. Keep what the user has.
                    return Err(Error::OtherFile(match reply {
                        ResumeReply::Restart(why) => why,
                        _ => "the server sent another version, size or page".into(),
                    }));
                }
                d.relinked = false;
            }
            match reply {
                ResumeReply::Append { total } => {
                    tracing::info!(id = %d.id, offset, "resuming");
                    d.expected_len = total;
                    d.notice = total.is_none().then(|| UNCONFIRMED_SIZE.to_string());
                    return Ok(Opened {
                        resp,
                        offset,
                        ranges_work: true,
                    });
                }
                // Asked for everything from byte zero, a server may simply send it.
                // If it is still the same file, the other ranges stay valid.
                ResumeReply::Full(_) if offset == 0 && is_same(d, &resp) => {
                    return Ok(Opened {
                        resp,
                        offset,
                        ranges_work: false,
                    });
                }
                ResumeReply::Full(why) => {
                    restart(d, why);
                    return begin(d, resp);
                }
                ResumeReply::Restart(why) => restart(d, &why),
            }
        }
        let resp = http::get(client, &url, &self.headers, None).await?;
        begin(d, resp)
    }

    /// Fill the gaps on disk. Returns a status if the user stopped it.
    async fn receive(&self, d: &mut Download, opened: Opened) -> Result<Option<Status>> {
        self.activity.clear();
        let config = self.inner.config();
        let split = match (&d.validator, &d.content_encoding, d.expected_len) {
            (Some(validator), None, Some(_)) if config.max_segments > 1 => Some(Split {
                validator: validator.clone(),
                max_connections: config.max_segments,
                min_len: config.min_segment,
            }),
            _ => None,
        };
        let fetch = Fetch {
            memory: self.inner.memory.clone(),
            limits: [self.limit.clone(), self.inner.limit.clone()],
            client: self.inner.segment_client.clone(),
            url: http::parse_url(&d.url)?,
            headers: self.headers.clone(),
            expected: d.expected_len,
            activity: self.activity.clone(),
            split,
        };
        let (tx, rx) = mpsc::channel(QUEUED_CHUNKS);
        let writer = {
            let (inner, d, progress) = (self.inner.clone(), d.clone(), self.progress.clone());
            spawn_blocking(move || {
                let file = writer::open_part(&d)?;
                let every = Checkpoints {
                    bytes: config.checkpoint_bytes,
                    interval: config.checkpoint_interval,
                };
                writer::write_chunks(file, rx, &inner.store, &d, &every, |n| {
                    progress.send_modify(|p| p.downloaded = n)
                })
            })
        };
        let gaps = d.ranges.gaps(d.expected_len);
        // Stopping drops the transfer, which closes the channel and ends the writer.
        let end = self
            .or_stop(transfer::fetch_gaps(fetch, &gaps, opened, tx))
            .await;

        // Whatever ended the transfer, keep every byte that reached the disk.
        match writer.await.map_err(|e| Error::Internal(e.to_string()))? {
            Ok(ranges) => d.set_ranges(ranges),
            Err(e) => {
                // Unflushed bytes may be lost: fall back to the last checkpoint.
                d.set_ranges(self.inner.store.find(&d.id)?.ranges);
                return Err(e);
            }
        }
        match end {
            Err(stopped) => return Ok(Some(stopped)),
            Ok(result) => result?,
        }
        let expected = *d.expected_len.get_or_insert(d.committed_len);
        if !d.ranges.gaps(Some(expected)).is_empty() {
            return Err(Error::Truncated {
                got: d.committed_len,
                expected,
            });
        }
        Ok(None)
    }

    async fn verify_and_finish(&self, d: &mut Download) -> Result<Status> {
        d.status = Status::Verifying;
        self.save(d).await?;

        let moved = writer::already_finalized(d);
        if let Some(expected) = d.sha256.clone() {
            let path = if moved { d.path() } else { d.part_path() };
            let stop = self.stop.clone();
            let actual = spawn_blocking(move || writer::sha256(&path, || stop.borrow().is_some()))
                .await
                .map_err(|e| Error::Internal(e.to_string()))??;
            let Some(actual) = actual else {
                return Ok(self.stop.borrow().map_or(Status::Paused, Stop::status));
            };
            if actual != expected {
                // Retrying must fetch new bytes, not check the same ones again.
                d.set_ranges(Ranges::default());
                d.finalizing = false;
                self.report(d);
                return Err(Error::ChecksumMismatch { expected, actual });
            }
        }
        if !moved {
            let (inner, mut rec) = (self.inner.clone(), d.clone());
            let (rec, result) = spawn_blocking(move || {
                let r = writer::finalize(&inner.store, &mut rec);
                (rec, r)
            })
            .await
            .map_err(|e| Error::Internal(e.to_string()))?;
            *d = rec;
            result?;
        }
        d.finalizing = false;
        Ok(Status::Completed)
    }
}

/// How long to wait before another attempt, or `None` if the server asks for too much.
fn retry_delay(error: &Error, failures: u32, first: Duration) -> Option<Duration> {
    let doubled = first.saturating_mul(1 << (failures - 1).min(20));
    // Random, so that many downloads cut off together do not return together.
    let jitter = f64::from(uuid::Uuid::new_v4().as_fields().0) / f64::from(u32::MAX);
    let delay = doubled.min(MAX_RETRY_DELAY).mul_f64(0.5 + jitter / 2.0);
    match error {
        Error::HttpStatus {
            retry_after: Some(asked),
            ..
        } => (*asked <= MAX_RETRY_AFTER).then(|| delay.max(*asked)),
        _ => Some(delay),
    }
}

const UNCONFIRMED_SIZE: &str =
    "the server never stated the size, so completeness could not be confirmed";

fn restart(d: &mut Download, why: &str) {
    tracing::info!(id = %d.id, why, "restarting from the beginning");
    d.forget_content();
    d.notice = Some(format!("restarted from the beginning: {why}"));
}

/// A full response for exactly the file that the record describes.
fn is_same(d: &Download, resp: &Response) -> bool {
    let meta = http::meta(resp);
    resp.status() == StatusCode::OK
        && meta.encoding.is_none()
        && meta.validator == d.validator
        && meta.len.is_some()
        && meta.len == d.expected_len
}

/// Take over a full response as the new content of this download.
fn begin(d: &mut Download, resp: Response) -> Result<Opened> {
    match resp.status() {
        StatusCode::OK => {}
        StatusCode::PARTIAL_CONTENT => {
            return Err(Error::BadResponse(
                "partial content for a full request".into(),
            ));
        }
        s => return Err(http::status_error(s, resp.headers())),
    }
    let meta = http::meta(&resp);
    if !d.filename_fixed
        && let Some(name) = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| filename::from_content_disposition(v.as_bytes()))
            .or_else(|| filename::from_url(resp.url()))
    {
        d.filename = name;
    }
    let extra = if meta.encoding.is_some() {
        Some("saved exactly as sent, still compressed by the server")
    } else if !meta.delimited {
        Some(UNCONFIRMED_SIZE)
    } else {
        None
    };
    if let Some(extra) = extra {
        d.notice = Some(match d.notice.take() {
            Some(n) if !n.contains(extra) => format!("{n}; {extra}"),
            _ => extra.into(),
        });
    }
    d.set_ranges(Ranges::default());
    d.expected_len = meta.len;
    d.validator = meta.validator;
    d.content_encoding = meta.encoding;
    Ok(Opened {
        resp,
        offset: 0,
        ranges_work: false,
    })
}

/// Move `user:pass@` out of the URL so it is never written to the database.
fn take_userinfo(url: &mut reqwest::Url) -> Option<String> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let decode = |s: &str| percent_encoding::percent_decode_str(s).collect::<Vec<u8>>();
    let mut raw = decode(url.username());
    raw.push(b':');
    raw.extend(decode(url.password().unwrap_or("")));
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Some(format!("Basic {}", base64(&raw)))
}

fn base64(data: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        for i in 0..4 {
            out.push(if i <= c.len() {
                CHARS[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// The database holds URLs and history, so other users must not read it.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(Error::file(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays() {
        let second = Duration::from_secs(1);
        let busy = |secs| Error::HttpStatus {
            status: 503,
            retry_after: Some(Duration::from_secs(secs)),
        };
        let network = Error::Network(String::new());
        for (n, max) in [(1, 1), (2, 2), (4, 8), (7, 60), (500, 60)] {
            let delay = retry_delay(&network, n, second).unwrap();
            let max = Duration::from_secs(max);
            assert!(delay >= max / 2 && delay <= max, "{n}: {delay:?}");
        }
        assert_eq!(retry_delay(&busy(90), 1, second), Some(90 * second));
        assert!(retry_delay(&busy(0), 1, second).unwrap() >= second / 2);
        assert_eq!(retry_delay(&busy(86_400), 1, second), None);
    }

    #[test]
    fn userinfo_becomes_basic_auth() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a:"), "YTo=");
        assert_eq!(base64(b"a:bc"), "YTpiYw==");
        let mut url = reqwest::Url::parse("https://user:p%61ss@h/f").unwrap();
        assert_eq!(take_userinfo(&mut url).unwrap(), "Basic dXNlcjpwYXNz");
        assert_eq!(url.as_str(), "https://h/f");
    }
}
