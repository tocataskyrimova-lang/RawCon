//! Measurement harness (ROADMAP В0-3).
//!
//! Every optimisation in `docs/ROADMAP.md` must carry a before/after number
//! produced by this tool, otherwise it is a guess. Three subcommands:
//!
//! * `bench scan`    — per-phase breakdown of the two-phase light scan.
//! * `bench convert` — per-stage breakdown of the conversion pipeline.
//! * `bench gen`     — deterministic synthetic photo library to measure on.
//!
//! Output is always a single JSON object on stdout, like every other RawCon
//! command (CLI contract: one JSON object per invocation).

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::convert::{spec_for, ConvertTimings};
use crate::exif;
use crate::journal::WorkJournal;
use crate::scanner::{scan_light_with, ScanOptions, ScanTimings};

fn ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

/// Timed two-phase scan of a directory.
pub fn bench_scan(
    source: &Path,
    gap_minutes: i64,
    scan_threads: Option<usize>,
) -> serde_json::Value {
    let root = crate::scanner::strip_verbatim(
        &source
            .canonicalize()
            .unwrap_or_else(|_| source.to_path_buf()),
    );
    let timings = ScanTimings::default();
    let t0 = Instant::now();
    let scan = scan_light_with(
        &root,
        gap_minutes,
        ScanOptions {
            include_organized_img: false,
            control: None,
            on_tree_ready: None,
            timings: Some(&timings),
            scan_threads,
            inventory_threads: None,
            use_index: true,
            force_rescan: false,
        },
    );
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let scan = match scan {
        Ok(s) => s,
        Err(e) => return serde_json::json!({"error": e.to_string()}),
    };
    // ScanTimings fields already store whole milliseconds.
    let exif_ms = timings.exif_ms.get() as f64;
    let accepted = timings.accepted.get();
    serde_json::json!({
        "bench": "scan",
        "source": root.to_string_lossy(),
        "wall_ms": wall_ms,
        "inventory_ms": timings.inventory_ms.get() as f64,
        "tree_ms": timings.tree_ms.get() as f64,
        "exif_ms": exif_ms,
        "aggregate_ms": timings.aggregate_ms.get() as f64,
        "dirs": timings.dirs.get(),
        "candidates": timings.candidates.get(),
        "accepted": accepted,
        "rejected_jpgs": scan.rejected_jpgs,
        "exif_files_per_sec": if exif_ms > 0.0 { accepted as f64 / (exif_ms / 1000.0) } else { 0.0 },
        "cameras": scan.cameras.len(),
        "drive_type": timings.drive_type.get(),
        "inventory_threads": timings.inventory_threads.get(),
        "exif_threads": timings.exif_threads.get(),
        "exif_fallback_1mb": crate::exif::exif_1mb_fallback_count(),
    })
}

/// Timed conversion of every RAW under a directory.
pub fn bench_convert(
    source: &Path,
    profile_id: &str,
    quality: Option<u8>,
    long_edge: Option<u32>,
    verify_deep: bool,
) -> serde_json::Value {
    let root = crate::scanner::strip_verbatim(
        &source
            .canonicalize()
            .unwrap_or_else(|_| source.to_path_buf()),
    );
    let spec = match spec_for(profile_id, quality, long_edge) {
        Ok(s) => s,
        Err(e) => return serde_json::json!({"error": e}),
    };
    let scan = match crate::scanner::scan_light(&root, 90) {
        Ok(s) => s,
        Err(e) => return serde_json::json!({"error": e.to_string()}),
    };
    let files: Vec<PathBuf> = scan
        .files
        .iter()
        .filter(|f| f.kind == crate::scanner::Kind::Raw)
        .map(|f| f.path.clone())
        .collect();
    let journal = match WorkJournal::open(&crate::journal::work_journal_path(&root)) {
        Ok(j) => j,
        Err(e) => return serde_json::json!({"error": e.to_string()}),
    };
    let timings = ConvertTimings::default();
    let t0 = Instant::now();
    let stats = crate::convert::convert_files_ctrl(
        &root,
        &files,
        &spec,
        &journal,
        None,
        None,
        false,
        Some(&timings),
        verify_deep,
    );
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stats = match stats {
        Ok(s) => s,
        Err(e) => return serde_json::json!({"error": e}),
    };
    serde_json::json!({
        "bench": "convert",
        "source": root.to_string_lossy(),
        "profile": spec.id,
        "files": files.len(),
        "converted": stats.converted,
        "errors": stats.errors,
        "wall_ms": wall_ms,
        "decode_ms": ms(timings.decode_ns.load(std::sync::atomic::Ordering::Relaxed)),
        "encode_ms": ms(timings.encode_ns.load(std::sync::atomic::Ordering::Relaxed)),
        "write_ms": ms(timings.write_ns.load(std::sync::atomic::Ordering::Relaxed)),
        "verify_ms": ms(timings.verify_ns.load(std::sync::atomic::Ordering::Relaxed)),
        "verify_deep": verify_deep,
        "journal_ms": ms(timings.journal_ns.load(std::sync::atomic::Ordering::Relaxed)),
        "files_per_sec": if wall_ms > 0.0 {
            stats.converted as f64 / (wall_ms / 1000.0)
        } else {
            0.0
        },
    })
}

