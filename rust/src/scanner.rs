//! Stage-1 light scanner: inventory without hashing + RAW directory tree.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use walkdir::WalkDir;

use crate::exif;
use crate::identity::{make_photo_id_from_digest, stat_digest};

pub const RAW_EXTS: &[&str] = &[
    ".arw", ".cr2", ".cr3", ".dng", ".nef", ".raf", ".orf", ".rw2",
];
pub const RASTER_EXTS: &[&str] = &[".jpg", ".jpeg", ".tif", ".tiff"];
pub const SKIP_DIR_NAMES: &[&str] = &[".photon_out", ".photon", "img"];
pub const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "__pycache__",
    "$recycle.bin",
    "system volume information",
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "appdata",
    "temp",
    "tmp",
    "cache",
    "gpucache",
    "code cache",
    "node_modules",
    "thumbnails",
    "captureone",
];
pub const MIN_RASTER_BYTES: u64 = 15360;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Raw,
    Jpg,
}

#[derive(Clone, Debug)]
pub struct LightFile {
    pub path: PathBuf,
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub ext: String,
    pub kind: Kind,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub capture_time: Option<String>,
    pub capture_source: String,
    pub frame_number: Option<i64>,
    pub identity_key: String,
    pub photo_id: String,
    pub meta: exif::Meta,
}

#[derive(Clone, Debug, Default)]
pub struct CameraSummary {
    pub make: String,
    pub model: String,
    pub arw: usize,
    pub cr2: usize,
    pub other_raw: usize,
    pub jpg: usize,
    pub shoots_estimate: usize,
}

#[derive(Clone, Debug)]
pub struct DirNode {
    pub rel_path: String,
    pub own_raw_count: usize,
    pub own_raw_bytes: u64,
    pub recursive_raw_count: usize,
    pub recursive_raw_bytes: u64,
    pub children: Vec<DirNode>,
}

pub struct ScanResult {
    pub source_root: PathBuf,
    pub files: Vec<LightFile>,
    pub rejected_jpgs: usize,
    pub excluded: usize,
    pub access_errors: usize,
    pub cameras: Vec<CameraSummary>,
    pub raw_tree: Option<DirNode>,
    /// Files served from the on-disk scan index (`scan_cache` in
    /// `.photon_work.sqlite`) without opening the file in Phase 2.
    pub cache_hits: usize,
}

/// Strip the Windows verbatim prefix (`\\?\C:\...`) from canonicalized paths
/// so strip_prefix/volume-relative computations behave normally.
pub fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        return PathBuf::from(rest);
    }
    p.to_path_buf()
}

pub fn is_reparse_point(path: &Path) -> bool {
    // В1-6: one GetFileAttributesW per directory. Symlinks and junctions
    // both carry FILE_ATTRIBUTE_REPARSE_POINT, so the extra
    // `path.is_symlink()` probe (its own syscall) is redundant.
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        path.is_symlink()
    }
}

/// True for an organized `<shoot>/Img` dir (sibling `Оригиналы/` exists).
pub fn is_organized_img_dir(img_dir: &Path) -> bool {
    img_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase() == "img")
        .unwrap_or(false)
        && img_dir
            .parent()
            .map(|p| p.join("Оригиналы").exists())
            .unwrap_or(false)
}

pub fn extract_frame_number(filename: &str) -> Option<i64> {
    let stem = Path::new(filename)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let upper = stem.to_uppercase();
    let prefixes = ["_DSC", "DSC", "IMG", "PXL", "DSCF", "_MG_", "MG_", "SAM_"];
    for p in prefixes {
        if let Some(rest) = upper.strip_prefix(p) {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if (3..=6).contains(&digits.len()) {
                return digits.parse().ok();
            }
        }
    }
    // P followed by exactly 3 digits, then the frame number.
    let b = upper.as_bytes();
    if b.len() > 5 && b[0] == b'P' && b[1..4].iter().all(|c| c.is_ascii_digit()) {
        let digits: String = upper[4..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if (1..=6).contains(&digits.len()) && digits.len() >= 3 {
            return digits.parse().ok();
        }
    }
    // Fallback: last run of 4-6 digits in the stem.
    let mut last: Option<String> = None;
    let mut cur = String::new();
    for ch in stem.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else {
            if (4..=6).contains(&cur.len()) {
                last = Some(cur.clone());
            }
            cur.clear();
        }
    }
    last.and_then(|s| s.parse().ok())
}

pub fn mtime_ns_pub(p: &Path) -> i128 {
    mtime_ns_of(p)
}

fn mtime_ns_of(p: &Path) -> i128 {
    match std::fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        },
        Err(_) => 0,
    }
}

/// Per-phase timings collected during a scan (ROADMAP В0-3 benchmark).
/// `Cell` keeps the collector allocation-free and shareable by reference.
#[derive(Clone, Default)]
pub struct ScanTimings {
    pub inventory_ms: std::cell::Cell<u128>,
    pub tree_ms: std::cell::Cell<u128>,
    pub exif_ms: std::cell::Cell<u128>,
    pub aggregate_ms: std::cell::Cell<u128>,
    pub dirs: std::cell::Cell<usize>,
    pub candidates: std::cell::Cell<usize>,
    pub accepted: std::cell::Cell<usize>,
    /// Threading actually used (В1-4/В1-5 bench evidence).
    pub drive_type: std::cell::Cell<u32>,
    pub inventory_threads: std::cell::Cell<usize>,
    pub exif_threads: std::cell::Cell<usize>,
}

