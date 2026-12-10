//! Stage-1 light scanner: inventory without hashing + RAW directory tree.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use walkdir::WalkDir;

use crate::exif;
use crate::identity::{make_photo_id_from_digest, stat_digest};

pub const RAW_EXTS: &[&str] = &[".arw", ".cr2", ".cr3", ".dng", ".nef", ".raf", ".orf", ".rw2"];
pub const RASTER_EXTS: &[&str] = &[".jpg", ".jpeg", ".tif", ".tiff"];
pub const SKIP_DIR_NAMES: &[&str] = &[".photon_out", ".photon", "img"];
pub const EXCLUDED_DIRS: &[&str] = &[
    ".git", "__pycache__", "$recycle.bin", "system volume information", "windows",
    "program files", "program files (x86)", "programdata", "appdata", "temp", "tmp",
    "cache", "gpucache", "code cache", "node_modules", "thumbnails", "captureone",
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
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        return attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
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
        && img_dir.parent().map(|p| p.join("Оригиналы").exists()).unwrap_or(false)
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
        let digits: String = upper[4..].chars().take_while(|c| c.is_ascii_digit()).collect();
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
}

#[derive(Clone, Default)]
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

    fn build(rel: &str, full: &BTreeMap<String, (usize, u64)>, children_of: &BTreeMap<String, Vec<String>>) -> DirNode {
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

pub fn scan_light_with(root: &Path, gap_minutes: i64, opts: ScanOptions<'_>) -> std::io::Result<ScanResult> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let root = strip_verbatim(&root.canonicalize()?);
    let excluded: HashSet<&str> = EXCLUDED_DIRS.iter().copied().collect();
    let ScanOptions { include_organized_img, control, on_tree_ready, timings } = opts;
    let mut result = ScanResult {
        source_root: root.clone(),
        files: Vec::new(),
        rejected_jpgs: 0,
        excluded: 0,
        access_errors: 0,
        cameras: Vec::new(),
        raw_tree: None,
    };

    // ---- Phase 1: inventory (no file is opened; stat from DirEntry only) ----
    if let Some(c) = &control {
        c.set_phase("inventory");
        c.total.store(0, Ordering::Relaxed);
        c.done.store(0, Ordering::Relaxed);
    }
    let mut candidates: Vec<RawEntry> = Vec::new();
    let mut dirs_seen = 0usize;
    let t_inventory = Instant::now();
    let walker = WalkDir::new(&root).follow_links(false);
    'walk: for entry in walker.into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if SKIP_DIR_NAMES.contains(&name.as_str()) {
                if name == "img" && include_organized_img && is_organized_img_dir(e.path()) {
                    return true;
                }
                return false;
            }
            if excluded.contains(name.as_str()) {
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
                result.access_errors += 1;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            if entry.file_type().is_dir() {
                dirs_seen += 1;
            }
            continue;
        }
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(_) => {
                result.access_errors += 1;
                continue;
            }
        };
        let path = entry.path().to_path_buf();
        let ext = path
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        let is_raw = RAW_EXTS.contains(&ext.as_str());
        let is_raster = RASTER_EXTS.contains(&ext.as_str());
        if !is_raw && !is_raster {
            continue;
        }
        let size = md.len();
        if is_raster && size < MIN_RASTER_BYTES {
            result.excluded += 1;
            continue;
        }
        if let Some(c) = &control {
            if c.is_stopped() {
                break 'walk;
            }
            c.wait_if_paused();
            if c.is_stopped() {
                break 'walk;
            }
            c.set_current(&path.to_string_lossy());
            c.bump_done(); // candidates found so far (total stays 0 => indeterminate UI)
        }
        let rel_path = path
            .strip_prefix(&root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.file_name().unwrap().to_string_lossy().to_string());
        let mtime_ns = md.modified().map(mtime_ns_from).unwrap_or(0);
        candidates.push(RawEntry { path, rel_path, size, mtime_ns, ext, is_raw });
    }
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
                    if s.is_empty() { ".".to_string() } else { s }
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

    // ---- Phase 2: parallel EXIF reads (64 KiB heads, pool capped at 4) ----
    let t_exif = Instant::now();
    if let Some(c) = &control {
        c.set_phase("exif");
        c.total.store(candidates.len(), Ordering::Relaxed);
        c.done.store(0, Ordering::Relaxed);
    }
    let rejected = Arc::new(AtomicUsize::new(0));
    let next_idx = Arc::new(AtomicUsize::new(0));
    let collected: Arc<Mutex<Vec<LightFile>>> = Arc::new(Mutex::new(Vec::new()));
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(4)
        .max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let control = control.clone();
            let rejected = rejected.clone();
            let next_idx = next_idx.clone();
            let collected = collected.clone();
            let candidates_ref = &candidates;
            scope.spawn(move || loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= candidates_ref.len() {
                    break;
                }
                if let Some(c) = &control {
                    if c.is_stopped() {
                        break;
                    }
                    c.wait_if_paused();
                    if c.is_stopped() {
                        break;
                    }
                }
                let cand = &candidates_ref[idx];
                if let Some(c) = &control {
                    c.set_current(&cand.path.to_string_lossy());
                }
                let meta = exif::extract_metadata(&cand.path);
                if !cand.is_raw && meta.make.is_none() && meta.model.is_none() {
                    rejected.fetch_add(1, Ordering::Relaxed);
                } else {
                    // В1-7: one digest per file (photo_id derives from it).
                    let digest = stat_digest(&cand.rel_path, cand.size, cand.mtime_ns);
                    let lf = LightFile {
                        identity_key: digest.clone(),
                        photo_id: make_photo_id_from_digest(&digest),
                        frame_number: extract_frame_number(&cand.path.file_name().unwrap().to_string_lossy()),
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
            lf.camera_make.clone().unwrap_or_default().trim().to_string(),
            lf.camera_model.clone().unwrap_or_default().trim().to_string(),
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
        tb.cmp(&ta).then(a.make.cmp(&b.make)).then(a.model.cmp(&b.model))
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
            let h = (x.wrapping_mul(374761393).wrapping_add(y.wrapping_mul(668265263))) ^ 0x9E3779B9;
            image::Rgb([((h >> 16) & 0xFF) as u8, ((h >> 8) & 0xFF) as u8, (h & 0xFF) as u8])
        });
        let mut cur = Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img)).unwrap();
        let meta = crate::exif::Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some("2026-01-15 10:00:00".into()),
            ..Default::default()
        };
        std::fs::write(sub.join("DSC0002.jpg"), crate::exif::inject_into_jpeg(cur.into_inner(), &meta)).unwrap();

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
        assert!(result.cameras.iter().any(|c| c.make == "Canon" && c.jpg == 1));
        assert_eq!(result.raw_tree.as_ref().unwrap().recursive_raw_count, 1);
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
        // Deepest chain node has its own count and no children.
        let mut node = &tree;
        loop {
            match node.children.iter().find(|c| c.rel_path.ends_with("n00")) {
                Some(c) => {
                    node = c;
                    break;
                }
                None => break,
            }
        }
        assert_eq!(node.own_raw_count, 1);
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
            .args(["/c", "mklink", "/J", &link.to_string_lossy(), &target.to_string_lossy()])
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
