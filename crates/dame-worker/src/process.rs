//! The background process itself. Every program that uses the worker can also be it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use dame_core::{Engine, EngineConfig, OsSecretStore};
use tracing_subscriber::filter::LevelFilter;

use crate::{Client, LOG_FILE, serve, spawn::detach};

/// Where the download list is kept unless the user says otherwise.
pub fn default_data_dir() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("dame"))
}

pub fn open_engine(data_dir: &Path) -> dame_core::Result<Engine> {
    Engine::open(data_dir, EngineConfig::default(), OsSecretStore::default())
}

/// Be the worker until nothing is left to do for `idle`. Nobody sees its output, so
/// problems go to a file. Returns whether it ended well.
pub async fn run(data_dir: &Path, idle: Duration) -> bool {
    detach();
    // Opened first: a second worker must not touch the log of the one that is running.
    let start = Instant::now();
    let engine = loop {
        match open_engine(data_dir) {
            Err(dame_core::Error::AlreadyRunning(_)) => {
                // Either another worker was faster, or an old one is still ending.
                if matches!(Client::connect(data_dir).await, Ok(Some(_))) {
                    return true;
                }
                if start.elapsed() > Duration::from_secs(10) {
                    return false;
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
        serve(
            data_dir,
            engine?,
            idle,
            async move { signal.received().await },
        )
        .await
    };
    match result.await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!("{error}");
            false
        }
    }
}

/// Ctrl-C, or SIGTERM on Unix.
///
/// Created before any work starts. From then on a signal is remembered until
/// `received` is called, instead of killing the process or getting lost.
pub struct StopSignal {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
}

impl StopSignal {
    #[cfg(unix)]
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(StopSignal {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    #[cfg(windows)]
    pub fn install() -> std::io::Result<Self> {
        Ok(StopSignal {
            interrupt: tokio::signal::windows::ctrl_c()?,
        })
    }

    pub async fn received(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
        #[cfg(windows)]
        self.interrupt.recv().await;
    }
}