/// Build a TIFF file that carries an embedded JPEG preview (a stand-in for a
/// RAW file). Layout matches what the EXIF reader expects:
/// little-endian TIFF, IFD0 with JPEGInterchangeFormat/Length entries.
fn raw_with_preview(jpeg: &[u8]) -> Vec<u8> {
    let mut b: Vec<u8> = Vec::new();
    b.extend_from_slice(b"II");
    b.extend_from_slice(&42u16.to_le_bytes());
    b.extend_from_slice(&8u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    let off = (8 + 2 + 24 + 4) as u32;
    for (tag, val) in [(0x0201u16, off), (0x0202u16, jpeg.len() as u32)] {
        b.extend_from_slice(&tag.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&val.to_le_bytes());
    }
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(jpeg);
    b
}

/// Deterministic synthetic library: same arguments always produce the same
/// bytes, so a benchmark run is comparable across machines and commits.
pub fn bench_gen(out: &Path, files: usize, dirs: usize) -> serde_json::Value {
    let dirs = dirs.max(1);
    let mut seed: u64 = 0x243F_6A88_85A3_08D3;
    let mut rnd = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };

    // One shared JPEG payload keeps generation fast: the encoder runs once,
    // only the file writes are repeated.
    let img = image::RgbImage::from_fn(480, 320, |x, y| {
        let h = (x.wrapping_mul(374761393) ^ y.wrapping_mul(668265263)) ^ rnd();
        image::Rgb([
            ((h >> 16) & 0xFF) as u8,
            ((h >> 8) & 0xFF) as u8,
            (h & 0xFF) as u8,
        ])
    });
    let mut cur = Cursor::new(Vec::new());
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 85);
        if let Err(e) = enc.encode_image(&image::DynamicImage::ImageRgb8(img)) {
            return serde_json::json!({"error": e.to_string()});
        }
    }
    let jpeg = cur.into_inner();
    let raw_payload = raw_with_preview(&jpeg);

    // Ten capture buckets so the scan produces a realistic camera/shoot split.
    let metas: Vec<exif::Meta> = (0..10)
        .map(|i| exif::Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some(format!("2026-01-{:02} 1{}:00:00", (i % 28) + 1, i % 10)),
            iso: Some(100 * (i + 1)),
            exposure_time: Some(format!("1/{}", 60 + i)),
            f_number: Some(2.8),
            lens: Some("RF 24-105".into()),
            ..Default::default()
        })
        .collect();

    if let Err(e) = std::fs::create_dir_all(out) {
        return serde_json::json!({"error": e.to_string()});
    }
    let mut raws = 0usize;
    let mut jpgs = 0usize;
    for i in 0..files {
        let top = out.join(format!("d{:04}", i % dirs));
        let leaf = top.join(format!("s{:02}", (i / dirs) % 8));
        if let Err(e) = std::fs::create_dir_all(&leaf) {
            return serde_json::json!({"error": e.to_string()});
        }
        if i % 2 == 0 {
            let p = leaf.join(format!("DSC{:06}.ARW", i));
            if let Err(e) = std::fs::write(&p, &raw_payload) {
                return serde_json::json!({"error": e.to_string()});
            }
            raws += 1;
        } else {
            let p = leaf.join(format!("DSC{:06}.jpg", i));
            let bytes = exif::inject_into_jpeg(jpeg.clone(), &metas[(i / 2) % metas.len()]);
            if let Err(e) = std::fs::write(&p, &bytes) {
                return serde_json::json!({"error": e.to_string()});
            }
            jpgs += 1;
        }
    }
    serde_json::json!({
        "bench": "gen",
        "out": out.to_string_lossy(),
        "files": files,
        "dirs": dirs,
        "raws": raws,
        "jpgs": jpgs,
        "bytes_per_file": jpeg.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gen_creates_deterministic_library() {
        let root = std::env::temp_dir().join(format!("rawcon-bench-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let a = root.join("a");
        let b = root.join("b");
        let ra = bench_gen(&a, 12, 3);
        let rb = bench_gen(&b, 12, 3);
        assert_eq!(ra["files"], rb["files"]);
        assert_eq!(ra["raws"], 6, "{ra}");
        assert_eq!(ra["jpgs"], 6, "{ra}");
        let mut names: Vec<String> = Vec::new();
        for dir in ["d0000", "d0001", "d0002"] {
            for sub in ["s00", "s01", "s02", "s03", "s04", "s05", "s06", "s07"] {
                let p = a.join(dir).join(sub);
                if let Ok(rd) = std::fs::read_dir(&p) {
                    for e in rd.flatten() {
                        names.push(e.file_name().to_string_lossy().to_string());
                    }
                }
            }
        }
        names.sort();
        assert_eq!(names.len(), 12, "{names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bench_scan_reports_phases() {
        let root = std::env::temp_dir().join(format!("rawcon-bench-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let gen = bench_gen(&root, 6, 2);
        assert!(gen.get("error").is_none(), "{gen}");
        let v = bench_scan(&root, 90, None);
        assert!(v.get("error").is_none(), "{v}");
        assert!(v["candidates"].as_u64().unwrap() >= 6, "{v}");
        assert!(v["exif_ms"].as_f64().unwrap() >= 0.0, "{v}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
