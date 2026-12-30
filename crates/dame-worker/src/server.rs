use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dame_core::Engine;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{Semaphore, mpsc};

use crate::protocol::{MAX_REQUEST, Reply, Request, VERSION, read, write};
use crate::transport::{self, Listener};
use crate::{Error, Result, Worker};

const MAX_CONNECTIONS: usize = 64;

/// Own the engine and answer requests until nothing is left to do for `idle`,
/// a client asks to stop, or `interrupted` finishes.
pub async fn serve(
    data_dir: &Path,
    engine: Engine,
    idle: Duration,
    interrupted: impl Future<Output = ()>,
) -> Result<()> {
    let mut listener = Listener::bind(data_dir)?;
    let worker = Worker::new(engine);
    let places = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let (stopped, mut stop) = mpsc::channel(1);
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut busy = Instant::now();
    tracing::info!(pid = std::process::id(), "worker started");
    tokio::pin!(interrupted);
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let connection = match connection {
                    Ok(c) => c,
                    Err(error) => {
                        tracing::warn!(%error, "could not accept a connection");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // Too many: hang up at once.
                let Ok(place) = places.clone().try_acquire_owned() else { continue };
                let session = Session {
                    worker: worker.clone(),
                    data_dir: data_dir.into(),
                    stopped: stopped.clone(),
                };
                tokio::spawn(async move {
                    if let Err(error) = session.run(connection).await {
                        tracing::debug!(%error, "connection ended");
                    }
                    drop(place);
                });
            }
            _ = tick.tick() => {
                worker.measure_speed();
                if !worker.is_idle() || places.available_permits() < MAX_CONNECTIONS {
                    busy = Instant::now();
                } else if busy.elapsed() >= idle {
                    tracing::info!("nothing left to do");
                    break;
                }
            }
            _ = stop.recv() => break,
            _ = &mut interrupted => break,
        }
    }
    // First, so that new clients start another worker instead of reaching this one.
    transport::remove(data_dir);
    drop(listener);
    worker.stop().await;
    tracing::info!("worker ended");
    Ok(())
}

struct Session {
    worker: Worker,
    data_dir: PathBuf,
    stopped: mpsc::Sender<()>,
}

impl Session {
    async fn run(self, connection: impl AsyncRead + AsyncWrite) -> std::io::Result<()> {
        let (from, mut to) = tokio::io::split(connection);
        let mut from = std::pin::pin!(BufReader::new(from));
        let mut same_version = false;
        while let Some(message) = read::<serde_json::Value>(&mut from, MAX_REQUEST).await? {
            let request = match serde_json::from_value(message) {
                Ok(r) => r,
                Err(e) => {
                    write(&mut to, &Reply::Refused(format!("bad request: {e}"))).await?;
                    continue;
                }
            };
            let stop = matches!(request, Request::Stop);
            if let Request::Hello { version } = request {
                same_version = version == VERSION;
            } else if !same_version && !stop {
                write(&mut to, &Reply::Refused(Error::OtherVersion.to_string())).await?;
                continue;
            }
            if stop {
                transport::remove(&self.data_dir);
            }
            let reply = match self.worker.handle(request).await {
                Ok(reply) => reply,
                Err(e) => Reply::Refused(e.to_string()),
            };
            let sent = write(&mut to, &reply).await;
            if stop {
                let _ = self.stopped.try_send(());
            }
            sent?;
        }
        Ok(())
    }
}