#[derive(Clone)]
pub struct ScanOptions<'a> {
    /// Keep organized `<shoot>/Img` dirs (Stage2/3 collection); Stage-1 light
    /// scan passes false and prunes every `img/` directory.
    pub include_organized_img: bool,
    /// Optional pause/stop/progress control (Web UI jobs).
    pub control: Option<crate::job::JobControl>,
    /// Fired right after Phase 1 (inventory) with the RAW directory tree, so
    /// the Web UI can show folders before EXIF reading (Phase 2) finishes.
    pub on_tree_ready: Option<&'a dyn Fn(&DirNode)>,
    /// Optional per-phase timing collector (benchmark runs).
    pub timings: Option<&'a ScanTimings>,
    /// Phase-2 EXIF pool size override (В1-5 `--scan-threads`); None = auto by media type.
    pub scan_threads: Option<usize>,
    /// Phase-1 inventory parallelism override (В1-4); None = auto by media type.
    pub inventory_threads: Option<usize>,
    /// Use the on-disk scan index (`.photon_work.sqlite` → `scan_cache`)
    /// to skip EXIF reads for unchanged files. Default: true.
    pub use_index: bool,
    /// Ignore the index for reading (re-read every EXIF head); the index
    /// is still refreshed with the fresh results when `use_index` is set.
    pub force_rescan: bool,
}

impl Default for ScanOptions<'_> {
    fn default() -> Self {
        Self {
            include_organized_img: false,
            control: None,
            on_tree_ready: None,
            timings: None,
            scan_threads: None,
            inventory_threads: None,
            use_index: true,
            force_rescan: false,
        }
    }
}

/// В1-4 auto budget: removable media (flash/USB sticks) serialises on one
/// device queue — cap inventory parallelism at 2; fixed media up to 8.
fn auto_inventory_threads(drive_type: u32, parallelism: usize) -> usize {
    if drive_type == crate::volume::DRIVE_REMOVABLE {
        2
    } else {
        parallelism.clamp(1, 8)
    }
}

/// В1-5 auto budget for the Phase-2 EXIF pool (was hard-capped at 4).
/// Removable: 2 (same queue argument); fixed: up to 8.
fn auto_exif_threads(drive_type: u32, parallelism: usize) -> usize {
    if drive_type == crate::volume::DRIVE_REMOVABLE {
        2
    } else {
        parallelism.clamp(1, 8)
    }
}

pub fn scan_light(root: &Path, gap_minutes: i64) -> std::io::Result<ScanResult> {
    scan_light_with(root, gap_minutes, ScanOptions::default())
}

fn mtime_ns_from(t: SystemTime) -> i128 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

/// One Phase-1 inventory candidate: stat identity only, no file opened yet.
struct RawEntry {
    path: PathBuf,
    rel_path: String,
    size: u64,
    mtime_ns: i128,
    ext: String,
    is_raw: bool,
}

enum InventoryOutcome {
    Candidate(RawEntry),
    Excluded,
    Skipped,
    Stopped,
}

/// Classify one inventoried file (shared by the parallel segment walks and
/// the root-files segment). Mirrors the old single-walk Phase-1 logic.
fn inventory_candidate(
    path: PathBuf,
    md: &std::fs::Metadata,
    root: &Path,
    control: &Option<crate::job::JobControl>,
) -> InventoryOutcome {
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let is_raw = RAW_EXTS.contains(&ext.as_str());
    let is_raster = RASTER_EXTS.contains(&ext.as_str());
    if !is_raw && !is_raster {
        return InventoryOutcome::Skipped;
    }
    let size = md.len();
    if is_raster && size < MIN_RASTER_BYTES {
        return InventoryOutcome::Excluded;
    }
    if let Some(c) = control {
        if c.is_stopped() {
            return InventoryOutcome::Stopped;
        }
        c.wait_if_paused();
        if c.is_stopped() {
            return InventoryOutcome::Stopped;
        }
        c.set_current(&path.to_string_lossy());
        c.bump_done(); // candidates found so far (total stays 0 => indeterminate UI)
    }
    let rel_path = path
        .strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.file_name().unwrap().to_string_lossy().to_string());
    let mtime_ns = md.modified().map(mtime_ns_from).unwrap_or(0);
    InventoryOutcome::Candidate(RawEntry {
        path,
        rel_path,
        size,
        mtime_ns,
        ext,
        is_raw,
    })
}

