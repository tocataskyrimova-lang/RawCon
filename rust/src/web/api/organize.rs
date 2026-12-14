//! Stage-2 organize endpoints (ROADMAP V4-3).

use std::collections::HashMap;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use super::super::http::{err_json, respond_json};
use super::super::jobs::{start_job, AppState};
use super::json_str;

pub(crate) fn handle_organize(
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
    let dedup = v.get("dedup").and_then(|x| x.as_bool()).unwrap_or(true);
    let move_cross_volume = v
        .get("move_cross_volume")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let st = state.clone();
    match start_job(st, "organize", move |st2, control| {
        if mode == "leave" {
            return Ok(serde_json::json!({"mode": "leave", "moved": 0, "duplicates_skipped": 0}));
        }
        let org = crate::organize::Organizer::new(&source, target.as_deref(), gap)?;
        let result = if mode == "resume" {
            org.execute_plan_ctrl(None, None, Some(control), move_cross_volume)
        } else {
            let plan = org.build_plan(None, dedup)?;
            let r =
                org.execute_plan_ctrl(Some(&plan.plan_id), None, Some(control), move_cross_volume);
            // Duplicates were filtered at plan-build time; surface the count
            // in the execution result for the UI summary card.
            let mut r = r;
            if let Some(obj) = r.as_object_mut() {
                obj.insert(
                    "duplicates_skipped".into(),
                    serde_json::json!(plan.duplicates_skipped),
                );
            }
            r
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

pub(crate) fn handle_pending(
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

pub(crate) fn handle_organize_preview(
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
    let dedup = v.get("dedup").and_then(|x| x.as_bool()).unwrap_or(true);
    let org = match crate::organize::Organizer::new(&source, target.as_deref(), gap) {
        Ok(o) => o,
        Err(e) => return respond_json(stream, 500, &err_json(&e)),
    };
    let plan = match org.build_plan_persist(None, false, dedup) {
        Ok(p) => p,
        Err(e) => return respond_json(stream, 500, &err_json(&e)),
    };
    respond_json(
        stream,
        200,
        &serde_json::json!({
            "plan_id": plan.plan_id,
            "duplicates_skipped": plan.duplicates_skipped,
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
