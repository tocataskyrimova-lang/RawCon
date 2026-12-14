//! Stage-3 assembler: build the portable RawCon node on a target disk.
//!
//! Registers originals in the central SQLite DB by fast stat identity
//! (volume + relative path + size + mtime), copies only Img derivatives
//! into central PHOTO/, and links RAW+JPEG pairs into single frames.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::datetime;
use crate::identity::{
    blake_hex_short, make_asset_id, make_frame_id, make_photo_id_from_digest, stat_digest,
};
use crate::job::JobControl;
use crate::scanner::{scan_light_with, Kind, LightFile, ScanOptions};
use crate::sessions::{associate, AssocCand};
use crate::volume::{inspect_path_volume, register_or_match};

type PhotoSessRow = (
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
);
type SessManifestRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
);

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, description TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS volumes (volume_id TEXT PRIMARY KEY, volume_guid TEXT, volume_serial TEXT, device_serial TEXT, label TEXT, filesystem TEXT, mount_point TEXT, capacity_bytes INTEGER, free_bytes INTEGER, status TEXT NOT NULL DEFAULT 'UNKNOWN', last_seen_at TEXT NOT NULL, notes TEXT);
CREATE TABLE IF NOT EXISTS sessions (session_id TEXT PRIMARY KEY, short_id TEXT NOT NULL UNIQUE, session_fingerprint TEXT NOT NULL UNIQUE, current_boundary_fingerprint TEXT NOT NULL, first_frame_sha256 TEXT NOT NULL, last_frame_sha256 TEXT NOT NULL, started_at TEXT, ended_at TEXT, photo_count INTEGER NOT NULL DEFAULT 0, date_folder TEXT NOT NULL, relative_dir TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'ACTIVE', created_at TEXT NOT NULL, updated_at TEXT NOT NULL, completeness_status TEXT NOT NULL DEFAULT 'COMPLETE_FOR_SCANNED_SOURCES', raw_count INTEGER NOT NULL DEFAULT 0, jpeg_count INTEGER NOT NULL DEFAULT 0, jxl_count INTEGER NOT NULL DEFAULT 0, camera_model TEXT);
CREATE TABLE IF NOT EXISTS session_aliases (id INTEGER PRIMARY KEY AUTOINCREMENT, old_session_id TEXT NOT NULL, new_session_id TEXT NOT NULL, reason TEXT NOT NULL, created_at TEXT NOT NULL, FOREIGN KEY (new_session_id) REFERENCES sessions(session_id) ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS photos (photo_id TEXT PRIMARY KEY, sha256 TEXT NOT NULL UNIQUE, file_size INTEGER NOT NULL, capture_time TEXT, capture_time_source TEXT NOT NULL, capture_time_confidence TEXT NOT NULL, camera_make TEXT, camera_model TEXT, camera_serial TEXT, lens_model TEXT, iso INTEGER, exposure_time TEXT, f_number REAL, orientation INTEGER DEFAULT 1, session_id TEXT, frame_seq INTEGER, created_at TEXT NOT NULL, frame_id TEXT, asset_id TEXT, FOREIGN KEY (session_id) REFERENCES sessions(session_id) ON DELETE SET NULL);
CREATE TABLE IF NOT EXISTS original_locations (location_id INTEGER PRIMARY KEY AUTOINCREMENT, photo_id TEXT NOT NULL, volume_id TEXT NOT NULL, relative_path TEXT NOT NULL, original_filename TEXT NOT NULL, current_filename TEXT NOT NULL, file_size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, sidecars_json TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'ONLINE', first_seen_at TEXT NOT NULL, last_seen_at TEXT NOT NULL, last_verified_scan_id TEXT, UNIQUE (volume_id, relative_path), FOREIGN KEY (photo_id) REFERENCES photos(photo_id) ON DELETE CASCADE, FOREIGN KEY (volume_id) REFERENCES volumes(volume_id) ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS conversion_profiles (profile_id TEXT PRIMARY KEY, name TEXT NOT NULL, format TEXT NOT NULL, long_edge_px INTEGER, quality INTEGER, subsampling TEXT, backend_pref TEXT NOT NULL, version TEXT NOT NULL, params_json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS derivatives (derivative_id INTEGER PRIMARY KEY AUTOINCREMENT, photo_id TEXT NOT NULL, profile_id TEXT NOT NULL, relative_path TEXT NOT NULL UNIQUE, format TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL, file_size INTEGER NOT NULL, sha256 TEXT NOT NULL, has_exif INTEGER NOT NULL DEFAULT 1, has_icc INTEGER NOT NULL DEFAULT 1, verified_at TEXT NOT NULL, UNIQUE (photo_id, profile_id), FOREIGN KEY (photo_id) REFERENCES photos(photo_id) ON DELETE CASCADE, FOREIGN KEY (profile_id) REFERENCES conversion_profiles(profile_id));
CREATE TABLE IF NOT EXISTS scan_runs (scan_id TEXT PRIMARY KEY, volume_id TEXT NOT NULL, source_path TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT, files_found INTEGER NOT NULL DEFAULT 0, new_photos INTEGER NOT NULL DEFAULT 0, duplicates INTEGER NOT NULL DEFAULT 0, errors INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL, FOREIGN KEY (volume_id) REFERENCES volumes(volume_id));
CREATE TABLE IF NOT EXISTS import_jobs (job_id TEXT PRIMARY KEY, photo_id TEXT, source_volume_id TEXT NOT NULL, source_rel_path TEXT NOT NULL, profile_id TEXT NOT NULL, state TEXT NOT NULL, temp_path TEXT, target_rel_path TEXT, error_message TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS operation_journal (seq INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL, operation TEXT NOT NULL, entity_type TEXT NOT NULL, entity_id TEXT NOT NULL, details_json TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS rename_plans (plan_id TEXT PRIMARY KEY, created_at TEXT NOT NULL, total_items INTEGER NOT NULL, conflicts_count INTEGER NOT NULL, plan_json_path TEXT NOT NULL, plan_csv_path TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'DRY_RUN');
CREATE TABLE IF NOT EXISTS discovery_candidates (candidate_id TEXT PRIMARY KEY, scan_id TEXT NOT NULL, volume_id TEXT NOT NULL, relative_path TEXT NOT NULL, filename TEXT NOT NULL, file_size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, sha256 TEXT, ext TEXT NOT NULL, classification TEXT NOT NULL, reason TEXT NOT NULL, capture_time TEXT, camera_make TEXT, camera_model TEXT, camera_serial TEXT, frame_number INTEGER, paired_photo_id TEXT, status TEXT NOT NULL DEFAULT 'PENDING', created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS raw_jpeg_associations (id INTEGER PRIMARY KEY AUTOINCREMENT, raw_photo_id TEXT NOT NULL, jpeg_photo_id TEXT NOT NULL, association_type TEXT NOT NULL, confidence REAL NOT NULL, reason TEXT NOT NULL, created_at TEXT NOT NULL, UNIQUE (raw_photo_id, jpeg_photo_id));
CREATE TABLE IF NOT EXISTS frames (frame_id TEXT PRIMARY KEY, session_id TEXT, capture_time TEXT, camera_model TEXT, camera_serial TEXT, frame_number INTEGER, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS assets (asset_id TEXT PRIMARY KEY, frame_id TEXT NOT NULL, photo_id TEXT, asset_role TEXT NOT NULL, format TEXT NOT NULL, sha256 TEXT NOT NULL, file_size INTEGER NOT NULL, is_derivative INTEGER NOT NULL DEFAULT 0, relative_path TEXT, created_at TEXT NOT NULL, FOREIGN KEY (frame_id) REFERENCES frames(frame_id) ON DELETE CASCADE);
CREATE INDEX IF NOT EXISTS idx_photos_sha256 ON photos(sha256);
CREATE INDEX IF NOT EXISTS idx_photos_session_id ON photos(session_id);
CREATE INDEX IF NOT EXISTS idx_orig_photo_id ON original_locations(photo_id);
CREATE INDEX IF NOT EXISTS idx_assets_photo ON assets(photo_id);
"#;

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    datetime::from_unix_seconds(secs).format()
}

fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.execute_batch(SCHEMA_SQL)?;
    // Seed the six historical profiles (FK targets for derivatives).
    for (pid, name, fmt, le, q, sub, bp, params) in [
        (
            "COMPACT",
            "Compact JXL",
            "JXL",
            Some(2560),
            Some(75),
            "4:4:4",
            "CPU",
            "{\"effort\":5}",
        ),
        (
            "BALANCED",
            "Balanced JXL",
            "JXL",
            Some(2560),
            Some(85),
            "4:4:4",
            "CPU",
            "{\"effort\":5}",
        ),
        (
            "UNIVERSAL",
            "Universal JPEG",
            "JPEG",
            Some(2560),
            Some(85),
            "4:2:0",
            "AUTO",
            "{\"subsampling\":2}",
        ),
        (
            "QUALITY",
            "Quality JPEG 4:4:4",
            "JPEG",
            Some(2560),
            Some(85),
            "4:4:4",
            "CPU",
            "{\"subsampling\":0}",
        ),
        (
            "ALTERNATIVE",
            "Alternative AVIF",
            "AVIF",
            Some(2560),
            Some(60),
            "4:2:0",
            "CPU",
            "{\"speed\":6}",
        ),
        (
            "INSTANT",
            "Instant Embedded JPEG",
            "JPEG",
            None,
            None,
            "4:2:0",
            "CPU",
            "{\"embedded\":true}",
        ),
    ] {
        conn.execute(
            "INSERT OR IGNORE INTO conversion_profiles (profile_id,name,format,long_edge_px,quality,subsampling,backend_pref,version,params_json) VALUES (?1,?2,?3,?4,?5,?6,?7,'1.0',?8)",
            params![pid, name, fmt, le, q, sub, bp, params],
        )?;
    }
    Ok(conn)
}

fn converted_for(src: &Path) -> Option<PathBuf> {
    let mut dirs = vec![src.parent()?.join("Img")];
    if src
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy() == "Оригиналы")
        .unwrap_or(false)
    {
        if let Some(parent) = src.parent().and_then(|p| p.parent()) {
            dirs.push(parent.join("Img"));
        }
    }
    for d in dirs {
        if !d.exists() {
            continue;
        }
        for ext in [".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png"] {
            let cand = d.join(format!(
                "{}{}",
                src.file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                ext
            ));
            if cand.exists() && cand.canonicalize().ok() != src.canonicalize().ok() {
                return Some(cand);
            }
        }
    }
    None
}

fn fmt_by_ext(ext: &str) -> &'static str {
    match ext {
        ".jxl" => "JXL",
        ".avif" => "AVIF",
        ".tif" | ".tiff" => "TIFF",
        ".png" => "PNG",
        _ => "JPEG",
    }
}

fn seeded_profile_for_fmt(fmt: &str) -> &'static str {
    match fmt {
        "JXL" => "BALANCED",
        "AVIF" => "ALTERNATIVE",
        "TIFF" | "PNG" => "INSTANT",
        _ => "UNIVERSAL",
    }
}

fn journal_profile_for(source_root: &Path, converted: &Path) -> Option<String> {
    let db_path = source_root.join(".photon_work.sqlite");
    if !db_path.exists() {
        return None;
    }
    let conn =
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let rel = converted
        .strip_prefix(source_root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| converted.to_string_lossy().replace('\\', "/"));
    let sig: Option<String> = conn
        .query_row(
            "SELECT profile_id FROM conversions WHERE output_rel_path=?1 ORDER BY updated_at DESC LIMIT 1",
            params![rel],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    sig.and_then(|s| {
        let head = s.split('|').next().unwrap_or("").to_string();
        if head.is_empty() {
            None
        } else {
            Some(head)
        }
    })
}

/// Sibling name used when the destination binary is locked (running):
/// `rawcon.new.exe` next to `rawcon.exe`, swapped in at next startup.
pub fn pending_exe_path(exe: &Path) -> PathBuf {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "rawcon".into());
    let ext = exe
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = if ext.is_empty() {
        format!("{stem}.new")
    } else {
        format!("{stem}.new.{ext}")
    };
    exe.with_file_name(name)
}

/// В1-9: deploy the binary, updating an outdated copy in the node instead
/// of leaving it stale. Actions: "copied" (was missing), "updated" (was
/// outdated — direct copy, or staged as `.new` when the destination is
/// locked), "up_to_date", "failed".
pub fn deploy_from(exe_src: &Path, target_root: &Path) -> &'static str {
    let Ok(exe_src) = exe_src.canonicalize() else {
        return "failed";
    };
    let target = target_root
        .canonicalize()
        .unwrap_or_else(|_| target_root.to_path_buf());
    if std::fs::create_dir_all(&target).is_err() {
        return "failed";
    }
    let exe_dst = target.join(exe_src.file_name().unwrap_or_default());
    if exe_dst == exe_src {
        return "up_to_date"; // already running from the node itself
    }
    let src_meta = match std::fs::metadata(&exe_src) {
        Ok(m) => m,
        Err(_) => return "failed",
    };
    if exe_dst.exists() {
        if let Ok(dst_meta) = std::fs::metadata(&exe_dst) {
            // Size + mtime (1 s tolerance for FILETIME truncation when we
            // stamp the copy) decide freshness.
            let same_mtime = match (src_meta.modified(), dst_meta.modified()) {
                (Ok(a), Ok(b)) => a
                    .duration_since(b)
                    .map(|d| d.as_secs() <= 1)
                    .unwrap_or_else(|_| {
                        b.duration_since(a)
                            .map(|d| d.as_secs() <= 1)
                            .unwrap_or(false)
                    }),
                _ => false,
            };
            if dst_meta.len() == src_meta.len() && same_mtime {
                return "up_to_date";
            }
        }
        // Outdated: overwrite directly; a running destination is locked on
        // Windows, so stage rawcon.new.exe for the next-start swap.
        if copy_and_stamp(&exe_src, &exe_dst) {
            return "updated";
        }
        let pending = pending_exe_path(&exe_dst);
        if copy_and_stamp(&exe_src, &pending) {
            return "updated";
        }
        return "failed";
    }
    if copy_and_stamp(&exe_src, &exe_dst) {
        "copied"
    } else {
        "failed"
    }
}

fn copy_and_stamp(src: &Path, dst: &Path) -> bool {
    if std::fs::copy(src, dst).is_err() {
        return false;
    }
    if let Ok(m) = std::fs::metadata(src) {
        if let Ok(modified) = m.modified() {
            set_mtime(dst, modified);
        }
    }
    true
}

/// Set a file's mtime (best effort; used so deploy freshness compares
/// equal on the next run). FILETIME granularity is 100 ns.
#[cfg(windows)]
fn set_mtime(path: &Path, when: std::time::SystemTime) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, SetFileTime, FILE_GENERIC_WRITE};
    let Ok(dur) = when.duration_since(std::time::UNIX_EPOCH) else {
        return;
    };
    let units = (dur.as_secs() + 11_644_473_600) * 10_000_000 + (dur.subsec_nanos() / 100) as u64;
    let ft = FILETIME {
        dwLowDateTime: units as u32,
        dwHighDateTime: (units >> 32) as u32,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let h = CreateFileW(
            wide.as_ptr(),
            FILE_GENERIC_WRITE,
            0,
            std::ptr::null_mut(),
            3, // OPEN_EXISTING
            0,
            std::ptr::null_mut(),
        );
        if h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return;
        }
        let _ = SetFileTime(h, std::ptr::null(), std::ptr::null(), &ft);
        let _ = windows_sys::Win32::Foundation::CloseHandle(h);
    }
}

