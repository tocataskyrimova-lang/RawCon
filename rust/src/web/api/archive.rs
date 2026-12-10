//! Archive endpoints: state, image, thumb, open-original (ROADMAP V4-3).

use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::http::{err_json, respond, respond_full, respond_json};
use super::super::jobs::AppState;
use super::{json_str, open_cached_db, resolve_db_root};

use rusqlite::{params, OptionalExtension};

use super::count_sessions;

pub(crate) fn handle_state(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
) -> std::io::Result<()> {
    let root = resolve_db_root(state, query);
    let (
        has_db,
        sessions_count,
        photos_count,
        derivatives_count,
        derivatives_bytes,
        volumes_online,
        volumes_total,
    ) = match open_cached_db(state, &root) {
        Some(conn_arc) => {
            let conn = conn_arc.lock().unwrap();
            let q1 = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
            let mounts: Vec<String> = {
                let mut st = match conn.prepare("SELECT mount_point FROM volumes") {
                    Ok(s) => s,
                    Err(_) => return respond_json(stream, 500, &err_json("db query failed")),
                };
                st.query_map([], |r| r.get::<_, String>(0))
                    .map(|rows| rows.flatten().collect())
                    .unwrap_or_default()
            };
            let total = mounts.len() as i64;
            let online = mounts
                .iter()
                .filter(|m| Path::new(m.as_str()).exists())
                .count() as i64;
            (
                true,
                count_sessions(&conn),
                q1("SELECT COUNT(*) FROM photos"),
                q1("SELECT COUNT(*) FROM derivatives"),
                q1("SELECT COALESCE(SUM(file_size), 0) FROM derivatives"),
                online,
                total,
            )
        }
        None => (false, 0, 0, 0, 0, 0, 0),
    };
    respond_json(
        stream,
        200,
        &serde_json::json!({
            "has_db": has_db,
            "sessions_count": sessions_count,
            "photos_count": photos_count,
            "derivatives_count": derivatives_count,
            "derivatives_bytes": derivatives_bytes,
            "volumes_online": volumes_online,
            "volumes_total": volumes_total,
            "db_root": root.to_string_lossy(),
            "has_sessions": sessions_count > 0,
        }),
    )
}

/// Cache key for a thumbnail: derivative identity + size, so a regenerated
/// derivative never serves the stale thumbnail (В2-1).
pub(crate) fn thumb_key(photo_id: &str, derivative_id: i64, file_size: i64) -> String {
    let clean: String = photo_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{clean}_{derivative_id}_{file_size}")
}

pub(crate) fn thumb_cache_path(root: &Path, key: &str) -> PathBuf {
    root.join(".photon")
        .join("thumbs")
        .join(format!("{key}.jpg"))
}

