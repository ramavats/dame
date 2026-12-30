use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, Row, params};

use crate::segments::Ranges;
use crate::{Download, Error, Kind, Priority, Result, Status};

/// Each entry upgrades the schema by one version. Never edit a released entry.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE downloads (
    id               TEXT PRIMARY KEY,
    url              TEXT NOT NULL,
    dest_dir         TEXT NOT NULL,
    filename         TEXT NOT NULL,
    filename_fixed   INTEGER NOT NULL,
    status           TEXT NOT NULL,
    expected_len     INTEGER,
    committed_len    INTEGER NOT NULL,
    validator        TEXT,
    content_encoding TEXT,
    sha256           TEXT,
    has_secrets      INTEGER NOT NULL,
    finalizing       INTEGER NOT NULL,
    notice           TEXT,
    error            TEXT,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
) STRICT",
    "ALTER TABLE downloads ADD COLUMN priority INTEGER NOT NULL DEFAULT 1;
     ALTER TABLE downloads ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
     UPDATE downloads SET position = (
         SELECT COUNT(*) FROM downloads AS d
         WHERE (d.created_at, d.id) <= (downloads.created_at, downloads.id)
     );",
    "ALTER TABLE downloads ADD COLUMN ranges TEXT NOT NULL DEFAULT '';
     UPDATE downloads SET ranges = '0-' || committed_len WHERE committed_len > 0;",
    "ALTER TABLE downloads ADD COLUMN rate_limit INTEGER;",
    "ALTER TABLE downloads ADD COLUMN relinked INTEGER NOT NULL DEFAULT 0;",
    "ALTER TABLE downloads ADD COLUMN kind TEXT;",
];

pub(crate) struct Store(Mutex<Connection>);

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // A checkpoint must survive power loss once it is committed.
        conn.pragma_update(None, "synchronous", "FULL")?;
        let version = schema_version(&conn)?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
        }
        Ok(Store(Mutex::new(conn)))
    }

    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        schema_version(&conn)?;
        Ok(Store(Mutex::new(conn)))
    }

    /// The file was written by an older version and must be upgraded before use.
    pub fn is_outdated(path: &Path) -> Result<bool> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(schema_version(&conn)? < MIGRATIONS.len())
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Insert a record, or update one. Priority, position, speed limit and file type only change through
    /// their own methods, because running downloads save from an older copy.
    pub fn save(&self, d: &Download) -> Result<()> {
        let dir = d
            .dest_dir
            .to_str()
            .ok_or_else(|| Error::InvalidInput("destination folder is not valid Unicode".into()))?;
        self.conn().execute(
            "INSERT INTO downloads
             (id, url, dest_dir, filename, filename_fixed, status, expected_len, committed_len,
              validator, content_encoding, sha256, has_secrets, finalizing, notice, error,
              created_at, updated_at, priority, ranges, relinked, position)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,
                     (SELECT COALESCE(MAX(position), 0) + 1 FROM downloads))
             ON CONFLICT (id) DO UPDATE SET
              url = excluded.url, relinked = excluded.relinked,
              filename = excluded.filename, status = excluded.status,
              expected_len = excluded.expected_len, committed_len = excluded.committed_len,
              ranges = excluded.ranges,
              validator = excluded.validator, content_encoding = excluded.content_encoding,
              has_secrets = excluded.has_secrets, finalizing = excluded.finalizing,
              notice = excluded.notice, error = excluded.error,
              updated_at = excluded.updated_at",
            params![
                d.id,
                d.url,
                dir,
                d.filename,
                d.filename_fixed,
                d.status.as_str(),
                d.expected_len.map(|v| v as i64),
                d.committed_len as i64,
                d.validator,
                d.content_encoding,
                d.sha256,
                d.has_secrets,
                d.finalizing,
                d.notice,
                d.error,
                d.created_at,
                now(),
                d.priority as i64,
                d.ranges.to_text(),
                d.relinked,
            ],
        )?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn set_priority(&self, id: &str, priority: Priority) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET priority = ?2 WHERE id = ?1",
            params![id, priority as i64],
        )?;
        Ok(())
    }

    pub fn set_rate_limit(&self, id: &str, rate: Option<u64>) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET rate_limit = ?2 WHERE id = ?1",
            params![id, rate.map(|r| i64::try_from(r).unwrap_or(i64::MAX))],
        )?;
        Ok(())
    }

    pub fn set_kind(&self, id: &str, kind: Option<Kind>) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET kind = ?2 WHERE id = ?1",
            params![id, kind.map(Kind::as_str)],
        )?;
        Ok(())
    }

    /// Priority and position in the queue.
    pub fn order(&self, id: &str) -> Result<(Priority, i64)> {
        Ok(self.conn().query_row(
            "SELECT priority, position FROM downloads WHERE id = ?1",
            [id],
            |r| Ok((Priority::from_i64(r.get(0)?), r.get(1)?)),
        )?)
    }

    /// Record bytes that are already flushed to disk.
    pub fn checkpoint(&self, id: &str, committed: &Ranges) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET committed_len = ?2, ranges = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, committed.total() as i64, committed.to_text(), now()],
        )?;
        Ok(())
    }

    /// Downloads still marked active when the engine opens were cut off by a crash.
    /// Nobody asked them to stop, so they go back into the queue.
    pub fn mark_interrupted(&self) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE downloads SET status = 'queued', notice = 'interrupted'
             WHERE status IN ('downloading', 'verifying', 'retrying')",
            [],
        )?)
    }

    pub fn list(&self) -> Result<Vec<Download>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT * FROM downloads ORDER BY position")?;
        let rows = stmt.query_map([], from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Look up by ID or by an unambiguous prefix of one.
    pub fn find(&self, prefix: &str) -> Result<Download> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT * FROM downloads WHERE substr(id, 1, length(?1)) = ?1 AND ?1 <> '' LIMIT 2",
        )?;
        let mut rows = stmt
            .query_map([prefix], from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        match rows.len() {
            0 => Err(Error::NotFound(prefix.into())),
            1 => Ok(rows.remove(0)),
            _ => Err(Error::Ambiguous(prefix.into())),
        }
    }
}

