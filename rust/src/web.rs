//! Embedded local Web UI server (std-only HTTP, no external crates).
//!
//! Frontend is a single `web/index.html` baked in via `include_str!`.
//! All pipeline work runs in background threads controlled via `JobControl`
//! (pause/resume/stop) and reported through `GET /api/job/status`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::job::JobControl;
use crate::scanner::{Kind, ScanOptions};
use crate::volume;

const INDEX_HTML_TEMPLATE: &str = include_str!("web/index.html");

/// The frontend is a single embedded file, so it cannot know the commit it
/// was built from — the build stamp is injected at serve time.
fn index_html() -> String {
    INDEX_HTML_TEMPLATE.replace("__RAWCON_VERSION__", crate::VERSION)
}

#[derive(Clone, Default)]
pub struct JobInfo {
    pub kind: String,
    pub status: String, // idle | running | done | error | stopped
    pub done: usize,
    pub total: usize,
    pub current: String,
    pub converted: usize,
    pub skipped_done: usize,
    pub errors: usize,
    pub low_res_previews: usize,
    pub moved: usize,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub started_at: Option<std::time::Instant>,
    pub finished_at: Option<std::time::Instant>,
    pub job_seq: u64,
}

pub struct AppState {
    pub job: Mutex<JobInfo>,
    pub control: Mutex<Option<JobControl>>,
    pub db_root: Mutex<PathBuf>,
    /// RAW tree published after scan Phase 1, before EXIF reading finishes.
    pub partial_tree: Mutex<Option<serde_json::Value>>,
    /// In-memory thumbnail fallback when `<db_root>/.photon/thumbs/` is not
    /// writable (read-only media); bounded crudely (cleared at 256 entries).
    pub thumb_mem: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    /// В2-3: cached read-only DB connection per db_root (reopened when the
    /// root changes) instead of open-per-request.
    pub db_cache: Mutex<Option<(PathBuf, Arc<Mutex<Connection>>)>>,
}

impl AppState {
    pub fn new(db_root: PathBuf) -> Self {
        Self {
            job: Mutex::new(JobInfo {
                status: "idle".into(),
                ..Default::default()
            }),
            control: Mutex::new(None),
            db_root: Mutex::new(db_root),
            partial_tree: Mutex::new(None),
            thumb_mem: Mutex::new(std::collections::HashMap::new()),
            db_cache: Mutex::new(None),
        }
    }

    fn begin_job(&self, kind: &str) -> Result<JobControl, String> {
        let mut job = self.job.lock().unwrap();
        if job.status == "running" {
            return Err("A job is already running".into());
        }
        let control = JobControl::new();
        let seq = job.job_seq + 1;
        *job = JobInfo {
            kind: kind.to_string(),
            status: "running".into(),
            started_at: Some(std::time::Instant::now()),
            job_seq: seq,
            ..Default::default()
        };
        *self.control.lock().unwrap() = Some(control.clone());
        *self.partial_tree.lock().unwrap() = None;
        Ok(control)
    }

    fn finish_job(&self, result: Result<serde_json::Value, String>) {
        *self.partial_tree.lock().unwrap() = None;
        let mut job = self.job.lock().unwrap();
        job.finished_at = Some(std::time::Instant::now());
        match result {
            Ok(v) => {
                let stopped = v.get("stopped").and_then(|x| x.as_bool()).unwrap_or(false);
                job.status = if stopped {
                    "stopped".into()
                } else {
                    "done".into()
                };
                job.result = Some(v);
            }
            Err(e) => {
                job.status = "error".into();
                job.error = Some(e);
            }
        }
        // Preserve final live counters after the control handle is dropped.
        let ctrl = self.control.lock().unwrap().clone();
        if let Some(c) = ctrl {
            job.converted = job.converted.max(c.converted.load(Ordering::Relaxed));
            job.skipped_done = job.skipped_done.max(c.skipped.load(Ordering::Relaxed));
            job.errors = job.errors.max(c.errors.load(Ordering::Relaxed));
            job.low_res_previews = job.low_res_previews.max(c.low_res.load(Ordering::Relaxed));
            let d = c.done.load(Ordering::Relaxed);
            let t = c.total.load(Ordering::Relaxed);
            if t > 0 {
                job.done = d;
                job.total = t;
            }
        }
        *self.control.lock().unwrap() = None;
    }

