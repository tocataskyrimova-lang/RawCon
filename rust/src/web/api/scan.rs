//! Stage-1 scan endpoint (ROADMAP V4-3).

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use super::super::http::{err_json, respond_json};
use super::super::jobs::{start_job, AppState};
use super::json_str;

use crate::scanner::{Kind, ScanOptions};

pub(crate) fn scan_json(result: &crate::scanner::ScanResult) -> serde_json::Value {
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
        "cache_hits": result.cache_hits,
        "raw_tree": result.raw_tree.as_ref().map(crate::scanner::tree_to_json),
        "raw_files": result.files.iter().filter(|f| f.kind == Kind::Raw)
            .map(|f| serde_json::json!({"path": f.path.to_string_lossy(), "rel_path": f.rel_path, "size": f.size}))
            .collect::<Vec<_>>(),
    })
}

pub(crate) fn handle_scan(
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
    let force_rescan = v
        .get("force_rescan")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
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
                use_index: true,
                force_rescan,
            },
        )
        .map_err(|e| e.to_string())?;
        Ok(scan_json(&result))
    }) {
        Ok(()) => respond_json(stream, 200, &serde_json::json!({"started": true})),
        Err(e) => respond_json(stream, 409, &err_json(&e)),
    }
}
