//! Stage-3 assemble endpoint (ROADMAP V4-3).

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;

use super::super::http::{err_json, respond_json};
use super::super::jobs::{start_job, AppState};
use super::json_str;

pub(crate) fn handle_assemble(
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
    let dedup = v.get("dedup").and_then(|x| x.as_bool()).unwrap_or(true);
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
            dedup,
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
