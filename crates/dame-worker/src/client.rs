use std::path::Path;
use std::time::{Duration, Instant};

use dame_core::Engine;
use tokio::io::BufReader;

use crate::protocol::{About, MAX_REPLY, Reply, Request, VERSION, read, write};
use crate::transport::{self, Connection};
use crate::{Error, LOG_FILE, Result, Worker, spawn};

/// How long a worker may take to start, or an old one to finish.
const PATIENCE: Duration = Duration::from_secs(15);

/// A connection to the worker. While one is open, the worker does not exit by itself.
pub struct Client {
    connection: BufReader<Connection>,
    about: About,
}

impl Client {
    /// `None` if no worker is running.
    pub async fn connect(data_dir: &Path) -> Result<Option<Client>> {
        let Some(connection) = transport::connect(data_dir).await? else {
            return Ok(None);
        };
        let mut connection = BufReader::new(connection);
        // A worker that is just ending may hang up instead of answering.
        let hello = Request::Hello { version: VERSION };
        match exchange(&mut connection, &hello).await {
            Ok(Reply::About(about)) => Ok(Some(Client { connection, about })),
            Ok(_) => Err(Error::OtherVersion),
            Err(_) => Ok(None),
        }
    }

    /// Connect, starting `program` as the worker if there is none.
    pub async fn connect_or_spawn(data_dir: &Path, program: &Path) -> Result<Client> {
        if let Some(c) = Self::connect(data_dir).await? {
            return Ok(c);
        }
        dame_core::create_private_dir(data_dir)?;
        let start = Instant::now();
        let mut child =
            spawn::spawn(program, data_dir).map_err(|e| Error::NotStarted(e.to_string()))?;
        loop {
            // Asked first: if it ended because another worker was faster, that one answers.
            let ended = child.has_ended();
            if let Some(c) = Self::connect(data_dir).await? {
                return Ok(c);
            }
            if ended || start.elapsed() > PATIENCE {
                let log = std::fs::read_to_string(data_dir.join(LOG_FILE)).unwrap_or_default();
                let why = log
                    .lines()
                    .last()
                    .unwrap_or("it gave no reason")
                    .to_string();
                return Err(Error::NotStarted(why));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn about(&self) -> &About {
        &self.about
    }

    pub async fn request(&mut self, request: &Request) -> Result<Reply> {
        let same_version = self.about.version == VERSION;
        if !same_version && !matches!(request, Request::Stop) {
            return Err(Error::OtherVersion);
        }
        match exchange(&mut self.connection, request).await? {
            Reply::Refused(why) => Err(Error::Refused(why)),
            reply => Ok(reply),
        }
    }

    /// Put everything back in the queue and wait until the worker is gone.
    pub async fn stop(mut self) -> Result<()> {
        self.request(&Request::Stop).await?;
        let gone = read::<Reply>(&mut self.connection, MAX_REPLY);
        let _ = tokio::time::timeout(PATIENCE, gone).await;
        Ok(())
    }
}

async fn exchange(c: &mut BufReader<Connection>, request: &Request) -> std::io::Result<Reply> {
    write(c, request).await?;
    read(c, MAX_REPLY)
        .await?
        .ok_or_else(|| std::io::Error::other("it ended unexpectedly"))
}

/// Carries out requests in the running worker or, if there is none, right here.
/// Meant for quick changes that are not worth starting a worker for.
pub enum Link {
    Remote(Client),
    Local(Worker),
}

impl Link {
    /// `engine` opens the engine for this data directory.
    pub async fn open(
        data_dir: &Path,
        engine: impl Fn() -> dame_core::Result<Engine>,
    ) -> Result<Link> {
        let start = Instant::now();
        loop {
            if let Some(c) = Client::connect(data_dir).await? {
                return Ok(Link::Remote(c));
            }
            match engine() {
                Ok(engine) => return Ok(Link::Local(Worker::new(engine))),
                // A worker may be starting or ending right now.
                Err(dame_core::Error::AlreadyRunning(_)) if start.elapsed() < PATIENCE / 3 => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub async fn request(&mut self, request: Request) -> Result<Reply> {
        match self {
            Link::Remote(c) => c.request(&request).await,
            Link::Local(w) => w.handle(request).await,
        }
    }
}
