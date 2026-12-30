use std::path::PathBuf;
use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("another process already owns the engine at {0}")]
    AlreadyRunning(PathBuf),
    #[error("no download matches '{0}'")]
    NotFound(String),
    #[error("'{0}' matches more than one download; use more characters")]
    Ambiguous(String),
    #[error("download {0} is already completed")]
    AlreadyCompleted(String),
    #[error("download {0} is already active")]
    AlreadyActive(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error("this download used custom headers that are no longer stored; supply them again")]
    CredentialsNeeded,
    #[error("server returned HTTP {status}")]
    HttpStatus {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error("the server's certificate was refused: {0}")]
    Certificate(String),
    #[error("server broke the HTTP protocol: {0}")]
    BadResponse(String),
    #[error("server would not continue the download: {0}")]
    RangeRefused(String),
    #[error("the new link does not seem to lead to the same file ({0}); nothing was lost")]
    OtherFile(String),
    #[error("download {0} is not finished; cancel it first")]
    NotFinished(String),
    #[error("redirect refused: {0}")]
    Redirect(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("connection ended after {got} of {expected} bytes")]
    Truncated { got: u64, expected: u64 },
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("file error at {path}: {source}")]
    File {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("not enough free space: {needed} more bytes needed, {available} available")]
    DiskFull { needed: u64, available: u64 },
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("database was created by a newer version (schema {0})")]
    NewerSchema(i64),
    #[error("internal error: {0}")]
    Internal(String),
}

impl Error {
    pub(crate) fn file(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.into();
        move |source| Error::File { path, source }
    }

    /// Worth trying again without the user changing anything.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Network(_) | Error::Truncated { .. } | Error::RangeRefused(_) => true,
            Error::HttpStatus { status, .. } => {
                matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
            }
            _ => false,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // reqwest puts the URL in its message, and URLs can carry tokens.
        let e = e.without_url();
        let mut msg = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(s) = source {
            if let Some(rustls::Error::InvalidCertificate(why)) = tls_error(s) {
                return Error::Certificate(why.to_string());
            }
            msg.push_str(": ");
            msg.push_str(&s.to_string());
            source = s.source();
        }
        Error::Network(msg)
    }
}

/// TLS errors arrive wrapped in one or more `io::Error`s.
fn tls_error<'a>(e: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(tls) = e.downcast_ref() {
        return Some(tls);
    }
    tls_error(e.downcast_ref::<std::io::Error>()?.get_ref()?)
}
