//! Stage-1 conversion: selected files -> `<dir>/Img/<stem>.<ext>`, resumable
//! via the work journal, atomic tmp->verify->rename.
//!
//! Rust v1 scope: JPEG output profiles only; RAW is converted from its
//! embedded JPEG preview (TIFF JPEGInterchangeFormat). Full RAW development
//! (LibRaw parity) and JXL/AVIF encoding are explicit unsupported errors.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};

use crate::exif;
use crate::journal::WorkJournal;
use crate::scanner::RAW_EXTS;

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: String,
    pub ext: &'static str,
    pub quality: u8,
    pub long_edge: Option<u32>,
}

pub fn spec_for(profile_id: &str, quality: Option<u8>, long_edge: Option<u32>) -> Result<Profile, String> {
    let base = match profile_id {
        "UNIVERSAL" => Profile { id: "UNIVERSAL".into(), ext: "jpg", quality: 85, long_edge: Some(2560) },
        "QUALITY" => Profile { id: "QUALITY".into(), ext: "jpg", quality: 90, long_edge: Some(2560) },
        "BALANCED" | "COMPACT" => {
            return Err(format!(
                "profile {profile_id} (JXL) is not supported by the Rust v1 converter; use UNIVERSAL/QUALITY (JPEG)"
            ))
        }
        "ALTERNATIVE" => {
            return Err("profile ALTERNATIVE (AVIF) is not supported by the Rust v1 converter; use UNIVERSAL/QUALITY (JPEG)".into())
        }
        "INSTANT" => Profile { id: "INSTANT".into(), ext: "jpg", quality: 92, long_edge: None },
        other => return Err(format!("Unknown profile: {other}")),
    };
    Ok(Profile {
        quality: quality.unwrap_or(base.quality),
        long_edge: if long_edge.is_some() { long_edge } else { base.long_edge },
        ..base
    })
}

pub fn profile_sig(p: &Profile) -> String {
    format!("{}|q={}|le={:?}", p.id, p.quality, p.long_edge)
}

#[derive(Default, Debug)]
pub struct ConvertStats {
    pub converted: usize,
    pub skipped_done: usize,
    pub errors: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub error_messages: Vec<String>,
}

fn out_dir_for(src: &Path) -> PathBuf {
    src.parent().unwrap_or(Path::new(".")).join("Img")
}

fn correct_orientation(img: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

fn resize_long_edge(img: DynamicImage, long_edge: Option<u32>) -> DynamicImage {
    let Some(le) = long_edge else { return img };
    let (w, h) = img.dimensions();
    let cur = w.max(h);
    if cur <= le || cur == 0 {
        return img;
    }
    let scale = le as f64 / cur as f64;
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    img.resize(nw, nh, FilterType::Lanczos3)
}

fn decode_source(src: &Path, meta: &exif::Meta) -> Result<DynamicImage, String> {
    let ext = src
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let _ = meta;
    if RAW_EXTS.contains(&ext.as_str()) {
        let bytes = exif::extract_embedded_jpeg(src).ok_or_else(|| {
            "no embedded JPEG preview in RAW (Rust v1 has no RAW developer yet)".to_string()
        })?;
        return image::load_from_memory(&bytes).map_err(|e| e.to_string());
    }
    image::open(src).map_err(|e| e.to_string())
}

pub fn convert_files(
    source_root: &Path,
    files: &[PathBuf],
    profile: &Profile,
    journal: &WorkJournal,
    mut progress: Option<&mut dyn FnMut(usize, usize)>,
) -> ConvertStats {
    let source_root_owned = crate::scanner::strip_verbatim(
        &source_root.canonicalize().unwrap_or_else(|_| source_root.to_path_buf()),
    );
    let source_root: &Path = &source_root_owned;
    let t0 = Instant::now();
    let sig = profile_sig(profile);
    let mut stats = ConvertStats::default();
    let total = files.len();
    let mut done = 0usize;

    // Clean stale tmp files in target Img dirs.
    let mut out_dirs: Vec<PathBuf> = Vec::new();
    for f in files {
        let d = out_dir_for(f);
        if !out_dirs.contains(&d) {
            out_dirs.push(d);
        }
    }
    for d in &out_dirs {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') && name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    for src in files {
        let md = match std::fs::metadata(src) {
            Ok(m) => m,
            Err(e) => {
                stats.errors += 1;
                if stats.error_messages.len() < 20 {
                    stats.error_messages.push(format!("{}: {e}", src.display()));
                }
                done += 1;
                if let Some(p) = progress.as_deref_mut() {
                    p(done, total);
                }
                continue;
            }
        };
        let size = md.len();
        let mtime_ns = crate::scanner::mtime_ns_pub(src);
        let rel = src
            .strip_prefix(source_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| src.file_name().unwrap().to_string_lossy().to_string());
        let out_path = out_dir_for(src).join(format!("{}.{}", src.file_stem().unwrap().to_string_lossy(), profile.ext));
        if journal
            .is_conversion_done(&rel, size, mtime_ns, &sig)
            .unwrap_or(None)
            .is_some()
            && out_path.exists()
        {
            stats.skipped_done += 1;
            stats.bytes_in += size;
            if let Ok(m) = std::fs::metadata(&out_path) {
                stats.bytes_out += m.len();
            }
            done += 1;
            if let Some(p) = progress.as_deref_mut() {
                p(done, total);
            }
            continue;
        }

        let result = (|| -> Result<u64, String> {
            std::fs::create_dir_all(out_path.parent().unwrap()).map_err(|e| e.to_string())?;
            let meta = exif::extract_metadata(src);
            let img = decode_source(src, &meta)?;
            let img = correct_orientation(img, meta.orientation);
            let img = resize_long_edge(img, profile.long_edge);
            let uniq = format!(
                "{}{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let tmp = out_path.parent().unwrap().join(format!(
                ".{}.{}.tmp",
                src.file_stem().unwrap().to_string_lossy(),
                &uniq[uniq.len().saturating_sub(8)..]
            ));
            let f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let mut enc =
                image::codecs::jpeg::JpegEncoder::new_with_quality(f, profile.quality);
            let enc_res = {
                enc.encode_image(&img).map_err(|e| e.to_string())
            };
            if let Err(e) = enc_res {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            // Verify: full decode + non-empty (no content hashing).
            let verified = (|| -> Result<u64, String> {
                let m = std::fs::metadata(&tmp).map_err(|e| e.to_string())?;
                if m.len() == 0 {
                    return Err("empty output".into());
                }
                let bytes = std::fs::read(&tmp).map_err(|e| e.to_string())?;
                let v = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
                let _ = v.dimensions();
                Ok(m.len())
            })();
            match verified {
                Ok(out_size) => {
                    std::fs::rename(&tmp, &out_path).map_err(|e| e.to_string())?;
                    let out_rel = out_path
                        .strip_prefix(source_root)
                        .map(|r| r.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|_| out_path.to_string_lossy().replace('\\', "/"));
                    let _ = journal.mark_conversion_done(&rel, size, mtime_ns, &sig, &out_rel, None);
                    Ok(out_size)
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    Err(e)
                }
            }
        })();

        match result {
            Ok(out_size) => {
                stats.converted += 1;
                stats.bytes_in += size;
                stats.bytes_out += out_size;
            }
            Err(e) => {
                stats.errors += 1;
                if stats.error_messages.len() < 20 {
                    stats.error_messages.push(format!("{}: {e}", src.display()));
                }
            }
        }
        done += 1;
        if let Some(p) = progress.as_deref_mut() {
            p(done, total);
        }
        let _ = std::io::stdout().flush();
    }
    let _ = t0;
    stats
}
