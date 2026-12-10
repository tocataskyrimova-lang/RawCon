//! Embedded local Web UI server (std-only HTTP, no external crates).
//! Frontend is a single `index.html` baked in via `include_str!`.
//! Split per ROADMAP V4-3: http (transport), jobs (state), routes
//! (dispatch), api (endpoint handlers); this module is the public API.

pub mod api;
pub mod http;
pub mod jobs;
pub mod routes;

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use jobs::AppState;

const INDEX_HTML_TEMPLATE: &str = include_str!("index.html");

/// The frontend is a single embedded file, so it cannot know the commit it
/// was built from — the build stamp is injected at serve time.
pub(crate) fn index_html() -> String {
    INDEX_HTML_TEMPLATE.replace("__RAWCON_VERSION__", crate::VERSION)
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
                    let _ = routes::handle_client(stream, &st, &sd);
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
