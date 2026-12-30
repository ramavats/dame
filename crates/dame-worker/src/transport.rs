//! A private channel between processes of the same user.

use std::io::{Error, ErrorKind, Result};
use std::path::Path;

#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};

    const FILE: &str = "worker.sock";

    pub(crate) type Connection = UnixStream;
    pub(crate) type Accepted = UnixStream;
    pub(crate) struct Listener(UnixListener);

    impl Listener {
        /// Only for the owner of the engine: it replaces what a crashed worker left behind.
        pub fn bind(dir: &Path) -> Result<Self> {
            remove(dir);
            let path = dir.join(FILE);
            let listener = UnixListener::bind(&path).map_err(|e| match e.kind() {
                ErrorKind::InvalidInput => Error::other(format!(
                    "the path is too long for a socket: {}",
                    path.display()
                )),
                _ => e,
            })?;
            // The folder is private already.
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600))?;
            Ok(Listener(listener))
        }

        pub async fn accept(&mut self) -> Result<Accepted> {
            Ok(self.0.accept().await?.0)
        }
    }

    /// `None` if nobody is listening.
    pub(crate) async fn connect(dir: &Path) -> Result<Option<Connection>> {
        match UnixStream::connect(dir.join(FILE)).await {
            Ok(c) => Ok(Some(c)),
            Err(e) => match e.kind() {
                ErrorKind::NotFound
                | ErrorKind::ConnectionRefused
                // It ended before it accepted this connection.
                | ErrorKind::ConnectionReset
                | ErrorKind::InvalidInput => Ok(None),
                _ => Err(e),
            },
        }
    }

    pub(crate) fn remove(dir: &Path) {
        let _ = std::fs::remove_file(dir.join(FILE));
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    /// Holds the name of the pipe.
    const FILE: &str = "worker.pipe";
    const ERROR_PIPE_BUSY: i32 = 231;

    pub(crate) type Connection = NamedPipeClient;
    pub(crate) type Accepted = NamedPipeServer;

    /// Windows lets only the user, administrators and the system write to the pipe.
    /// The name is new each time and the first instance must be ours, so another
    /// program cannot wait there in our place.
    pub(crate) struct Listener {
        name: String,
        next: NamedPipeServer,
    }

    impl Listener {
        pub fn bind(dir: &Path) -> Result<Self> {
            let name = format!(r"\\.\pipe\dame-{}", uuid::Uuid::new_v4().simple());
            let next = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)?;
            // Renamed into place, so that nobody reads half a name.
            let draft = dir.join("worker.pipe.new");
            std::fs::write(&draft, &name)?;
            std::fs::rename(&draft, dir.join(FILE))?;
            Ok(Listener { name, next })
        }

        pub async fn accept(&mut self) -> Result<Accepted> {
            self.next.connect().await?;
            let next = ServerOptions::new().create(&self.name)?;
            Ok(std::mem::replace(&mut self.next, next))
        }
    }

    /// `None` if nobody is listening.
    pub(crate) async fn connect(dir: &Path) -> Result<Option<Connection>> {
        let name = match std::fs::read_to_string(dir.join(FILE)) {
            Ok(name) => name,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        for _ in 0..100 {
            match ClientOptions::new().open(&name) {
                Ok(c) => return Ok(Some(c)),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                // Between two instances.
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::new(ErrorKind::TimedOut, "the worker is too busy"))
    }

    pub(crate) fn remove(dir: &Path) {
        let _ = std::fs::remove_file(dir.join(FILE));
    }
}