/// Build the RAW directory tree from a dir -> (count, bytes) map.
///
/// Linear (ROADMAP В1-3): the old builder re-scanned every map key for every
/// node — O(D²). Here each node's parent is derived from its path once, so
/// children are indexed in a single pass and the recursive assembly visits
/// each node exactly once.
fn build_raw_tree(own_map: &BTreeMap<String, (usize, u64)>) -> Option<DirNode> {
    if own_map.is_empty() {
        return None;
    }
    // Dense map: every ancestor dir of an own-entry exists as a node.
    let mut full: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for (rel, vals) in own_map {
        full.insert(rel.clone(), *vals);
        if rel == "." {
            continue;
        }
        let parts: Vec<&str> = rel.split('/').collect();
        for i in 1..parts.len() {
            full.entry(parts[..i].join("/")).or_insert((0, 0));
        }
        full.entry(".".to_string()).or_insert((0, 0));
    }
    if !full.contains_key(".") {
        full.insert(".".to_string(), (0, 0));
    }

    // Parent index: parent_rel -> sorted child rels (keys iterate sorted).
    let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rel in full.keys() {
        if rel == "." {
            continue;
        }
        let parent = match rel.rfind('/') {
            Some(idx) => rel[..idx].to_string(),
            None => ".".to_string(),
        };
        children_of.entry(parent).or_default().push(rel.clone());
    }

    fn build(
        rel: &str,
        full: &BTreeMap<String, (usize, u64)>,
        children_of: &BTreeMap<String, Vec<String>>,
    ) -> DirNode {
        let (own_c, own_b) = full.get(rel).copied().unwrap_or((0, 0));
        let mut node = DirNode {
            rel_path: rel.to_string(),
            own_raw_count: own_c,
            own_raw_bytes: own_b,
            recursive_raw_count: own_c,
            recursive_raw_bytes: own_b,
            children: Vec::new(),
        };
        if let Some(child_rels) = children_of.get(rel) {
            for cr in child_rels {
                let child = build(cr, full, children_of);
                node.recursive_raw_count += child.recursive_raw_count;
                node.recursive_raw_bytes += child.recursive_raw_bytes;
                node.children.push(child);
            }
        }
        node
    }
    Some(build(".", &full, &children_of))
}

