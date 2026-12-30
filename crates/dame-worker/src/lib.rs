//! Keeps downloads going without a terminal or window.
//!
//! One worker process per data directory owns the engine. Programs reach it through
//! a socket (a named pipe on Windows) that only the same user can open, and send
//! one JSON message per line. The worker starts when it is needed and exits when
//! nothing is left to do.

mod client;
mod process;
mod protocol;
mod server;
mod spawn;
mod transport;
mod worker;

pub use client::{Client, Link};
pub use process::{StopSignal, default_data_dir, open_engine, run};
pub use protocol::{About, Connection, Details, Item, Reply, Request, Settings};
pub use server::serve;
pub use worker::Worker;

/// Where the worker writes its messages, inside the data directory.
pub const LOG_FILE: &str = "worker.log";

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Engine(#[from] dame_core::Error),
    /// The worker received the request and said no.
    #[error("{0}")]
    Refused(String),
    #[error("lost contact with the background worker: {0}")]
    Lost(#[from] std::io::Error),
    #[error("the background worker did not start: {0}")]
    NotStarted(String),
    #[error(
        "the background worker belongs to another version of dm; stop it with 'dm stop' and try again"
    )]
    OtherVersion,
}