fn schema_version(conn: &Connection) -> Result<usize> {
    let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    match usize::try_from(v) {
        Ok(n) if n <= MIGRATIONS.len() => Ok(n),
        _ => Err(Error::NewerSchema(v)),
    }
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<Download> {
    let status: String = r.get("status")?;
    let invalid = |column: &str, value: &str| {
        rusqlite::Error::InvalidColumnType(
            0,
            format!("{column} '{value}'"),
            rusqlite::types::Type::Text,
        )
    };
    let text: String = r.get("ranges")?;
    let ranges = Ranges::parse(&text).ok_or_else(|| invalid("ranges", &text))?;
    Ok(Download {
        id: r.get("id")?,
        url: r.get("url")?,
        dest_dir: r.get::<_, String>("dest_dir")?.into(),
        filename: r.get("filename")?,
        filename_fixed: r.get("filename_fixed")?,
        status: Status::parse(&status).ok_or_else(|| invalid("status", &status))?,
        expected_len: r.get::<_, Option<i64>>("expected_len")?.map(|v| v as u64),
        committed_len: ranges.total(),
        ranges,
        validator: r.get("validator")?,
        content_encoding: r.get("content_encoding")?,
        relinked: r.get("relinked")?,
        sha256: r.get("sha256")?,
        has_secrets: r.get("has_secrets")?,
        finalizing: r.get("finalizing")?,
        notice: r.get("notice")?,
        error: r.get("error")?,
        priority: Priority::from_i64(r.get("priority")?),
        rate_limit: r.get::<_, Option<i64>>("rate_limit")?.map(|v| v as u64),
        chosen_kind: r
            .get::<_, Option<String>>("kind")?
            .and_then(|k| Kind::parse(&k)),
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_a_version_1_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        for (id, created) in [("newer", 20), ("older", 10)] {
            conn.execute(
                "INSERT INTO downloads VALUES
                 (?1,'http://h/f','/d','f',0,'paused',9,5,'\"v\"',NULL,NULL,0,0,NULL,NULL,?2,?2)",
                params![id, created],
            )
            .unwrap();
        }
        drop(conn);

        assert!(Store::is_outdated(&path).unwrap());
        let store = Store::open(&path).unwrap();
        assert!(!Store::is_outdated(&path).unwrap());
        let all = store.list().unwrap();
        assert_eq!([&all[0].id, &all[1].id], ["older", "newer"]);
        assert_eq!(
            (all[0].committed_len, all[0].priority),
            (5, Priority::Normal)
        );
        assert_eq!(all[0].ranges.gaps(Some(9)), [(5, 9)]);
        assert_eq!(store.order("newer").unwrap(), (Priority::Normal, 2));

        // A save from a stale copy must not undo a priority change.
        store.set_priority("older", Priority::High).unwrap();
        store.save(&all[0]).unwrap();
        assert_eq!(store.order("older").unwrap(), (Priority::High, 1));
    }
}