    fn set_progress(&self, done: usize, total: usize, current: &str) {
        let mut job = self.job.lock().unwrap();
        job.done = done;
        job.total = total;
        job.current = current.to_string();
    }

    fn snapshot(&self) -> serde_json::Value {
        let job = self.job.lock().unwrap();
        let ctrl = self.control.lock().unwrap().clone();
        let running = job.status == "running";
        let (
            ctrl_done,
            ctrl_total,
            ctrl_current,
            ctrl_converted,
            ctrl_skipped,
            ctrl_errors,
            ctrl_low_res,
        ) = match &ctrl {
            Some(c) => (
                c.done.load(Ordering::Relaxed),
                c.total.load(Ordering::Relaxed),
                c.current.lock().map(|g| g.clone()).unwrap_or_default(),
                c.converted.load(Ordering::Relaxed),
                c.skipped.load(Ordering::Relaxed),
                c.errors.load(Ordering::Relaxed),
                c.low_res.load(Ordering::Relaxed),
            ),
            None => (0, 0, String::new(), 0, 0, 0, 0),
        };
        // While running, live control counters win (inventory phase keeps
        // total == 0 with done == candidates found so far).
        let has_ctrl = ctrl.is_some();
        let eff_done = if running && has_ctrl {
            ctrl_done
        } else {
            job.done
        };
        let eff_total = if running && (has_ctrl || ctrl_total > 0) {
            ctrl_total
        } else {
            job.total
        };
        let eff_converted = if running {
            ctrl_converted
        } else {
            job.converted
        };
        let eff_skipped = if running {
            ctrl_skipped
        } else {
            job.skipped_done
        };
        let eff_errors = if running { ctrl_errors } else { job.errors };
        let eff_low_res = if running {
            ctrl_low_res
        } else {
            job.low_res_previews
        };
        let elapsed = job.started_at.map(|t| {
            let end = job.finished_at.unwrap_or_else(std::time::Instant::now);
            end.duration_since(t).as_secs_f64()
        });
        let phase = ctrl.as_ref().map(|c| c.phase_value()).unwrap_or_default();
        // В1-8: Phase-2 (exif) rate is measured from the phase start, not
        // blended with inventory time. `done` is reset when the exif phase
        // begins, so activity/total line up with phase_elapsed.
        let phase_elapsed = if phase == "exif" {
            ctrl.as_ref()
                .and_then(|c| c.phase_elapsed_sec())
                .or(elapsed)
        } else {
            elapsed
        };
        // Activity rate: converted files for Stage 1, items done for other jobs.
        let activity = if eff_converted > 0 {
            eff_converted
        } else {
            eff_done
        };
        let fps = match phase_elapsed {
            Some(e) if e > 0.0 && activity > 0 => activity as f64 / e,
            _ => 0.0,
        };
        let eta = match phase_elapsed {
            Some(e) if e > 0.0 && activity > 0 && eff_total > eff_done => {
                Some((eff_total - eff_done) as f64 / (activity as f64 / e))
            }
            _ => None,
        };
        let partial_tree = self.partial_tree.lock().map(|g| g.clone()).unwrap_or(None);
        serde_json::json!({
            "job_seq": job.job_seq,
            "phase": phase,
            "partial_tree": partial_tree,
            "kind": job.kind,
            "status": job.status,
            "done": eff_done,
            "total": eff_total,
            "current": if running && !ctrl_current.is_empty() { ctrl_current } else { job.current.clone() },
            "converted": eff_converted,
            "skipped_done": eff_skipped,
            "errors": eff_errors,
            "low_res_previews": eff_low_res,
            "moved": job.moved,
            "elapsed_sec": elapsed,
            "phase_elapsed_sec": phase_elapsed,
            "exif_fallback_1mb": crate::exif::exif_1mb_fallback_count(),
            "fps": fps,
            "eta_sec": eta,
            "result": job.result,
            "error": job.error,
        })
    }
}

