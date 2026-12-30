use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, mpsc};

use crate::segments::Ranges;
use crate::{Download, Error, Result, filename, store::Store};

/// Persist a directory entry. Windows has no equivalent and does not need one.
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    match File::open(dir).and_then(|d| d.sync_all()) {
        // Some network and FUSE filesystems cannot sync directories.
        Err(e) if !matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => {
            return Err(Error::file(dir)(e));
        }
        _ => {}
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Check that the partial file can still contain everything we recorded.
pub(crate) fn check_part(d: &Download) -> Result<(), &'static str> {
    if d.ranges.is_empty() {
        return Ok(());
    }
    match std::fs::symlink_metadata(d.part_path()) {
        Ok(m) if m.is_file() && m.len() >= d.ranges.end() => Ok(()),
        Ok(_) => Err("the partial file was modified"),
        Err(_) => Err("the partial file is missing"),
    }
}

/// Open the partial file, dropping anything past the last confirmed byte.
/// Unconfirmed bytes before it lie in gaps and are fetched again.
pub(crate) fn open_part(d: &Download) -> Result<File> {
    let path = d.part_path();
    let err = |e| Error::file(&path)(e);
    let file = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => OpenOptions::new().write(true).open(&path).map_err(err)?,
        Ok(_) => return Err(err(ErrorKind::AlreadyExists.into())),
        Err(e) if e.kind() == ErrorKind::NotFound && d.ranges.is_empty() => {
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(err)?;
            sync_dir(&d.dest_dir)?;
            f
        }
        Err(e) => return Err(err(e)),
    };
    file.set_len(d.ranges.end()).map_err(err)?;
    Ok(file)
}

pub(crate) fn delete_part(d: &Download) -> Result<()> {
    let part = d.part_path();
    match std::fs::remove_file(&part) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::file(part)(e)),
        _ => Ok(()),
    }
}

/// Refuse to start what cannot fit. `needed` is what is still to be written.
/// Other programs can use the space later, so writing can still fail.
pub(crate) fn check_space(dir: &Path, needed: u64) -> Result<()> {
    match fs4::statvfs(dir) {
        // Some virtual filesystems do not know their size and report zero.
        Ok(fs) if fs.total_space() > 0 && fs.available_space() < needed => Err(Error::DiskFull {
            needed,
            available: fs.available_space(),
        }),
        Ok(_) => Ok(()),
        Err(e) => {
            tracing::debug!(error = %e, "cannot tell how much space is free");
            Ok(())
        }
    }
}

pub(crate) struct Checkpoints {
    pub bytes: u64,
    pub interval: Duration,
}

pub(crate) struct Chunk {
    pub offset: u64,
    pub bytes: Bytes,
    /// Share of the engine's memory budget, returned once the chunk is written.
    pub memory: OwnedSemaphorePermit,
}

/// Write chunks until the channel closes. Data is flushed before each checkpoint
/// is recorded, so the database never claims bytes that a crash could lose.
pub(crate) fn write_chunks(
    mut file: File,
    mut chunks: mpsc::Receiver<Chunk>,
    store: &Store,
    d: &Download,
    every: &Checkpoints,
    on_progress: impl Fn(u64),
) -> Result<Ranges> {
    let path = d.part_path();
    let mut written = d.ranges.clone();
    let mut total = written.total();
    let mut unsaved = 0;
    let mut position = None;
    let mut last = Instant::now();
    let commit = |file: &File, written: &Ranges| -> Result<()> {
        file.sync_data().map_err(Error::file(&path))?;
        store.checkpoint(&d.id, written)
    };
    while let Some(chunk) = chunks.blocking_recv() {
        let Chunk {
            offset,
            bytes,
            memory,
        } = chunk;
        let seek = match position {
            Some(p) if p == offset => Ok(0),
            _ => file.seek(SeekFrom::Start(offset)),
        };
        if let Err(e) = seek.and_then(|_| file.write_all(&bytes)) {
            // Most likely the disk is full. What was written before is still good,
            // provided that it can be flushed.
            if let Err(e) = commit(&file, &written) {
                tracing::debug!(error = %e, "could not save the last progress");
            }
            return Err(Error::file(&path)(e));
        }
        let len = bytes.len() as u64;
        drop((bytes, memory));
        position = Some(offset + len);
        written.add(offset, offset + len);
        total += len;
        unsaved += len;
        on_progress(total);
        if unsaved >= every.bytes || last.elapsed() >= every.interval {
            commit(&file, &written)?;
            unsaved = 0;
            last = Instant::now();
        }
    }
    if unsaved > 0 {
        commit(&file, &written)?;
    }
    Ok(written)
}

/// Hash a file, or return `None` if `stopped` becomes true.
pub(crate) fn sha256(path: &Path, stopped: impl Fn() -> bool) -> Result<Option<String>> {
    let mut file = File::open(path).map_err(Error::file(path))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        if stopped() {
            return Ok(None);
        }
        match file.read(&mut buf).map_err(Error::file(path))? {
            0 => break,
            n => hasher.update(&buf[..n]),
        }
    }
    Ok(Some(
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    ))
}

