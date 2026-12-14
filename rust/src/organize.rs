//! Stage-2 organizer: persisted move plan + execution (atomic rename on the
//! same volume, verified copy via tmp+rename across volumes).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::datetime;
use crate::identity::blake_hex_short;
use crate::journal::{work_journal_path, WorkJournal};
use crate::scanner::{scan_light_with, Kind, LightFile, ScanOptions};
use crate::sessions::{associate, cluster_sorted, AssocCand};

#[derive(Clone, Debug)]
pub struct OrganizeItem {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct ShootPlan {
    pub session_id: String,
    pub rel_dir: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    /// Plan items landing in this shoot (В1-10): counted by the backend
    /// while the plan is built, so the UI never re-derives them by
    /// substring-matching destination paths.
    pub raw_count: usize,
    pub img_count: usize,
}

pub struct OrganizePlan {
    pub plan_id: String,
    pub items: Vec<OrganizeItem>,
    pub shoots: Vec<ShootPlan>,
    /// Items dropped at plan-build time by duplicate protection
    /// (`quick_content_sig` match in-plan or already in the archive).
    pub duplicates_skipped: usize,
}

pub struct Organizer {
    pub source_root: PathBuf,
    pub target_root: PathBuf,
    pub gap_minutes: i64,
    pub journal: WorkJournal,
}

fn converted_for(src: &Path) -> Option<PathBuf> {
    let mut dirs = vec![src.parent()?.join("Img")];
    if src
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy() == "Оригиналы")
        .unwrap_or(false)
    {
        if let Some(parent) = src.parent().and_then(|p| p.parent()) {
            dirs.push(parent.join("Img"));
        }
    }
    for d in dirs {
        if !d.exists() {
            continue;
        }
        for ext in [".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png"] {
            let cand = d.join(format!(
                "{}{}",
                src.file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                ext
            ));
            if cand.exists() && cand.canonicalize().ok() != src.canonicalize().ok() {
                return Some(cand);
            }
        }
    }
    None
}

/// Duplicate-protection state for plan building. The cheap
/// `(filename_lower, size)` pair gates the expensive signature: the
/// head/tail content fingerprint is only computed when the pair collides
/// with an earlier plan item or with a file already in the target dir.
#[derive(Default)]
struct DedupState {
    /// First planned source per `(filename_lower, size)`, with its content
    /// signature computed lazily on the first collision under that key.
    seen_first: std::collections::HashMap<(String, u64), (PathBuf, Option<String>)>,
    /// Full signatures already accepted into the plan (all variants whose
    /// name+size collided but content differed from the first).
    seen_full: HashSet<(String, u64, String)>,
    target_index: std::collections::HashMap<PathBuf, Vec<(String, u64, PathBuf)>>,
}

impl DedupState {
    /// True when `src` duplicates an earlier plan item or a file already
    /// present in the destination directory (same lower-cased filename,
    /// same size, same quick content signature).
    fn check(&mut self, src: &Path, size: u64, dst: &Path) -> bool {
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let dir = dst.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        // Snapshot candidate paths (small dirs) before sig hashing so no
        // borrow of the index is held across filesystem reads.
        let target_candidates: Vec<PathBuf> = {
            let entries = self.target_index.entry(dir.clone()).or_insert_with(|| {
                let mut v = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        if let Ok(md) = e.metadata() {
                            if md.is_file() {
                                v.push((
                                    e.file_name().to_string_lossy().to_lowercase(),
                                    md.len(),
                                    e.path(),
                                ));
                            }
                        }
                    }
                }
                v
            });
            entries
                .iter()
                .filter(|(n, s, _)| n == &name && *s == size)
                .map(|(_, _, p)| p.clone())
                .collect()
        };
        let key = (name.clone(), size);
        if !self.seen_first.contains_key(&key) && target_candidates.is_empty() {
            // Fast path: no collision under this name+size anywhere —
            // remember the first source, compute no signature yet.
            self.seen_first.insert(key, (src.to_path_buf(), None));
            return false;
        }
        let sig = crate::identity::quick_content_sig(src, size);
        if sig.is_empty() {
            return false;
        }
        let full = (name.clone(), size, sig.clone());
        if self.seen_full.contains(&full) {
            return true;
        }
        if let Some((first_path, first_sig)) = self.seen_first.get_mut(&key) {
            let fsig = match first_sig {
                Some(s) => s.clone(),
                None => {
                    let s = crate::identity::quick_content_sig(first_path, size);
                    *first_sig = Some(s.clone());
                    s
                }
            };
            if !fsig.is_empty() && fsig == sig {
                return true;
            }
        }
        for p in &target_candidates {
            if crate::identity::quick_content_sig(p, size) == sig {
                self.seen_full.insert(full);
                return true;
            }
        }
        // New distinct content under a colliding name+size: accepted, and
        // remembered so further identical copies are skipped too.
        self.seen_first
            .entry(key)
            .or_insert_with(|| (src.to_path_buf(), None));
        self.seen_full.insert(full);
        false
    }
}