pub fn bind(port: u16) -> Result<(TcpListener, u16), String> {
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let actual = listener.local_addr().map_err(|e| e.to_string())?.port();
    Ok((listener, actual))
}

pub fn serve_listener(listener: TcpListener, state: Arc<AppState>, shutdown: Arc<AtomicBool>) {
    listener.set_nonblocking(true).ok();
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                // Accepted sockets inherit the listener's non-blocking mode
                // on Windows; connection threads need blocking reads (with
                // read timeouts) — otherwise keep-alive's second read()
                // returns WouldBlock instantly and looks like EOF.
                let _ = stream.set_nonblocking(false);
                let st = state.clone();
                let sd = shutdown.clone();
                std::thread::spawn(move || {
                    let _ = handle_client(stream, &st, &sd);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

pub fn open_browser(url: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let r = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if (r as isize) > 32 {
            return;
        }
    }
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
}

// --- HTTP plumbing -----------------------------------------------------------

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    body: Vec<u8>,
    keep_alive: bool,
}

// Per-connection-thread keep-alive flag consulted by `respond_full`
// (handlers don't thread a context through every response call).
thread_local! {
    static KEEP_ALIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(h) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(h);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for part in qs.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((a, b)) => (a, b),
            None => (part, ""),
        };
        m.insert(percent_decode(k), percent_decode(v));
    }
    m
}

fn read_request(stream: &mut TcpStream, idle_timeout: std::time::Duration) -> Option<Request> {
    stream.set_read_timeout(Some(idle_timeout)).ok();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 128 * 1024 {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let version = parts.next().unwrap_or("").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target.clone(), HashMap::new()),
    };
    let mut content_len: usize = 0;
    let mut connection_hdr = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("connection") {
                connection_hdr = v.trim().to_lowercase();
            }
        }
    }
    // В2-3: HTTP/1.1 defaults to keep-alive; explicit header wins.
    let keep_alive = if connection_hdr.contains("close") {
        false
    } else if connection_hdr.contains("keep-alive") {
        true
    } else {
        version == "HTTP/1.1"
    };
    let mut body: Vec<u8> = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_len);
    Some(Request {
        method,
        path,
        query,
        body,
        keep_alive,
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn respond(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    respond_full(stream, code, ctype, body, "")
}

fn respond_full(
    stream: &mut TcpStream,
    code: u16,
    ctype: &str,
    body: &[u8],
    extra_headers: &str,
) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let extra = if extra_headers.is_empty() {
        String::new()
    } else {
        format!("{extra_headers}\r\n")
    };
    let conn_hdr = if KEEP_ALIVE.try_with(|c| c.get()).unwrap_or(false) {
        "keep-alive"
    } else {
        "close"
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n{extra}\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn respond_json(stream: &mut TcpStream, code: u16, v: &serde_json::Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_default();
    respond(stream, code, "application/json; charset=utf-8", &body)
}

fn err_json(msg: &str) -> serde_json::Value {
    serde_json::json!({"error": msg})
}

/// Native Windows folder-picker dialog (SHBrowseForFolderW). Runs on the
/// request thread and blocks until the user confirms or cancels.
fn browse_folder_dialog(title: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };
        use windows_sys::Win32::UI::Shell::{
            SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
            BROWSEINFOW,
        };
        unsafe {
            // COM apartment for the shell dialog; result ignored (already init ok).
            let _ = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED as u32);
            let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let mut display = [0u16; 260];
            let bi = BROWSEINFOW {
                hwndOwner: std::ptr::null_mut(),
                pidlRoot: std::ptr::null_mut(),
                pszDisplayName: display.as_mut_ptr(),
                lpszTitle: title_w.as_ptr(),
                ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
                lpfn: None,
                lParam: 0,
                iImage: 0,
            };
            let pidl = SHBrowseForFolderW(&bi);
            let result = if pidl.is_null() {
                None
            } else {
                let mut path_buf = [0u16; 1024];
                let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr());
                windows_sys::Win32::System::Com::CoTaskMemFree(pidl as *mut std::ffi::c_void);
                if ok == 0 {
                    None
                } else {
                    let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
                    Some(String::from_utf16_lossy(&path_buf[..len]))
                }
            };
            CoUninitialize();
            result
        }
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        None
    }
}

