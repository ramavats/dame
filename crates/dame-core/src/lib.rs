//! Local-first download engine. The README explains the rules it follows.

mod activity;
mod engine;
mod error;
mod filename;
mod http;
mod kind;
mod limiter;
mod model;
mod queue;
mod secrets;
mod segments;
mod store;
mod transfer;
mod writer;

pub use activity::{Activity, Connection};
pub use engine::{Control, Engine, EngineConfig, Handle, View, create_private_dir};
pub use error::{Error, Result};
pub use http::redact;
pub use kind::Kind;
pub use model::{Download, NewDownload, Priority, Progress, Status};
pub use secrets::{MemorySecretStore, OsSecretStore, Persistence, SecretStore};

/// The async runtime meant for programs that embed the engine.
///
/// The engine mostly waits for the network and the disk, so a few threads are
/// enough. One per CPU, the usual default, costs memory on large machines because
/// the allocator keeps a pool for each thread.
pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cpus.min(4))
        .enable_all()
        .build()
}
