//! Job orchestration: AppState, JobInfo, snapshot, background job runner.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::job::JobControl;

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

    pub(crate) fn set_progress(&self, done: usize, total: usize, current: &str) {
        let mut job = self.job.lock().unwrap();
        job.done = done;
        job.total = total;
        job.current = current.to_string();
    }

    pub(crate) fn snapshot(&self) -> serde_json::Value {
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

pub(crate) fn start_job<F>(state: Arc<AppState>, kind: &str, work: F) -> Result<(), String>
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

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