/// В2-1: 420px JPEG thumbnail with disk cache (<db_root>/.photon/thumbs/)
/// and an in-memory fallback for read-only roots. The archive grid must
/// never pull full-size derivatives (500 frames ≈ 250 MB before this).
pub(crate) fn handle_thumb(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
) -> std::io::Result<()> {
    let root = resolve_db_root(state, query);
    let Some(photo_id) = query.get("photo_id") else {
        return respond_json(stream, 400, &err_json("photo_id is required"));
    };
    let Some(conn_arc) = open_cached_db(state, &root) else {
        return respond_json(stream, 404, &err_json("database not found"));
    };
    let row: Option<(i64, String, i64)> = {
        let conn = conn_arc.lock().unwrap();
        conn.query_row(
            "SELECT derivative_id, relative_path, file_size FROM derivatives WHERE photo_id=?1 ORDER BY derivative_id LIMIT 1",
            params![photo_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap_or(None)
    };
    let Some((derivative_id, rel, file_size)) = row else {
        return respond_json(stream, 404, &err_json("no derivative for photo"));
    };
    let key = thumb_key(photo_id, derivative_id, file_size);
    let cache_headers = format!("Cache-Control: public, max-age=86400\r\nETag: \"{key}\"");

    if let Ok(mem) = state.thumb_mem.lock() {
        if let Some(bytes) = mem.get(&key) {
            return respond_full(stream, 200, "image/jpeg", bytes, &cache_headers);
        }
    }
    let cache_file = thumb_cache_path(&root, &key);
    if let Ok(bytes) = std::fs::read(&cache_file) {
        return respond_full(stream, 200, "image/jpeg", &bytes, &cache_headers);
    }

    let file = root.join(&rel);
    let original = match std::fs::read(&file) {
        Ok(b) => b,
        Err(_) => return respond_json(stream, 404, &err_json("derivative file missing")),
    };
    // Decode + downscale; formats the image crate cannot decode (JXL/AVIF
    // derivatives) fall back to serving the original bytes untouched.
    let thumb: Option<Vec<u8>> = (|| {
        use image::GenericImageView as _;
        let img = image::load_from_memory(&original).ok()?;
        let (w, h) = img.dimensions();
        let long = w.max(h);
        let resized = if long > 420 {
            let scale = 420.0 / long as f64;
            let nw = ((w as f64 * scale).round() as u32).max(1);
            let nh = ((h as f64 * scale).round() as u32).max(1);
            img.resize(nw, nh, image::imageops::FilterType::Lanczos3)
        } else {
            img
        };
        let mut cur = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 82);
        enc.encode_image(&resized).ok()?;
        Some(cur.into_inner())
    })();
    let (bytes, ctype) = match thumb {
        Some(b) => {
            // Best-effort disk cache via tmp+rename; read-only roots fall
            // back to the bounded in-memory cache below.
            if let Some(parent) = cache_file.parent() {
                let _ = std::fs::create_dir_all(parent);
                let tmp = parent.join(format!("{key}.jpg.tmp"));
                if std::fs::write(&tmp, &b).is_ok() {
                    let _ = std::fs::rename(&tmp, &cache_file);
                }
            }
            if let Ok(mut mem) = state.thumb_mem.lock() {
                if mem.len() >= 256 {
                    mem.clear();
                }
                mem.insert(key.clone(), b.clone());
            }
            (b, "image/jpeg")
        }
        None => (original, "application/octet-stream"),
    };
    respond_full(stream, 200, ctype, &bytes, &cache_headers)
}

pub(crate) fn handle_image(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
) -> std::io::Result<()> {
    let root = resolve_db_root(state, query);
    let Some(photo_id) = query.get("photo_id") else {
        return respond_json(stream, 400, &err_json("photo_id is required"));
    };
    let Some(conn_arc) = open_cached_db(state, &root) else {
        return respond_json(stream, 404, &err_json("database not found"));
    };
    let rel: Option<String> = {
        let conn = conn_arc.lock().unwrap();
        conn.query_row(
            "SELECT relative_path FROM derivatives WHERE photo_id=?1 ORDER BY derivative_id LIMIT 1",
            params![photo_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
    };
    let Some(rel) = rel else {
        return respond_json(stream, 404, &err_json("no derivative for photo"));
    };
    let file = root.join(&rel);
    match std::fs::read(&file) {
        Ok(bytes) => {
            let ext = file
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let ctype = match ext.as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "png" => "image/png",
                "avif" => "image/avif",
                "jxl" => "image/jxl",
                _ => "application/octet-stream",
            };
            respond(stream, 200, ctype, &bytes)
        }
        Err(_) => respond_json(stream, 404, &err_json("derivative file missing")),
    }
}

pub(crate) fn handle_open_original(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let Some(photo_id) = json_str(&v, "photo_id").map(|s| s.to_string()) else {
        return respond_json(stream, 400, &err_json("photo_id is required"));
    };
    let root = json_str(&v, "db_root")
        .map(PathBuf::from)
        .unwrap_or_else(|| state.db_root.lock().unwrap().clone());
    let Some(conn_arc) = open_cached_db(state, &root) else {
        return respond_json(stream, 404, &err_json("database not found"));
    };
    let conn_guard = conn_arc.lock().unwrap();
    let conn = &*conn_guard;
    let mut st = match conn.prepare(
        "SELECT v.mount_point, ol.relative_path, v.status FROM original_locations ol \
         JOIN volumes v ON v.volume_id=ol.volume_id WHERE ol.photo_id=?1",
    ) {
        Ok(s) => s,
        Err(e) => return respond_json(stream, 500, &err_json(&e.to_string())),
    };
    let rows: Vec<(String, String, String)> = st
        .query_map(params![photo_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();
    for (mount, rel, vstatus) in &rows {
        if vstatus == "OFFLINE" || vstatus == "IDENTITY_CONFLICT" || vstatus == "UNKNOWN" {
            continue;
        }
        let path = Path::new(mount).join(rel);
        if path.exists() {
            open_path_in_explorer(&path);
            return respond_json(
                stream,
                200,
                &serde_json::json!({"ok": true, "path": path.to_string_lossy()}),
            );
        }
    }
    respond_json(
        stream,
        404,
        &err_json("original not available (volume offline or file missing)"),
    )
}

fn open_path_in_explorer(path: &Path) {
    // Highlight the file in Explorer instead of opening it in the
    // associated app (ShellExecute "open" would launch the RAW viewer).
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = cmd.arg(format!("/select,\"{}\"", path.display())).spawn();
}
