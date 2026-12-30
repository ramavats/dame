use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dame_core::{Activity, Control, Engine, Progress, Status};
use tokio::sync::watch;

use crate::protocol::{About, Connection, Details, Item, Reply, Request, Settings, VERSION};
use crate::{Error, Result};

/// A minute of speeds, at two a second.
const SPEEDS_KEPT: usize = 120;

/// The engine plus everything it is currently working on. Carries out requests,
/// whether they come from this process or another one. Cheap to clone.
#[derive(Clone)]
pub struct Worker(Arc<Inner>);

struct Inner {
    engine: Engine,
    running: Mutex<HashMap<String, Running>>,
    /// Held while starting, pausing or cancelling. Otherwise starting the queue could
    /// get in the way of a download that another request is just adding or pausing.
    changing: tokio::sync::Mutex<()>,
    /// Counts downloads that stopped running.
    ended: watch::Sender<u64>,
    /// The rest of the queue has been started along with the first download.
    started_queue: AtomicBool,
    stopping: AtomicBool,
}

struct Running {
    control: Control,
    progress: watch::Receiver<Progress>,
    speed: Speed,
    speeds: VecDeque<u64>,
    activity: Activity,
    connections: Vec<Speed>,
}

struct Speed {
    bytes: u64,
    at: Instant,
    rate: f64,
}

impl Speed {
    fn new(bytes: u64) -> Self {
        Speed {
            bytes,
            at: Instant::now(),
            rate: 0.0,
        }
    }

    fn update(&mut self, bytes: u64, now: Instant) {
        let passed = now.saturating_duration_since(self.at).as_secs_f64();
        // Pauses of the whole computer would show up as a nonsense rate.
        if passed > 0.0 {
            let rate = bytes.saturating_sub(self.bytes) as f64 / passed;
            self.rate = match self.rate {
                0.0 => rate,
                old => old * 0.7 + rate * 0.3,
            };
        }
        (self.bytes, self.at) = (bytes, now);
    }
}

impl Worker {
    pub fn new(engine: Engine) -> Self {
        Worker(Arc::new(Inner {
            engine,
            running: Mutex::default(),
            changing: tokio::sync::Mutex::default(),
            ended: watch::Sender::new(0),
            started_queue: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
        }))
    }