fn dedup_skip(state: &mut DedupState, src: &Path, size: u64, dst: &Path, enabled: bool) -> bool {
    enabled && state.check(src, size, dst)
}

/// Cross-volume move: copy to a tmp file in the destination directory,
/// verify the byte length, then rename into place (same-volume rename is
/// atomic; the source stays untouched until the copy is verified).
fn copy_cross_volume(src: &Path, dst: &Path) -> bool {
    let Some(parent) = dst.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let uniq = format!(
        "{}{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let stem = dst
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        stem,
        &uniq[uniq.len().saturating_sub(8)..]
    ));
    if std::fs::copy(src, &tmp).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    let len_ok = (|| {
        let a = std::fs::metadata(src).ok()?.len();
        let b = std::fs::metadata(&tmp).ok()?.len();
        Some(a == b)
    })()
    .unwrap_or(false);
    if !len_ok {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    // A previous crashed attempt may have left the destination in place
    // (source still present in cross-volume mode): replacing is safe
    // because the tmp copy is verified byte-length-equal.
    if dst.exists() {
        let _ = std::fs::remove_file(dst);
    }
    match std::fs::rename(&tmp, dst) {
        Ok(()) => true,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

fn allocate_shoot_id(first_cand: &LightFile, taken: &mut HashSet<String>) -> String {
    let ct = first_cand.capture_time.clone().unwrap_or_default();
    let yyyymmdd: String = ct.chars().take(10).filter(|c| *c != '-').collect();
    let yyyymmdd = if yyyymmdd.len() == 8 {
        yyyymmdd
    } else {
        "00000000".into()
    };
    let hhmm_full: String = ct.chars().skip(11).take(5).filter(|c| *c != ':').collect();
    let hhmm = if hhmm_full.len() == 4 {
        hhmm_full
    } else {
        "0000".into()
    };
    let seed = format!(
        "{}|{}|{}",
        first_cand.camera_model.clone().unwrap_or_default(),
        ct,
        first_cand
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    );
    let hex4 = blake_hex_short(seed.as_bytes(), 4);
    let base = format!("SHOOT_{yyyymmdd}_{hhmm}_{hex4}");
    let mut sid = base.clone();
    let mut n = 2;
    while taken.contains(&sid) {
        sid = format!("{base}_{n}");
        n += 1;
    }
    taken.insert(sid.clone());
    sid
}

fn existing_shoot_ids(target_root: &Path, journal: &WorkJournal) -> HashSet<String> {
    let mut taken = HashSet::new();
    if target_root.exists() {
        if let Ok(rd) = std::fs::read_dir(target_root) {
            for y in rd.flatten() {
                if let Ok(rd2) = std::fs::read_dir(y.path()) {
                    for m in rd2.flatten() {
                        if let Ok(rd3) = std::fs::read_dir(m.path()) {
                            for d in rd3.flatten() {
                                let name = d.file_name().to_string_lossy().to_string();
                                if let Some(pos) = name.find("SHOOT_") {
                                    taken.insert(name[pos..].to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(plan_id) = journal.unfinished_plan_id() {
        if let Ok(rows) = journal.list_plan(&plan_id) {
            for row in rows {
                if let Some(pos) = row.dst_path.find("SHOOT_") {
                    let rest = &row.dst_path[pos..];
                    let sid: String = rest
                        .chars()
                        .take_while(|c| *c != '\\' && *c != '/')
                        .collect();
                    taken.insert(sid);
                }
            }
        }
    }
    taken
}

impl Organizer {
    pub fn new(
        source_root: &Path,
        target_root: Option<&Path>,
        gap_minutes: i64,
    ) -> Result<Self, String> {
        let source_root = crate::scanner::strip_verbatim(
            &source_root
                .canonicalize()
                .unwrap_or_else(|_| source_root.to_path_buf()),
        );
        let target_root = target_root
            .map(|p| {
                crate::scanner::strip_verbatim(
                    &p.canonicalize().unwrap_or_else(|_| p.to_path_buf()),
                )
            })
            .unwrap_or_else(|| source_root.clone());
        // The journal normally lives on the source disk next to the files.
        // If that volume is read-only (e.g. an SD card), fall back to a
        // journal in the target root — plan/execution state only needs
        // *a* writable home, and resume still finds it via this Organizer.
        let journal = match WorkJournal::open(&work_journal_path(&source_root)) {
            Ok(j) => j,
            Err(src_err) if target_root != source_root => {
                WorkJournal::open(&work_journal_path(&target_root)).map_err(|tgt_err| {
                    format!(
                        "cannot open work journal in source ({src_err}) or target ({tgt_err}): {tgt_err}"
                    )
                })?
            }
            Err(e) => return Err(format!("cannot open work journal: {e}")),
        };
        Ok(Self {
            source_root,
            target_root,
            gap_minutes,
            journal,
        })
    }

    pub fn build_plan(&self, plan_id: Option<String>, dedup: bool) -> Result<OrganizePlan, String> {
        self.build_plan_persist(plan_id, true, dedup)
    }

    pub fn build_plan_persist(
        &self,
        plan_id: Option<String>,
        persist: bool,
        dedup: bool,
    ) -> Result<OrganizePlan, String> {
        let scan = scan_light_with(
            &self.source_root,
            self.gap_minutes,
            ScanOptions {
                include_organized_img: true,
                control: None,
                on_tree_ready: None,
                timings: None,
                scan_threads: None,
                inventory_threads: None,
                use_index: true,
                force_rescan: false,
            },
        )
        .map_err(|e| format!("cannot scan {}: {e}", self.source_root.display()))?;
        let files: Vec<LightFile> = scan.files;

        // Associations on AssocCand views.
        let mut cands: Vec<AssocCand> = files
            .iter()
            .map(|f| AssocCand {
                photo_id: f.photo_id.clone(),
                filename: f
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                capture_time: f.capture_time.clone(),
                camera_model: f.camera_model.clone(),
                frame_number: f.frame_number,
                classification: if f.kind == Kind::Raw {
                    "CAMERA_RAW".into()
                } else {
                    "CAMERA_JPEG".into()
                },
                ext: f.ext.clone(),
                paired_raw_photo_id: None,
            })
            .collect();
        let assocs = associate(&mut cands, 0.8);
        let mut paired_raw_by_jpeg: std::collections::HashMap<String, String> = Default::default();
        for a in &assocs {
            paired_raw_by_jpeg.insert(a.jpeg_photo_id.clone(), a.raw_photo_id.clone());
        }
        let by_pid: std::collections::HashMap<String, usize> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.photo_id.clone(), i))
            .collect();

        // Frame units: RAW + paired JPGs, or lone JPG.
        struct Unit {
            raw: Option<usize>,
            jpgs: Vec<usize>,
            time: Option<String>,
            sort_key: String,
        }
        let mut units: Vec<Unit> = Vec::new();
        let mut used_jpg: HashSet<String> = HashSet::new();
        for (i, f) in files.iter().enumerate() {
            if f.kind != Kind::Raw {
                continue;
            }
            let mut jpgs = Vec::new();
            for (jpg_pid, raw_pid) in &paired_raw_by_jpeg {
                if raw_pid == &f.photo_id {
                    if let Some(&ji) = by_pid.get(jpg_pid) {
                        jpgs.push(ji);
                        used_jpg.insert(jpg_pid.clone());
                    }
                }
            }
            units.push(Unit {
                raw: Some(i),
                jpgs,
                time: f.capture_time.clone(),
                sort_key: f.identity_key.clone(),
            });
        }
        for (i, f) in files.iter().enumerate() {
            if f.kind == Kind::Jpg && !used_jpg.contains(&f.photo_id) {
                units.push(Unit {
                    raw: None,
                    jpgs: vec![i],
                    time: f.capture_time.clone(),
                    sort_key: f.identity_key.clone(),
                });
            }
        }

        // Sort units by (time, key), cluster dated, undated separate.
        let mut order: Vec<usize> = (0..units.len()).collect();
        order.sort_by(|&a, &b| {
            (
                units[a].time.as_deref().unwrap_or("9999-99-99 99:99:99"),
                units[a].sort_key.as_str(),
            )
                .cmp(&(
                    units[b].time.as_deref().unwrap_or("9999-99-99 99:99:99"),
                    units[b].sort_key.as_str(),
                ))
        });
        let times: Vec<Option<String>> = units.iter().map(|u| u.time.clone()).collect();
        let dated_order: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&i| datetime::parse_dt(units[i].time.as_deref().unwrap_or("")).is_some())
            .collect();
        let clusters = cluster_sorted(&dated_order, &times, self.gap_minutes);
        let undated: Vec<usize> = order
            .iter()
            .copied()
            .filter(|&i| datetime::parse_dt(units[i].time.as_deref().unwrap_or("")).is_none())
            .collect();

        let mut taken = existing_shoot_ids(&self.target_root, &self.journal);
        let mut items: Vec<OrganizeItem> = Vec::new();
        let mut shoots: Vec<ShootPlan> = Vec::new();
        let mut used_dst: HashSet<PathBuf> = HashSet::new();
        let mut used_conv: HashSet<PathBuf> = HashSet::new();
        let mut dedup_state = DedupState::default();
        let mut duplicates_skipped = 0usize;

        let unique_dst = |dst: PathBuf, used: &mut HashSet<PathBuf>| -> PathBuf {
            let mut cand = dst.clone();
            let mut n = 1;
            while used.contains(&cand) {
                cand = dst.with_file_name(format!(
                    "{}_{}{}",
                    dst.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    n,
                    dst.extension()
                        .map(|e| format!(".{}", e.to_string_lossy()))
                        .unwrap_or_default()
                ));
                n += 1;
            }
            used.insert(cand.clone());
            cand
        };

        let mut all_clusters: Vec<Vec<usize>> = clusters;
        if !undated.is_empty() {
            all_clusters.push(undated);
        }
        for cl in &all_clusters {
            // Earliest member photo (raw preferred) drives the SHOOT seed.
            let mut members: Vec<usize> = Vec::new();
            for &ui in cl {
                if let Some(r) = units[ui].raw {
                    members.push(r);
                }
                members.extend(units[ui].jpgs.iter().copied());
            }
            members.sort_by(|&a, &b| {
                (
                    files[a]
                        .capture_time
                        .as_deref()
                        .unwrap_or("9999-99-99 99:99:99"),
                    files[a].identity_key.as_str(),
                )
                    .cmp(&(
                        files[b]
                            .capture_time
                            .as_deref()
                            .unwrap_or("9999-99-99 99:99:99"),
                        files[b].identity_key.as_str(),
                    ))
            });
            let first = &files[members[0]];
            let sid = allocate_shoot_id(first, &mut taken);
            let is_undated = first.capture_time.is_none()
                || datetime::parse_dt(first.capture_time.as_deref().unwrap_or("")).is_none();
            let rel_dir = if is_undated {
                format!("UNKNOWN_DATE/{sid}")
            } else {
                let day = first.capture_time.clone().unwrap();
                format!("{}/{}/{}_{}", &day[..4], &day[5..7], &day[..10], sid)
            };
            shoots.push(ShootPlan {
                session_id: sid.clone(),
                rel_dir: rel_dir.clone(),
                started_at: cl.first().and_then(|&ui| units[ui].time.clone()),
                ended_at: cl.last().and_then(|&ui| units[ui].time.clone()),
                raw_count: 0,
                img_count: 0,
            });
            let mut shoot_raw = 0usize;
            let mut shoot_img = 0usize;
            let base = self.target_root.join(&rel_dir);
            for &ui in cl {
                let unit = &units[ui];
                if let Some(ri) = unit.raw {
                    let raw = &files[ri];
                    let dst = unique_dst(
                        base.join("Оригиналы").join(
                            raw.path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default(),
                        ),
                        &mut used_dst,
                    );
                    if raw.path.canonicalize().ok() != dst.canonicalize().ok() {
                        if dedup_skip(&mut dedup_state, &raw.path, raw.size, &dst, dedup) {
                            duplicates_skipped += 1;
                        } else {
                            items.push(OrganizeItem {
                                src: raw.path.clone(),
                                dst,
                                kind: "raw".into(),
                            });
                            shoot_raw += 1;
                        }
                    }
                    if let Some(conv) = converted_for(&raw.path) {
                        if used_conv.insert(conv.clone()) {
                            let dst_img = unique_dst(
                                base.join("Img").join(
                                    conv.file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_default(),
                                ),
                                &mut used_dst,
                            );
                            if conv.canonicalize().ok() != dst_img.canonicalize().ok() {
                                let conv_size =
                                    std::fs::metadata(&conv).map(|m| m.len()).unwrap_or(0);
                                if dedup_skip(&mut dedup_state, &conv, conv_size, &dst_img, dedup) {
                                    duplicates_skipped += 1;
                                } else {
                                    items.push(OrganizeItem {
                                        src: conv,
                                        dst: dst_img,
                                        kind: "img".into(),
                                    });
                                    shoot_img += 1;
                                }
                            }
                        }
                    }
                }
                for &ji in &unit.jpgs {
                    let jpg = &files[ji];
                    let dst = unique_dst(
                        base.join("Img").join(
                            jpg.path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default(),
                        ),
                        &mut used_dst,
                    );
                    if jpg.path.canonicalize().ok() != dst.canonicalize().ok() {
                        if dedup_skip(&mut dedup_state, &jpg.path, jpg.size, &dst, dedup) {
                            duplicates_skipped += 1;
                        } else {
                            items.push(OrganizeItem {
                                src: jpg.path.clone(),
                                dst,
                                kind: "jpg".into(),
                            });
                            shoot_img += 1;
                        }
                    }
                    if let Some(conv) = converted_for(&jpg.path) {
                        if conv.canonicalize().ok() != jpg.path.canonicalize().ok()
                            && used_conv.insert(conv.clone())
                        {
                            let dst_img = unique_dst(
                                base.join("Img").join(
                                    conv.file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_default(),
                                ),
                                &mut used_dst,
                            );
                            if conv.canonicalize().ok() != dst_img.canonicalize().ok() {
                                let conv_size =
                                    std::fs::metadata(&conv).map(|m| m.len()).unwrap_or(0);
                                if dedup_skip(&mut dedup_state, &conv, conv_size, &dst_img, dedup) {
                                    duplicates_skipped += 1;
                                } else {
                                    items.push(OrganizeItem {
                                        src: conv,
                                        dst: dst_img,
                                        kind: "img".into(),
                                    });
                                    shoot_img += 1;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(last) = shoots.last_mut() {
                last.raw_count = shoot_raw;
                last.img_count = shoot_img;
            }
        }

        let plan_id = plan_id.unwrap_or_else(WorkJournal::new_plan_id);
        let rows: Vec<(String, String, String)> = items
            .iter()
            .map(|i| {
                (
                    i.src.to_string_lossy().to_string(),
                    i.dst.to_string_lossy().to_string(),
                    i.kind.clone(),
                )
            })
            .collect();
        if persist {
            self.journal
                .create_move_plan(&plan_id, &rows)
                .map_err(|e| format!("cannot persist move plan: {e}"))?;
        }
        Ok(OrganizePlan {
            plan_id,
            items,
            shoots,
            duplicates_skipped,
        })
    }

    pub fn execute_plan_ctrl(
        &self,
        plan_id: Option<&str>,
        limit: Option<usize>,
        control: Option<crate::job::JobControl>,
        move_cross_volume: bool,
    ) -> serde_json::Value {
        let pid = plan_id
            .map(|s| s.to_string())
            .or_else(|| self.journal.unfinished_plan_id());
        let Some(pid) = pid else {
            return serde_json::json!({"plan_id": null, "moved": 0, "already_moved": 0, "errors": 0, "pending_remaining": 0});
        };
        let rows = self.journal.pending_rows(Some(&pid)).unwrap_or_default();
        // Cross-volume rows are no longer refused: same-volume rows use an
        // atomic rename, cross-volume rows a verified copy (see loop).
        let (total, already_done) = self.journal.plan_stats(&pid);
        if let Some(c) = &control {
            c.total
                .store(total as usize, std::sync::atomic::Ordering::Relaxed);
            c.done
                .store(already_done as usize, std::sync::atomic::Ordering::Relaxed);
        }
        let (mut moved, mut already, mut errors) = (0usize, 0usize, 0usize);
        for row in &rows {
            if let Some(l) = limit {
                if moved >= l {
                    break;
                }
            }
            if let Some(c) = &control {
                if c.is_stopped() {
                    break;
                }
                c.wait_if_paused();
                if c.is_stopped() {
                    break;
                }
                c.set_current(&row.src_path);
            }
            let src = Path::new(&row.src_path);
            let dst = Path::new(&row.dst_path);
            if !src.exists() {
                if dst.exists() {
                    let _ = self.journal.mark_moved(&pid, row.seq);
                    already += 1;
                } else {
                    errors += 1;
                }
                if let Some(c) = &control {
                    c.bump_done();
                }
                continue;
            }
            if src.canonicalize().ok() == dst.canonicalize().ok() {
                let _ = self.journal.mark_moved(&pid, row.seq);
                already += 1;
                if let Some(c) = &control {
                    c.bump_done();
                }
                continue;
            }
            if let Some(parent) = dst.parent() {
                if std::fs::create_dir_all(parent).is_err() {
                    errors += 1;
                    if let Some(c) = &control {
                        c.bump_done();
                    }
                    continue;
                }
            }
            let same_volume = crate::volume::root_string(src).to_lowercase()
                == crate::volume::root_string(dst).to_lowercase();
            let ok = if same_volume {
                std::fs::rename(src, dst).is_ok()
            } else {
                copy_cross_volume(src, dst)
            };
            if ok {
                let _ = self.journal.mark_moved(&pid, row.seq);
                moved += 1;
                let _ = total;
                // Cross-volume copies leave the source in place unless the
                // caller explicitly asked to move (delete after verify).
                if !same_volume && move_cross_volume {
                    let _ = std::fs::remove_file(src);
                }
            } else {
                errors += 1;
            }
            if let Some(c) = &control {
                c.bump_done();
            }
        }
        let remaining = self.journal.plan_stats(&pid).1;
        let pending_remaining = self.journal.plan_stats(&pid).0 - remaining;
        // On full success, prune emptied source subdirectories bottom-up
        // (never source_root itself or organized target folders).
        let mut removed_empty_dirs = 0usize;
        if errors == 0 && pending_remaining == 0 {
            let mut dirs: Vec<PathBuf> = rows
                .iter()
                .filter_map(|r| Path::new(&r.src_path).parent().map(|p| p.to_path_buf()))
                .collect();
            dirs.sort();
            dirs.dedup();
            dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
            for d in dirs {
                if d == self.source_root {
                    continue;
                }
                if let Ok(rel) = d.strip_prefix(&self.target_root) {
                    let first = rel
                        .components()
                        .next()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .unwrap_or_default();
                    let is_year = first.len() == 4 && first.chars().all(|c| c.is_ascii_digit());
                    if is_year || first == "UNKNOWN_DATE" {
                        continue;
                    }
                }
                if std::fs::remove_dir(&d).is_ok() {
                    removed_empty_dirs += 1;
                }
            }
        }
        serde_json::json!({
            "plan_id": pid, "moved": moved, "already_moved": already,
            "errors": errors, "pending_remaining": pending_remaining,
            "removed_empty_dirs": removed_empty_dirs,
            "stopped": control.as_ref().map(|c| c.is_stopped()).unwrap_or(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn write_jpg(path: &Path, capture: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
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
            capture_time: Some(capture.to_string()),
            ..Default::default()
        };
        std::fs::write(path, crate::exif::inject_into_jpeg(cur.into_inner(), &meta)).unwrap();
    }

    /// В1-10: per-shoot counts come from the backend plan builder and must
    /// add up to the plan items — no path-substring matching involved.
    #[test]
    fn plan_shoot_counts_match_items() {
        let base = std::env::temp_dir().join(format!("rawcon-org-counts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        write_jpg(&src.join("a").join("DSC0001.jpg"), "2026-01-15 10:00:00");
        write_jpg(&src.join("a").join("DSC0002.jpg"), "2026-01-15 10:10:00");
        write_jpg(&src.join("b").join("DSC0003.jpg"), "2026-02-20 12:00:00");

        let org = Organizer::new(&src, None, 90).expect("organizer");
        let plan = org.build_plan_persist(None, false, true).expect("plan");
        assert_eq!(
            plan.shoots.len(),
            2,
            "two days -> two shoots: {:?}",
            plan.shoots
        );
        let raw_sum: usize = plan.shoots.iter().map(|s| s.raw_count).sum();
        let img_sum: usize = plan.shoots.iter().map(|s| s.img_count).sum();
        assert_eq!(
            raw_sum,
            plan.items.iter().filter(|i| i.kind == "raw").count()
        );
        assert_eq!(
            img_sum,
            plan.items
                .iter()
                .filter(|i| i.kind == "img" || i.kind == "jpg")
                .count()
        );
        // Jan shoot owns the two Jan frames, Feb shoot the single Feb frame.
        let jan = plan
            .shoots
            .iter()
            .find(|s| s.rel_dir.contains("2026-01-15"))
            .expect("jan shoot");
        let feb = plan
            .shoots
            .iter()
            .find(|s| s.rel_dir.contains("2026-02-20"))
            .expect("feb shoot");
        assert_eq!(jan.img_count, 2, "{jan:?}");
        assert_eq!(feb.img_count, 1, "{feb:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dedup_skips_identical_copy_in_plan() {
        // Same bytes + same filename in two folders (e.g. copied from
        // another card): dedup ON keeps one item, OFF keeps both.
        let base = std::env::temp_dir().join(format!("rawcon-org-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        write_jpg(&src.join("x").join("DSC0001.jpg"), "2026-01-15 10:00:00");
        write_jpg(&src.join("y").join("DSC0001.jpg"), "2026-01-15 10:00:00");
        // Sanity: the helper is deterministic, files really are identical.
        assert_eq!(
            std::fs::read(src.join("x/DSC0001.jpg")).unwrap(),
            std::fs::read(src.join("y/DSC0001.jpg")).unwrap()
        );

        let org = Organizer::new(&src, None, 90).expect("organizer");
        let on = org
            .build_plan_persist(None, false, true)
            .expect("plan dedup on");
        assert_eq!(
            on.items.len(),
            1,
            "duplicate copy must be skipped: {:?}",
            on.items
        );
        assert_eq!(on.duplicates_skipped, 1);

        let off = org
            .build_plan_persist(None, false, false)
            .expect("plan dedup off");
        assert_eq!(off.items.len(), 2, "dedup off keeps both copies");
        assert_eq!(off.duplicates_skipped, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cross_volume_copy_verified_and_keeps_source() {
        let base = std::env::temp_dir().join(format!("rawcon-org-xvol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src.bin");
        let dst = base.join("deep").join("DSC0001.ARW");
        let data = vec![7u8; 300_000];
        std::fs::create_dir_all(base.join("deep")).unwrap();
        std::fs::write(&src, &data).unwrap();
        assert!(copy_cross_volume(&src, &dst));
        assert_eq!(std::fs::read(&dst).unwrap(), data);
        assert!(src.exists(), "copy path must leave the source in place");
        // No stray tmp files left in the destination dir.
        let leftovers: Vec<_> = std::fs::read_dir(dst.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
