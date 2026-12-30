use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::Kind;
use crate::segments::Ranges;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Downloading,
    Verifying,
    /// Waiting to try again after a temporary failure.
    Retrying,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Downloading => "downloading",
            Status::Verifying => "verifying",
            Status::Retrying => "retrying",
            Status::Paused => "paused",
            Status::Completed => "completed",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        use Status::*;
        [
            Queued,
            Downloading,
            Verifying,
            Retrying,
            Paused,
            Completed,
            Failed,
            Cancelled,
        ]
        .into_iter()
        .find(|v| v.as_str() == s)
    }

    /// True while a running engine is working on the download.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Status::Downloading | Status::Verifying | Status::Retrying
        )
    }
}

/// Higher priorities start first. The numbers are stored; do not change them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
        }
    }

    pub(crate) fn from_i64(n: i64) -> Self {
        match n {
            ..=0 => Priority::Low,
            1 => Priority::Normal,
            2.. => Priority::High,
        }
    }
}

/// Persisted state of one download.
#[derive(Debug, Clone)]
pub struct Download {
    pub id: String,
    /// Never contains a username or password, but the query may hold tokens.
    pub url: String,
    pub dest_dir: PathBuf,
    pub filename: String,
    /// The user picked the name, so the server may not change it.
    pub filename_fixed: bool,
    pub status: Status,
    pub expected_len: Option<u64>,
    /// Bytes known to be flushed to disk. Never ahead of the file.
    pub committed_len: u64,
    /// Which bytes those are. `committed_len` is always their total.
    pub(crate) ranges: Ranges,
    /// Strong ETag or trustworthy Last-Modified, usable in `If-Range`.
    pub validator: Option<String>,
    pub content_encoding: Option<String>,
    /// The link was changed. The data on disk may only be continued once the new
    /// link has proven to lead to the same file.
    pub(crate) relinked: bool,
    pub sha256: Option<String>,
    /// Custom headers were supplied. Their values are never stored here.
    pub has_secrets: bool,
    /// The file was about to be moved to its final name.
    pub finalizing: bool,
    /// Something the user should know, such as why a download restarted.
    pub notice: Option<String>,
    pub error: Option<String>,
    pub priority: Priority,
    /// Speed limit for this download alone, in bytes per second.
    pub rate_limit: Option<u64>,
    /// Chosen by the user. Otherwise the file name decides; see `kind`.
    pub chosen_kind: Option<Kind>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Download {
    pub(crate) fn set_ranges(&mut self, ranges: Ranges) {
        self.committed_len = ranges.total();
        self.ranges = ranges;
    }

    /// The bytes that are safely on disk: sorted, end-exclusive.
    pub fn ranges(&self) -> &[(u64, u64)] {
        self.ranges.as_slice()
    }

    pub fn kind(&self) -> Kind {
        self.chosen_kind.unwrap_or_else(|| Kind::of(&self.filename))
    }

    /// Forget everything that is known about the file, including the partial data.
    pub(crate) fn forget_content(&mut self) {
        self.set_ranges(Ranges::default());
        self.expected_len = None;
        self.validator = None;
        self.content_encoding = None;
        self.relinked = false;
        self.finalizing = false;
    }

    pub fn path(&self) -> PathBuf {
        self.dest_dir.join(&self.filename)
    }

    /// Partial data lives beside the destination so the final move stays on one filesystem.
    pub fn part_path(&self) -> PathBuf {
        self.dest_dir.join(format!("dm-{}.part", self.id))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NewDownload {
    pub url: String,
    pub dest_dir: PathBuf,
    pub filename: Option<String>,
    pub sha256: Option<String>,
    /// All custom headers are treated as secrets.
    pub headers: Vec<(String, String)>,
    pub priority: Priority,
    /// Record it, but leave it out of the queue until it is resumed.
    pub paused: bool,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub status: Status,
    pub filename: String,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub notice: Option<String>,
    /// The last problem, while waiting to retry.
    pub error: Option<String>,
    /// When the next attempt starts, while waiting to retry.
    pub retry_at: Option<std::time::Instant>,
}

impl From<&Download> for Progress {
    fn from(d: &Download) -> Self {
        Progress {
            status: d.status,
            filename: d.filename.clone(),
            downloaded: d.committed_len,
            total: d.expected_len,
            notice: d.notice.clone(),
            error: d.error.clone(),
            retry_at: None,
        }
    }
}