pub fn scan_light_with(
    root: &Path,
    gap_minutes: i64,
    opts: ScanOptions<'_>,
) -> std::io::Result<ScanResult> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let root = strip_verbatim(&root.canonicalize()?);
    let excluded: HashSet<&str> = EXCLUDED_DIRS.iter().copied().collect();
    let ScanOptions {
        include_organized_img,
        control,
        on_tree_ready,
        timings,
        scan_threads,
        inventory_threads,
        use_index,
        force_rescan,
    } = opts;
    let mut result = ScanResult {
        source_root: root.clone(),
        files: Vec::new(),
        rejected_jpgs: 0,
        excluded: 0,
        access_errors: 0,
        cameras: Vec::new(),
        raw_tree: None,
        cache_hits: 0,
    };

    // ---- Phase 1: inventory (no file is opened; stat from DirEntry only) ----
    if let Some(c) = &control {
        c.set_phase("inventory");
        c.total.store(0, Ordering::Relaxed);
        c.done.store(0, Ordering::Relaxed);
    }
    // В1-4: parallel Phase 1 over top-level subtrees. The root is split
    // into segments (each top-level dir + one root-files segment); workers
    // pull segments dynamically. Composition is identical to the old
    // single walk (same filters, same candidate classification); only the
    // discovery order differs, and Phase 2 sorts by rel_path afterwards.
    // Removable media caps parallelism at 2 (owner amendment).
    let t_inventory = Instant::now();
    let drive_type = crate::volume::drive_type_for_path(&root);
    let parallelism = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let inv_cap = inventory_threads
        .filter(|n| *n > 0)
        .unwrap_or_else(|| auto_inventory_threads(drive_type, parallelism));

    let mut segments: Vec<PathBuf> = Vec::new();
    let mut root_files: Vec<PathBuf> = Vec::new();
    if root.is_file() {
        root_files.push(root.clone());
    } else if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let ft = match e.file_type() {
                Ok(f) => f,
                Err(_) => continue,
            };
            if ft.is_dir() {
                let name = e.file_name().to_string_lossy().to_lowercase();
                if SKIP_DIR_NAMES.contains(&name.as_str())
                    && !(name == "img" && include_organized_img && is_organized_img_dir(&e.path()))
                {
                    continue;
                }
                if excluded.contains(name.as_str()) {
                    continue;
                }
                if is_reparse_point(&e.path()) {
                    continue;
                }
                segments.push(e.path());
            } else if ft.is_file() {
                root_files.push(e.path());
            }
        }
    }
    let n_segments = segments.len() + if root_files.is_empty() { 0 } else { 1 };
    let inv_workers = inv_cap.min(n_segments.max(1)).max(1);
    if let Some(t) = timings {
        t.drive_type.set(drive_type);
        t.inventory_threads.set(inv_workers);
    }

    let candidates_arc: Arc<Mutex<Vec<RawEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let dirs_counter = Arc::new(AtomicUsize::new(1)); // root itself, as in the old count
    let excluded_counter = Arc::new(AtomicUsize::new(0));
    let errors_counter = Arc::new(AtomicUsize::new(0));
    let next_seg = Arc::new(AtomicUsize::new(0));
    // Set by either phase when the user stops the job: a stopped scan must
    // not prune the on-disk index (see the cache sync after Phase 2).
    let stopped = Arc::new(AtomicBool::new(false));

    std::thread::scope(|scope| {
        for _ in 0..inv_workers {
            let control = control.clone();
            let stopped = stopped.clone();
            let candidates_arc = candidates_arc.clone();
            let dirs_counter = dirs_counter.clone();
            let excluded_counter = excluded_counter.clone();
            let errors_counter = errors_counter.clone();
            let next_seg = next_seg.clone();
            let segments_ref = &segments;
            let root_files_ref = &root_files;
            let root_ref = &root;
            let excluded_ref = &excluded;
            let n_segments_c = n_segments;
            scope.spawn(move || loop {
                let seg_idx = next_seg.fetch_add(1, Ordering::Relaxed);
                if seg_idx >= n_segments_c {
                    break;
                }
                if let Some(c) = &control {
                    if c.is_stopped() {
                        stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                let mut local: Vec<RawEntry> = Vec::new();
                let handle =
                    |path: PathBuf, md: &std::fs::Metadata, local: &mut Vec<RawEntry>| -> bool {
                        match inventory_candidate(path, md, root_ref, &control) {
                            InventoryOutcome::Candidate(r) => {
                                local.push(r);
                                true
                            }
                            InventoryOutcome::Excluded => {
                                excluded_counter.fetch_add(1, Ordering::Relaxed);
                                true
                            }
                            InventoryOutcome::Stopped => {
                                stopped.store(true, Ordering::Relaxed);
                                false
                            }
                            InventoryOutcome::Skipped => true,
                        }
                    };
                if seg_idx < segments_ref.len() {
                    // Segment root itself counts as one dir (its subdirs are
                    // counted at depth >= 1 below).
                    dirs_counter.fetch_add(1, Ordering::Relaxed);
                    let seg_root = &segments_ref[seg_idx];
                    let walker = WalkDir::new(seg_root).follow_links(false);
                    'seg: for entry in walker.into_iter().filter_entry(|e| {
                        if e.depth() == 0 {
                            return true;
                        }
                        if e.file_type().is_dir() {
                            let name = e.file_name().to_string_lossy().to_lowercase();
                            if SKIP_DIR_NAMES.contains(&name.as_str()) {
                                if name == "img"
                                    && include_organized_img
                                    && is_organized_img_dir(e.path())
                                {
                                    return true;
                                }
                                return false;
                            }
                            if excluded_ref.contains(name.as_str()) {
                                return false;
                            }
                            if is_reparse_point(e.path()) {
                                return false;
                            }
                        }
                        true
                    }) {
                        let entry = match entry {
                            Ok(e) => e,
                            Err(_) => {
                                errors_counter.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                        if !entry.file_type().is_file() {
                            if entry.file_type().is_dir() && entry.depth() > 0 {
                                dirs_counter.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                        let md = match entry.metadata() {
                            Ok(m) => m,
                            Err(_) => {
                                errors_counter.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                        if !handle(entry.path().to_path_buf(), &md, &mut local) {
                            break 'seg;
                        }
                    }
                } else {
                    for path in root_files_ref.iter() {
                        let md = match std::fs::metadata(path) {
                            Ok(m) => m,
                            Err(_) => {
                                errors_counter.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                        if !handle(path.clone(), &md, &mut local) {
                            break;
                        }
                    }
                }
                if !local.is_empty() {
                    candidates_arc.lock().unwrap().extend(local);
                }
            });
        }
    });
    let candidates: Vec<RawEntry> = std::mem::take(&mut *candidates_arc.lock().unwrap());
    let dirs_seen = dirs_counter.load(Ordering::Relaxed);
    result.excluded = excluded_counter.load(Ordering::Relaxed);
    result.access_errors = errors_counter.load(Ordering::Relaxed);
    if let Some(t) = timings {
        t.inventory_ms.set(t_inventory.elapsed().as_millis());
        t.dirs.set(dirs_seen);
        t.candidates.set(candidates.len());
    }

    // RAW tree needs no EXIF: build and publish it immediately after Phase 1.
    let t_tree = Instant::now();
    let mut own_map: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for cand in &candidates {
        if cand.is_raw {
            let dir_rel = Path::new(&cand.rel_path)
                .parent()
                .map(|p| {
                    let s = p.to_string_lossy().replace('\\', "/");
                    if s.is_empty() {
                        ".".to_string()
                    } else {
                        s
                    }
                })
                .unwrap_or_else(|| ".".to_string());
            let e = own_map.entry(dir_rel).or_insert((0, 0));
            e.0 += 1;
            e.1 += cand.size;
        }
    }
    result.raw_tree = build_raw_tree(&own_map);
    if let (Some(cb), Some(tree)) = (on_tree_ready, &result.raw_tree) {
        cb(tree);
    }
    if let Some(t) = timings {
        t.tree_ms.set(t_tree.elapsed().as_millis());
    }

    // Scan index: load before Phase 2. Never fails the scan — a missing or
    // locked journal simply means an all-miss pass. The journal handle
    // stays on this thread; workers only borrow the loaded map.
    let mut cache_journal: Option<crate::journal::WorkJournal> = None;
    let mut scan_cache: std::collections::HashMap<String, crate::journal::CachedScanRow> =
        std::collections::HashMap::new();
    if use_index {
        if let Ok(j) = crate::journal::WorkJournal::open(&crate::journal::work_journal_path(&root))
        {
            if !force_rescan {
                scan_cache = j.load_scan_cache().unwrap_or_default();
            }
            cache_journal = Some(j);
        }
    }
    let cache_hits = Arc::new(AtomicUsize::new(0));
    let cache_rows: Arc<Mutex<Vec<crate::journal::CachedScanRow>>> =
        Arc::new(Mutex::new(Vec::new()));

    // ---- Phase 2: parallel EXIF reads (64 KiB heads, adaptive pool В1-5) ----
    let t_exif = Instant::now();
    if let Some(c) = &control {
        c.set_phase("exif");
        c.total.store(candidates.len(), Ordering::Relaxed);
        c.done.store(0, Ordering::Relaxed);
    }
    let rejected = Arc::new(AtomicUsize::new(0));
    let next_idx = Arc::new(AtomicUsize::new(0));
    let collected: Arc<Mutex<Vec<LightFile>>> = Arc::new(Mutex::new(Vec::new()));
    // В1-5: adaptive pool (was hard-capped at 4). Auto by media type —
    // removable capped at 2, fixed up to 8; --scan-threads overrides.
    let workers = scan_threads
        .filter(|n| *n > 0)
        .unwrap_or_else(|| auto_exif_threads(drive_type, parallelism));
    if let Some(t) = timings {
        t.exif_threads.set(workers);
    }
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let control = control.clone();
            let rejected = rejected.clone();
            let next_idx = next_idx.clone();
            let collected = collected.clone();
            let cache_hits = cache_hits.clone();
            let cache_rows = cache_rows.clone();
            let stopped = stopped.clone();
            let scan_cache_ref = &scan_cache;
            let candidates_ref = &candidates;
            scope.spawn(move || loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= candidates_ref.len() {
                    break;
                }
                if let Some(c) = &control {
                    if c.is_stopped() {
                        stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                    c.wait_if_paused();
                    if c.is_stopped() {
                        stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                let cand = &candidates_ref[idx];
                if let Some(c) = &control {
                    c.set_current(&cand.path.to_string_lossy());
                }
                // Index hit (same rel_path + size + mtime_ns): reuse the
                // cached metadata/rejected flag without opening the file.
                let cached = scan_cache_ref
                    .get(&cand.rel_path)
                    .filter(|r| r.size == cand.size && r.mtime_ns == cand.mtime_ns);
                let (meta, was_rejected) = if let Some(row) = cached {
                    cache_hits.fetch_add(1, Ordering::Relaxed);
                    (
                        exif::Meta {
                            make: row.make.clone(),
                            model: row.model.clone(),
                            serial: row.serial.clone(),
                            lens: row.lens.clone(),
                            capture_time: row.capture_time.clone(),
                            capture_source: row.capture_source.clone().unwrap_or_default(),
                            capture_confidence: row.capture_confidence.clone().unwrap_or_default(),
                            iso: row.iso,
                            exposure_time: row.exposure_time.clone(),
                            f_number: row.f_number,
                            orientation: row.orientation,
                            ..Default::default()
                        },
                        row.rejected,
                    )
                } else {
                    let meta = exif::extract_metadata(&cand.path);
                    let rej = !cand.is_raw && meta.make.is_none() && meta.model.is_none();
                    cache_rows
                        .lock()
                        .unwrap()
                        .push(crate::journal::CachedScanRow {
                            rel_path: cand.rel_path.clone(),
                            size: cand.size,
                            mtime_ns: cand.mtime_ns,
                            is_raw: cand.is_raw,
                            rejected: rej,
                            make: meta.make.clone(),
                            model: meta.model.clone(),
                            serial: meta.serial.clone(),
                            lens: meta.lens.clone(),
                            capture_time: meta.capture_time.clone(),
                            capture_source: (!meta.capture_source.is_empty())
                                .then(|| meta.capture_source.clone()),
                            capture_confidence: (!meta.capture_confidence.is_empty())
                                .then(|| meta.capture_confidence.clone()),
                            iso: meta.iso,
                            exposure_time: meta.exposure_time.clone(),
                            f_number: meta.f_number,
                            orientation: meta.orientation,
                        });
                    (meta, rej)
                };
                if was_rejected {
                    rejected.fetch_add(1, Ordering::Relaxed);
                } else {
                    // В1-7: one digest per file (photo_id derives from it).
                    let digest = stat_digest(&cand.rel_path, cand.size, cand.mtime_ns);
                    let lf = LightFile {
                        identity_key: digest.clone(),
                        photo_id: make_photo_id_from_digest(&digest),
                        frame_number: extract_frame_number(
                            &cand.path.file_name().unwrap().to_string_lossy(),
                        ),
                        path: cand.path.clone(),
                        rel_path: cand.rel_path.clone(),
                        size: cand.size,
                        mtime_ns: cand.mtime_ns,
                        ext: cand.ext.clone(),
                        kind: if cand.is_raw { Kind::Raw } else { Kind::Jpg },
                        camera_make: meta.make.clone(),
                        camera_model: meta.model.clone(),
                        capture_time: meta.capture_time.clone(),
                        capture_source: meta.capture_source.clone(),
                        meta,
                    };
                    collected.lock().unwrap().push(lf);
                }
                if let Some(c) = &control {
                    c.bump_done();
                }
            });
        }
    });
    if let Some(t) = timings {
        t.exif_ms.set(t_exif.elapsed().as_millis());
    }
    result.rejected_jpgs = rejected.load(Ordering::Relaxed);
    result.cache_hits = cache_hits.load(Ordering::Relaxed);
    // Refresh the on-disk index: upsert everything Phase 2 actually read
    // (all of it on a force rescan), prune files gone from the tree.
    // Best-effort — a locked journal must not fail a completed scan.
    // Pruning is skipped on a stopped scan: the candidate list is then
    // incomplete and pruning would wipe index rows for the unscanned
    // remainder of the disk (upserts of fully-read files stay safe).
    if let Some(j) = &cache_journal {
        let rows = std::mem::take(&mut *cache_rows.lock().unwrap());
        let _ = j.upsert_scan_cache(&rows);
        if !stopped.load(Ordering::Relaxed) {
            let keep: HashSet<String> = candidates.iter().map(|c| c.rel_path.clone()).collect();
            let _ = j.delete_scan_cache_missing(&keep);
        }
    }
    let mut files = collected.lock().unwrap().clone();
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    result.files = files;
    if let Some(t) = timings {
        t.accepted.set(result.files.len());
    }

    // Camera aggregation over the (sorted) accepted files.
    let t_agg = Instant::now();
    let mut cam_map: std::collections::HashMap<(String, String), CameraSummary> =
        std::collections::HashMap::new();
    let mut cam_times: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    for lf in &result.files {
        let key = (
            lf.camera_make
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            lf.camera_model
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
        );
        if key != (String::new(), String::new()) {
            let cs = cam_map.entry(key.clone()).or_insert_with(|| CameraSummary {
                make: key.0.clone(),
                model: key.1.clone(),
                ..Default::default()
            });
            match lf.kind {
                Kind::Raw => {
                    if lf.ext == ".arw" {
                        cs.arw += 1;
                    } else if lf.ext == ".cr2" {
                        cs.cr2 += 1;
                    } else {
                        cs.other_raw += 1;
                    }
                }
                Kind::Jpg => cs.jpg += 1,
            }
            if let Some(ct) = &lf.capture_time {
                cam_times.entry(key).or_default().push(ct.clone());
            }
        }
    }
    for (key, times) in &cam_times {
        if let Some(cs) = cam_map.get_mut(key) {
            let mut secs: Vec<i64> = times
                .iter()
                .filter_map(|t| crate::datetime::parse_dt(t).map(|d| d.to_epoch_seconds()))
                .collect();
            secs.sort_unstable();
            let mut shoots = 0usize;
            let mut prev: Option<i64> = None;
            for s in &secs {
                match prev {
                    None => shoots = 1,
                    Some(p) if s - p > gap_minutes * 60 => shoots += 1,
                    _ => {}
                }
                prev = Some(*s);
            }
            cs.shoots_estimate = shoots;
        }
    }
    let mut cameras: Vec<CameraSummary> = cam_map.into_values().collect();
    cameras.sort_by(|a, b| {
        let ta = a.arw + a.cr2 + a.other_raw + a.jpg;
        let tb = b.arw + b.cr2 + b.other_raw + b.jpg;
        tb.cmp(&ta)
            .then(a.make.cmp(&b.make))
            .then(a.model.cmp(&b.model))
    });
    result.cameras = cameras;
    if let Some(t) = timings {
        t.aggregate_ms.set(t_agg.elapsed().as_millis());
    }
    Ok(result)
}

pub fn tree_to_json(node: &DirNode) -> serde_json::Value {
    serde_json::json!({
        "rel_path": node.rel_path,
        "own_raw_count": node.own_raw_count,
        "own_raw_bytes": node.own_raw_bytes,
        "recursive_raw_count": node.recursive_raw_count,
        "recursive_raw_bytes": node.recursive_raw_bytes,
        "children": node.children.iter().map(tree_to_json).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_number_extraction() {
        assert_eq!(extract_frame_number("DSC01234.ARW"), Some(1234));
        assert_eq!(extract_frame_number("IMG0042.jpg"), Some(42));
        assert_eq!(extract_frame_number("P1234567.CR2"), Some(4567));
        assert_eq!(extract_frame_number("notes.txt"), None);
    }

    #[test]
    fn two_phase_scan_inventory_then_exif_with_early_tree() {
        use std::io::Cursor;
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!("rawcon-scan2ph-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        // Fake RAW: inventory only needs the extension + stat.
        std::fs::write(sub.join("DSC0001.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();
        // Real raster with EXIF (>= MIN_RASTER_BYTES) so Phase 2 accepts it.
        let img = image::RgbImage::from_fn(480, 320, |x, y| {
            let h = (x
                .wrapping_mul(374761393)
                .wrapping_add(y.wrapping_mul(668265263)))
                ^ 0x9E3779B9;
            image::Rgb([
                ((h >> 16) & 0xFF) as u8,
                ((h >> 8) & 0xFF) as u8,
                (h & 0xFF) as u8,
            ])
        });
        let mut cur = Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img))
            .unwrap();
        let meta = crate::exif::Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some("2026-01-15 10:00:00".into()),
            ..Default::default()
        };
        std::fs::write(
            sub.join("DSC0002.jpg"),
            crate::exif::inject_into_jpeg(cur.into_inner(), &meta),
        )
        .unwrap();

        let control = crate::job::JobControl::new();
        let seen: Arc<Mutex<Vec<(String, String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let ctrl_cb = control.clone();
        let on_tree = move |tree: &DirNode| {
            seen_cb.lock().unwrap().push((
                ctrl_cb.phase_value(),
                tree.rel_path.clone(),
                tree.recursive_raw_count,
            ));
        };
        let result = scan_light_with(
            &dir,
            90,
            ScanOptions {
                include_organized_img: false,
                control: Some(control.clone()),
                on_tree_ready: Some(&on_tree),
                timings: None,
                scan_threads: None,
                inventory_threads: None,
                use_index: true,
                force_rescan: false,
            },
        )
        .expect("two-phase scan");

        // Early tree fired exactly once, still in inventory phase, root "."
        // with the single RAW counted recursively.
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "on_tree_ready must fire once: {seen:?}");
        assert_eq!(seen[0].0, "inventory");
        assert_eq!(seen[0].1, ".");
        assert_eq!(seen[0].2, 1);

        // Phase 2 ran to completion with an honest total.
        assert_eq!(control.phase_value(), "exif");
        assert_eq!(control.total.load(Ordering::Relaxed), 2);
        assert_eq!(control.done.load(Ordering::Relaxed), 2);

        // Both files accepted, deterministic rel_path order, Canon counted.
        assert_eq!(result.files.len(), 2);
        assert_eq!(result.files[0].rel_path, "a/DSC0001.ARW");
        assert_eq!(result.files[1].rel_path, "a/DSC0002.jpg");
        assert_eq!(result.rejected_jpgs, 0);
        assert!(result
            .cameras
            .iter()
            .any(|c| c.make == "Canon" && c.jpg == 1));
        assert_eq!(result.raw_tree.as_ref().unwrap().recursive_raw_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_index_cache_hits_on_rescan_and_force_bypasses() {
        let dir = std::env::temp_dir().join(format!("rawcon-scanidx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("DSC0001.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();

        let opts = |force: bool| ScanOptions {
            force_rescan: force,
            ..Default::default()
        };
        let first = scan_light_with(&dir, 90, opts(false)).expect("first scan");
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.cache_hits, 0, "cold index: no hits on first scan");

        // Index persisted next to the tree under scan.
        assert!(crate::journal::work_journal_path(&dir).exists());

        let second = scan_light_with(&dir, 90, opts(false)).expect("second scan");
        assert_eq!(second.files.len(), 1);
        assert_eq!(
            second.cache_hits, 1,
            "unchanged file must come from the index"
        );
        assert_eq!(
            second.files[0].rel_path, first.files[0].rel_path,
            "cached scan yields the same file list"
        );

        let forced = scan_light_with(&dir, 90, opts(true)).expect("forced scan");
        assert_eq!(forced.files.len(), 1);
        assert_eq!(
            forced.cache_hits, 0,
            "force_rescan ignores the index for reading"
        );

        let no_index = scan_light_with(
            &dir,
            90,
            ScanOptions {
                use_index: false,
                ..Default::default()
            },
        )
        .expect("no-index scan");
        assert_eq!(no_index.cache_hits, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopped_scan_does_not_prune_scan_index() {
        let dir = std::env::temp_dir().join(format!("rawcon-scanstop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("DSC0001.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();
        // Populate the index with a normal scan.
        let first = scan_light_with(&dir, 90, ScanOptions::default()).expect("first scan");
        assert_eq!(first.files.len(), 1);
        // Plant a stale row for a file that is not on disk any more: a
        // completed scan would prune it; a stopped one must not.
        {
            let j = crate::journal::WorkJournal::open(&crate::journal::work_journal_path(&dir))
                .unwrap();
            j.upsert_scan_cache(&[crate::journal::CachedScanRow {
                rel_path: "gone/OLD.ARW".into(),
                size: 10,
                mtime_ns: 1,
                is_raw: true,
                rejected: false,
                make: None,
                model: None,
                serial: None,
                lens: None,
                capture_time: None,
                capture_source: None,
                capture_confidence: None,
                iso: None,
                exposure_time: None,
                f_number: None,
                orientation: 1,
            }])
            .unwrap();
        }
        let control = crate::job::JobControl::new();
        control.request_stop();
        let stopped_scan = scan_light_with(
            &dir,
            90,
            ScanOptions {
                control: Some(control),
                ..Default::default()
            },
        )
        .expect("stopped scan still returns Ok");
        assert!(stopped_scan.files.is_empty());
        let j =
            crate::journal::WorkJournal::open(&crate::journal::work_journal_path(&dir)).unwrap();
        let cache = j.load_scan_cache().unwrap();
        assert!(
            cache.contains_key("gone/OLD.ARW"),
            "stopped scan must not prune the index: {cache:?}"
        );
        assert!(cache.contains_key("a/DSC0001.ARW"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В1-3: the tree builder is linear — a wide 5000-dir map (plus nested
    /// chains) builds correctly; the old O(D²) builder re-scanned all keys
    /// per node (bench: tree_ms 146ms @5000 dirs on the pre-fix build).
    #[test]
    fn raw_tree_builds_for_5000_dirs() {
        let mut map: BTreeMap<String, (usize, u64)> = BTreeMap::new();
        for i in 0..5000 {
            map.insert(format!("d{i:05}"), (1, 100));
        }
        // Nested chain: a/b/c/... each contributing one file.
        let mut chain = String::new();
        for i in 0..50 {
            if i > 0 {
                chain.push('/');
            }
            chain.push_str(&format!("n{i:02}"));
            map.insert(chain.clone(), (1, 10));
        }
        let t0 = Instant::now();
        let tree = build_raw_tree(&map).expect("tree");
        assert!(
            t0.elapsed().as_millis() < 2000,
            "tree build must stay fast (linear), took {:?}",
            t0.elapsed()
        );
        assert_eq!(tree.rel_path, ".");
        assert_eq!(tree.recursive_raw_count, 5050);
        assert_eq!(tree.recursive_raw_bytes, 5000 * 100 + 50 * 10);
        assert_eq!(tree.children.len(), 5001);
        // The n00 chain head carries its own count.
        let mut node = &tree;
        if let Some(c) = node.children.iter().find(|c| c.rel_path.ends_with("n00")) {
            node = c;
        }
        assert_eq!(node.own_raw_count, 1);
    }

    /// В1-4/В1-5: removable media caps both pools at 2; fixed media scales
    /// with parallelism up to 8 (was hard-capped at 4 for Phase 2).
    #[test]
    fn thread_budgets_by_media_type() {
        use crate::volume::DRIVE_REMOVABLE;
        assert_eq!(auto_inventory_threads(DRIVE_REMOVABLE, 16), 2);
        assert_eq!(auto_exif_threads(DRIVE_REMOVABLE, 16), 2);
        assert_eq!(auto_inventory_threads(crate::volume::DRIVE_FIXED, 16), 8);
        assert_eq!(auto_exif_threads(crate::volume::DRIVE_FIXED, 16), 8);
        assert_eq!(auto_exif_threads(crate::volume::DRIVE_FIXED, 2), 2);
        assert_eq!(auto_exif_threads(crate::volume::DRIVE_FIXED, 1), 1);
    }

    /// В1-4: parallel inventory must produce exactly the same candidate
    /// composition (and tree) as the single-threaded walk.
    #[test]
    fn parallel_inventory_matches_single_threaded() {
        let dir = std::env::temp_dir().join(format!("rawcon-par-inv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in 0..12 {
            let sub = dir.join(format!("top{d:02}")).join("leaf");
            std::fs::create_dir_all(&sub).unwrap();
            for i in 0..3 {
                std::fs::write(
                    sub.join(format!("DSC{d}{i}.ARW")),
                    b"II*\x00\x08\x00\x00\x00",
                )
                .unwrap();
            }
        }
        std::fs::write(dir.join("ROOT1.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();

        let run = |inv: usize| {
            let r = scan_light_with(
                &dir,
                90,
                ScanOptions {
                    include_organized_img: false,
                    control: None,
                    on_tree_ready: None,
                    timings: None,
                    scan_threads: None,
                    inventory_threads: Some(inv),
                    use_index: true,
                    force_rescan: false,
                },
            )
            .expect("scan");
            let mut rels: Vec<String> = r.files.iter().map(|f| f.rel_path.clone()).collect();
            rels.sort();
            (rels, r.raw_tree.as_ref().unwrap().recursive_raw_count)
        };
        let (one, tree1) = run(1);
        let (many, tree8) = run(8);
        assert_eq!(one.len(), 37, "{one:?}");
        assert_eq!(one, many, "parallel composition must match single-threaded");
        assert_eq!(tree1, 37);
        assert_eq!(tree8, 37);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В1-6 regression: a junction (reparse point) inside the scanned tree
    /// must still be excluded after the single-GetFileAttributesW rewrite.
    #[cfg(windows)]
    #[test]
    fn junction_dir_is_excluded_from_scan() {
        let dir = std::env::temp_dir().join(format!("rawcon-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("target");
        let real = dir.join("real");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(target.join("DSC0001.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();
        std::fs::write(real.join("DSC0002.ARW"), b"II*\x00\x08\x00\x00\x00").unwrap();
        let link = dir.join("link");
        use std::os::windows::process::CommandExt as _;
        let st = std::process::Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .creation_flags(0x0800_0000)
            .status()
            .expect("mklink");
        assert!(st.success(), "mklink /J failed");
        assert!(is_reparse_point(&link));
        let res = scan_light(&dir, 90).expect("scan");
        let rels: Vec<&str> = res.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"real/DSC0002.ARW"), "{rels:?}");
        assert!(
            !rels.iter().any(|r| r.starts_with("link/")),
            "junction contents must not be scanned: {rels:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
