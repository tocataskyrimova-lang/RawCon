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
    pub current: Arc<Mutex<String>>,
}

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    #[allow(dead_code)]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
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
        if let Ok(mut g) = self.phase.lock() {
            *g = p.to_string();
        }
    }
    pub fn phase_value(&self) -> String {
        self.phase.lock().map(|g| g.clone()).unwrap_or_default()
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
