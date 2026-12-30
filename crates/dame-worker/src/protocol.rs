use std::path::PathBuf;

use dame_core::{Download, Kind, NewDownload, Priority, Progress, Status};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Raise this when a message changes in a way that older programs would misread.
/// `Hello` and `Stop` must keep working across versions.
pub(crate) const VERSION: u32 = 2;
pub(crate) const MAX_REQUEST: u64 = 1024 * 1024;
/// Lists can be long.
pub(crate) const MAX_REPLY: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Sent first on every connection.
    Hello {
        version: u32,
    },
    Add(NewDownload),
    /// Start or resume one download. `headers` replaces the stored ones if not empty.
    Start {
        id: String,
        headers: Vec<(String, String)>,
    },
    /// Start everything in the queue. Replies with all that is running or could not start.
    StartQueued,
    Pause {
        id: String,
    },
    /// Replies with what was paused.
    PauseAll,
    Cancel {
        id: String,
        delete_partial: bool,
    },
    /// Take completed or cancelled downloads off the list. Finished files stay.
    /// Replies with what was removed, as it was.
    Remove {
        ids: Vec<String>,
    },
    /// Another link to the same file, for a download that is not running. Does not start
    /// it. See `Engine::set_url` for what happens to the headers and the partial data.
    SetUrl {
        id: String,
        url: String,
        headers: Vec<(String, String)>,
        start_over: bool,
    },
    SetPriority {
        id: String,
        priority: Priority,
    },
    /// Bytes per second for one download, or no limit.
    SetRateLimit {
        id: String,
        rate: Option<u64>,
    },
    /// `None` lets the file name decide again.
    SetKind {
        id: String,
        kind: Option<Kind>,
    },
    Configure(Settings),
    /// Replies with the current settings, all of them filled in.
    Settings,
    List,
    Find {
        id: String,
    },
    /// One download with its pieces, connections and recent speed.
    Inspect {
        id: String,
    },
    /// Reply when one of these stops running, or after `ms` at the latest.
    Wait {
        ids: Vec<String>,
        ms: u64,
    },
    /// Put everything back in the queue and end the worker.
    Stop,
}

/// What to change; `None` leaves a setting alone. Lasts until the worker ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub max_active: Option<usize>,
    pub max_per_host: Option<usize>,
    pub max_segments: Option<usize>,
    pub max_retries: Option<u32>,
    /// Bytes per second for all downloads together. Zero means no limit.
    pub rate_limit: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // Few exist at a time.
pub enum Reply {
    About(About),
    Item(Item),
    Items(Vec<Item>),
    Details(Details),
    Settings(Settings),
    Done,
    Refused(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct About {
    /// The protocol version, not the program's.
    pub version: u32,
    pub pid: u32,
}

/// The current state of one download.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub url: String,
    pub path: PathBuf,
    pub part_path: PathBuf,
    pub filename: String,
    pub kind: Kind,
    pub kind_chosen: bool,
    /// Milliseconds since 1970.
    pub added_at: i64,
    pub status: Status,
    /// The engine is working on it, or it is waiting its turn.
    pub running: bool,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Bytes per second.
    pub speed: u64,
    pub priority: Priority,
    pub rate_limit: Option<u64>,
    pub has_checksum: bool,
    pub notice: Option<String>,
    pub error: Option<String>,
    /// Seconds until the next attempt, while waiting to retry.
    pub retry_in: Option<u64>,
}

/// What a window shows about the download that is selected in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Details {
    pub item: Item,
    /// The bytes safely on disk, end-exclusive. Up to a few seconds behind; what the
    /// connections have fetched since then is in their pieces.
    pub ranges: Vec<(u64, u64)>,
    /// Empty when it is not running.
    pub connections: Vec<Connection>,
    /// Bytes per second, twice a second for the last minute. The newest comes last.
    pub speeds: Vec<u64>,
}

/// A connection's place in the list stays the same, so it can keep its colour.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    pub open: bool,
    pub speed: u64,
    /// What it has fetched since the transfer began, end-exclusive.
    pub pieces: Vec<(u64, u64)>,
}

impl From<Download> for Item {
    fn from(d: Download) -> Self {
        Item {
            path: d.path(),
            kind: d.kind(),
            kind_chosen: d.chosen_kind.is_some(),
            part_path: d.part_path(),
            running: false,
            speed: 0,
            retry_in: None,
            id: d.id,
            url: d.url,
            added_at: d.created_at,
            filename: d.filename,
            status: d.status,
            downloaded: d.committed_len,
            total: d.expected_len,
            priority: d.priority,
            rate_limit: d.rate_limit,
            has_checksum: d.sha256.is_some(),
            notice: d.notice,
            error: d.error,
        }
    }
}

impl Item {
    /// Fill in what is newer than the database.
    pub(crate) fn update(&mut self, p: &Progress, speed: u64) {
        self.running = true;
        self.speed = speed;
        self.path.set_file_name(&p.filename);
        self.filename = p.filename.clone();
        if !self.kind_chosen {
            self.kind = Kind::of(&p.filename);
        }
        self.status = p.status;
        self.downloaded = p.downloaded;
        self.total = p.total;
        self.notice = p.notice.clone();
        self.error = p.error.clone();
        self.retry_in = p.retry_at.map(|t| {
            t.saturating_duration_since(std::time::Instant::now())
                .as_secs()
        });
    }
}

/// Read one message, or `None` if the other side hung up.
pub(crate) async fn read<T: DeserializeOwned>(
    from: &mut (impl AsyncBufRead + Unpin),
    max: u64,
) -> std::io::Result<Option<T>> {
    let mut line = Vec::new();
    from.take(max).read_until(b'\n', &mut line).await?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        let why = "message is too long or incomplete";
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
    }
    Ok(Some(serde_json::from_slice(&line)?))
}

pub(crate) async fn write(
    to: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    to.write_all(&line).await?;
    to.flush().await
}
