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

/// One scan-index row: EXIF metadata cached by `(rel_path, size, mtime_ns)`
/// so a repeat scan of an unchanged tree does not re-read file heads.
/// Keyed by rel_path alone (like the scan identity); a size/mtime change
/// makes the row stale and forces a fresh EXIF read.
#[derive(Clone, Debug, PartialEq)]
pub struct CachedScanRow {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub is_raw: bool,
    pub rejected: bool,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub lens: Option<String>,
    pub capture_time: Option<String>,
    pub capture_source: Option<String>,
    pub capture_confidence: Option<String>,
    pub iso: Option<i64>,
    pub exposure_time: Option<String>,
    pub f_number: Option<f64>,
    pub orientation: u32,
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
            CREATE INDEX IF NOT EXISTS idx_move_status ON move_plan(status);
            CREATE TABLE IF NOT EXISTS scan_cache (
                rel_path TEXT PRIMARY KEY,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                is_raw INTEGER NOT NULL,
                rejected INTEGER NOT NULL DEFAULT 0,
                make TEXT,
                model TEXT,
                serial TEXT,
                lens TEXT,
                capture_time TEXT,
                capture_source TEXT,
                capture_confidence TEXT,
                iso INTEGER,
                exposure_time TEXT,
                f_number REAL,
                orientation INTEGER NOT NULL DEFAULT 1
            );",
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

    /// Load the whole scan index keyed by rel_path.
    pub fn load_scan_cache(
        &self,
    ) -> rusqlite::Result<std::collections::HashMap<String, CachedScanRow>> {
        let mut st = self.conn.prepare(
            "SELECT rel_path,size,mtime_ns,is_raw,rejected,make,model,serial,lens,capture_time,capture_source,capture_confidence,iso,exposure_time,f_number,orientation FROM scan_cache",
        )?;
        let rows = st.query_map([], |r| {
            Ok(CachedScanRow {
                rel_path: r.get(0)?,
                size: r.get::<_, i64>(1)? as u64,
                mtime_ns: r.get::<_, i64>(2)? as i128,
                is_raw: r.get::<_, i64>(3)? != 0,
                rejected: r.get::<_, i64>(4)? != 0,
                make: r.get(5)?,
                model: r.get(6)?,
                serial: r.get(7)?,
                lens: r.get(8)?,
                capture_time: r.get(9)?,
                capture_source: r.get(10)?,
                capture_confidence: r.get(11)?,
                iso: r.get(12)?,
                exposure_time: r.get(13)?,
                f_number: r.get(14)?,
                orientation: r.get::<_, i64>(15)? as u32,
            })
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let row = row?;
            map.insert(row.rel_path.clone(), row);
        }
        Ok(map)
    }

    /// Batch-upsert changed/new index rows in one transaction.
    pub fn upsert_scan_cache(&self, rows: &[CachedScanRow]) -> rusqlite::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT INTO scan_cache (rel_path,size,mtime_ns,is_raw,rejected,make,model,serial,lens,capture_time,capture_source,capture_confidence,iso,exposure_time,f_number,orientation)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
                 ON CONFLICT(rel_path) DO UPDATE SET size=excluded.size,mtime_ns=excluded.mtime_ns,is_raw=excluded.is_raw,rejected=excluded.rejected,make=excluded.make,model=excluded.model,serial=excluded.serial,lens=excluded.lens,capture_time=excluded.capture_time,capture_source=excluded.capture_source,capture_confidence=excluded.capture_confidence,iso=excluded.iso,exposure_time=excluded.exposure_time,f_number=excluded.f_number,orientation=excluded.orientation",
            )?;
            for r in rows {
                st.execute(params![
                    r.rel_path,
                    r.size as i64,
                    r.mtime_ns as i64,
                    r.is_raw as i64,
                    r.rejected as i64,
                    r.make,
                    r.model,
                    r.serial,
                    r.lens,
                    r.capture_time,
                    r.capture_source,
                    r.capture_confidence,
                    r.iso,
                    r.exposure_time,
                    r.f_number,
                    r.orientation as i64,
                ])?;
            }
        }
        tx.commit()
    }

    /// Delete index rows whose rel_path is absent from the current scan.
    pub fn delete_scan_cache_missing(
        &self,
        keep: &std::collections::HashSet<String>,
    ) -> rusqlite::Result<()> {
        let existing: Vec<String> = {
            let mut st = self.conn.prepare("SELECT rel_path FROM scan_cache")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let stale: Vec<String> = existing.into_iter().filter(|k| !keep.contains(k)).collect();
        if stale.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for k in &stale {
            tx.execute("DELETE FROM scan_cache WHERE rel_path=?1", params![k])?;
        }
        tx.commit()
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

    #[test]
    fn scan_cache_roundtrip_upsert_and_prune() {
        let dir = std::env::temp_dir().join(format!("rawcon-journal-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let j = WorkJournal::open(&dir.join(WORK_DB_FILENAME)).unwrap();
        let row = |rel: &str, rejected: bool| CachedScanRow {
            rel_path: rel.into(),
            size: 100,
            mtime_ns: 42,
            is_raw: true,
            rejected,
            make: Some("SONY".into()),
            model: Some("ILCE-7M2".into()),
            serial: None,
            lens: None,
            capture_time: Some("2017-08-26 19:28:28".into()),
            capture_source: Some("EXIF_DATETIME_ORIGINAL".into()),
            capture_confidence: Some("HIGH".into()),
            iso: Some(125),
            exposure_time: Some("1/100".into()),
            f_number: Some(4.0),
            orientation: 1,
        };
        j.upsert_scan_cache(&[row("a/DSC1.ARW", false), row("a/bad.jpg", true)])
            .unwrap();
        let loaded = j.load_scan_cache().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["a/DSC1.ARW"].iso, Some(125));
        assert!(loaded["a/bad.jpg"].rejected);
        // Upsert updates an existing rel_path in place.
        let mut upd = row("a/DSC1.ARW", false);
        upd.iso = Some(800);
        upd.mtime_ns = 43;
        j.upsert_scan_cache(&[upd]).unwrap();
        let loaded = j.load_scan_cache().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["a/DSC1.ARW"].iso, Some(800));
        // Prune everything not in the keep set.
        let keep: std::collections::HashSet<String> =
            ["a/DSC1.ARW".to_string()].into_iter().collect();
        j.delete_scan_cache_missing(&keep).unwrap();
        let loaded = j.load_scan_cache().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("a/DSC1.ARW"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
