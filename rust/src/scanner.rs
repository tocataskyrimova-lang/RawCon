//! Stage-1 light scanner: inventory without hashing + RAW directory tree.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use walkdir::WalkDir;

use crate::exif;
use crate::identity::{make_photo_id_from_stat, stat_digest};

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
    // Symlinks via std; junctions/reparse via Win32 attributes.
    if path.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetFileAttributesW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs != windows_sys::Win32::Storage::FileSystem::INVALID_FILE_ATTRIBUTES
            && attrs & 0x400 != 0
        {
            return true;
        }
    }
    false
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

#[derive(Clone, Default)]
pub struct ScanOptions {
    /// Keep organized `<shoot>/Img` dirs (Stage2/3 collection); Stage-1 light
    /// scan passes false and prunes every `img/` directory.
    pub include_organized_img: bool,
    /// Optional pause/stop/progress control (Web UI jobs).
    pub control: Option<crate::job::JobControl>,
}

pub fn scan_light(root: &Path, gap_minutes: i64) -> std::io::Result<ScanResult> {
    scan_light_with(root, gap_minutes, ScanOptions::default())
}

pub fn scan_light_with(root: &Path, gap_minutes: i64, opts: ScanOptions) -> std::io::Result<ScanResult> {
    let root = strip_verbatim(&root.canonicalize()?);
    let excluded: HashSet<&str> = EXCLUDED_DIRS.iter().copied().collect();
    let mut result = ScanResult {
        source_root: root.clone(),
        files: Vec::new(),
        rejected_jpgs: 0,
        excluded: 0,
        access_errors: 0,
        cameras: Vec::new(),
        raw_tree: None,
    };
    let mut cam_map: std::collections::HashMap<(String, String), CameraSummary> =
        std::collections::HashMap::new();
    let mut cam_times: std::collections::HashMap<(String, String), Vec<String>> =
        std::collections::HashMap::new();
    let mut own_map: BTreeMap<String, (usize, u64)> = BTreeMap::new();

    let control = opts.control.clone();
    let walker = WalkDir::new(&root).follow_links(false);
    for entry in walker.into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_dir() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if SKIP_DIR_NAMES.contains(&name.as_str()) {
                if name == "img" && opts.include_organized_img && is_organized_img_dir(e.path()) {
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
            continue;
        }
        if let Some(c) = &control {
            if c.is_stopped() {
                break;
            }
            c.wait_if_paused();
            if c.is_stopped() {
                break;
            }
            c.set_current(&entry.path().to_string_lossy());
            c.bump_done();
        }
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
        let md = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                result.access_errors += 1;
                continue;
            }
        };
        let size = md.len();
        if is_raster && size < MIN_RASTER_BYTES {
            result.excluded += 1;
            continue;
        }
        let rel_path = path
            .strip_prefix(&root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.file_name().unwrap().to_string_lossy().to_string());
        let meta = exif::extract_metadata(&path);
        if is_raster && meta.make.is_none() && meta.model.is_none() {
            result.rejected_jpgs += 1;
            continue;
        }
        let mtime_ns = mtime_ns_of(&path);
        let lf = LightFile {
            identity_key: stat_digest(&rel_path, size, mtime_ns),
            photo_id: make_photo_id_from_stat(&rel_path, size, mtime_ns),
            frame_number: extract_frame_number(&path.file_name().unwrap().to_string_lossy()),
            path: path.clone(),
            rel_path: rel_path.clone(),
            size,
            mtime_ns,
            ext: ext.clone(),
            kind: if is_raw { Kind::Raw } else { Kind::Jpg },
            camera_make: meta.make.clone(),
            camera_model: meta.model.clone(),
            capture_time: meta.capture_time.clone(),
            capture_source: meta.capture_source.clone(),
            meta,
        };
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
        if is_raw {
            let dir_rel = Path::new(&rel_path)
                .parent()
                .map(|p| {
                    let s = p.to_string_lossy().replace('\\', "/");
                    if s.is_empty() { ".".to_string() } else { s }
                })
                .unwrap_or_else(|| ".".to_string());
            let e = own_map.entry(dir_rel).or_insert((0, 0));
            e.0 += 1;
            e.1 += size;
        }
        result.files.push(lf);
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

    if !own_map.is_empty() {
        fn build(rel: &str, map: &BTreeMap<String, (usize, u64)>, prefix: &str) -> DirNode {
            let (own_c, own_b) = map.get(rel).copied().unwrap_or((0, 0));
            let mut children: Vec<DirNode> = Vec::new();
            let child_prefix = if rel == "." {
                "".to_string()
            } else {
                format!("{rel}/")
            };
            let _ = prefix;
            let mut child_rels: Vec<String> = Vec::new();
            for k in map.keys() {
                if k == rel {
                    continue;
                }
                if let Some(rest) = k.strip_prefix(&child_prefix) {
                    if !rest.contains('/') {
                        child_rels.push(k.clone());
                    }
                }
            }
            // also include intermediate ancestors that may have no own RAW
            for k in map.keys() {
                let mut parts: Vec<&str> = k.split('/').collect();
                if k == "." {
                    continue;
                }
                while parts.len() > 1 {
                    parts.pop();
                    let anc = parts.join("/");
                    if anc != rel && (anc == "." || anc.starts_with(&child_prefix)) && !child_rels.iter().any(|c| Path::new(c).parent().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default() == anc || c == &anc) {
                        // handled by recursion through existing keys only;
                        // ancestors without own entries are created below.
                    }
                }
            }
            child_rels.sort();
            child_rels.dedup();
            for cr in child_rels {
                children.push(build(&cr, map, ""));
            }
            let mut node = DirNode {
                rel_path: rel.to_string(),
                own_raw_count: own_c,
                own_raw_bytes: own_b,
                recursive_raw_count: own_c,
                recursive_raw_bytes: own_b,
                children,
            };
            for ch in &node.children {
                node.recursive_raw_count += ch.recursive_raw_count;
                node.recursive_raw_bytes += ch.recursive_raw_bytes;
            }
            node
        }
        // Ensure every ancestor dir of an own-entry exists in the map.
        let mut full: BTreeMap<String, (usize, u64)> = own_map.clone();
        for rel in own_map.keys() {
            if rel == "." {
                continue;
            }
            let parts: Vec<&str> = rel.split('/').collect();
            for i in 1..parts.len() {
                full.entry(parts[..i].join("/")).or_insert((0, 0));
            }
            full.entry(".".to_string()).or_insert((0, 0));
        }
        result.raw_tree = Some(build(".", &full, ""));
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
}
