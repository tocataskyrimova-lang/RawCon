//! HTTP transport plumbing (ROADMAP V4-3): request parsing and responses.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;

pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
    pub(crate) keep_alive: bool,
}

// Per-connection-thread keep-alive flag consulted by `respond_full`
// (handlers don't thread a context through every response call).
thread_local! {
    pub(crate) static KEEP_ALIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn percent_decode(s: &str) -> String {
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

pub(crate) fn parse_query(qs: &str) -> HashMap<String, String> {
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

pub(crate) fn read_request(
    stream: &mut TcpStream,
    idle_timeout: std::time::Duration,
) -> Option<Request> {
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

pub(crate) fn respond(
    stream: &mut TcpStream,
    code: u16,
    ctype: &str,
    body: &[u8],
) -> std::io::Result<()> {
    respond_full(stream, code, ctype, body, "")
}

pub(crate) fn respond_full(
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

pub(crate) fn respond_json(
    stream: &mut TcpStream,
    code: u16,
    v: &serde_json::Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_default();
    respond(stream, code, "application/json; charset=utf-8", &body)
}

pub(crate) fn err_json(msg: &str) -> serde_json::Value {
    serde_json::json!({"error": msg})
}

/// Native Windows folder-picker dialog (SHBrowseForFolderW). Runs on the
/// request thread and blocks until the user confirms or cancels.
/// В2-3 (backlog P1-4): before closing a socket, briefly drain any unread
/// client bytes and shut down gracefully — closing with unread request
/// data is what produced intermittent RST/ConnectionReset under polling.
pub(crate) fn drain_on_close(stream: &mut TcpStream) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b+c"), "a b c");
        let q = parse_query("camera=EOS%20R5&year=2026");
        assert_eq!(q.get("camera").map(|s| s.as_str()), Some("EOS R5"));
    }
}
