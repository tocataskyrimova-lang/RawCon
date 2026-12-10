//! Local work journal on the processed disk: `.photon_work.sqlite`.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::identity::blake_hex_short;

pub const WORK_DB_FILENAME: &str = ".photon_work.sqlite";

pub fn work_journal_path(root: &Path) -> PathBuf {
    root.join(WORK_DB_FILENAME)
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    crate::datetime::from_unix_seconds(secs).format()
}

pub struct WorkJournal {
    conn: Connection,
    path: PathBuf,
}

/// One conversion-done journal row (В1-2 batching unit).
#[derive(Clone, Debug)]
pub struct ConversionMark {
    pub relative_path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub profile_id: String,
    pub output_rel_path: String,
}

#[derive(Clone, Debug)]
pub struct MoveRow {
    pub seq: i64,
    pub src_path: String,
    pub dst_path: String,
}

impl WorkJournal {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        // В1-2: WAL + synchronous=NORMAL. The work journal is a Resume
        // accelerator, not the source of truth (stat identity + output
        // files are), so losing the last uncommitted batch on power loss
        // only redoes a few conversions — while FULL-sync autocommit cost
        // an fsync per converted file.
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversions (
                relative_path TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                profile_id TEXT NOT NULL,
                output_rel_path TEXT,
                output_sha256 TEXT,
                status TEXT NOT NULL DEFAULT 'DONE',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (relative_path, size, mtime_ns, profile_id)
            );
            CREATE TABLE IF NOT EXISTS move_plan (
                plan_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                src_path TEXT NOT NULL,
                dst_path TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'raw',
                status TEXT NOT NULL DEFAULT 'PENDING',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (plan_id, seq)
            );
            CREATE INDEX IF NOT EXISTS idx_move_status ON move_plan(status);",
        )?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// Open a second connection to the same journal file (worker threads).
    pub fn reopen(&self) -> rusqlite::Result<WorkJournal> {
        Self::open(&self.path)
    }

    pub fn is_conversion_done(
        &self,
        relative_path: &str,
        size: u64,
        mtime_ns: i128,
        profile_id: &str,
    ) -> rusqlite::Result<Option<(Option<String>, Option<String>)>> {
        let row = self
            .conn
            .query_row(
                "SELECT output_rel_path, output_sha256 FROM conversions
                 WHERE relative_path=? AND size=? AND mtime_ns=? AND profile_id=? AND status='DONE'",
                params![relative_path, size as i64, mtime_ns as i64, profile_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    #[allow(dead_code)] // single-row form kept for tests/callers; hot path batches
    pub fn mark_conversion_done(
        &self,
        relative_path: &str,
        size: u64,
        mtime_ns: i128,
        profile_id: &str,
        output_rel_path: &str,
        output_sha256: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO conversions (relative_path,size,mtime_ns,profile_id,output_rel_path,output_sha256,status,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,'DONE',?7)
             ON CONFLICT(relative_path,size,mtime_ns,profile_id) DO UPDATE SET
                output_rel_path=excluded.output_rel_path,
                output_sha256=excluded.output_sha256,
                status='DONE', updated_at=excluded.updated_at",
            params![relative_path, size as i64, mtime_ns as i64, profile_id, output_rel_path, output_sha256, now_iso()],
        )?;
        Ok(())
    }

    /// В1-2: batch version of mark_conversion_done — one transaction for
    /// the whole slice instead of one autocommit (fsync) per file.
    pub fn mark_conversions_done(&self, rows: &[ConversionMark]) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        let tx = self.conn.unchecked_transaction()?;
        for r in rows {
            tx.execute(
                "INSERT INTO conversions (relative_path,size,mtime_ns,profile_id,output_rel_path,output_sha256,status,updated_at)
                 VALUES (?1,?2,?3,?4,?5,NULL,'DONE',?6)
                 ON CONFLICT(relative_path,size,mtime_ns,profile_id) DO UPDATE SET
                    output_rel_path=excluded.output_rel_path,
                    output_sha256=excluded.output_sha256,
                    status='DONE', updated_at=excluded.updated_at",
                params![r.relative_path, r.size as i64, r.mtime_ns as i64, r.profile_id, r.output_rel_path, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn new_plan_id() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = format!("{}:{}", std::process::id(), nanos);
        format!("ORG_{}", blake_hex_short(seed.as_bytes(), 12))
    }

    pub fn create_move_plan(
        &self,
        plan_id: &str,
        items: &[(String, String, String)],
    ) -> rusqlite::Result<()> {
        let now = now_iso();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM move_plan WHERE plan_id=?1", params![plan_id])?;
        for (i, (src, dst, kind)) in items.iter().enumerate() {
            tx.execute(
                "INSERT INTO move_plan (plan_id,seq,src_path,dst_path,kind,status,updated_at) VALUES (?1,?2,?3,?4,?5,'PENDING',?6)",
                params![plan_id, i as i64, src, dst, kind, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn row_to_move(r: &rusqlite::Row) -> rusqlite::Result<MoveRow> {
        Ok(MoveRow {
            seq: r.get("seq")?,
            src_path: r.get("src_path")?,
            dst_path: r.get("dst_path")?,
        })
    }

    pub fn list_plan(&self, plan_id: &str) -> rusqlite::Result<Vec<MoveRow>> {
        let mut st = self
            .conn
            .prepare("SELECT * FROM move_plan WHERE plan_id=?1 ORDER BY seq")?;
        let rows = st.query_map(params![plan_id], Self::row_to_move)?;
        rows.collect()
    }

    pub fn pending_rows(&self, plan_id: Option<&str>) -> rusqlite::Result<Vec<MoveRow>> {
        let mut out = Vec::new();
        if let Some(pid) = plan_id {
            let mut st = self.conn.prepare(
                "SELECT * FROM move_plan WHERE plan_id=?1 AND status='PENDING' ORDER BY seq",
            )?;
            let rows = st.query_map(params![pid], Self::row_to_move)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut st = self
                .conn
                .prepare("SELECT * FROM move_plan WHERE status='PENDING' ORDER BY plan_id, seq")?;
            let rows = st.query_map([], Self::row_to_move)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    pub fn unfinished_plan_id(&self) -> Option<String> {
        self.conn
            .query_row(
                "SELECT plan_id FROM move_plan WHERE status='PENDING' GROUP BY plan_id ORDER BY MAX(updated_at) DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn mark_moved(&self, plan_id: &str, seq: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE move_plan SET status='MOVED', updated_at=?1 WHERE plan_id=?2 AND seq=?3",
            params![now_iso(), plan_id, seq],
        )?;
        Ok(())
    }

    pub fn plan_stats(&self, plan_id: &str) -> (i64, i64) {
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM move_plan WHERE plan_id=?1",
                params![plan_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let moved: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM move_plan WHERE plan_id=?1 AND status='MOVED'",
                params![plan_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        (total, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rawcon-journal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join(WORK_DB_FILENAME);
        let j = WorkJournal::open(&db).unwrap();
        assert!(j
            .is_conversion_done("a/b.jpg", 1, 2, "P")
            .unwrap()
            .is_none());
        j.mark_conversion_done("a/b.jpg", 1, 2, "P", "a/Img/b.jpg", None)
            .unwrap();
        assert!(j
            .is_conversion_done("a/b.jpg", 1, 2, "P")
            .unwrap()
            .is_some());
        let pid = WorkJournal::new_plan_id();
        j.create_move_plan(&pid, &[("s".into(), "d".into(), "raw".into())])
            .unwrap();
        assert_eq!(j.unfinished_plan_id().as_deref(), Some(pid.as_str()));
        j.mark_moved(&pid, 0).unwrap();
        assert!(j.unfinished_plan_id().is_none());

        // В1-2: batched marks land in one transaction and are readable back.
        let batch: Vec<ConversionMark> = (0..3)
            .map(|i| ConversionMark {
                relative_path: format!("b/{i}.arw"),
                size: 10 + i,
                mtime_ns: 20 + i as i128,
                profile_id: "P".into(),
                output_rel_path: format!("b/Img/{i}.jpg"),
            })
            .collect();
        j.mark_conversions_done(&batch).unwrap();
        for r in &batch {
            assert!(j
                .is_conversion_done(&r.relative_path, r.size, r.mtime_ns, &r.profile_id)
                .unwrap()
                .is_some());
        }
        j.mark_conversions_done(&[]).unwrap(); // empty batch is a no-op
        let _ = std::fs::remove_dir_all(&dir);
    }
}
