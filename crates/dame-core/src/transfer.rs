//! Fetches the missing ranges of one download over one or more connections.

use std::sync::{Arc, Mutex};

use reqwest::header::HeaderMap;
use reqwest::{Client, Response, Url};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::activity::Activity;
use crate::http::{self, ResumeReply};
use crate::limiter::Limiter;
use crate::segments::Plan;
use crate::writer::Chunk;
use crate::{Error, Result};

/// Received bytes that may wait for the disk, over all downloads together. When it
/// is used up, connections stop reading and the servers slow down.
pub(crate) const MEMORY_BUDGET: usize = 2 * 1024 * 1024;

/// The first response, already checked against the download record.
pub(crate) struct Opened {
    pub resp: Response,
    pub offset: u64,
    /// The server has shown that it answers range requests correctly.
    pub ranges_work: bool,
}

pub(crate) struct Fetch {
    /// Bytes that may wait for the disk, shared by the whole engine.
    pub memory: Arc<Semaphore>,
    /// All must be respected: this download's own limit and the total.
    pub limits: [Arc<Limiter>; 2],
    pub client: Client,
    pub url: Url,
    pub headers: HeaderMap,
    pub expected: Option<u64>,
    pub activity: Activity,
    /// Set only if more connections are allowed for this resource.
    pub split: Option<Split>,
}

pub(crate) struct Split {
    pub validator: String,
    pub max_connections: usize,
    pub min_len: u64,
}

struct Shared {
    fetch: Fetch,
    plan: Mutex<Plan>,
    chunks: mpsc::Sender<Chunk>,
    ranges_work: mpsc::UnboundedSender<()>,
}

/// Run until every gap is filled, or no connection is left to fill them.
///
/// Dropping the future closes all connections.
pub(crate) async fn fetch_gaps(
    fetch: Fetch,
    gaps: &[(u64, u64)],
    opened: Opened,
    chunks: mpsc::Sender<Chunk>,
) -> Result<()> {
    let (min_len, max) = match &fetch.split {
        Some(s) => (Some(s.min_len), s.max_connections.max(1)),
        None => (None, 1),
    };
    // The gap that the open response starts at must be assigned first.
    let mut gaps = gaps.to_vec();
    gaps.sort_by_key(|g| g.0 != opened.offset);
    let (ranges_work, mut proof) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        fetch,
        plan: Mutex::new(Plan::new(&gaps)),
        chunks,
        ranges_work,
    });

    // One extra connection tests the server before the rest are opened.
    let mut target = if opened.ranges_work { max } else { max.min(2) };
    let mut may_grow = true;
    let mut opened = Some(opened.resp);
    let mut connections = JoinSet::new();
    let mut last_error = None;
    loop {
        while connections.len() < target && !shared.chunks.is_closed() {
            let next = shared.plan.lock().unwrap().assign(min_len);
            let Some((id, offset)) = next else { break };
            let (shared, opened) = (shared.clone(), opened.take());
            connections.spawn(async move {
                let result = shared.fetch_piece(id, offset, opened).await;
                if result.is_err() {
                    shared.plan.lock().unwrap().release(id);
                }
                result
            });
        }
        if connections.is_empty() {
            let finished = shared.plan.lock().unwrap().is_finished();
            // If the writer stopped, its own error is the one to report.
            return match last_error {
                Some(e) if !finished => Err(e),
                _ => Ok(()),
            };
        }
        tokio::select! {
            Some(()) = proof.recv(), if may_grow => target = max,
            Some(ended) = connections.join_next() => {
                if let Err(e) = ended.map_err(|e| Error::Internal(e.to_string()))? {
                    // Carry on with what still works instead of insisting.
                    tracing::debug!(error = %e, left = connections.len(), "connection lost");
                    may_grow = false;
                    target = connections.len();
                    last_error = Some(e);
                }
            }
        }
    }
}

impl Shared {
    async fn fetch_piece(&self, id: usize, offset: u64, opened: Option<Response>) -> Result<()> {
        let mut resp = match opened {
            Some(resp) => resp,
            None => self.open(offset).await?,
        };
        let reading = self.fetch.activity.open(offset);
        while let Some(mut bytes) = resp.chunk().await? {
            let take = self.plan.lock().unwrap().take(id, bytes.len());
            bytes.truncate(take.len);
            // Never ask for more than the whole budget, or this would wait forever.
            let size = take.len.min(MEMORY_BUDGET) as u32;
            let memory = self.fetch.memory.clone().acquire_many_owned(size).await;
            let chunk = Chunk {
                memory: memory.map_err(|e| Error::Internal(e.to_string()))?,
                offset: take.offset,
                bytes,
            };
            // Not reading further makes the server slow down too.
            for limit in &self.fetch.limits {
                limit.wait(take.len).await;
            }
            reading.received(take.len);
            // A closed channel means the writer failed and will say why.
            if self.chunks.send(chunk).await.is_err() || take.finished {
                return Ok(());
            }
        }
        let ended = self.plan.lock().unwrap().end_of_body(id);
        ended.map_err(|(got, expected)| Error::Truncated { got, expected })
    }

    async fn open(&self, offset: u64) -> Result<Response> {
        let f = &self.fetch;
        let validator = f.split.as_ref().map(|s| s.validator.as_str());
        let validator = validator.ok_or_else(|| Error::Internal("no validator".into()))?;
        let resp = http::get(&f.client, &f.url, &f.headers, Some((offset, validator))).await?;
        match http::check_resume(resp.status(), resp.headers(), offset, f.expected, validator)? {
            ResumeReply::Append { .. } => {
                let _ = self.ranges_work.send(());
                Ok(resp)
            }
            ResumeReply::Full(why) => Err(Error::RangeRefused(why.into())),
            ResumeReply::Restart(why) => Err(Error::RangeRefused(why)),
        }
    }
}