fn handle_browse_folder(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let title = json_str(&v, "title")
        .unwrap_or("Выберите папку")
        .to_string();
    match browse_folder_dialog(&title) {
        Some(path) => respond_json(stream, 200, &serde_json::json!({"path": path})),
        None => respond_json(stream, 200, &serde_json::json!({"cancelled": true})),
    }
}

// --- DB helpers --------------------------------------------------------------

fn db_path_for(root: &Path) -> PathBuf {
    root.join(".photon").join("photon.db")
}

fn open_readonly_db(root: &Path) -> Option<Connection> {
    let p = db_path_for(root);
    if !p.exists() {
        return None;
    }
    Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
}

/// В2-3: cached read-only connection (keyed by db_root). Callers lock the
/// returned mutex for the duration of their queries; each query still
/// starts a fresh read transaction, so WAL updates from assemble become
/// visible between requests.
fn open_cached_db(state: &Arc<AppState>, root: &Path) -> Option<Arc<Mutex<Connection>>> {
    let mut g = state.db_cache.lock().unwrap();
    if let Some((cached_root, conn)) = g.as_ref() {
        if cached_root == root {
            return Some(conn.clone());
        }
    }
    let conn = Arc::new(Mutex::new(open_readonly_db(root)?));
    *g = Some((root.to_path_buf(), conn.clone()));
    Some(conn)
}

fn count_sessions(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE status='ACTIVE'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

// --- job runner ---------------------------------------------------------------

fn start_job<F>(state: Arc<AppState>, kind: &str, work: F) -> Result<(), String>
where
    F: FnOnce(Arc<AppState>, JobControl) -> Result<serde_json::Value, String> + Send + 'static,
{
    let control = state.begin_job(kind)?;
    std::thread::spawn(move || {
        let st = state.clone();
        let ctrl = control.clone();
        // NOTE(relay): catch_unwind only works with panic=unwind. The release
        // profile sets panic="abort" (Cargo.toml), so in release builds a job
        // panic aborts the whole process instead of landing here — decide one
        // strategy (see docs/AUDIT.md backlog P0-1) before adding panicky code.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(st.clone(), ctrl)));
        let mapped = match result {
            Ok(r) => r,
            Err(_) => Err("job panicked".to_string()),
        };
        st.finish_job(mapped);
    });
    Ok(())
}

fn json_str<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

// --- routing -------------------------------------------------------------------

/// В2-3 (backlog P1-4): before closing a socket, briefly drain any unread
/// client bytes and shut down gracefully — closing with unread request
/// data is what produced intermittent RST/ConnectionReset under polling.
fn drain_on_close(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(100)));
    let mut buf = [0u8; 4096];
    let mut drained = 0usize;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                drained += n;
                if drained > 65_536 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

