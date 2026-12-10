//! API endpoint handlers and shared helpers (ROADMAP V4-3).

use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags};

use super::http::respond_json;
use super::jobs::AppState;

pub mod archive;
pub mod assemble;
pub mod convert;
pub mod organize;
pub mod scan;
pub mod search;

fn json_str<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

// --- routing -------------------------------------------------------------------

/// В2-3 (backlog P1-4): before closing a socket, briefly drain any unread
/// client bytes and shut down gracefully — closing with unread request
/// data is what produced intermittent RST/ConnectionReset under polling.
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
pub(crate) fn open_cached_db(state: &Arc<AppState>, root: &Path) -> Option<Arc<Mutex<Connection>>> {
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

pub(crate) fn count_sessions(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE status='ACTIVE'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

// --- job runner ---------------------------------------------------------------

pub(crate) fn resolve_db_root(state: &Arc<AppState>, query: &HashMap<String, String>) -> PathBuf {
    if let Some(d) = query.get("db_root") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    state.db_root.lock().unwrap().clone()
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

pub(crate) fn handle_browse_folder(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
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
