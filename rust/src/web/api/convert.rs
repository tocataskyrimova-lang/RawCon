//! Stage-1 convert endpoint (ROADMAP V4-3).

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use super::super::http::{err_json, respond_json};
use super::super::jobs::{start_job, AppState};
use super::json_str;

use crate::scanner::{Kind, ScanOptions};

pub(crate) fn handle_convert(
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
                use_index: true,
                force_rescan: false,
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
            "developed": stats.developed,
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
