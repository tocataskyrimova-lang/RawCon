//! Shared job control (pause/stop/progress) for pipeline operations.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct JobControl {
    pub paused: Arc<AtomicBool>,
    pub stop: Arc<AtomicBool>,
    pub done: Arc<AtomicUsize>,
    pub total: Arc<AtomicUsize>,
    pub converted: Arc<AtomicUsize>,
    pub skipped: Arc<AtomicUsize>,
    pub errors: Arc<AtomicUsize>,
    pub low_res: Arc<AtomicUsize>,
    pub phase: Arc<Mutex<String>>, // "" | "inventory" | "exif" (two-phase scan)
    /// When the current phase began (В1-8): fps/eta for the exif phase must
    /// be measured from the phase start, not from job start.
    pub phase_started_at: Arc<Mutex<Option<std::time::Instant>>>,
    pub current: Arc<Mutex<String>>,
}

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    pub fn set_paused(&self, v: bool) {
        self.paused.store(v, Ordering::Relaxed);
    }
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
    }
    pub fn wait_if_paused(&self) {
        while self.paused.load(Ordering::Relaxed) && !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
    pub fn set_phase(&self, p: &str) {
        let changed = match self.phase.lock() {
            Ok(mut g) => {
                let changed = *g != p;
                if changed {
                    *g = p.to_string();
                }
                changed
            }
            Err(_) => false,
        };
        if changed {
            if let Ok(mut t) = self.phase_started_at.lock() {
                *t = Some(std::time::Instant::now());
            }
        }
    }
    pub fn phase_value(&self) -> String {
        self.phase.lock().map(|g| g.clone()).unwrap_or_default()
    }
    /// Seconds since the current phase began (None until the first set_phase).
    pub fn phase_elapsed_sec(&self) -> Option<f64> {
        let t = self.phase_started_at.lock().ok().and_then(|g| *g)?;
        Some(t.elapsed().as_secs_f64())
    }
    pub fn set_current(&self, s: &str) {
        if let Ok(mut g) = self.current.lock() {
            *g = s.to_string();
        }
    }
    pub fn bump_done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_start_stamps_on_change_only() {
        let c = JobControl::new();
        assert!(c.phase_elapsed_sec().is_none());
        c.set_phase("inventory");
        let t1 = c.phase_started_at.lock().unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        // Re-setting the same phase must not reset the phase clock.
        c.set_phase("inventory");
        assert_eq!(*c.phase_started_at.lock().unwrap(), Some(t1));
        c.set_phase("exif");
        let t2 = c.phase_started_at.lock().unwrap().unwrap();
        assert!(t2 > t1);
        assert!(c.phase_elapsed_sec().unwrap() >= 0.0);
        assert_eq!(c.phase_value(), "exif");
    }
}
