//! В4-2 smoke test: end-to-end pipeline through the real binary.
//!
//! Generates a deterministic library (`bench gen`), then drives every
//! stage via CLI — scan → convert → organize (plan) → assemble — and
//! finally boots the Web UI from the deployed node to assert
//! /api/search, /api/session/{id}/photos and /api/thumb. A regression in
//! stage contracts (not just compilation) fails here.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command};

const EXE: &str = env!("CARGO_BIN_EXE_rawcon");

/// Percent-encode a query value (spaces, `&`, `=`, non-ASCII, …) so paths
/// stay a single token on the request line even on Windows profiles whose
/// user directory contains spaces. Drive letter, `:` and backslashes are
/// kept literal — the server's percent-decoder passes them through.
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b':'
            | b'\\'
            | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn run(args: &[&str]) -> (bool, serde_json::Value) {
    let out = Command::new(EXE)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run {EXE} {args:?}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let v: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{args:?} stdout not JSON ({e}): {stdout}"));
    (out.status.success(), v)
}

fn http(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect ui");
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .ok();
    match body {
        Some(b) => write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}",
            b.len()
        )
        .unwrap(),
        None => write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap(),
    }
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap_or(0);
    let text = String::from_utf8_lossy(&resp).to_string();
    let code: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0);
    (code, text)
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_exit(child: &mut Child) {
    for _ in 0..100 {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn smoke_pipeline_end_to_end() {
    let base = std::env::temp_dir().join(format!("rawcon-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let src = base.join("src");
    let node = base.join("node");

    // Fixtures: deterministic synthetic library (12 ARW + 12 JPG).
    let (ok, gen) = run(&[
        "bench",
        "gen",
        "--out",
        src.to_str().unwrap(),
        "--files",
        "24",
        "--dirs",
        "3",
    ]);
    assert!(ok && gen["raws"] == 12 && gen["jpgs"] == 12, "gen: {gen}");

    // Stage 1a: light scan.
    let (ok, scan) = run(&["scan", "--source", src.to_str().unwrap()]);
    assert!(ok, "scan failed: {scan}");
    assert_eq!(scan["files"], 24, "scan: {scan}");

    // Stage 1b: conversion into Img/.
    let (ok, conv) = run(&[
        "convert",
        "--source",
        src.to_str().unwrap(),
        "--profile",
        "UNIVERSAL",
    ]);
    assert!(ok, "convert failed: {conv}");
    assert_eq!(conv["errors"], 0, "convert: {conv}");
    assert!(conv["converted"].as_u64().unwrap() >= 12, "convert: {conv}");
    let img_count = count_files(&src, "Img", "jpg");
    assert!(img_count >= 12, "expected Img outputs, got {img_count}");

    // Stage 2 (plan only): shoots carry backend counts (В1-10).
    let (ok, org) = run(&["organize", "--source", src.to_str().unwrap(), "--plan-only"]);
    assert!(ok, "organize plan failed: {org}");
    let shoots = org["plan"]["shoots"].as_array().expect("plan.shoots");
    assert!(!shoots.is_empty(), "plan: {org}");
    let counted: u64 = shoots
        .iter()
        .map(|s| s["raw_count"].as_u64().unwrap_or(0) + s["img_count"].as_u64().unwrap_or(0))
        .sum();
    assert!(counted > 0, "shoots without counts: {org}");

    // Stage 3: assemble the portable node (+ deploy the binary).
    let (ok, asm) = run(&[
        "assemble",
        "--source",
        src.to_str().unwrap(),
        "--target",
        node.to_str().unwrap(),
        "--deploy",
    ]);
    assert!(ok, "assemble failed: {asm}");
    assert_eq!(asm["errors"], 0, "assemble: {asm}");
    assert!(asm["photos_new"].as_u64().unwrap() > 0, "assemble: {asm}");
    assert!(
        asm["derivatives_copied"].as_u64().unwrap() > 0,
        "assemble: {asm}"
    );
    assert!(node.join("rawcon.exe").exists(), "deployed exe missing");
    assert!(node.join(".photon").join("photon.db").exists());

    // Idempotency: second assemble copies nothing new.
    let (ok, asm2) = run(&[
        "assemble",
        "--source",
        src.to_str().unwrap(),
        "--target",
        node.to_str().unwrap(),
    ]);
    assert!(ok, "assemble(2) failed: {asm2}");
    assert_eq!(asm2["derivatives_copied"], 0, "assemble(2): {asm2}");
    assert_eq!(asm2["deploy_action"], "skipped", "assemble(2): {asm2}");

    // Web UI from the deployed node: search metadata + photos + thumb.
    let port = free_port();
    let mut child = Command::new(node.join("rawcon.exe"))
        .args(["--ui", "--port", &port.to_string()])
        .current_dir(&node)
        .spawn()
        .expect("spawn ui");
    let node_q = pct_encode(&node.display().to_string());
    let (code, resp) = http(port, "GET", &format!("/api/search?db_root={node_q}"), None);
    assert_eq!(code, 200, "search: {resp}");
    let body: serde_json::Value =
        serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
    let sessions = body["sessions"].as_array().expect("sessions");
    assert!(!sessions.is_empty(), "search: {body}");
    assert!(
        sessions[0].get("photos").is_none(),
        "search must be metadata-only: {body}"
    );
    let sid = sessions[0]["session_id"].as_str().unwrap().to_string();

    let (code, resp) = http(
        port,
        "GET",
        &format!("/api/session/{sid}/photos?db_root={node_q}&limit=5"),
        None,
    );
    assert_eq!(code, 200, "session photos: {resp}");
    let body: serde_json::Value =
        serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap();
    let photos = body["photos"].as_array().expect("photos");
    assert!(!photos.is_empty(), "photos: {body}");
    let pid = photos
        .iter()
        .find(|p| p["derivative_path"].is_string())
        .and_then(|p| p["photo_id"].as_str())
        .expect("photo with derivative");

    let (code, resp) = http(
        port,
        "GET",
        &format!("/api/thumb?db_root={node_q}&photo_id={pid}"),
        None,
    );
    assert_eq!(code, 200, "thumb: {}", &resp[..resp.len().min(200)]);

    let _ = http(port, "POST", "/api/shutdown", Some("{}"));
    wait_exit(&mut child);
    let _ = std::fs::remove_dir_all(&base);
}

fn count_files(root: &Path, dir_name: &str, ext: &str) -> usize {
    fn walk(p: &Path, dir_name: &str, ext: &str, n: &mut usize) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                if path.file_name().map(|n| n == dir_name).unwrap_or(false) {
                    if let Ok(inner) = std::fs::read_dir(&path) {
                        *n += inner
                            .flatten()
                            .filter(|x| {
                                x.path()
                                    .extension()
                                    .map(|v| v.to_string_lossy().eq_ignore_ascii_case(ext))
                                    .unwrap_or(false)
                            })
                            .count();
                    }
                } else {
                    walk(&path, dir_name, ext, n);
                }
            }
        }
    }
    let mut n = 0;
    walk(root, dir_name, ext, &mut n);
    n
}
