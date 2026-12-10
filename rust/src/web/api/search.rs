//! Archive search endpoints (ROADMAP V4-3).

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::Arc;

use super::super::http::{err_json, respond_json};
use super::super::jobs::AppState;
use super::{open_cached_db, resolve_db_root};

use rusqlite::{params, OptionalExtension};

use super::super::http::percent_decode;

pub(crate) fn handle_search(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
) -> std::io::Result<()> {
    let root = resolve_db_root(state, query);
    let Some(conn_arc) = open_cached_db(state, &root) else {
        return respond_json(
            stream,
            200,
            &serde_json::json!({
                "sessions": [], "cameras": [], "years": [], "db_root": root.to_string_lossy(),
                "error": "database not found",
            }),
        );
    };
    let conn_guard = conn_arc.lock().unwrap();
    let conn = &*conn_guard;
    let cameras: Vec<String> = {
        let mut st = match conn.prepare(
            "SELECT DISTINCT camera_model FROM photos WHERE camera_model IS NOT NULL AND camera_model<>'' ORDER BY 1",
        ) {
            Ok(s) => s,
            Err(_) => return respond_json(stream, 500, &err_json("db query failed")),
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let years: Vec<String> = {
        let mut st = match conn.prepare(
            "SELECT DISTINCT substr(date_folder,1,4) FROM sessions \
             WHERE status='ACTIVE' AND substr(date_folder,1,1) GLOB '[0-9]' ORDER BY 1 DESC",
        ) {
            Ok(s) => s,
            Err(_) => return respond_json(stream, 500, &err_json("db query failed")),
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let camera = query.get("camera").cloned().unwrap_or_default();
    let year = query.get("year").cloned().unwrap_or_default();
    let month = query.get("month").cloned().unwrap_or_default();
    let q = query.get("q").cloned().unwrap_or_default();

    let mut sql = String::from(
        "SELECT s.session_id,s.short_id,s.date_folder,s.started_at,s.ended_at,s.photo_count,s.completeness_status,s.relative_dir,s.camera_model \
         FROM sessions s WHERE s.status='ACTIVE'",
    );
    let mut conds: Vec<String> = Vec::new();
    if !camera.is_empty() {
        conds.push("EXISTS (SELECT 1 FROM photos p WHERE p.session_id=s.session_id AND p.camera_model=?cam)".into());
    }
    if !year.is_empty() {
        conds.push("substr(s.date_folder,1,4)=?year".into());
    }
    if !month.is_empty() {
        conds.push("substr(s.date_folder,6,2)=?month".into());
    }
    if !q.is_empty() {
        conds.push("(s.session_id LIKE ?q OR s.short_id LIKE ?q OR EXISTS (SELECT 1 FROM original_locations ol WHERE ol.photo_id IN (SELECT photo_id FROM photos p2 WHERE p2.session_id=s.session_id) AND ol.original_filename LIKE ?q))".into());
    }
    if !conds.is_empty() {
        sql.push_str(" AND ");
        sql.push_str(&conds.join(" AND "));
    }
    sql.push_str(" ORDER BY s.started_at DESC");

    // Positional-param query (rebuilt SQL with ? placeholders in same order).
    // В2-2: metadata only — photos are served paginated by
    // /api/session/{id}/photos; cover is a single indexed subquery here.
    let mut psql = String::from(
        "SELECT s.session_id,s.short_id,s.date_folder,s.started_at,s.ended_at,s.photo_count,s.completeness_status,s.relative_dir,s.camera_model, \
         (SELECT p2.photo_id FROM photos p2 JOIN derivatives d2 ON d2.photo_id=p2.photo_id WHERE p2.session_id=s.session_id ORDER BY p2.frame_seq LIMIT 1) \
         FROM sessions s WHERE s.status='ACTIVE'",
    );
    if !conds.is_empty() {
        // conds were written with named placeholders; rewrite to positional.
        let joined = conds.join(" AND ");
        let joined = joined
            .replace("?cam", "?")
            .replace("?year", "?")
            .replace("?month", "?")
            .replace("?q", "?");
        psql.push_str(" AND ");
        psql.push_str(&joined);
    }
    psql.push_str(" ORDER BY s.started_at DESC");

    let sessions: Vec<serde_json::Value>;
    {
        let mut st2 = match conn.prepare(&psql) {
            Ok(s) => s,
            Err(e) => return respond_json(stream, 500, &err_json(&e.to_string())),
        };
        let mut collect =
            |args: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<Vec<serde_json::Value>> {
                let mut rows = st2.query(args)?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let sid: String = row.get(0)?;
                    out.push(serde_json::json!({
                        "session_id": sid,
                        "short_id": row.get::<_, String>(1)?,
                        "date_folder": row.get::<_, String>(2)?,
                        "started_at": row.get::<_, Option<String>>(3)?,
                        "ended_at": row.get::<_, Option<String>>(4)?,
                        "photo_count": row.get::<_, i64>(5)?,
                        "completeness_status": row.get::<_, String>(6)?,
                        "relative_dir": row.get::<_, String>(7)?,
                        "camera_model": row.get::<_, Option<String>>(8)?,
                        "cover_photo_id": row.get::<_, Option<String>>(9)?,
                    }));
                }
                Ok(out)
            };
        let like = format!("%{q}%");
        // В2-2 (backlog P2-1): params built dynamically in condition order
        // (camera, year, month, q×3) instead of the old 15-branch cascade.
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::new();
        if !camera.is_empty() {
            args.push(&camera);
        }
        if !year.is_empty() {
            args.push(&year);
        }
        if !month.is_empty() {
            args.push(&month);
        }
        if !q.is_empty() {
            args.push(&like);
            args.push(&like);
            args.push(&like);
        }
        let res: rusqlite::Result<Vec<serde_json::Value>> = collect(&args);
        match res {
            Ok(v) => sessions = v,
            Err(e) => return respond_json(stream, 500, &err_json(&e.to_string())),
        }
    }

    respond_json(
        stream,
        200,
        &serde_json::json!({
            "sessions": sessions,
            "cameras": cameras,
            "years": years,
            "db_root": root.to_string_lossy(),
        }),
    )
}

/// В2-2: one page of a session's photos (single JOINs on MIN(rowid/
/// derivative_id) instead of per-row correlated subqueries).
/// GET /api/session/{id}/photos?offset=&limit= (limit clamped 1..=500).
pub(crate) fn handle_session_photos(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
    path: &str,
) -> std::io::Result<()> {
    let root = resolve_db_root(state, query);
    let Some(conn_arc) = open_cached_db(state, &root) else {
        return respond_json(stream, 404, &err_json("database not found"));
    };
    let conn_guard = conn_arc.lock().unwrap();
    let conn = &*conn_guard;
    let session_id = percent_decode(
        path.strip_prefix("/api/session/")
            .and_then(|s| s.strip_suffix("/photos"))
            .unwrap_or(""),
    );
    if session_id.is_empty() {
        return respond_json(stream, 400, &err_json("session id is required"));
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE session_id=?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    if exists.unwrap_or(0) == 0 {
        return respond_json(stream, 404, &err_json("session not found"));
    }
    let offset: i64 = query
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .max(0);
    let limit: i64 = query
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM photos WHERE session_id=?1",
            params![session_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut st = match conn.prepare(
        "SELECT p.photo_id, p.capture_time, p.camera_model, ol.original_filename, \
         d.relative_path, d.width, d.height, p.iso, p.exposure_time, p.f_number, p.lens_model, p.frame_seq \
         FROM photos p \
         LEFT JOIN original_locations ol ON ol.rowid=(SELECT MIN(rowid) FROM original_locations WHERE photo_id=p.photo_id) \
         LEFT JOIN derivatives d ON d.derivative_id=(SELECT MIN(derivative_id) FROM derivatives WHERE photo_id=p.photo_id) \
         WHERE p.session_id=?1 ORDER BY p.frame_seq LIMIT ?2 OFFSET ?3",
    ) {
        Ok(s) => s,
        Err(e) => return respond_json(stream, 500, &err_json(&e.to_string())),
    };
    let rows = st.query_map(params![session_id, limit, offset], |r| {
        Ok(serde_json::json!({
            "photo_id": r.get::<_, String>(0)?,
            "capture_time": r.get::<_, Option<String>>(1)?,
            "camera_model": r.get::<_, Option<String>>(2)?,
            "filename": r.get::<_, Option<String>>(3)?,
            "derivative_path": r.get::<_, Option<String>>(4)?,
            "derivative_width": r.get::<_, Option<i64>>(5)?,
            "derivative_height": r.get::<_, Option<i64>>(6)?,
            "iso": r.get::<_, Option<i64>>(7)?,
            "exposure_time": r.get::<_, Option<String>>(8)?,
            "f_number": r.get::<_, Option<f64>>(9)?,
            "lens_model": r.get::<_, Option<String>>(10)?,
            "frame_seq": r.get::<_, Option<i64>>(11)?,
        }))
    });
    let photos: Vec<serde_json::Value> = match rows {
        Ok(r) => r.flatten().collect(),
        Err(e) => return respond_json(stream, 500, &err_json(&e.to_string())),
    };
    respond_json(
        stream,
        200,
        &serde_json::json!({
            "session_id": session_id,
            "photos": photos,
            "total": total,
            "offset": offset,
            "limit": limit,
        }),
    )
}