#[cfg(not(windows))]
fn set_mtime(_path: &Path, _when: std::time::SystemTime) {}

struct SessRow {
    session_id: String,
    started_at: Option<String>,
    ended_at: Option<String>,
    date_folder: String,
}

fn allocate_session_id(
    conn: &Connection,
    first_digest: &str,
    last_digest: &str,
) -> rusqlite::Result<(String, String, String)> {
    let fp = blake_hex_short(format!("{first_digest}:{last_digest}").as_bytes(), 32);
    for len in [8usize, 10, 12, 16] {
        let short = fp[..len].to_uppercase();
        let sid = format!("SHOOT_{short}");
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM sessions WHERE session_id=?1 OR short_id=?2",
                params![sid, short],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok((sid, short, fp));
        }
    }
    let short = fp[..20].to_uppercase();
    Ok((format!("SHOOT_{short}"), short, fp))
}

fn dominant_camera(conn: &Connection, sid: &str) -> Option<String> {
    conn.query_row(
        "SELECT camera_model FROM photos WHERE session_id=?1 AND camera_model IS NOT NULL GROUP BY camera_model ORDER BY COUNT(*) DESC LIMIT 1",
        params![sid],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .filter(|s| !s.is_empty())
}

fn update_session_camera(conn: &Connection, sid: &str) -> rusqlite::Result<()> {
    if let Some(cam) = dominant_camera(conn, sid) {
        conn.execute(
            "UPDATE sessions SET camera_model=?1 WHERE session_id=?2",
            params![cam, sid],
        )?;
    }
    Ok(())
}

fn create_session(
    conn: &Connection,
    cl: &[(String, String, Option<String>)], // (photo_id, digest, capture)
    unknown: bool,
) -> rusqlite::Result<SessRow> {
    let now = now_iso();
    let (sid, short, fp) = allocate_session_id(conn, &cl[0].1, &cl[cl.len() - 1].1)?;
    let (date_folder, rel_dir, started, ended) = if unknown {
        (
            "UNKNOWN_DATE".to_string(),
            format!("PHOTO/UNKNOWN_DATE/{sid}"),
            None,
            None,
        )
    } else {
        let started = cl.first().and_then(|c| c.2.clone());
        let ended = cl.last().and_then(|c| c.2.clone());
        let day = started.clone().unwrap_or_default();
        let day10 = &day[..10.min(day.len())];
        (
            format!("{}/{}", &day10[..4], &day10[5..7]),
            format!(
                "PHOTO/{}/{}/{}_{}",
                &day10[..4],
                &day10[5..7],
                &day10[..10],
                sid
            ),
            started,
            ended,
        )
    };
    conn.execute(
        "INSERT INTO sessions (session_id,short_id,session_fingerprint,current_boundary_fingerprint,first_frame_sha256,last_frame_sha256,started_at,ended_at,photo_count,date_folder,relative_dir,status,created_at,updated_at)
         VALUES (?1,?2,?3,?3,?4,?5,?6,?7,?8,?9,?10,'ACTIVE',?11,?11)",
        params![sid, short, fp, cl[0].1, cl[cl.len() - 1].1, started, ended, cl.len() as i64, date_folder, rel_dir, now],
    )?;
    for (i, (pid, _, _)) in cl.iter().enumerate() {
        conn.execute(
            "UPDATE photos SET session_id=?1, frame_seq=?2 WHERE photo_id=?3",
            params![sid, (i + 1) as i64, pid],
        )?;
    }
    update_session_camera(conn, &sid)?;
    Ok(SessRow {
        session_id: sid,
        started_at: cl.first().and_then(|c| c.2.clone()),
        ended_at: cl.last().and_then(|c| c.2.clone()),
        date_folder: if unknown {
            "UNKNOWN_DATE".into()
        } else {
            cl.first()
                .and_then(|c| c.2.clone())
                .map(|d| format!("{}/{}", &d[..4], &d[5..7]))
                .unwrap_or_default()
        },
    })
}

fn attach_to_existing(
    conn: &Connection,
    target_sid: &str,
    cl: &[(String, String, Option<String>)],
) -> rusqlite::Result<()> {
    let mut seq: i64 = conn.query_row(
        "SELECT COALESCE(MAX(frame_seq),0) FROM photos WHERE session_id=?1",
        params![target_sid],
        |r| r.get(0),
    )?;
    for (pid, _, _) in cl {
        seq += 1;
        conn.execute(
            "UPDATE photos SET session_id=?1, frame_seq=?2 WHERE photo_id=?3",
            params![target_sid, seq, pid],
        )?;
    }
    // Recompute boundaries over all photos in the session.
    let mut st = conn.prepare(
        "SELECT sha256, capture_time FROM photos WHERE session_id=?1 ORDER BY COALESCE(capture_time,'9999'), sha256",
    )?;
    let rows: Vec<(String, Option<String>)> = st
        .query_map(params![target_sid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
        let fp = blake_hex_short(format!("{}:{}", first.0, last.0).as_bytes(), 32);
        conn.execute(
            "UPDATE sessions SET current_boundary_fingerprint=?1, first_frame_sha256=?2, last_frame_sha256=?3, started_at=?4, ended_at=?5, photo_count=?6, updated_at=?7 WHERE session_id=?8",
            params![fp, first.0, last.0, first.1, last.1, rows.len() as i64, now_iso(), target_sid],
        )?;
    }
    update_session_camera(conn, target_sid)?;
    Ok(())
}

fn assign_sessions_db(
    conn: &Connection,
    new_photos: &[(String, String, Option<String>)],
    gap_minutes: i64,
) -> rusqlite::Result<(Vec<String>, Vec<String>, Vec<serde_json::Value>)> {
    let mut created: Vec<String> = Vec::new();
    let mut extended: Vec<String> = Vec::new();
    let mut proposals: Vec<serde_json::Value> = Vec::new();
    if new_photos.is_empty() {
        return Ok((created, extended, proposals));
    }
    let mut existing: Vec<SessRow> = {
        let mut st = conn.prepare(
            "SELECT session_id, started_at, ended_at, date_folder FROM sessions WHERE status='ACTIVE' ORDER BY started_at",
        )?;
        let rows = st.query_map([], |r| {
            Ok(SessRow {
                session_id: r.get(0)?,
                started_at: r.get(1)?,
                ended_at: r.get(2)?,
                date_folder: r.get(3)?,
            })
        })?;
        rows.collect::<Result<_, _>>()?
    };

    let mut sorted: Vec<(String, String, Option<String>)> = new_photos.to_vec();
    sorted.sort_by(|a, b| {
        (
            a.2.as_deref().unwrap_or("9999-99-99 99:99:99"),
            a.1.as_str(),
        )
            .cmp(&(
                b.2.as_deref().unwrap_or("9999-99-99 99:99:99"),
                b.1.as_str(),
            ))
    });
    let dated: Vec<_> = sorted
        .iter()
        .filter(|p| datetime::parse_dt(p.2.as_deref().unwrap_or("")).is_some())
        .cloned()
        .collect();
    let undated: Vec<_> = sorted
        .iter()
        .filter(|p| datetime::parse_dt(p.2.as_deref().unwrap_or("")).is_none())
        .cloned()
        .collect();

    // `dated` holds only parseable timestamps, but EXIF strings come from
    // user-controlled files: never unwrap on them, skip instead.
    let mut clusters: Vec<Vec<(String, String, Option<String>)>> = Vec::new();
    for p in &dated {
        let Some(cur) = datetime::parse_dt(p.2.as_deref().unwrap_or("")) else {
            continue;
        };
        match clusters.last_mut() {
            Some(last) => {
                let prev = datetime::parse_dt(last.last().unwrap().2.as_deref().unwrap_or(""));
                let same_window = prev
                    .map(|pd| cur.to_epoch_seconds() - pd.to_epoch_seconds() <= gap_minutes * 60)
                    .unwrap_or(false);
                if same_window {
                    last.push(p.clone());
                } else {
                    clusters.push(vec![p.clone()]);
                }
            }
            None => clusters.push(vec![p.clone()]),
        }
    }

    for cl in &clusters {
        let Some(cl_start) = cl
            .first()
            .and_then(|f| datetime::parse_dt(f.2.as_deref().unwrap_or("")))
        else {
            continue;
        };
        let Some(cl_end) = cl
            .last()
            .and_then(|f| datetime::parse_dt(f.2.as_deref().unwrap_or("")))
        else {
            continue;
        };
        let mut matching: Vec<&SessRow> = Vec::new();
        for s in &existing {
            let (Some(ss), Some(se)) = (
                s.started_at.as_deref().and_then(datetime::parse_dt),
                s.ended_at.as_deref().and_then(datetime::parse_dt),
            ) else {
                continue;
            };
            let dist = if cl_end.to_epoch_seconds() < ss.to_epoch_seconds() {
                (ss.to_epoch_seconds() - cl_end.to_epoch_seconds()) as f64 / 60.0
            } else if cl_start.to_epoch_seconds() > se.to_epoch_seconds() {
                (cl_start.to_epoch_seconds() - se.to_epoch_seconds()) as f64 / 60.0
            } else {
                0.0
            };
            if dist <= gap_minutes as f64 {
                matching.push(s);
            }
        }
        if matching.is_empty() {
            let rec = create_session(conn, cl, false)?;
            created.push(rec.session_id.clone());
            existing.push(rec);
        } else {
            matching.sort_by(|a, b| a.started_at.cmp(&b.started_at));
            if matching.len() >= 2 {
                proposals.push(serde_json::json!({
                    "left_session_id": matching[0].session_id,
                    "right_session_id": matching[1].session_id,
                    "bridged_photo_ids": cl.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
                    "reason": "New frames bridge two existing sessions within gap threshold",
                }));
            }
            let target_sid = matching[0].session_id.clone();
            attach_to_existing(conn, &target_sid, cl)?;
            if !extended.contains(&target_sid) {
                extended.push(target_sid);
            }
        }
    }
    if !undated.is_empty() {
        if let Some(unk) = existing
            .iter()
            .find(|s| s.date_folder == "UNKNOWN_DATE")
            .map(|s| s.session_id.clone())
        {
            attach_to_existing(conn, &unk, &undated)?;
            if !extended.contains(&unk) {
                extended.push(unk);
            }
        } else {
            let rec = create_session(conn, &undated, true)?;
            created.push(rec.session_id.clone());
        }
    }
    Ok((created, extended, proposals))
}

#[derive(Clone)]
struct Cand {
    file: LightFile,
    volume_rel: String,
    identity_digest: String,
    photo_id: String,
    converted: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
pub fn assemble(
    source_root: &Path,
    target_root: &Path,
    profile_id: &str,
    convert_missing: bool,
    deploy: bool,
    gap_minutes: i64,
    mut progress: Option<&mut dyn FnMut(usize, usize)>,
    control: Option<JobControl>,
    dedup: bool,
) -> Result<serde_json::Value, String> {
    let source_root =
        crate::scanner::strip_verbatim(&source_root.canonicalize().map_err(|e| e.to_string())?);
    let target_root = target_root.to_path_buf();
    std::fs::create_dir_all(&target_root).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(target_root.join("PHOTO")).map_err(|e| e.to_string())?;
    let db_path = target_root.join(".photon").join("photon.db");
    let conn = open_db(&db_path).map_err(|e| e.to_string())?;

    let vol_info = inspect_path_volume(&source_root, true);
    let (volume_id, vol_status) = register_or_match(&conn, &vol_info).map_err(|e| e.to_string())?;
    if ["UNKNOWN", "OFFLINE", "IDENTITY_CONFLICT"].contains(&vol_status.as_str()) {
        return Err(format!(
            "Source volume {volume_id} is blocked: {vol_status}"
        ));
    }
    let mount_point: String = conn
        .query_row(
            "SELECT mount_point FROM volumes WHERE volume_id=?1",
            params![volume_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| vol_info.mount_point.clone());

    let scan = scan_light_with(
        &source_root,
        gap_minutes,
        ScanOptions {
            include_organized_img: true,
            control: control.clone(),
            on_tree_ready: None,
            timings: None,
            scan_threads: None,
            inventory_threads: None,
            use_index: true,
            force_rescan: false,
        },
    )
    .map_err(|e| e.to_string())?;

    if convert_missing {
        let spec = crate::convert::spec_for(profile_id, None, None)?;
        let journal =
            crate::journal::WorkJournal::open(&crate::journal::work_journal_path(&source_root))
                .map_err(|e| e.to_string())?;
        let raws: Vec<PathBuf> = scan
            .files
            .iter()
            .filter(|f| f.kind == Kind::Raw)
            .map(|f| f.path.clone())
            .collect();
        if !raws.is_empty() {
            // Forward live control so pause/stop/progress work during
            // Stage-3 pre-conversion exactly like Stage 1.
            // Reborrowed view of `progress` for the nested conversion call;
            // the plain as_deref_mut() would tie the borrow to the parameter.
            #[allow(clippy::needless_match)]
            let prog: Option<&mut dyn FnMut(usize, usize)> = match progress.as_deref_mut() {
                Some(p) => Some(p),
                None => None,
            };
            crate::convert::convert_files_ctrl(
                &source_root,
                &raws,
                &spec,
                &journal,
                prog,
                control.clone(),
                false,
                None,
                false,
            )
            .map_err(|e| e.to_string())?;
        }
    }

    let mut cands: Vec<Cand> = Vec::new();
    for f in scan.files {
        let volume_rel = crate::volume::root_string(&f.path);
        let _ = volume_rel;
        let vrel = f
            .path
            .strip_prefix(&mount_point)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| f.rel_path.clone());
        let converted = converted_for(&f.path);
        cands.push(Cand {
            identity_digest: stat_digest(&vrel, f.size, f.mtime_ns),
            photo_id: String::new(),
            file: f,
            volume_rel: vrel,
            converted,
        });
    }
    // Identity: fast location lookup only (no content hashing). With dedup
    // on, a *different* location whose file has the same size + capture
    // time + camera model + quick content signature is the same frame
    // again (e.g. copied from another card): attach the new location to
    // the existing photo instead of minting a duplicate photo/derivative.
    let mut duplicates_skipped = 0usize;
    let mut batch_seen: std::collections::HashMap<(u64, String, String, String), String> =
        std::collections::HashMap::new();
    for c in &mut cands {
        let fast: Option<String> = conn
            .query_row(
                "SELECT photo_id FROM original_locations WHERE volume_id=?1 AND relative_path=?2 AND file_size=?3 AND mtime_ns=?4",
                params![volume_id, c.volume_rel, c.file.size as i64, c.file.mtime_ns as i64],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        // identity_digest was computed from the same (volume_rel, size, mtime).
        let is_new_location = fast.is_none();
        let mut photo_id = fast.unwrap_or_else(|| make_photo_id_from_digest(&c.identity_digest));
        if dedup && is_new_location {
            let sig = crate::identity::quick_content_sig(&c.file.path, c.file.size);
            if !sig.is_empty() {
                let key = (
                    c.file.size,
                    c.file.capture_time.clone().unwrap_or_default(),
                    c.file.camera_model.clone().unwrap_or_default(),
                    sig.clone(),
                );
                if let Some(existing) = batch_seen.get(&key) {
                    photo_id = existing.clone();
                    duplicates_skipped += 1;
                } else {
                    // Candidates already in the DB with the same size and
                    // capture identity: compare their content signatures.
                    let mut stmt = conn
                        .prepare(
                            "SELECT photo_id FROM photos WHERE file_size=?1 AND capture_time IS ?2 AND camera_model IS ?3",
                        )
                        .map_err(|e| e.to_string())?;
                    let existing_ids: Vec<String> = stmt
                        .query_map(
                            params![c.file.size as i64, c.file.capture_time, c.file.camera_model],
                            |r| r.get::<_, String>(0),
                        )
                        .map_err(|e| e.to_string())?
                        .collect::<Result<_, _>>()
                        .map_err(|e| e.to_string())?;
                    let mut found: Option<String> = None;
                    for eid in &existing_ids {
                        // Check *all* locations of the existing photo: the
                        // first row may point at a volume that is offline
                        // right now while a later copy is present on disk.
                        let locs: Vec<(String, String)> = {
                            let mut stmt = conn
                                .prepare(
                                    "SELECT v.mount_point, ol.relative_path FROM original_locations ol JOIN volumes v ON v.volume_id=ol.volume_id WHERE ol.photo_id=?1",
                                )
                                .map_err(|e| e.to_string())?;
                            let rows = stmt
                                .query_map(params![eid], |r| {
                                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                                })
                                .map_err(|e| e.to_string())?
                                .collect::<Result<Vec<_>, _>>()
                                .map_err(|e| e.to_string())?;
                            drop(stmt);
                            rows
                        };
                        for (mount, rel) in &locs {
                            let p = Path::new(mount).join(rel);
                            if !p.exists() {
                                continue;
                            }
                            if crate::identity::quick_content_sig(&p, c.file.size) == sig {
                                found = Some(eid.clone());
                                break;
                            }
                        }
                    }
                    if let Some(existing) = found {
                        photo_id = existing;
                        duplicates_skipped += 1;
                    }
                    batch_seen.insert(key, photo_id.clone());
                }
            }
        }
        c.photo_id = photo_id;
    }

    // Associations (frame linking).
    let mut assoc_cands: Vec<AssocCand> = cands
        .iter()
        .map(|c| AssocCand {
            photo_id: c.photo_id.clone(),
            filename: c
                .file
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            capture_time: c.file.capture_time.clone(),
            camera_model: c.file.camera_model.clone(),
            frame_number: c.file.frame_number,
            classification: if c.file.kind == Kind::Raw {
                "CAMERA_RAW".into()
            } else {
                "CAMERA_JPEG".into()
            },
            ext: c.file.ext.clone(),
            paired_raw_photo_id: None,
        })
        .collect();
    let assocs = associate(&mut assoc_cands, 0.8);
    let mut paired_raw_by_jpeg: HashMap<String, String> = HashMap::new();
    for a in &assocs {
        paired_raw_by_jpeg.insert(a.jpeg_photo_id.clone(), a.raw_photo_id.clone());
    }
    let paired_raws: HashSet<String> = paired_raw_by_jpeg.values().cloned().collect();
    // Persist associations known against already-registered photos only is
    // deferred to registration below (rows inserted after photos exist).

    let now = now_iso();
    let mut photos_new = 0usize;
    let mut photos_existing = 0usize;
    let mut locations_added = 0usize;
    let mut photos_for_sessions: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen_new: HashSet<String> = HashSet::new();

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    for c in &cands {
        let pid = &c.photo_id;
        let fid = make_frame_id(paired_raw_by_jpeg.get(pid).unwrap_or(pid));
        let role = if c.file.kind == Kind::Raw {
            "CAMERA_RAW"
        } else {
            "CAMERA_JPEG"
        };
        let aid = make_asset_id(&c.identity_digest, role);
        tx.execute(
            "INSERT OR IGNORE INTO frames (frame_id,capture_time,camera_model,camera_serial,frame_number,created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![fid, c.file.capture_time, c.file.camera_model, c.file.meta.serial, c.file.frame_number, now],
        )
        .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT OR IGNORE INTO assets (asset_id,frame_id,photo_id,asset_role,format,sha256,file_size,is_derivative,relative_path,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,0,?8,?9)",
            params![
                aid, fid, pid, role, c.file.ext.trim_start_matches('.').to_uppercase(),
                c.identity_digest, c.file.size as i64, c.volume_rel, now,
            ],
        )
        .map_err(|e| e.to_string())?;
        let exists_photo: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM photos WHERE photo_id=?1",
                params![pid],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if exists_photo.is_none() && !seen_new.contains(pid) {
            tx.execute(
                "INSERT INTO photos (photo_id,sha256,file_size,capture_time,capture_time_source,capture_time_confidence,camera_make,camera_model,camera_serial,lens_model,iso,exposure_time,f_number,orientation,frame_id,asset_id,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
                params![
                    pid, c.identity_digest, c.file.size as i64, c.file.capture_time,
                    if c.file.capture_time.is_some() { c.file.capture_source.clone() } else { "UNKNOWN_DATE".into() },
                    if c.file.capture_time.is_some() { c.file.meta.capture_confidence.clone() } else { "NONE".into() },
                    c.file.camera_make, c.file.camera_model, c.file.meta.serial, c.file.meta.lens,
                    c.file.meta.iso, c.file.meta.exposure_time, c.file.meta.f_number,
                    c.file.meta.orientation as i64, fid, aid, now,
                ],
            )
            .map_err(|e| e.to_string())?;
            seen_new.insert(pid.clone());
            photos_for_sessions.push((
                pid.clone(),
                c.identity_digest.clone(),
                c.file.capture_time.clone(),
            ));
            photos_new += 1;
        } else if exists_photo.is_some() {
            photos_existing += 1;
        }
        let loc_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM original_locations WHERE volume_id=?1 AND relative_path=?2",
                params![volume_id, c.volume_rel],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO original_locations (photo_id,volume_id,relative_path,original_filename,current_filename,file_size,mtime_ns,status,first_seen_at,last_seen_at)
             VALUES (?1,?2,?3,?4,?4,?5,?6,'ONLINE',?7,?7)
             ON CONFLICT(volume_id,relative_path) DO UPDATE SET photo_id=excluded.photo_id,file_size=excluded.file_size,mtime_ns=excluded.mtime_ns,status='ONLINE',last_seen_at=excluded.last_seen_at",
            params![
                pid, volume_id, c.volume_rel,
                c.file.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                c.file.size as i64, c.file.mtime_ns as i64, now,
            ],
        )
        .map_err(|e| e.to_string())?;
        if loc_exists.is_none() {
            locations_added += 1;
        }
    }
    // Persist associations now that photos exist.
    for a in &assocs {
        tx.execute(
            "INSERT OR IGNORE INTO raw_jpeg_associations (raw_photo_id,jpeg_photo_id,association_type,confidence,reason,created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![a.raw_photo_id, a.jpeg_photo_id, a.association_type, a.confidence, a.reason, now],
        )
        .ok();
    }
    tx.commit().map_err(|e| e.to_string())?;

    let (created_sessions, extended_sessions, merge_proposals) =
        assign_sessions_db(&conn, &photos_for_sessions, gap_minutes).map_err(|e| e.to_string())?;
    let mut touched: HashSet<String> = HashSet::new();
    touched.extend(created_sessions.iter().cloned());
    touched.extend(extended_sessions.iter().cloned());

    // Derivative tasks: one representative per unique photo.
    let mut rep: HashMap<String, Cand> = HashMap::new();
    let mut rep_order: Vec<String> = Vec::new();
    for c in &cands {
        match rep.get(&c.photo_id) {
            None => {
                rep.insert(c.photo_id.clone(), c.clone());
                rep_order.push(c.photo_id.clone());
            }
            Some(cur) => {
                let prefer = (cur.converted.is_none() && c.converted.is_some())
                    || (cur.file.kind == Kind::Raw && c.file.kind == Kind::Jpg);
                if prefer {
                    rep.insert(c.photo_id.clone(), c.clone());
                }
            }
        }
    }

    let mut derivatives_copied = 0usize;
    let mut derivatives_existing = 0usize;
    let mut derivatives_skipped = 0usize;
    let mut errors = 0usize;
    let mut error_messages: Vec<String> = Vec::new();
    let total_tasks = rep_order.len();
    let tmp_root = target_root.join(".photon").join("tmp");
    std::fs::create_dir_all(&tmp_root).ok();

    let mut stopped = false;
    if let Some(c) = &control {
        c.total
            .store(total_tasks, std::sync::atomic::Ordering::Relaxed);
        c.done.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    for (done_idx, pid) in rep_order.iter().enumerate() {
        if let Some(c) = &control {
            if c.is_stopped() {
                stopped = true;
                break;
            }
            c.wait_if_paused();
            if c.is_stopped() {
                stopped = true;
                break;
            }
            c.set_current(&format!("Img: {pid} ({}/{})", done_idx + 1, total_tasks));
        }
        let c = rep.get(pid).unwrap().clone();
        // Paired RAW: author's JPG already represents the frame.
        if c.file.kind == Kind::Raw && paired_raws.contains(pid) {
            derivatives_skipped += 1;
            if let Some(p) = progress.as_deref_mut() {
                if let Some(c) = &control {
                    c.done
                        .store(done_idx + 1, std::sync::atomic::Ordering::Relaxed);
                }
                p(done_idx + 1, total_tasks);
            }
            continue;
        }
        let (deriv_src, deriv_profile, deriv_fmt, out_ext, verbatim) =
            if let Some(conv) = &c.converted {
                let ext = conv
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                    .unwrap_or_default();
                let fmt = fmt_by_ext(&ext);
                let prof = journal_profile_for(&source_root, conv)
                    .unwrap_or_else(|| seeded_profile_for_fmt(fmt).to_string());
                let oe = if ext == ".jpeg" {
                    "jpg".to_string()
                } else {
                    ext.trim_start_matches('.').to_string()
                };
                (conv.clone(), prof, fmt.to_string(), oe, false)
            } else if c.file.kind == Kind::Jpg {
                let fmt = if c.file.ext == ".tif" || c.file.ext == ".tiff" {
                    "TIFF"
                } else {
                    "JPEG"
                };
                let oe = if fmt == "TIFF" { "tif" } else { "jpg" };
                (
                    c.file.path.clone(),
                    "INSTANT".to_string(),
                    fmt.to_string(),
                    oe.to_string(),
                    true,
                )
            } else {
                derivatives_skipped += 1;
                if let Some(p) = progress.as_deref_mut() {
                    if let Some(c) = &control {
                        c.done
                            .store(done_idx + 1, std::sync::atomic::Ordering::Relaxed);
                    }
                    p(done_idx + 1, total_tasks);
                }
                continue;
            };

        let task = (|| -> Result<Option<bool>, String> {
            let prow: Option<PhotoSessRow> = conn
                .query_row(
                    "SELECT p.session_id, s.short_id, s.relative_dir, p.capture_time, p.frame_seq, p.frame_id
                     FROM photos p JOIN sessions s ON s.session_id=p.session_id WHERE p.photo_id=?1",
                    params![pid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let Some((session_id, short_id, relative_dir, capture_time, frame_seq, frame_id)) =
                prow
            else {
                return Ok(None);
            };
            touched.insert(session_id.clone());

            let deriv_rel_src = deriv_src
                .strip_prefix(&source_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| {
                    deriv_src
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default()
                });
            let dmd = std::fs::metadata(&deriv_src).map_err(|e| e.to_string())?;
            let deriv_digest = stat_digest(
                &deriv_rel_src,
                dmd.len(),
                crate::scanner::mtime_ns_pub(&deriv_src),
            );

            let existing: Option<String> = conn
                .query_row(
                    "SELECT relative_path FROM derivatives WHERE photo_id=?1 AND profile_id=?2",
                    params![pid, deriv_profile],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let mut restore_rel: Option<String> = None;
            if let Some(rel) = &existing {
                if target_root.join(rel).exists() {
                    return Ok(Some(false));
                }
                restore_rel = Some(rel.clone());
            }

            conn.execute(
                "INSERT OR IGNORE INTO conversion_profiles (profile_id,name,format,long_edge_px,quality,subsampling,backend_pref,version,params_json) VALUES (?1,?1,?2,NULL,NULL,NULL,'CPU','assembled-1','{}')",
                params![deriv_profile, deriv_fmt],
            )
            .map_err(|e| e.to_string())?;

            let date_compact = capture_time
                .as_deref()
                .map(|t| t[..10.min(t.len())].replace('-', ""))
                .filter(|s| s.len() == 8)
                .unwrap_or_else(|| "00000000".into());
            let target_rel = if let Some(rel) = &restore_rel {
                rel.clone()
            } else {
                let mut cand_rel = format!(
                    "{}/{}_{}_{:06}.{}",
                    relative_dir,
                    date_compact,
                    short_id,
                    frame_seq.unwrap_or(0),
                    out_ext
                );
                let mut n = 1;
                while target_root.join(&cand_rel).exists() {
                    cand_rel = format!(
                        "{}/{}_{}_{:06}_{}.{}",
                        relative_dir,
                        date_compact,
                        short_id,
                        frame_seq.unwrap_or(0),
                        n,
                        out_ext
                    );
                    n += 1;
                }
                cand_rel
            };
            let target_file = target_root.join(&target_rel);
            std::fs::create_dir_all(target_file.parent().unwrap()).map_err(|e| e.to_string())?;
            let tmp_file = tmp_root.join(format!("{}.tmp", uuid_hex()));
            std::fs::copy(&deriv_src, &tmp_file).map_err(|e| e.to_string())?;
            // В1-1 fast verification of the copy: on-disk length must match
            // the source (short-copy guard), JPEG markers checked in memory,
            // dimensions read from the SOF header — no full decode. Non-JPEG
            // derivatives (legacy TIFF/PNG) keep the deep-decode fallback.
            let verified = (|| -> Result<(u32, u32, u64), String> {
                let src_len = std::fs::metadata(&deriv_src)
                    .map_err(|e| e.to_string())?
                    .len();
                let sz = std::fs::metadata(&tmp_file)
                    .map_err(|e| e.to_string())?
                    .len();
                if sz == 0 {
                    return Err("empty derivative".into());
                }
                if sz != src_len {
                    return Err(format!("short copy: {sz} of {src_len} bytes"));
                }
                let bytes = std::fs::read(&tmp_file).map_err(|e| e.to_string())?;
                if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
                    crate::convert::verify_jpeg_bytes(&bytes)?;
                    let (w, h) = crate::convert::jpeg_dimensions(&bytes)
                        .ok_or_else(|| "no JPEG SOF segment (corrupt derivative)".to_string())?;
                    Ok((w, h, sz))
                } else {
                    let img = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
                    Ok((img.width(), img.height(), sz))
                }
            })();
            let (w, h, fsize) = match verified {
                Ok(v) => v,
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp_file);
                    return Err(e);
                }
            };
            std::fs::rename(&tmp_file, &target_file).map_err(|e| e.to_string())?;

            let asset_role = if verbatim {
                if deriv_fmt == "JPEG" {
                    "AUTHOR_JPEG"
                } else {
                    "DEVELOPED_TIFF"
                }
            } else {
                match deriv_fmt.as_str() {
                    "JXL" => "COMPACT_JXL",
                    "AVIF" => "COMPACT_AVIF",
                    "TIFF" => "COMPACT_TIFF",
                    _ => "COMPACT_JPEG",
                }
            };
            if restore_rel.is_some() {
                conn.execute(
                    "UPDATE derivatives SET width=?1,height=?2,file_size=?3,sha256=?4,verified_at=?5 WHERE photo_id=?6 AND profile_id=?7",
                    params![w as i64, h as i64, fsize as i64, deriv_digest, now_iso(), pid, deriv_profile],
                )
                .map_err(|e| e.to_string())?;
            } else {
                conn.execute(
                    "INSERT INTO derivatives (photo_id,profile_id,relative_path,format,width,height,file_size,sha256,has_exif,has_icc,verified_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,1,1,?9)",
                    params![pid, deriv_profile, target_rel, deriv_fmt, w as i64, h as i64, fsize as i64, deriv_digest, now_iso()],
                )
                .map_err(|e| e.to_string())?;
            }
            if let Some(fid) = &frame_id {
                conn.execute(
                    "INSERT OR IGNORE INTO assets (asset_id,frame_id,photo_id,asset_role,format,sha256,file_size,is_derivative,relative_path,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,1,?8,?9)",
                    params![
                        make_asset_id(&deriv_digest, asset_role), fid, pid, asset_role,
                        deriv_fmt, deriv_digest, fsize as i64, target_rel, now_iso(),
                    ],
                )
                .map_err(|e| e.to_string())?;
            }
            Ok(Some(true))
        })();

        match task {
            Ok(Some(true)) => derivatives_copied += 1,
            Ok(Some(false)) => derivatives_existing += 1,
            Ok(None) => derivatives_skipped += 1,
            Err(e) => {
                errors += 1;
                if error_messages.len() < 20 {
                    error_messages.push(format!("{pid}: {e}"));
                }
            }
        }
        if let Some(p) = progress.as_deref_mut() {
            if let Some(c) = &control {
                c.done
                    .store(done_idx + 1, std::sync::atomic::Ordering::Relaxed);
            }
            p(done_idx + 1, total_tasks);
        }
    }
    // Total rows in DB (informational); copied/existing above are this run only.
    let derivatives_total: usize = conn
        .query_row("SELECT COUNT(*) FROM derivatives", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as usize;

    // Completeness + session.json for touched sessions.
    for sid in &touched {
        let total_p: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE session_id=?1",
                params![sid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let with_deriv: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT p.photo_id) FROM photos p JOIN derivatives d ON d.photo_id=p.photo_id WHERE p.session_id=?1",
                params![sid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let paired_ok: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT a.raw_photo_id) FROM raw_jpeg_associations a JOIN photos p ON p.photo_id=a.raw_photo_id JOIN derivatives d ON d.photo_id=a.jpeg_photo_id WHERE p.session_id=?1",
                params![sid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let covered = std::cmp::min(total_p, with_deriv + paired_ok);
        let status = if total_p > 0 && covered >= total_p {
            "COMPLETE_FOR_SCANNED_SOURCES"
        } else {
            "PARTIAL"
        };
        update_session_camera(&conn, sid).ok();
        conn.execute(
            "UPDATE sessions SET completeness_status=?1, photo_count=?2 WHERE session_id=?3",
            params![status, total_p, sid],
        )
        .ok();
        write_session_manifest(&conn, &target_root, sid);
    }

    let scan_id = format!("SCAN_{}", uuid_hex());
    conn.execute(
        "INSERT INTO scan_runs (scan_id,volume_id,source_path,started_at,finished_at,files_found,new_photos,duplicates,errors,status) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'COMPLETED')",
        params![scan_id, volume_id, source_root.to_string_lossy().to_string(), now, now_iso(), cands.len() as i64, photos_new as i64, duplicates_skipped as i64, errors as i64],
    )
    .ok();

    let deploy_action: &str = if deploy {
        match std::env::current_exe() {
            Ok(exe_src) => deploy_from(&exe_src, &target_root),
            Err(_) => "failed",
        }
    } else {
        "skipped"
    };
    let deployed = matches!(deploy_action, "copied" | "updated" | "up_to_date");
    let deploy_pending = {
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "rawcon.exe".into());
        target_root
            .join(
                pending_exe_path(Path::new(&exe_name))
                    .file_name()
                    .unwrap_or_default(),
            )
            .exists()
    };

    Ok(serde_json::json!({
        "volume_id": volume_id,
        "volume_status": vol_status,
        "candidates": cands.len(),
        "photos_new": photos_new,
        "photos_existing": photos_existing,
        "locations_added": locations_added,
        "derivatives_copied": derivatives_copied,
        "derivatives_registered_existing": derivatives_existing,
        "derivatives_total_in_db": derivatives_total,
        "derivatives_skipped": derivatives_skipped,
        "duplicates_skipped": duplicates_skipped,
        "errors": errors,
        "error_messages": error_messages,
        "target_root": target_root.to_string_lossy(),
        "profile_id": profile_id,
        "sessions_created": created_sessions,
        "sessions_extended": extended_sessions,
        "merge_proposals": merge_proposals,
        "deployed_portable": deployed,
        "deploy_action": deploy_action,
        "deploy_pending": deploy_pending,
        "stopped": stopped || control.as_ref().map(|c| c.is_stopped()).unwrap_or(false),
    }))
}

fn uuid_hex() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    blake_hex_short(format!("{}:{nanos}", std::process::id()).as_bytes(), 32)
}

fn write_session_manifest(conn: &Connection, target_root: &Path, session_id: &str) {
    let sess: Option<SessManifestRow> = conn
        .query_row(
            "SELECT session_id,short_id,session_fingerprint,current_boundary_fingerprint,started_at,ended_at,photo_count,relative_dir FROM sessions WHERE session_id=?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()
        .ok()
        .flatten();
    let Some((sid, short, fp, bfp, started, ended, count, rel_dir)) = sess else {
        return;
    };
    let mut st = match conn.prepare(
        "SELECT p.photo_id,p.sha256,p.capture_time,p.camera_model,p.iso,p.frame_seq,d.relative_path,d.format,d.file_size FROM photos p LEFT JOIN derivatives d ON d.photo_id=p.photo_id WHERE p.session_id=?1 ORDER BY p.frame_seq",
    ) {
        Ok(s) => s,
        Err(_) => return,
    };
    let frames: Vec<serde_json::Value> = st
        .query_map(params![session_id], |r| {
            Ok(serde_json::json!({
                "photo_id": r.get::<_, String>(0)?,
                "sha256": r.get::<_, String>(1)?,
                "capture_time": r.get::<_, Option<String>>(2)?,
                "camera_model": r.get::<_, Option<String>>(3)?,
                "iso": r.get::<_, Option<i64>>(4)?,
                "frame_seq": r.get::<_, Option<i64>>(5)?,
                "derivative_path": r.get::<_, Option<String>>(6)?,
                "format": r.get::<_, Option<String>>(7)?,
                "derivative_size": r.get::<_, Option<i64>>(8)?,
            }))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    let payload = serde_json::json!({
        "session_id": sid, "short_id": short, "session_fingerprint": fp,
        "current_boundary_fingerprint": bfp, "started_at": started, "ended_at": ended,
        "photo_count": count, "frames": frames,
    });
    let dir = target_root.join(&rel_dir);
    std::fs::create_dir_all(&dir).ok();
    let _ = std::fs::write(
        dir.join("session.json"),
        serde_json::to_string_pretty(&payload).unwrap_or_default(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn write_jpg_with_exif(path: &Path, capture: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        // Hash-noise frame: incompressible enough to pass the 15 KiB raster minimum.
        let img = image::RgbImage::from_fn(480, 320, |x, y| {
            let h = (x
                .wrapping_mul(374761393)
                .wrapping_add(y.wrapping_mul(668265263)))
                ^ 0x9E3779B9;
            image::Rgb([
                ((h >> 16) & 0xFF) as u8,
                ((h >> 8) & 0xFF) as u8,
                (h & 0xFF) as u8,
            ])
        });
        let mut cur = Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img))
            .unwrap();
        let meta = crate::exif::Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some(capture.to_string()),
            orientation: 6, // written value must reset to 1 in the file; parses back as 1
            ..Default::default()
        };
        std::fs::write(path, crate::exif::inject_into_jpeg(cur.into_inner(), &meta)).unwrap();
    }

    #[test]
    fn assemble_populates_camera_model_and_run_stats() {
        let base =
            std::env::temp_dir().join(format!("rawcon-assemble-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let target = base.join("node");
        write_jpg_with_exif(&src.join("a").join("DSC0001.jpg"), "2026-01-15 10:00:00");
        write_jpg_with_exif(&src.join("a").join("DSC0002.jpg"), "2026-01-15 10:30:00");

        let stats = assemble(
            &src,
            &target,
            "UNIVERSAL",
            false,
            false,
            90,
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(stats["errors"], 0, "{stats}");
        assert_eq!(stats["photos_new"], 2, "{stats}");
        assert_eq!(stats["derivatives_copied"], 2, "{stats}");
        assert_eq!(stats["derivatives_registered_existing"], 0, "{stats}");
        assert_eq!(stats["derivatives_total_in_db"], 2, "{stats}");

        let conn = Connection::open(target.join(".photon").join("photon.db")).unwrap();
        let cam: Option<String> = conn
            .query_row("SELECT camera_model FROM sessions LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(cam.as_deref(), Some("EOS R5"));
        drop(conn);

        // Second run: nothing copied, both derivatives already registered.
        let stats2 = assemble(
            &src,
            &target,
            "UNIVERSAL",
            false,
            false,
            90,
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(stats2["photos_new"], 0, "{stats2}");
        assert_eq!(stats2["derivatives_copied"], 0, "{stats2}");
        assert_eq!(stats2["derivatives_registered_existing"], 2, "{stats2}");
        assert_eq!(stats2["derivatives_total_in_db"], 2, "{stats2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dedup_attaches_second_location_to_existing_photo() {
        // Identical bytes at two locations (same capture EXIF): with dedup
        // ON the second location joins the first photo (one derivative,
        // two original_locations); with dedup OFF each gets its own photo.
        let base =
            std::env::temp_dir().join(format!("rawcon-assemble-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        write_jpg_with_exif(&src.join("a").join("DSC0001.jpg"), "2026-01-15 10:00:00");
        write_jpg_with_exif(&src.join("b").join("DSC0002.jpg"), "2026-01-15 10:00:00");
        assert_eq!(
            std::fs::read(src.join("a/DSC0001.jpg")).unwrap(),
            std::fs::read(src.join("b/DSC0002.jpg")).unwrap(),
            "test premise: identical bytes"
        );

        let on = assemble(
            &src,
            &base.join("node_on"),
            "UNIVERSAL",
            false,
            false,
            90,
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(on["errors"], 0, "{on}");
        assert_eq!(on["photos_new"], 1, "{on}");
        assert_eq!(on["duplicates_skipped"], 1, "{on}");
        assert_eq!(on["derivatives_copied"], 1, "{on}");
        assert_eq!(on["locations_added"], 2, "{on}");

        let off = assemble(
            &src,
            &base.join("node_off"),
            "UNIVERSAL",
            false,
            false,
            90,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(off["photos_new"], 2, "{off}");
        assert_eq!(off["duplicates_skipped"], 0, "{off}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// В1-9: deploy lifecycle — copied, then up_to_date, then updated when
    /// the source binary changes (same size, newer mtime).
    #[test]
    fn deploy_updates_outdated_binary() {
        let base = std::env::temp_dir().join(format!("rawcon-deploy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let srcdir = base.join("bin");
        let node = base.join("node");
        std::fs::create_dir_all(&srcdir).unwrap();
        let exe = srcdir.join("rawcon.exe");
        std::fs::write(&exe, b"v1-binary-bytes").unwrap();
        let dst = node.join("rawcon.exe");

        assert_eq!(deploy_from(&exe, &node), "copied");
        assert_eq!(std::fs::read(&dst).unwrap(), b"v1-binary-bytes");
        assert_eq!(deploy_from(&exe, &node), "up_to_date");

        // Same length, different content + clearly newer mtime -> updated.
        std::fs::write(&exe, b"v2-binary-bytes").unwrap();
        set_mtime(
            &exe,
            std::time::SystemTime::now() + std::time::Duration::from_secs(3600),
        );
        assert_eq!(deploy_from(&exe, &node), "updated");
        assert_eq!(std::fs::read(&dst).unwrap(), b"v2-binary-bytes");
        assert_eq!(deploy_from(&exe, &node), "up_to_date");

        assert_eq!(
            pending_exe_path(&dst)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            "rawcon.new.exe"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
