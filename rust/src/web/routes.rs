//! Route dispatch: one connection = sequential keep-alive requests.

use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::api::{archive, assemble, convert, organize, scan, search};
use super::http::{drain_on_close, err_json, read_request, respond, respond_json, KEEP_ALIVE};
use super::index_html;
use super::jobs::AppState;
use crate::volume;

pub(crate) fn handle_client(
    mut stream: TcpStream,
    state: &Arc<AppState>,
    shutdown: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    // В2-3: keep-alive loop — one connection thread serves sequential
    // requests on the same socket until the client closes, the request
    // says Connection: close, or the server shuts down.
    let mut first = true;
    loop {
        let idle = if first {
            std::time::Duration::from_secs(15)
        } else {
            std::time::Duration::from_secs(5)
        };
        first = false;
        let Some(req) = read_request(&mut stream, idle) else {
            break;
        };
        KEEP_ALIVE.with(|c| c.set(req.keep_alive));
        let keep_alive = req.keep_alive;
        let path = req.path.as_str();
        let result = match (req.method.as_str(), path) {
            ("GET", "/") => {
                let html = index_html();
                respond(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    html.as_bytes(),
                )
            }
            ("GET", "/api/version") => respond_json(
                &mut stream,
                200,
                &serde_json::json!({
                    "version": crate::VERSION,
                    "package_version": env!("CARGO_PKG_VERSION"),
                    "commit": env!("RAWCON_COMMIT"),
                }),
            ),
            ("GET", "/api/state") => archive::handle_state(&mut stream, state, &req.query),
            ("GET", "/api/drives") => {
                let vols: Vec<serde_json::Value> = volume::list_connected_volumes()
                    .iter()
                    .map(|v| {
                        serde_json::json!({
                            "volume_id": v.volume_id,
                            "mount_point": v.mount_point,
                            "label": v.label,
                            "filesystem": v.filesystem,
                            "capacity_gb": v.capacity_bytes as f64 / 1073741824.0,
                            "free_gb": v.free_bytes as f64 / 1073741824.0,
                        })
                    })
                    .collect();
                respond_json(&mut stream, 200, &serde_json::json!({"volumes": vols}))
            }
            ("GET", "/api/job/status") => respond_json(&mut stream, 200, &state.snapshot()),
            ("POST", "/api/job/pause") => {
                if let Some(c) = state.control.lock().unwrap().as_ref() {
                    c.set_paused(true);
                }
                respond_json(&mut stream, 200, &state.snapshot())
            }
            ("POST", "/api/job/resume") => {
                if let Some(c) = state.control.lock().unwrap().as_ref() {
                    c.set_paused(false);
                }
                respond_json(&mut stream, 200, &state.snapshot())
            }
            ("POST", "/api/job/stop") => {
                if let Some(c) = state.control.lock().unwrap().as_ref() {
                    c.request_stop();
                }
                respond_json(&mut stream, 200, &state.snapshot())
            }
            ("POST", "/api/browse-folder") => {
                super::api::handle_browse_folder(&mut stream, &req.body)
            }
            ("POST", "/api/shutdown") => {
                shutdown.store(true, Ordering::Relaxed);
                respond_json(&mut stream, 200, &serde_json::json!({"ok": true}))
            }
            ("POST", "/api/scan") => scan::handle_scan(&mut stream, state, &req.body),
            ("POST", "/api/convert") => convert::handle_convert(&mut stream, state, &req.body),
            ("POST", "/api/organize") => organize::handle_organize(&mut stream, state, &req.body),
            ("POST", "/api/organize/preview") => {
                organize::handle_organize_preview(&mut stream, state, &req.body)
            }
            ("GET", "/api/organize/pending") => {
                organize::handle_pending(&mut stream, state, &req.query)
            }
            ("POST", "/api/assemble") => assemble::handle_assemble(&mut stream, state, &req.body),
            ("GET", "/api/search") => search::handle_search(&mut stream, state, &req.query),
            ("GET", p) if p.starts_with("/api/session/") && p.ends_with("/photos") => {
                search::handle_session_photos(&mut stream, state, &req.query, p)
            }
            ("GET", "/api/image") => archive::handle_image(&mut stream, state, &req.query),
            ("GET", "/api/thumb") => archive::handle_thumb(&mut stream, state, &req.query),
            ("POST", "/api/open-original") => {
                archive::handle_open_original(&mut stream, state, &req.body)
            }
            _ => respond_json(&mut stream, 404, &err_json("not found")),
        };
        let _ = result;
        if !keep_alive || shutdown.load(Ordering::Relaxed) {
            break;
        }
    }
    drain_on_close(&mut stream);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    use rusqlite::{params, Connection};

    use crate::web::{bind, serve_listener};

    fn http_get(port: u16, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let code: u16 = resp
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp)
    }

    fn http_get_bytes(port: u16, path: &str) -> (u16, String, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let split = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let head = String::from_utf8_lossy(&resp[..split]).to_string();
        let code: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, head, resp[split + 4..].to_vec())
    }

    #[test]
    fn server_drives_and_search_empty_db() {
        let dir = std::env::temp_dir().join(format!("rawcon-web-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (listener, port) = bind(0).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(AppState::new(dir.clone()));
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || serve_listener(listener, state, sd));

        let (code, resp) = http_get(port, "/api/drives");
        assert_eq!(code, 200);
        assert!(resp.contains("\"volumes\""));

        let (code2, resp2) = http_get(port, "/api/search");
        assert_eq!(code2, 200);
        assert!(resp2.contains("\"sessions\""));

        let (code3, _) = http_get(port, "/");
        assert_eq!(code3, 200);
        shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В2-1: /api/thumb serves a ≤420px JPEG, caches it on disk under
    /// .photon/thumbs/, and sends cache headers.
    #[test]
    fn thumb_endpoint_downscales_and_caches() {
        let dir = std::env::temp_dir().join(format!("rawcon-thumb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photon = dir.join(".photon");
        std::fs::create_dir_all(&photon).unwrap();
        // 800x400 derivative (twice the thumb budget).
        let deriv_dir = dir.join("PHOTO").join("s1");
        std::fs::create_dir_all(&deriv_dir).unwrap();
        let img = image::RgbImage::from_fn(800, 400, |x, y| {
            image::Rgb([((x * 7) % 256) as u8, ((y * 11) % 256) as u8, 128])
        });
        let mut cur = std::io::Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img))
            .unwrap();
        let jpeg = cur.into_inner();
        std::fs::write(deriv_dir.join("x.jpg"), &jpeg).unwrap();
        {
            let conn = Connection::open(photon.join("photon.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE derivatives (derivative_id INTEGER PRIMARY KEY, photo_id TEXT NOT NULL, relative_path TEXT NOT NULL, file_size INTEGER NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO derivatives VALUES (7, 'PHO_TEST', 'PHOTO/s1/x.jpg', ?1)",
                params![jpeg.len() as i64],
            )
            .unwrap();
        }

        let (listener, port) = bind(0).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(AppState::new(dir.clone()));
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || serve_listener(listener, state, sd));

        let (code, head, body) = http_get_bytes(port, "/api/thumb?photo_id=PHO_TEST");
        assert_eq!(code, 200, "{head}");
        assert!(
            head.to_lowercase().contains("content-type: image/jpeg"),
            "{head}"
        );
        assert!(head.contains("ETag:"), "{head}");
        assert_eq!(
            crate::convert::jpeg_dimensions(&body),
            Some((420, 210)),
            "long edge must be capped at 420"
        );
        let cache =
            archive::thumb_cache_path(&dir, &archive::thumb_key("PHO_TEST", 7, jpeg.len() as i64));
        assert!(cache.exists(), "disk cache file must be created: {cache:?}");
        // Second hit comes back identical (cache path).
        let (code2, _, body2) = http_get_bytes(port, "/api/thumb?photo_id=PHO_TEST");
        assert_eq!(code2, 200);
        assert_eq!(body, body2);

        shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В2-2: /api/search returns session metadata only (no embedded photos);
    /// photos come paginated from /api/session/{id}/photos. Filter combos
    /// go through the dynamic params path.
    #[test]
    fn search_is_metadata_only_and_photos_paginate() {
        let dir = std::env::temp_dir().join(format!("rawcon-search2-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let photon = dir.join(".photon");
        std::fs::create_dir_all(&photon).unwrap();
        {
            let conn = Connection::open(photon.join("photon.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, short_id TEXT, date_folder TEXT, started_at TEXT, ended_at TEXT, photo_count INTEGER, completeness_status TEXT, relative_dir TEXT, camera_model TEXT, status TEXT);
                 CREATE TABLE photos (photo_id TEXT PRIMARY KEY, session_id TEXT, capture_time TEXT, camera_model TEXT, iso INTEGER, exposure_time TEXT, f_number REAL, lens_model TEXT, frame_seq INTEGER);
                 CREATE TABLE derivatives (derivative_id INTEGER PRIMARY KEY, photo_id TEXT, relative_path TEXT, width INTEGER, height INTEGER, file_size INTEGER);
                 CREATE TABLE original_locations (photo_id TEXT, original_filename TEXT);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions VALUES ('SHOOT_X','X','2026/01','2026-01-15 10:00:00','2026-01-15 11:00:00',3,'PARTIAL','2026/01/2026-01-15_SHOOT_X','EOS R5','ACTIVE')",
                [],
            )
            .unwrap();
            for i in 1..=3_i64 {
                conn.execute(
                    "INSERT INTO photos VALUES (?1,'SHOOT_X','2026-01-15 10:00:00','EOS R5',100,'1/125',2.8,'RF',?2)",
                    params![format!("PHO_{i}"), i],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO derivatives VALUES (?1,?2,?3,800,400,1234)",
                    params![i, format!("PHO_{i}"), format!("PHOTO/{i}.jpg")],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO original_locations VALUES (?1,?2)",
                    params![format!("PHO_{i}"), format!("DSC{i}.ARW")],
                )
                .unwrap();
            }
        }

        let (listener, port) = bind(0).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(AppState::new(dir.clone()));
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || serve_listener(listener, state, sd));

        let (code, resp) = http_get(port, "/api/search");
        assert_eq!(code, 200);
        let body: serde_json::Value =
            serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        let sessions = body["sessions"].as_array().expect("sessions");
        assert_eq!(sessions.len(), 1, "{body}");
        assert!(
            sessions[0].get("photos").is_none(),
            "search must not embed photos: {body}"
        );
        assert_eq!(sessions[0]["cover_photo_id"], "PHO_1");

        // Filter combination through the dynamic-params path.
        let (code, resp) = http_get(port, "/api/search?camera=EOS%20R5&year=2026");
        assert_eq!(code, 200);
        assert!(resp.contains("SHOOT_X"), "{resp}");
        let (code, resp) = http_get(port, "/api/search?camera=Nope");
        assert_eq!(code, 200);
        assert!(!resp.contains("SHOOT_X"), "{resp}");

        // Pagination: limit=2 then offset=2.
        let (code, resp) = http_get(port, "/api/session/SHOOT_X/photos?offset=0&limit=2");
        assert_eq!(code, 200);
        let body: serde_json::Value =
            serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        assert_eq!(body["total"], 3, "{body}");
        assert_eq!(body["photos"].as_array().unwrap().len(), 2, "{body}");
        assert_eq!(body["photos"][0]["filename"], "DSC1.ARW", "{body}");
        let (code, resp) = http_get(port, "/api/session/SHOOT_X/photos?offset=2&limit=2");
        assert_eq!(code, 200);
        let body: serde_json::Value =
            serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
        assert_eq!(body["photos"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["photos"][0]["photo_id"], "PHO_3", "{body}");

        let (code404, _) = http_get(port, "/api/session/NOPE/photos");
        assert_eq!(code404, 404);

        shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В2-3: keep-alive — many sequential requests on ONE socket (the
    /// polling pattern that used to churn connections and occasionally RST).
    #[test]
    fn keep_alive_serves_many_requests_on_one_socket() {
        use std::io::{BufRead, BufReader};
        let dir = std::env::temp_dir().join(format!("rawcon-keepalive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (listener, port) = bind(0).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(AppState::new(dir.clone()));
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || serve_listener(listener, state, sd));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for i in 0..200 {
            write!(
                stream,
                "GET /api/job/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
            )
            .unwrap();
            stream.flush().unwrap();
            let mut status_line = String::new();
            reader.read_line(&mut status_line).unwrap();
            assert!(status_line.contains(" 200 "), "request {i}: {status_line}");
            let mut content_len = 0usize;
            let mut conn_hdr = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let lower = line.to_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_len = v.trim().parse().unwrap();
                } else if lower.starts_with("connection:") {
                    conn_hdr = lower.trim().to_string();
                }
                if line == "\r\n" {
                    break;
                }
            }
            if i == 0 {
                assert!(
                    conn_hdr.contains("keep-alive"),
                    "first response: {conn_hdr}"
                );
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).unwrap();
        }

        shutdown.store(true, Ordering::Relaxed);
        drop(stream);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
