//! Session clustering + RAW/JPEG association scoring (pure logic).

use crate::datetime;
use crate::scanner::extract_frame_number;

/// Cluster already-sorted indices by capture-time gap (minutes).
/// `order` must be sorted by (capture_time or max, sort_key).
pub fn cluster_sorted(
    order: &[usize],
    times: &[Option<String>],
    gap_minutes: i64,
) -> Vec<Vec<usize>> {
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    let mut prev: Option<i64> = None;
    for &idx in order {
        let cur = times[idx].as_deref().and_then(datetime::parse_dt);
        if let Some(cur_dt) = cur {
            let secs = cur_dt.to_epoch_seconds();
            match prev {
                Some(p) if secs - p <= gap_minutes * 60 => {
                    clusters.last_mut().unwrap().push(idx);
                }
                _ => clusters.push(vec![idx]),
            }
            prev = Some(secs);
        }
    }
    clusters
}

#[derive(Clone, Debug)]
pub struct AssocCand {
    pub photo_id: String,
    pub filename: String,
    pub capture_time: Option<String>,
    pub camera_model: Option<String>,
    pub frame_number: Option<i64>,
    pub classification: String,
    pub ext: String,
    pub paired_raw_photo_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Assoc {
    pub raw_photo_id: String,
    pub jpeg_photo_id: String,
    pub association_type: String,
    pub confidence: f32,
    pub reason: String,
}

fn is_raw(c: &AssocCand) -> bool {
    c.classification == "CAMERA_RAW"
        || crate::scanner::RAW_EXTS.contains(&c.ext.to_lowercase().as_str())
}

fn is_jpeg(c: &AssocCand) -> bool {
    matches!(
        c.classification.as_str(),
        "CAMERA_JPEG" | "DEVELOPED_PHOTO" | "SESSION_MEMBER"
    ) || [".jpg", ".jpeg", ".tif", ".tiff"].contains(&c.ext.to_lowercase().as_str())
}

fn stem(name: &str) -> String {
    std::path::Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

pub fn score_pair(raw: &AssocCand, jpg: &AssocCand) -> (f32, Vec<String>) {
    let mut conf = 0.0f32;
    let mut reasons = Vec::new();
    if !stem(&jpg.filename).is_empty() && stem(&jpg.filename) == stem(&raw.filename) {
        conf += 0.5;
        reasons.push("matching_stem".to_string());
    } else {
        let j_num = jpg
            .frame_number
            .or_else(|| extract_frame_number(&jpg.filename));
        let r_num = raw
            .frame_number
            .or_else(|| extract_frame_number(&raw.filename));
        if let (Some(j), Some(r)) = (j_num, r_num) {
            if j == r {
                conf += 0.4;
                reasons.push("matching_frame_number".to_string());
            }
        }
    }
    if let (Some(a), Some(b)) = (raw.capture_time.as_deref(), jpg.capture_time.as_deref()) {
        if let Some(d) = datetime::diff_minutes(a, b) {
            if d * 60.0 <= 2.0 {
                conf += 0.4;
                reasons.push(format!("dt_diff={:.1}s", d * 60.0));
            }
        }
    }
    let rm = raw.camera_model.clone().unwrap_or_default();
    let jm = jpg.camera_model.clone().unwrap_or_default();
    let compatible =
        rm.is_empty() || jm.is_empty() || rm == jm || rm.starts_with(&jm) || jm.starts_with(&rm);
    if compatible {
        conf += 0.1;
        reasons.push("compatible_camera".to_string());
    }
    ((conf * 1000.0).round() / 1000.0, reasons)
}

pub fn associate(cands: &mut [AssocCand], threshold: f32) -> Vec<Assoc> {
    let raw_idx: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| is_raw(c))
        .map(|(i, _)| i)
        .collect();
    let jpg_idx: Vec<usize> = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| is_jpeg(c))
        .map(|(i, _)| i)
        .collect();
    let mut out = Vec::new();
    for &ji in &jpg_idx {
        let mut scored: Vec<(f32, usize, Vec<String>)> = Vec::new();
        for &ri in &raw_idx {
            let (conf, reasons) = score_pair(&cands[ri].clone(), &cands[ji].clone());
            if conf >= threshold {
                scored.push((conf, ri, reasons));
            }
        }
        if scored.is_empty() {
            continue;
        }
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let top = scored[0].0;
        let ties = scored.iter().filter(|s| (s.0 - top).abs() < 1e-6).count();
        if ties > 1 {
            continue;
        }
        let (conf, ri, reasons) = &scored[0];
        let raw_pid = cands[*ri].photo_id.clone();
        cands[ji].paired_raw_photo_id = Some(raw_pid.clone());
        out.push(Assoc {
            raw_photo_id: raw_pid,
            jpeg_photo_id: cands[ji].photo_id.clone(),
            association_type: if cands[ji].classification == "DEVELOPED_PHOTO" {
                "AUTHOR_EDIT".into()
            } else {
                "RAW_JPEG_PAIR".into()
            },
            confidence: *conf,
            reason: reasons.join(", "),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(pid: &str, fname: &str, cls: &str) -> AssocCand {
        AssocCand {
            photo_id: pid.into(),
            filename: fname.into(),
            capture_time: Some("2026-01-15 10:00:00".into()),
            camera_model: Some("M1".into()),
            frame_number: Some(1),
            classification: cls.into(),
            ext: std::path::Path::new(fname)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                .unwrap_or_default(),
            paired_raw_photo_id: None,
        }
    }

    #[test]
    fn scoring_and_tie() {
        let raw = cand("PHO_R", "DSC0001.ARW", "CAMERA_RAW");
        let jpg = cand("PHO_J", "DSC0001.jpg", "CAMERA_JPEG");
        let (conf, _) = score_pair(&raw, &jpg);
        assert!((conf - 1.0).abs() < 1e-6);
        let mut v = vec![
            raw.clone(),
            cand("PHO_R2", "DSC0001.ARW", "CAMERA_RAW"),
            jpg,
        ];
        let a = associate(&mut v, 0.8);
        assert!(a.is_empty(), "tie must be skipped");
        let mut v2 = vec![raw, cand("PHO_J2", "DSC0001.jpg", "CAMERA_JPEG")];
        let a2 = associate(&mut v2, 0.8);
        assert_eq!(a2.len(), 1);
    }

    #[test]
    fn clustering_gap() {
        let times: Vec<Option<String>> = [
            "2026-01-15 10:00:00",
            "2026-01-15 11:29:00",
            "2026-01-15 13:00:00",
        ]
        .iter()
        .map(|s| Some(s.to_string()))
        .collect();
        let order = vec![0, 1, 2];
        let cl = cluster_sorted(&order, &times, 90);
        assert_eq!(cl.len(), 2);
    }
}