    pub async fn handle(&self, request: Request) -> Result<Reply> {
        let engine = &self.0.engine;
        Ok(match request {
            Request::Hello { .. } => Reply::About(About {
                version: VERSION,
                pid: std::process::id(),
            }),
            Request::Add(new) => {
                let d = engine.add(new).await?;
                if d.status == Status::Queued {
                    let _changing = self.0.changing.lock().await;
                    // Another request may have started the queue, and this with it.
                    let queued = engine.find(&d.id)?.status == Status::Queued;
                    if queued && !self.is_running(&d.id) {
                        self.start(&d.id, Vec::new()).await?;
                    }
                    self.start_rest().await?;
                }
                Reply::Item(self.find(&d.id)?)
            }
            Request::Start { id, headers } => {
                let _changing = self.0.changing.lock().await;
                let id = engine.find(&id)?.id;
                if !headers.is_empty() || !self.is_running(&id) {
                    self.start(&id, headers).await?;
                    self.start_rest().await?;
                }
                Reply::Item(self.find(&id)?)
            }
            Request::StartQueued => {
                let _changing = self.0.changing.lock().await;
                self.0.started_queue.store(true, SeqCst);
                let mut ids: Vec<_> = self.0.running.lock().unwrap().keys().cloned().collect();
                ids.extend(self.start_queue().await?);
                let mut items = self.items()?;
                items.retain(|i| ids.contains(&i.id));
                Reply::Items(items)
            }
            Request::Pause { id } => {
                let _changing = self.0.changing.lock().await;
                let id = engine.find(&id)?.id;
                self.end(std::slice::from_ref(&id), Control::pause).await;
                engine.pause(&id).await?;
                Reply::Item(self.find(&id)?)
            }
            Request::PauseAll => {
                let _changing = self.0.changing.lock().await;
                let mut ids = Vec::new();
                for i in self.items()? {
                    if i.running || i.status == Status::Queued {
                        ids.push(i.id);
                    }
                }
                self.end(&ids, Control::pause).await;
                for id in &ids {
                    match engine.pause(id).await {
                        // It finished just before.
                        Err(dame_core::Error::AlreadyCompleted(_)) => {}
                        other => drop(other?),
                    }
                }
                let mut items = self.items()?;
                items.retain(|i| ids.contains(&i.id) && i.status == Status::Paused);
                Reply::Items(items)
            }
            Request::Cancel { id, delete_partial } => {
                let _changing = self.0.changing.lock().await;
                let id = engine.find(&id)?.id;
                self.end(std::slice::from_ref(&id), Control::cancel).await;
                Reply::Item(engine.cancel(&id, delete_partial).await?.into())
            }
            Request::Remove { ids } => {
                let _changing = self.0.changing.lock().await;
                let removed = engine.remove(&ids).await?;
                Reply::Items(removed.into_iter().map(Item::from).collect())
            }
            Request::SetUrl {
                id,
                url,
                headers,
                start_over,
            } => {
                let _changing = self.0.changing.lock().await;
                Reply::Item(engine.set_url(&id, &url, headers, start_over).await?.into())
            }
            Request::SetPriority { id, priority } => {
                let d = engine.set_priority(&id, priority)?;
                Reply::Item(self.find(&d.id)?)
            }
            Request::SetRateLimit { id, rate } => {
                let d = engine.set_rate_limit(&id, rate)?;
                Reply::Item(self.find(&d.id)?)
            }
            Request::SetKind { id, kind } => {
                let d = engine.set_kind(&id, kind)?;
                Reply::Item(self.find(&d.id)?)
            }
            Request::Configure(settings) => {
                self.configure(settings);
                Reply::Done
            }
            Request::Settings => Reply::Settings(self.settings()),
            Request::Inspect { id } => Reply::Details(self.inspect(&id)?),
            Request::List => Reply::Items(self.items()?),
            Request::Find { id } => Reply::Item(self.find(&id)?),
            Request::Wait { ids, ms } => {
                let mut ended = self.0.ended.subscribe();
                let one_ended = async {
                    while ids.iter().all(|id| self.is_running(id)) {
                        let _ = ended.changed().await;
                    }
                };
                let most = Duration::from_millis(ms.min(60_000));
                let _ = tokio::time::timeout(most, one_ended).await;
                let items: Result<Vec<_>> = ids.iter().map(|id| self.find(id)).collect();
                Reply::Items(items?)
            }
            Request::Stop => {
                self.stop().await;
                Reply::Done
            }
        })
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.0.running.lock().unwrap().is_empty()
    }

    /// Meant to be called about twice a second.
    pub(crate) fn measure_speed(&self) {
        let now = Instant::now();
        for r in self.0.running.lock().unwrap().values_mut() {
            let bytes = r.progress.borrow().downloaded;
            r.speed.update(bytes, now);
            if r.speeds.len() == SPEEDS_KEPT {
                r.speeds.pop_front();
            }
            r.speeds.push_back(r.speed.rate as u64);
            let connections = r.activity.connections();
            // Fewer after a retry, which starts counting from zero.
            r.connections.truncate(connections.len());
            for (i, c) in connections.iter().enumerate() {
                match r.connections.get_mut(i) {
                    Some(speed) => speed.update(c.received, now),
                    None => r.connections.push(Speed::new(c.received)),
                }
            }
        }
    }

    /// Put everything back in the queue and refuse to start anything else.
    pub(crate) async fn stop(&self) {
        let ids: Vec<_> = {
            let running = self.0.running.lock().unwrap();
            self.0.stopping.store(true, SeqCst);
            running.keys().cloned().collect()
        };
        self.end(&ids, Control::requeue).await;
    }

    fn configure(&self, s: Settings) {
        self.0.engine.configure(|c| {
            c.max_active = s.max_active.unwrap_or(c.max_active);
            c.max_per_host = s.max_per_host.unwrap_or(c.max_per_host);
            c.max_segments = s.max_segments.unwrap_or(c.max_segments);
            c.max_retries = s.max_retries.unwrap_or(c.max_retries);
            c.rate_limit = s.rate_limit.or(c.rate_limit).filter(|r| *r > 0);
        });
    }

    fn settings(&self) -> Settings {
        let c = self.0.engine.config();
        Settings {
            max_active: Some(c.max_active),
            max_per_host: Some(c.max_per_host),
            max_segments: Some(c.max_segments),
            max_retries: Some(c.max_retries),
            rate_limit: Some(c.rate_limit.unwrap_or(0)),
        }
    }

