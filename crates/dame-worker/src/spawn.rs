//! Starts the worker so that it outlives the terminal it was started from. The program
//! must accept `--data-dir <folder> worker` and then call `run`.

use std::io::Result;
use std::path::Path;

#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

/// Called by the worker itself: leave the terminal, so that closing it or pressing
/// Ctrl-C there has no effect. On Windows it already starts without one.
pub(crate) fn detach() {
    #[cfg(unix)]
    if let Err(error) = rustix::process::setsid() {
        tracing::debug!(%error, "could not leave the terminal session");
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::process::{Child, Command, Stdio};

    pub(crate) struct Spawned(Child);

    pub(crate) fn spawn(program: &Path, data_dir: &Path) -> Result<Spawned> {
        Command::new(program)
            .arg("--data-dir")
            .arg(data_dir)
            .arg("worker")
            // Otherwise it would keep the current folder from being unmounted.
            .current_dir(data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Spawned)
    }

    impl Spawned {
        pub fn has_ended(&mut self) -> bool {
            matches!(self.0.try_wait(), Ok(Some(_)) | Err(_))
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::io::Error;
    use winsafe::co;

    pub(crate) struct Spawned(winsafe::guard::CloseHandlePiGuard);

    /// The standard library lets the child inherit our output, and then whoever
    /// reads that, as in `dm add ... | more`, would wait for the worker to end.
    pub(crate) fn spawn(program: &Path, data_dir: &Path) -> Result<Spawned> {
        let text = |p: &Path| {
            p.to_str()
                .map(String::from)
                .ok_or_else(|| Error::other(format!("not valid Unicode: {}", p.display())))
        };
        let (program, data_dir) = (text(program)?, text(data_dir)?);
        let command = format!("{} --data-dir {} worker", quote(&program), quote(&data_dir));
        winsafe::CreateProcess(
            Some(&program),
            Some(&command),
            None,
            None,
            false,
            co::CREATE::NO_WINDOW | co::CREATE::NEW_PROCESS_GROUP,
            &[],
            Some(&data_dir),
            &mut winsafe::STARTUPINFO::default(),
        )
        .map(Spawned)
        .map_err(|e| Error::from_raw_os_error(e.raw() as i32))
    }

    impl Spawned {
        pub fn has_ended(&mut self) -> bool {
            !matches!(
                self.0.hProcess.WaitForSingleObject(Some(0)),
                Ok(co::WAIT::TIMEOUT)
            )
        }
    }

    /// Paths cannot contain quotes, but backslashes before the closing one count as escapes.
    fn quote(path: &str) -> String {
        let trailing = path.len() - path.trim_end_matches('\\').len();
        format!("\"{path}{}\"", "\\".repeat(trailing))
    }

    #[test]
    fn quoting() {
        assert_eq!(quote(r"C:\a b\c"), r#""C:\a b\c""#);
        assert_eq!(quote(r"C:\"), r#""C:\\""#);
    }
}
