//! Stage-2 organizer: persisted move plan + same-volume os.replace execution.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::identity::blake_hex_short;
use crate::journal::{WorkJournal, work_journal_path};
use crate::scanner::{Kind, LightFile, ScanOptions, scan_light_with};
use crate::sessions::{AssocCand, associate, cluster_sorted};
use crate::datetime;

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
}

pub struct OrganizePlan {
    pub plan_id: String,
    pub items: Vec<OrganizeItem>,
    pub shoots: Vec<ShootPlan>,
}

pub struct Organizer {
    pub source_root: PathBuf,
    pub target_root: PathBuf,
    pub gap_minutes: i64,
    pub journal: WorkJournal,
}

fn converted_for(src: &Path) -> Option<PathBuf> {
    let mut dirs = vec![src.parent()?.join("Img")];
    if src.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy() == "Оригиналы").unwrap_or(false) {
        if let Some(parent) = src.parent().and_then(|p| p.parent()) {
            dirs.push(parent.join("Img"));
        }
    }
    for d in dirs {
        if !d.exists() {
            continue;
        }
        for ext in [".jxl", ".jpg", ".jpeg", ".avif", ".tif", ".tiff", ".png"] {
            let cand = d.join(format!("{}{}", src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(), ext));
            if cand.exists() && cand.canonicalize().ok() != src.canonicalize().ok() {
                return Some(cand);
            }
        }
    }
    None
}

fn allocate_shoot_id(first_cand: &LightFile, taken: &mut HashSet<String>) -> String {
    let ct = first_cand.capture_time.clone().unwrap_or_default();
    let yyyymmdd: String = ct.chars().take(10).filter(|c| *c != '-').collect();
    let yyyymmdd = if yyyymmdd.len() == 8 { yyyymmdd } else { "00000000".into() };
    let hhmm_full: String = ct.chars().skip(11).take(5).filter(|c| *c != ':').collect();
    let hhmm = if hhmm_full.len() == 4 { hhmm_full } else { "0000".into() };
    let seed = format!(
        "{}|{}|{}",
        first_cand.camera_model.clone().unwrap_or_default(),
        ct,
        first_cand.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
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
                    let sid: String = rest.chars().take_while(|c| *c != '\\' && *c != '/').collect();
                    taken.insert(sid);
                }
            }
        }
    }
    taken
}

impl Organizer {
    pub fn new(source_root: &Path, target_root: Option<&Path>, gap_minutes: i64) -> Self {
        let source_root = crate::scanner::strip_verbatim(
            &source_root.canonicalize().unwrap_or_else(|_| source_root.to_path_buf()),
        );
        let target_root = target_root
            .map(|p| crate::scanner::strip_verbatim(&p.canonicalize().unwrap_or_else(|_| p.to_path_buf())))
            .unwrap_or_else(|| source_root.clone());
        let journal = WorkJournal::open(&work_journal_path(&source_root)).expect("open work journal");
        Self { source_root, target_root, gap_minutes, journal }
    }

    pub fn build_plan(&self, plan_id: Option<String>) -> OrganizePlan {
        self.build_plan_persist(plan_id, true)
    }