/// Give the finished partial file its real name without ever replacing another file.
///
/// The chosen name is saved before the move, so a crash at any point leaves enough
/// information to tell our own file from someone else's.
pub(crate) fn finalize(store: &Store, d: &mut Download) -> Result<()> {
    let part = d.part_path();
    let wanted = d.filename.clone();
    d.finalizing = true;
    for n in 0..10_000 {
        if n > 0 {
            d.filename = filename::numbered(&wanted, n);
        }
        let dest = d.path();
        if std::fs::symlink_metadata(&dest).is_ok() {
            if same_file::is_same_file(&part, &dest).unwrap_or(false) {
                // Linked just before a crash: only the cleanup is left.
                return remove_part(d);
            }
            continue;
        }
        store.save(d)?;
        match std::fs::hard_link(&part, &dest) {
            Ok(()) => return remove_part(d),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => tracing::debug!(error = %e, "no hard links here; renaming instead"),
        }
        // Claim the name with an empty file, then replace that file atomically.
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::file(dest)(e)),
        }
        if let Err(e) = std::fs::rename(&part, &dest) {
            let _ = std::fs::remove_file(&dest);
            return Err(Error::file(dest)(e));
        }
        return sync_dir(&d.dest_dir);
    }
    Err(Error::file(d.path())(ErrorKind::AlreadyExists.into()))
}

fn remove_part(d: &Download) -> Result<()> {
    // The final name must be durable before the old one goes away.
    sync_dir(&d.dest_dir)?;
    let part = d.part_path();
    std::fs::remove_file(&part).map_err(Error::file(part))?;
    sync_dir(&d.dest_dir)
}

/// A crash can hit between the final move and recording it.
pub(crate) fn already_finalized(d: &Download) -> bool {
    let gone = matches!(std::fs::symlink_metadata(d.part_path()),
        Err(e) if e.kind() == ErrorKind::NotFound);
    d.finalizing
        && gone
        && std::fs::symlink_metadata(d.path())
            .is_ok_and(|m| m.is_file() && Some(m.len()) == d.expected_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Status;

    fn setup() -> (tempfile::TempDir, Store, Download) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db")).unwrap();
        let d = Download {
            id: "abc".into(),
            url: "http://h/f".into(),
            dest_dir: dir.path().into(),
            filename: "f.txt".into(),
            filename_fixed: false,
            status: Status::Verifying,
            expected_len: Some(4),
            committed_len: 4,
            ranges: Ranges::parse("0-4").unwrap(),
            validator: None,
            content_encoding: None,
            relinked: false,
            sha256: None,
            has_secrets: false,
            finalizing: false,
            notice: None,
            error: None,
            priority: Default::default(),
            rate_limit: None,
            chosen_kind: None,
            created_at: 0,
            updated_at: 0,
        };
        std::fs::write(d.part_path(), "data").unwrap();
        (dir, store, d)
    }

    #[test]
    fn crash_between_link_and_cleanup_makes_no_duplicate() {
        let (_dir, store, mut d) = setup();
        std::fs::hard_link(d.part_path(), d.path()).unwrap();
        finalize(&store, &mut d).unwrap();
        assert_eq!(d.filename, "f.txt");
        assert!(!d.part_path().exists());
        assert_eq!(std::fs::read(d.path()).unwrap(), b"data");
    }

    #[test]
    fn crash_after_the_move_is_recognised_as_done() {
        let (_dir, store, mut d) = setup();
        finalize(&store, &mut d).unwrap();
        // The saved record must be enough on its own; `d` was lost in the crash.
        let saved = store.find("abc").unwrap();
        assert!(already_finalized(&saved));
        std::fs::write(saved.path(), "something else").unwrap();
        assert!(!already_finalized(&saved));
    }

    #[test]
    fn a_strangers_file_is_not_mistaken_for_ours() {
        let (_dir, store, mut d) = setup();
        std::fs::write(d.path(), "mine").unwrap();
        assert!(!already_finalized(&d));
        finalize(&store, &mut d).unwrap();
        assert_eq!(d.filename, "f (1).txt");
        assert_eq!(std::fs::read(d.dest_dir.join("f.txt")).unwrap(), b"mine");
    }

    #[test]
    fn a_failed_write_keeps_what_was_written_before() {
        let (_dir, store, mut d) = setup();
        d.set_ranges(Ranges::default());
        store.save(&d).unwrap();
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let (tx, rx) = mpsc::channel(2);
        // No file can be this large, so the second write fails like a full disk.
        for offset in [0, u64::MAX - 10] {
            tx.try_send(Chunk {
                offset,
                bytes: Bytes::from_static(b"data"),
                memory: budget.clone().try_acquire_owned().unwrap(),
            })
            .ok()
            .unwrap();
        }
        drop(tx);
        let every = Checkpoints {
            bytes: u64::MAX,
            interval: Duration::MAX,
        };
        let result = write_chunks(open_part(&d).unwrap(), rx, &store, &d, &every, |_| {});
        assert!(matches!(result, Err(Error::File { .. })));
        assert_eq!(store.find("abc").unwrap().ranges.to_text(), "0-4");
        assert_eq!(budget.available_permits(), 2);
    }

    #[test]
    fn stopping_interrupts_hashing() {
        let (_dir, _store, d) = setup();
        assert_eq!(sha256(&d.part_path(), || true).unwrap(), None);
    }
}