    fn is_running(&self, id: &str) -> bool {
        self.0.running.lock().unwrap().contains_key(id)
    }

    // Both look at what is running before they look at the database. The other way
    // around, a download that ends in between would show its old state as final.

    fn find(&self, id: &str) -> Result<Item> {
        let live = self.live();
        let mut item = Item::from(self.0.engine.find(id)?);
        if let Some((progress, speed)) = live.get(&item.id) {
            item.update(progress, *speed);
        }
        Ok(item)
    }

    fn inspect(&self, id: &str) -> Result<Details> {
        let item = self.find(id)?;
        let (mut connections, mut speeds) = (Vec::new(), Vec::new());
        if let Some(r) = self.0.running.lock().unwrap().get(&item.id) {
            speeds.extend(&r.speeds);
            for (i, c) in r.activity.connections().into_iter().enumerate() {
                let speed = r.connections.get(i).map_or(0, |s| s.rate as u64);
                connections.push(Connection {
                    open: c.open,
                    speed: if c.open { speed } else { 0 },
                    pieces: c.pieces,
                });
            }
        }
        Ok(Details {
            ranges: self.0.engine.find(&item.id)?.ranges().to_vec(),
            item,
            connections,
            speeds,
        })
    }

    fn items(&self) -> Result<Vec<Item>> {
        let live = self.live();
        let mut items: Vec<_> = self.0.engine.list()?.into_iter().map(Item::from).collect();
        for item in &mut items {
            if let Some((progress, speed)) = live.get(&item.id) {
                item.update(progress, *speed);
            }
        }
        Ok(items)
    }

    fn live(&self) -> HashMap<String, (Progress, u64)> {
        let running = self.0.running.lock().unwrap();
        let state = |r: &Running| (r.progress.borrow().clone(), r.speed.rate as u64);
        running
            .iter()
            .map(|(id, r)| (id.clone(), state(r)))
            .collect()
    }

    async fn start(&self, id: &str, headers: Vec<(String, String)>) -> Result<()> {
        let mut handle = self.0.engine.start(id, headers).await?;
        let (control, progress) = (handle.control(), handle.progress());
        let activity = handle.activity();
        let bytes = progress.borrow().downloaded;
        {
            let mut running = self.0.running.lock().unwrap();
            // Checked under the lock, so that `stop` sees every download.
            if self.0.stopping.load(SeqCst) {
                control.requeue();
            }
            let entry = Running {
                control,
                progress,
                speed: Speed::new(bytes),
                speeds: VecDeque::new(),
                activity,
                connections: Vec::new(),
            };
            running.insert(id.into(), entry);
        }
        let (worker, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            match handle.wait().await {
                Ok(d) => tracing::info!(%id, status = d.status.as_str(), "ended"),
                Err(error) => tracing::info!(%id, %error, "failed"),
            }
            worker.0.running.lock().unwrap().remove(&id);
            worker.0.ended.send_modify(|n| *n += 1);
        });
        Ok(())
    }

    /// The first download that starts takes the rest of the queue along.
    async fn start_rest(&self) -> Result<()> {
        if !self.0.started_queue.swap(true, SeqCst) {
            self.start_queue().await?;
        }
        Ok(())
    }

    /// Call with `changing` held. Returns the IDs of everything it started or tried to start.
    async fn start_queue(&self) -> Result<Vec<String>> {
        let mut queued = self.0.engine.list()?;
        queued.retain(|d| d.status == Status::Queued && !self.is_running(&d.id));
        // Stable sort: equal priorities keep their queue order.
        queued.sort_by_key(|d| std::cmp::Reverse(d.priority));
        let mut ids = Vec::new();
        for d in queued {
            match self.start(&d.id, Vec::new()).await {
                Ok(()) => {}
                // Its headers are gone, for example. That must not hold up the others.
                Err(Error::Engine(e)) => drop(self.0.engine.fail(&d.id, &e).await?),
                Err(e) => return Err(e),
            }
            ids.push(d.id);
        }
        Ok(ids)
    }

    /// Stop these downloads and wait until they have.
    async fn end(&self, ids: &[String], how: impl Fn(&Control)) {
        let mut ended = self.0.ended.subscribe();
        for id in ids {
            if let Some(r) = self.0.running.lock().unwrap().get(id) {
                how(&r.control);
            }
        }
        while ids.iter().any(|id| self.is_running(id)) {
            let _ = ended.changed().await;
        }
    }
}