fn handle_client(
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
            ("GET", "/api/state") => {
                let root = resolve_db_root(state, &req.query);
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
                        let q1 = |sql: &str| {
                            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0)
                        };
                        let mounts: Vec<String> = {
                            let mut st = match conn.prepare("SELECT mount_point FROM volumes") {
                                Ok(s) => s,
                                Err(_) => {
                                    return respond_json(
                                        &mut stream,
                                        500,
                                        &err_json("db query failed"),
                                    )
                                }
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
                    &mut stream,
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
            ("POST", "/api/browse-folder") => handle_browse_folder(&mut stream, &req.body),
            ("POST", "/api/shutdown") => {
                shutdown.store(true, Ordering::Relaxed);
                respond_json(&mut stream, 200, &serde_json::json!({"ok": true}))
            }
            ("POST", "/api/scan") => handle_scan(&mut stream, state, &req.body),
            ("POST", "/api/convert") => handle_convert(&mut stream, state, &req.body),
            ("POST", "/api/organize") => handle_organize(&mut stream, state, &req.body),
            ("POST", "/api/organize/preview") => {
                handle_organize_preview(&mut stream, state, &req.body)
            }
            ("GET", "/api/organize/pending") => handle_pending(&mut stream, state, &req.query),
            ("POST", "/api/assemble") => handle_assemble(&mut stream, state, &req.body),
            ("GET", "/api/search") => handle_search(&mut stream, state, &req.query),
            ("GET", p) if p.starts_with("/api/session/") && p.ends_with("/photos") => {
                handle_session_photos(&mut stream, state, &req.query, p)
            }
            ("GET", "/api/image") => handle_image(&mut stream, state, &req.query),
            ("GET", "/api/thumb") => handle_thumb(&mut stream, state, &req.query),
            ("POST", "/api/open-original") => handle_open_original(&mut stream, state, &req.body),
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

fn scan_json(result: &crate::scanner::ScanResult) -> serde_json::Value {
    serde_json::json!({
        "source": result.source_root.to_string_lossy(),
        "files": result.files.len(),
        "rejected_jpgs": result.rejected_jpgs,
        "excluded": result.excluded,
        "access_errors": result.access_errors,
        "cameras": result.cameras.iter().map(|c| serde_json::json!({
            "make": c.make, "model": c.model,
            "counts": {"ARW": c.arw, "CR2": c.cr2, "OTHER_RAW": c.other_raw, "JPG": c.jpg},
            "shoots_estimate": c.shoots_estimate,
        })).collect::<Vec<_>>(),
        "raw_tree": result.raw_tree.as_ref().map(crate::scanner::tree_to_json),
        "raw_files": result.files.iter().filter(|f| f.kind == Kind::Raw)
            .map(|f| serde_json::json!({"path": f.path.to_string_lossy(), "rel_path": f.rel_path, "size": f.size}))
            .collect::<Vec<_>>(),
    })
}

fn handle_scan(stream: &mut TcpStream, state: &Arc<AppState>, body: &[u8]) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let Some(source) = json_str(&v, "source").map(PathBuf::from) else {
        return respond_json(stream, 400, &err_json("source is required"));
    };
    if !source.exists() {
        return respond_json(stream, 400, &err_json("source not found"));
    }
    let st = state.clone();
    match start_job(st, "scan", move |st2, control| {
        // Publish the RAW tree as soon as inventory (Phase 1) completes.
        let st_tree = st2.clone();
        let on_tree = move |tree: &crate::scanner::DirNode| {
            if let Ok(mut g) = st_tree.partial_tree.lock() {
                *g = Some(crate::scanner::tree_to_json(tree));
            }
        };
        let result = crate::scanner::scan_light_with(
            &source,
            90,
            ScanOptions {
                include_organized_img: false,
                control: Some(control),
                on_tree_ready: Some(&on_tree),
                timings: None,
                scan_threads: None,
                inventory_threads: None,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(scan_json(&result))
    }) {
        Ok(()) => respond_json(stream, 200, &serde_json::json!({"started": true})),
        Err(e) => respond_json(stream, 409, &err_json(&e)),
    }
}

fn handle_convert(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let Some(source) = json_str(&v, "source").map(PathBuf::from) else {
        return respond_json(stream, 400, &err_json("source is required"));
    };
    if !source.exists() {
        return respond_json(stream, 400, &err_json("source not found"));
    }
    let dirs: Vec<String> = v
        .get("dirs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let profile = json_str(&v, "profile").unwrap_or("UNIVERSAL").to_string();
    let use_external = v
        .get("use_external_decoder")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let verify_deep = v
        .get("verify_deep")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let st = state.clone();
    match start_job(st, "convert", move |st2, control| {
        let root =
            crate::scanner::strip_verbatim(&source.canonicalize().map_err(|e| e.to_string())?);
        let scan = crate::scanner::scan_light_with(
            &root,
            90,
            ScanOptions {
                include_organized_img: false,
                control: Some(control.clone()),
                on_tree_ready: None,
                timings: None,
                scan_threads: None,
                inventory_threads: None,
            },
        )
        .map_err(|e| e.to_string())?;
        let files: Vec<PathBuf> = scan
            .files
            .iter()
            .filter(|f| {
                f.kind == Kind::Raw
                    && (dirs.is_empty()
                        || dirs.iter().any(|d| {
                            let d = d.trim_end_matches('/');
                            d == "." || f.rel_path == d || f.rel_path.starts_with(&format!("{d}/"))
                        }))
            })
            .map(|f| f.path.clone())
            .collect();
        let spec = crate::convert::spec_for(&profile, None, None)?;
        let journal = crate::journal::WorkJournal::open(&crate::journal::work_journal_path(&root))
            .map_err(|e| e.to_string())?;
        let mut prog = |done: usize, total: usize| {
            st2.set_progress(done, total, "");
            let mut job = st2.job.lock().unwrap();
            job.done = done;
            job.total = total;
        };
        let stats = crate::convert::convert_files_ctrl(
            &root,
            &files,
            &spec,
            &journal,
            Some(&mut prog),
            Some(control),
            use_external,
            None,
            verify_deep,
        )?;
        {
            let mut job = st2.job.lock().unwrap();
            job.converted = stats.converted;
            job.skipped_done = stats.skipped_done;
            job.errors = stats.errors;
            job.low_res_previews = stats.low_res_previews;
        }
        Ok(serde_json::json!({
            "converted": stats.converted,
            "skipped_done": stats.skipped_done,
            "errors": stats.errors,
            "bytes_in": stats.bytes_in,
            "bytes_out": stats.bytes_out,
            "low_res_previews": stats.low_res_previews,
            "profile_note": stats.profile_note,
            "stopped": stats.stopped,
            "external_decoder_used": stats.external_decoder_used,
            "error_messages": stats.error_messages,
        }))
    }) {
        Ok(()) => respond_json(stream, 200, &serde_json::json!({"started": true})),
        Err(e) => respond_json(stream, 409, &err_json(&e)),
    }
}

fn handle_organize(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let Some(source) = json_str(&v, "source").map(PathBuf::from) else {
        return respond_json(stream, 400, &err_json("source is required"));
    };
    if !source.exists() {
        return respond_json(stream, 400, &err_json("source not found"));
    }
    let target = json_str(&v, "target").map(PathBuf::from);
    let gap = v.get("gap_minutes").and_then(|x| x.as_i64()).unwrap_or(90);
    let mode = json_str(&v, "mode").unwrap_or("leave").to_string();
    let st = state.clone();
    match start_job(st, "organize", move |st2, control| {
        if mode == "leave" {
            return Ok(serde_json::json!({"mode": "leave", "moved": 0}));
        }
        let org = crate::organize::Organizer::new(&source, target.as_deref(), gap)?;
        let result = if mode == "resume" {
            org.execute_plan_ctrl(None, None, Some(control))
        } else {
            let plan = org.build_plan(None)?;
            org.execute_plan_ctrl(Some(&plan.plan_id), None, Some(control))
        };
        {
            let mut job = st2.job.lock().unwrap();
            job.moved = result.get("moved").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
            job.errors = result.get("errors").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
        }
        Ok(result)
    }) {
        Ok(()) => respond_json(stream, 200, &serde_json::json!({"started": true})),
        Err(e) => respond_json(stream, 409, &err_json(&e)),
    }
}

fn handle_pending(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    query: &HashMap<String, String>,
) -> std::io::Result<()> {
    let source = query
        .get("source")
        .map(PathBuf::from)
        .unwrap_or_else(|| state.db_root.lock().unwrap().clone());
    let journal_file = crate::journal::work_journal_path(&source);
    if !journal_file.exists() {
        return respond_json(stream, 200, &serde_json::json!({"pending": false}));
    }
    match crate::journal::WorkJournal::open(&journal_file) {
        Ok(j) => match j.unfinished_plan_id() {
            Some(pid) => {
                let (total, moved) = j.plan_stats(&pid);
                respond_json(
                    stream,
                    200,
                    &serde_json::json!({
                        "pending": true, "plan_id": pid, "total": total, "moved": moved,
                        "remaining": total - moved,
                    }),
                )
            }
            None => respond_json(stream, 200, &serde_json::json!({"pending": false})),
        },
        Err(e) => respond_json(stream, 500, &err_json(&e.to_string())),
    }
}

fn handle_organize_preview(
    stream: &mut TcpStream,
    _state: &Arc<AppState>,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let Some(source) = json_str(&v, "source").map(PathBuf::from) else {
        return respond_json(stream, 400, &err_json("source is required"));
    };
    if !source.exists() {
        return respond_json(stream, 400, &err_json("source not found"));
    }
    let target = json_str(&v, "target").map(PathBuf::from);
    let gap = v.get("gap_minutes").and_then(|x| x.as_i64()).unwrap_or(90);
    let org = match crate::organize::Organizer::new(&source, target.as_deref(), gap) {
        Ok(o) => o,
        Err(e) => return respond_json(stream, 500, &err_json(&e)),
    };
    let plan = match org.build_plan_persist(None, false) {
        Ok(p) => p,
        Err(e) => return respond_json(stream, 500, &err_json(&e)),
    };
    respond_json(
        stream,
        200,
        &serde_json::json!({
            "plan_id": plan.plan_id,
            "shoots": plan.shoots.iter().map(|s| serde_json::json!({
                "session_id": s.session_id, "rel_dir": s.rel_dir,
                "started_at": s.started_at, "ended_at": s.ended_at,
                "raw_count": s.raw_count, "img_count": s.img_count,
            })).collect::<Vec<_>>(),
            "items": plan.items.iter().map(|i| serde_json::json!({
                "src": i.src.to_string_lossy(), "dst": i.dst.to_string_lossy(), "kind": i.kind,
            })).collect::<Vec<_>>(),
        }),
    )
}

fn handle_assemble(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
    let (Some(source), Some(target)) = (
        json_str(&v, "source").map(PathBuf::from),
        json_str(&v, "target").map(PathBuf::from),
    ) else {
        return respond_json(stream, 400, &err_json("source and target are required"));
    };
    if !source.exists() {
        return respond_json(stream, 400, &err_json("source not found"));
    }
    let profile = json_str(&v, "profile").unwrap_or("UNIVERSAL").to_string();
    let convert_missing = v
        .get("convert_missing")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let deploy = v.get("deploy").and_then(|x| x.as_bool()).unwrap_or(true);
    let gap = v.get("gap_minutes").and_then(|x| x.as_i64()).unwrap_or(90);
    let st = state.clone();
    let target_for_state = target.clone();
    match start_job(st, "assemble", move |st2, control| {
        let mut prog = |done: usize, total: usize| {
            st2.set_progress(done, total, "");
        };
        let result = crate::assemble::assemble(
            &source,
            &target,
            &profile,
            convert_missing,
            deploy,
            gap,
            Some(&mut prog),
            Some(control),
        )?;
        *st2.db_root.lock().unwrap() = target_for_state.clone();
        {
            let mut job = st2.job.lock().unwrap();
            job.errors = result.get("errors").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
        }
        Ok(result)
    }) {
        Ok(()) => respond_json(stream, 200, &serde_json::json!({"started": true})),
        Err(e) => respond_json(stream, 409, &err_json(&e)),
    }
}

fn resolve_db_root(state: &Arc<AppState>, query: &HashMap<String, String>) -> PathBuf {
    if let Some(d) = query.get("db_root") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    state.db_root.lock().unwrap().clone()
}

fn handle_search(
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
fn handle_session_photos(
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

/// Cache key for a thumbnail: derivative identity + size, so a regenerated
/// derivative never serves the stale thumbnail (В2-1).
fn thumb_key(photo_id: &str, derivative_id: i64, file_size: i64) -> String {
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

fn thumb_cache_path(root: &Path, key: &str) -> PathBuf {
    root.join(".photon")
        .join("thumbs")
        .join(format!("{key}.jpg"))
}

/// В2-1: 420px JPEG thumbnail with disk cache (<db_root>/.photon/thumbs/)
/// and an in-memory fallback for read-only roots. The archive grid must
/// never pull full-size derivatives (500 frames ≈ 250 MB before this).
fn handle_thumb(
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

fn handle_image(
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

fn handle_open_original(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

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
        let cache = thumb_cache_path(&dir, &thumb_key("PHO_TEST", 7, jpeg.len() as i64));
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

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b+c"), "a b c");
        let q = parse_query("camera=EOS%20R5&year=2026");
        assert_eq!(q.get("camera").map(|s| s.as_str()), Some("EOS R5"));
    }

    /// A panic inside a background job must be reported as a failed job, not
    /// as a dead server. This only holds when the release profile unwinds
    /// (`catch_unwind` is a no-op under `panic = "abort"`).
    #[test]
    fn job_panic_is_reported_as_error() {
        let dir = std::env::temp_dir().join(format!("rawcon-panic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(AppState::new(dir.clone()));
        let st = state.clone();
        let started = start_job(
            st,
            "panic-probe",
            move |_st, _ctrl| -> Result<serde_json::Value, String> {
                panic!("boom");
            },
        );
        assert!(started.is_ok(), "job must start: {started:?}");

        let mut snap = state.snapshot();
        for _ in 0..500 {
            if snap.get("status").and_then(|s| s.as_str()) != Some("running") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            snap = state.snapshot();
        }
        assert_eq!(
            snap.get("status").and_then(|s| s.as_str()),
            Some("error"),
            "panicking job must land in status=error: {snap}"
        );
        assert!(
            snap.get("error").and_then(|e| e.as_str()).is_some(),
            "error message must be present: {snap}"
        );
        // The server state stays usable after the panic.
        assert_eq!(
            state.snapshot().get("status").and_then(|s| s.as_str()),
            Some("error")
        );
        // В1-8: phase timing is always reported (falls back to total elapsed).
        assert!(state.snapshot().get("phase_elapsed_sec").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Guard for the release profile: `panic = "abort"` silently disables
    /// `catch_unwind`, so the panic test above would pass in debug builds
    /// while the shipped binary would still die on a panicking job.
    #[test]
    fn release_profile_does_not_abort_on_panic() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest).expect("Cargo.toml");
        let release = text
            .split("[profile.release]")
            .nth(1)
            .expect("[profile.release] section in Cargo.toml");
        assert!(
            !release.contains("panic = \"abort\""),
            "release profile must not use panic=abort: catch_unwind would never run"
        );
    }
}