    pub fn build_plan_persist(&self, plan_id: Option<String>, persist: bool) -> OrganizePlan {
        let scan = scan_light_with(
            &self.source_root,
            self.gap_minutes,
            ScanOptions { include_organized_img: true, control: None, on_tree_ready: None },
        )
        .unwrap_or_else(|_| panic!("cannot scan {}", self.source_root.display()));
        let files: Vec<LightFile> = scan.files;

        // Associations on AssocCand views.
        let mut cands: Vec<AssocCand> = files
            .iter()
            .map(|f| AssocCand {
                photo_id: f.photo_id.clone(),
                filename: f.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                capture_time: f.capture_time.clone(),
                camera_model: f.camera_model.clone(),
                frame_number: f.frame_number,
                classification: if f.kind == Kind::Raw { "CAMERA_RAW".into() } else { "CAMERA_JPEG".into() },
                ext: f.ext.clone(),
                paired_raw_photo_id: None,
            })
            .collect();
        let assocs = associate(&mut cands, 0.8);
        let mut paired_raw_by_jpeg: std::collections::HashMap<String, String> = Default::default();
        for a in &assocs {
            paired_raw_by_jpeg.insert(a.jpeg_photo_id.clone(), a.raw_photo_id.clone());
        }
        let by_pid: std::collections::HashMap<String, usize> =
            files.iter().enumerate().map(|(i, f)| (f.photo_id.clone(), i)).collect();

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
            (units[a].time.as_deref().unwrap_or("9999-99-99 99:99:99"), units[a].sort_key.as_str())
                .cmp(&(units[b].time.as_deref().unwrap_or("9999-99-99 99:99:99"), units[b].sort_key.as_str()))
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

        let unique_dst = |dst: PathBuf, used: &mut HashSet<PathBuf>| -> PathBuf {
            let mut cand = dst.clone();
            let mut n = 1;
            while used.contains(&cand) {
                cand = dst.with_file_name(format!(
                    "{}_{}{}",
                    dst.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
                    n,
                    dst.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default()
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
                (files[a].capture_time.as_deref().unwrap_or("9999-99-99 99:99:99"), files[a].identity_key.as_str())
                    .cmp(&(files[b].capture_time.as_deref().unwrap_or("9999-99-99 99:99:99"), files[b].identity_key.as_str()))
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
            });
            let base = self.target_root.join(&rel_dir);
            for &ui in cl {
                let unit = &units[ui];
                if let Some(ri) = unit.raw {
                    let raw = &files[ri];
                    let dst = unique_dst(base.join("Оригиналы").join(&raw.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), &mut used_dst);
                    if raw.path.canonicalize().ok() != dst.canonicalize().ok() {
                        items.push(OrganizeItem { src: raw.path.clone(), dst, kind: "raw".into() });
                    }
                    if let Some(conv) = converted_for(&raw.path) {
                        if used_conv.insert(conv.clone()) {
                            let dst_img = unique_dst(base.join("Img").join(conv.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), &mut used_dst);
                            if conv.canonicalize().ok() != dst_img.canonicalize().ok() {
                                items.push(OrganizeItem { src: conv, dst: dst_img, kind: "img".into() });
                            }
                        }
                    }
                }
                for &ji in &unit.jpgs {
                    let jpg = &files[ji];
                    let dst = unique_dst(base.join("Img").join(jpg.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), &mut used_dst);
                    if jpg.path.canonicalize().ok() != dst.canonicalize().ok() {
                        items.push(OrganizeItem { src: jpg.path.clone(), dst, kind: "jpg".into() });
                    }
                    if let Some(conv) = converted_for(&jpg.path) {
                        if conv.canonicalize().ok() != jpg.path.canonicalize().ok()
                            && used_conv.insert(conv.clone())
                        {
                            let dst_img = unique_dst(base.join("Img").join(conv.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), &mut used_dst);
                            if conv.canonicalize().ok() != dst_img.canonicalize().ok() {
                                items.push(OrganizeItem { src: conv, dst: dst_img, kind: "img".into() });
                            }
                        }
                    }
                }
            }
        }

        let plan_id = plan_id.unwrap_or_else(WorkJournal::new_plan_id);
        let rows: Vec<(String, String, String)> = items
            .iter()
            .map(|i| (i.src.to_string_lossy().to_string(), i.dst.to_string_lossy().to_string(), i.kind.clone()))
            .collect();
        if persist {
            self.journal.create_move_plan(&plan_id, &rows).expect("persist move plan");
        }
        OrganizePlan { plan_id, items, shoots }
    }

    pub fn execute_plan(&self, plan_id: Option<&str>, limit: Option<usize>) -> serde_json::Value {
        self.execute_plan_ctrl(plan_id, limit, None)
    }

    pub fn execute_plan_ctrl(
        &self,
        plan_id: Option<&str>,
        limit: Option<usize>,
        control: Option<crate::job::JobControl>,
    ) -> serde_json::Value {
        let pid = plan_id.map(|s| s.to_string()).or_else(|| self.journal.unfinished_plan_id());
        let Some(pid) = pid else {
            return serde_json::json!({"plan_id": null, "moved": 0, "already_moved": 0, "errors": 0, "pending_remaining": 0});
        };
        let rows = self.journal.pending_rows(Some(&pid)).unwrap_or_default();
        // Same-volume validation for the whole remainder BEFORE moving.
        for row in &rows {
            let sa = crate::volume::root_string(Path::new(&row.src_path)).to_lowercase();
            let da = crate::volume::root_string(Path::new(&row.dst_path)).to_lowercase();
            if sa != da {
                return serde_json::json!({
                    "plan_id": pid, "moved": 0, "already_moved": 0, "errors": 1,
                    "pending_remaining": rows.len(),
                    "error": format!("Cross-volume organize refused: {} -> {}", row.src_path, row.dst_path),
                });
            }
        }
        let (total, already_done) = self.journal.plan_stats(&pid);
        if let Some(c) = &control {
            c.total.store(total as usize, std::sync::atomic::Ordering::Relaxed);
            c.done.store(already_done as usize, std::sync::atomic::Ordering::Relaxed);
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
                if let Some(c) = &control { c.bump_done(); }
                continue;
            }
            if src.canonicalize().ok() == dst.canonicalize().ok() {
                let _ = self.journal.mark_moved(&pid, row.seq);
                already += 1;
                if let Some(c) = &control { c.bump_done(); }
                continue;
            }
            if let Some(parent) = dst.parent() {
                if let Err(_) = std::fs::create_dir_all(parent) {
                    errors += 1;
                if let Some(c) = &control { c.bump_done(); }
                    continue;
                }
            }
            match std::fs::rename(src, dst) {
                Ok(()) => {
                    let _ = self.journal.mark_moved(&pid, row.seq);
                    moved += 1;
                    let _ = total;
                }
                Err(_) => errors += 1,
            }
                if let Some(c) = &control { c.bump_done(); }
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

    #[allow(dead_code)]
    pub fn unfinished(&self) -> Option<serde_json::Value> {
        let pid = self.journal.unfinished_plan_id()?;
        let (total, moved) = self.journal.plan_stats(&pid);
        Some(serde_json::json!({"plan_id": pid, "total": total, "moved": moved, "pending": total - moved}))
    }
}
