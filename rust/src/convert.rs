//! Stage-1 conversion: selected files -> `<dir>/Img/<stem>.<ext>`, resumable
//! via the work journal, atomic tmp->verify->rename.
//!
//! Rust v1 scope: JPEG output profiles only; RAW is converted from its
//! embedded JPEG preview (TIFF JPEGInterchangeFormat). Full RAW development
//! (LibRaw parity) and JXL/AVIF encoding are explicit unsupported errors.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};

use crate::exif;
use crate::job::JobControl;
use crate::journal::WorkJournal;
use crate::scanner::RAW_EXTS;

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: String,
    pub ext: &'static str,
    pub quality: u8,
    pub long_edge: Option<u32>,
    pub note: &'static str,
}

pub fn spec_for(
    profile_id: &str,
    quality: Option<u8>,
    long_edge: Option<u32>,
) -> Result<Profile, String> {
    let base = match profile_id {
        "UNIVERSAL" => Profile { id: "UNIVERSAL".into(), ext: "jpg", quality: 85, long_edge: Some(2560), note: "" },
        "QUALITY" => Profile { id: "QUALITY".into(), ext: "jpg", quality: 90, long_edge: Some(2560), note: "" },
        // JXL encoder is not available in the Rust build: BALANCED/COMPACT
        // fall back to high-quality JPEG instead of failing the CLI default.
        "BALANCED" | "COMPACT" => Profile {
            id: profile_id.into(),
            ext: "jpg",
            quality: 90,
            long_edge: Some(2560),
            note: "JPEG fallback q90 (JXL encoder not available in Rust build)",
        },
        "ALTERNATIVE" => {
            return Err("profile ALTERNATIVE (AVIF) is not supported by the Rust v1 converter; use UNIVERSAL/QUALITY (JPEG)".into())
        }
        "INSTANT" => Profile { id: "INSTANT".into(), ext: "jpg", quality: 92, long_edge: None, note: "" },
        other => return Err(format!("Unknown profile: {other}")),
    };
    Ok(Profile {
        quality: quality.unwrap_or(base.quality),
        long_edge: if long_edge.is_some() {
            long_edge
        } else {
            base.long_edge
        },
        ..base
    })
}

pub fn profile_sig(p: &Profile) -> String {
    format!("{}|q={}|le={:?}", p.id, p.quality, p.long_edge)
}

/// Fast output verification (ROADMAP В1-1): SOI/EOI markers + non-empty.
/// The bytes were just produced by our own encoder in memory, so a full
/// decode only re-proves what the marker check already covers at O(1).
pub fn verify_jpeg_bytes(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 4 {
        return Err("output too small to be a JPEG".into());
    }
    if bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("missing SOI marker (FFD8)".into());
    }
    let n = bytes.len();
    if bytes[n - 2] != 0xFF || bytes[n - 1] != 0xD9 {
        return Err("missing EOI marker (FFD9): truncated output".into());
    }
    Ok(())
}

/// JPEG dimensions from the SOF segment header — no pixel decode (В1-1,
/// used by assemble where width/height must be recorded in the DB).
pub fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        // Find next marker prefix, skipping fill bytes.
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && bytes[j] == 0xFF {
            j += 1;
        }
        if j >= bytes.len() {
            return None;
        }
        let marker = bytes[j];
        i = j + 1;
        match marker {
            // Standalone markers (no length field): TEM, RST0-7, SOI, EOI.
            0x01 | 0xD0..=0xD9 => {
                if marker == 0xD9 {
                    return None; // EOI before any SOF
                }
                continue;
            }
            _ => {}
        }
        if i + 1 >= bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        );
        if is_sof {
            // payload: precision(1) height(2) width(2) ...
            if i + 7 > bytes.len() {
                return None;
            }
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

/// Per-stage timings collected during a conversion (ROADMAP В0-3 benchmark).
/// Atomic accumulators: workers add in parallel, the reader sums them.
#[derive(Default)]
pub struct ConvertTimings {
    /// Source decode + orientation + resize.
    pub decode_ns: AtomicU64,
    /// JPEG encode + EXIF injection.
    pub encode_ns: AtomicU64,
    /// Write of the temporary output file.
    pub write_ns: AtomicU64,
    /// Verification of the written file.
    pub verify_ns: AtomicU64,
    /// Rename into place + journal commit.
    pub journal_ns: AtomicU64,
}

#[derive(Default, Debug)]
pub struct ConvertStats {
    pub converted: usize,
    pub skipped_done: usize,
    pub errors: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub low_res_previews: usize,
    pub stopped: bool,
    pub external_decoder_used: bool,
    pub profile_note: String,
    pub error_messages: Vec<String>,
}

/// Optional external RAW decoder next to the executable (Task 3):
/// `dcraw_emu.exe` (LibRaw) preferred, then `darktable-cli.exe`.
pub fn find_external_decoder_in(dir: &Path) -> Option<PathBuf> {
    for name in ["dcraw_emu.exe", "darktable-cli.exe"] {
        let p = dir.join(name);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn find_external_decoder() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    find_external_decoder_in(dir)
}

fn no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
}

/// Monotonic counter for external-decoder temp files. The PID alone is not
/// unique across parallel workers, so two threads could stomp on each
/// other's TIFF/JPG (docs/AUDIT.md backlog P0-2).
static EXT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Numeric part of the current thread id (std::ThreadId renders as
/// "ThreadId(7)"). Used for readability only — EXT_TMP_SEQ guarantees
/// uniqueness.
fn thread_tag() -> String {
    let id = format!("{:?}", std::thread::current().id());
    let digits: String = id.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        "0".to_string()
    } else {
        digits
    }
}

/// Unique temp path for one external-decoder invocation.
fn external_tmp_path(prefix: &str, ext: &str) -> PathBuf {
    let seq = EXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "rawcon_{prefix}_{}_{}_{seq}.{ext}",
        std::process::id(),
        thread_tag()
    ))
}

/// Run an external decoder and read its output. The temp file is removed on
/// every exit path, including a failing decoder.
fn decode_with_external(src: &Path, exe: &Path) -> Option<DynamicImage> {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("dcraw") {
        // Develop to 8-bit TIFF (NOT -e, which only extracts the preview).
        let tmp = external_tmp_path("dcraw", "tif");
        let img = (|| {
            let mut cmd = std::process::Command::new(exe);
            no_window(&mut cmd);
            let out = cmd
                .args(["-w", "-o", "1", "-q", "3", "-T", "-Z"])
                .arg(tmp.to_string_lossy().to_string())
                .arg(src)
                .output()
                .ok()?;
            if out.status.success() || tmp.exists() {
                image::open(&tmp).ok()
            } else {
                None
            }
        })();
        let _ = std::fs::remove_file(&tmp);
        return img;
    }
    if name.contains("darktable") {
        let tmp = external_tmp_path("dt", "jpg");
        let img = (|| {
            let mut cmd = std::process::Command::new(exe);
            no_window(&mut cmd);
            let out = cmd.arg(src).arg(&tmp).output().ok()?;
            if out.status.success() || tmp.exists() {
                image::open(&tmp).ok()
            } else {
                None
            }
        })();
        let _ = std::fs::remove_file(&tmp);
        return img;
    }
    None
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

fn decode_source(
    src: &Path,
    meta: &exif::Meta,
    external: Option<&Path>,
) -> Result<DynamicImage, String> {
    let ext = src
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let _ = meta;
    if RAW_EXTS.contains(&ext.as_str()) {
        if let Some(exe) = external {
            if let Some(img) = decode_with_external(src, exe) {
                return Ok(img);
            }
            // fall through to embedded preview on external failure
        }
        let bytes = exif::extract_embedded_jpeg(src).ok_or_else(|| {
            "no embedded JPEG preview in RAW (Rust v1 has no RAW developer yet)".to_string()
        })?;
        return image::load_from_memory(&bytes).map_err(|e| e.to_string());
    }
    image::open(src).map_err(|e| e.to_string())
}

#[cfg(test)] // no-control convenience wrapper, used only by unit tests
pub fn convert_files(
    source_root: &Path,
    files: &[PathBuf],
    profile: &Profile,
    journal: &WorkJournal,
    progress: Option<&mut dyn FnMut(usize, usize)>,
) -> Result<ConvertStats, String> {
    convert_files_ctrl(
        source_root,
        files,
        profile,
        journal,
        progress,
        None,
        false,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn convert_files_ctrl(
    source_root: &Path,
    files: &[PathBuf],
    profile: &Profile,
    journal: &WorkJournal,
    progress: Option<&mut dyn FnMut(usize, usize)>,
    control: Option<JobControl>,
    use_external_decoder: bool,
    // Optional per-stage timing collector (benchmark runs).
    timings: Option<&ConvertTimings>,
    // В1-1: full-decode verification (diagnostic only; hot path is SOI/EOI).
    verify_deep: bool,
) -> Result<ConvertStats, String> {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};

    let external = if use_external_decoder {
        find_external_decoder()
    } else {
        None
    };
    let source_root_owned = crate::scanner::strip_verbatim(
        &source_root
            .canonicalize()
            .unwrap_or_else(|_| source_root.to_path_buf()),
    );
    let source_root: &Path = &source_root_owned;
    let t0 = Instant::now();
    let sig = profile_sig(profile);
    let mut stats = ConvertStats {
        external_decoder_used: external.is_some(),
        profile_note: profile.note.to_string(),
        ..Default::default()
    };
    let total = files.len();
    if let Some(c) = &control {
        c.total.store(total, Ordering::Relaxed);
        c.done.store(0, Ordering::Relaxed);
    }

    // Clean stale tmp files in target Img dirs.
    let mut out_dirs: Vec<PathBuf> = Vec::new();
    for f in files {
        let d = out_dir_for(f);
        if !out_dirs.contains(&d) {
            out_dirs.push(d);
        }
    }
    for d in &out_dirs {
        // В1-7: create output dirs once here; workers used to call
        // create_dir_all per file.
        let _ = std::fs::create_dir_all(d);
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') && name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    struct Task {
        src: PathBuf,
        rel: String,
        size: u64,
        mtime_ns: i128,
        out_path: PathBuf,
    }

    // Main-thread precompute: stat + journal skip check.
    let mut tasks: Vec<Task> = Vec::new();
    let mut done_pre = 0usize;
    for src in files {
        let md = match std::fs::metadata(src) {
            Ok(m) => m,
            Err(e) => {
                stats.errors += 1;
                if stats.error_messages.len() < 20 {
                    stats.error_messages.push(format!("{}: {e}", src.display()));
                }
                done_pre += 1;
                continue;
            }
        };
        let size = md.len();
        let mtime_ns = crate::scanner::mtime_ns_pub(src);
        let rel = src
            .strip_prefix(source_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| {
                src.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        let stem = src
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let out_path = out_dir_for(src).join(format!("{stem}.{}", profile.ext));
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
            done_pre += 1;
            continue;
        }
        tasks.push(Task {
            src: src.clone(),
            rel,
            size,
            mtime_ns,
            out_path,
        });
    }

    // Seed live Web-UI counters from the journal pre-check so a resumed job's
    // progress bar starts at done_pre instead of 0.
    if let Some(c) = &control {
        c.done.store(done_pre, Ordering::Relaxed);
        c.skipped.store(stats.skipped_done, Ordering::Relaxed);
        c.errors.store(stats.errors, Ordering::Relaxed);
        c.converted.store(0, Ordering::Relaxed);
        c.low_res.store(0, Ordering::Relaxed);
    }

    struct Counters {
        converted: AtomicUsize,
        errors: AtomicUsize,
        bytes_in: AtomicUsize,
        bytes_out: AtomicUsize,
        low_res: AtomicUsize,
        done: AtomicUsize,
        stopped: AtomicBool,
        messages: Mutex<Vec<String>>,
    }
    let counters = Arc::new(Counters {
        converted: AtomicUsize::new(0),
        errors: AtomicUsize::new(0),
        bytes_in: AtomicUsize::new(0),
        bytes_out: AtomicUsize::new(0),
        low_res: AtomicUsize::new(0),
        done: AtomicUsize::new(done_pre),
        stopped: AtomicBool::new(false),
        messages: Mutex::new(stats.error_messages.clone()),
    });
    // В1-2: dedicated journal writer thread. Workers send ConversionMarks
    // over a channel (no global lock held across SQL); the writer flushes
    // in batches of 64 or every 250 ms — including while workers are
    // paused — and once more when all senders drop (job end/stop), so a
    // stopped job never loses marks for files already renamed into place.
    let (journal_tx, journal_rx) =
        std::sync::mpsc::sync_channel::<crate::journal::ConversionMark>(4096);
    let writer_journal = journal
        .reopen()
        .map_err(|e| format!("cannot reopen work journal for parallel conversion: {e}"))?;
    let journal_writer = std::thread::spawn(move || {
        use std::sync::mpsc::RecvTimeoutError;
        let mut buf: Vec<crate::journal::ConversionMark> = Vec::new();
        let flush = |buf: &mut Vec<crate::journal::ConversionMark>| {
            if !buf.is_empty() {
                let _ = writer_journal.mark_conversions_done(buf);
                buf.clear();
            }
        };
        loop {
            match journal_rx.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(mark) => {
                    buf.push(mark);
                    if buf.len() >= 64 {
                        flush(&mut buf);
                    }
                }
                Err(RecvTimeoutError::Timeout) => flush(&mut buf),
                Err(RecvTimeoutError::Disconnected) => {
                    flush(&mut buf);
                    break;
                }
            }
        }
    });
    let next_idx = Arc::new(AtomicUsize::new(0));
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);

    std::thread::scope(|scope| {
        for _wid in 0..workers {
            let counters = counters.clone();
            let journal_tx = journal_tx.clone();
            let next_idx = next_idx.clone();
            let control = control.clone();
            let external = external.clone();
            let sig_ref = &sig;
            let tasks_ref = &tasks;
            scope.spawn(move || loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= tasks_ref.len() {
                    break;
                }
                if let Some(c) = &control {
                    if c.is_stopped() {
                        counters.stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                    c.wait_if_paused();
                    if c.is_stopped() {
                        counters.stopped.store(true, Ordering::Relaxed);
                        break;
                    }
                    c.set_current(&tasks_ref[idx].src.to_string_lossy());
                }
                let task = &tasks_ref[idx];
                let result = (|| -> Result<(u64, bool), String> {
                    let t_stage = Instant::now();
                    let meta = exif::extract_metadata(&task.src);
                    let decoded = decode_source(&task.src, &meta, external.as_deref())?;
                    let (dw, dh) = decoded.dimensions();
                    let src_ext = task
                        .src
                        .extension()
                        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                        .unwrap_or_default();
                    let low_res = RAW_EXTS.contains(&src_ext.as_str()) && dw.max(dh) < 2000;
                    let img = correct_orientation(decoded, meta.orientation);
                    let img = resize_long_edge(img, profile.long_edge);
                    let t_decoded = t_stage.elapsed();
                    let uniq = format!(
                        "{}{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0)
                    );
                    let stem = task
                        .src
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let tmp = task.out_path.parent().unwrap().join(format!(
                        ".{}.{}.tmp",
                        stem,
                        &uniq[uniq.len().saturating_sub(8)..]
                    ));
                    let mut cursor = Cursor::new(Vec::<u8>::new());
                    {
                        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(
                            &mut cursor,
                            profile.quality,
                        );
                        if let Err(e) = enc.encode_image(&img) {
                            return Err(e.to_string());
                        }
                    }
                    let jpeg_bytes = exif::inject_into_jpeg(cursor.into_inner(), &meta);
                    let t_encoded = t_stage.elapsed();
                    if let Err(e) = std::fs::write(&tmp, &jpeg_bytes) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e.to_string());
                    }
                    let t_written = t_stage.elapsed();
                    // В1-1 fast verification (owner amendment): SOI/EOI
                    // markers on the in-memory buffer, then confirm the
                    // on-disk .tmp length matches before rename — this
                    // catches a short write (e.g. disk-full) that the
                    // marker check alone would miss. Deep mode additionally
                    // full-decodes (diagnostics only, off by default).
                    let verified = (|| -> Result<u64, String> {
                        verify_jpeg_bytes(&jpeg_bytes)?;
                        let on_disk = std::fs::metadata(&tmp).map_err(|e| e.to_string())?.len();
                        if on_disk != jpeg_bytes.len() as u64 {
                            return Err(format!(
                                "short write: .tmp has {on_disk} of {} bytes",
                                jpeg_bytes.len()
                            ));
                        }
                        if verify_deep {
                            let v =
                                image::load_from_memory(&jpeg_bytes).map_err(|e| e.to_string())?;
                            let _ = v.dimensions();
                        }
                        Ok(on_disk)
                    })();
                    let t_verified = t_stage.elapsed();
                    let out = match verified {
                        Ok(out_size) => {
                            std::fs::rename(&tmp, &task.out_path).map_err(|e| e.to_string())?;
                            let out_rel = task
                                .out_path
                                .strip_prefix(source_root)
                                .map(|r| r.to_string_lossy().replace('\\', "/"))
                                .unwrap_or_else(|_| {
                                    task.out_path.to_string_lossy().replace('\\', "/")
                                });
                            let _ = journal_tx.send(crate::journal::ConversionMark {
                                relative_path: task.rel.clone(),
                                size: task.size,
                                mtime_ns: task.mtime_ns,
                                profile_id: sig_ref.clone(),
                                output_rel_path: out_rel,
                            });
                            Ok((out_size, low_res))
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            Err(e)
                        }
                    };
                    if let Some(tm) = timings {
                        let t_end = t_stage.elapsed();
                        tm.decode_ns
                            .fetch_add(t_decoded.as_nanos() as u64, Ordering::Relaxed);
                        tm.encode_ns.fetch_add(
                            (t_encoded - t_decoded).as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                        tm.write_ns.fetch_add(
                            (t_written - t_encoded).as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                        tm.verify_ns.fetch_add(
                            (t_verified - t_written).as_nanos() as u64,
                            Ordering::Relaxed,
                        );
                        tm.journal_ns
                            .fetch_add((t_end - t_verified).as_nanos() as u64, Ordering::Relaxed);
                    }
                    out
                })();
                match result {
                    Ok((out_size, low_res)) => {
                        counters.converted.fetch_add(1, Ordering::Relaxed);
                        counters
                            .bytes_in
                            .fetch_add(task.size as usize, Ordering::Relaxed);
                        counters
                            .bytes_out
                            .fetch_add(out_size as usize, Ordering::Relaxed);
                        if low_res {
                            counters.low_res.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(c) = &control {
                            c.converted.fetch_add(1, Ordering::Relaxed);
                            if low_res {
                                c.low_res.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(e) => {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                        if let Some(c) = &control {
                            c.errors.fetch_add(1, Ordering::Relaxed);
                        }
                        let mut msgs = counters.messages.lock().unwrap();
                        if msgs.len() < 20 {
                            msgs.push(format!("{}: {e}", task.src.display()));
                        }
                    }
                }
                counters.done.fetch_add(1, Ordering::Relaxed);
                if let Some(c) = &control {
                    c.bump_done();
                }
            });
        }
    });

    // В1-2: all workers finished — drop the last sender and wait for the
    // writer's final flush so every converted file is marked in the journal.
    drop(journal_tx);
    let _ = journal_writer.join();

    stats.converted = counters.converted.load(Ordering::Relaxed);
    stats.errors += counters.errors.load(Ordering::Relaxed);
    stats.bytes_in += counters.bytes_in.load(Ordering::Relaxed) as u64;
    stats.bytes_out += counters.bytes_out.load(Ordering::Relaxed) as u64;
    stats.low_res_previews = counters.low_res.load(Ordering::Relaxed);
    stats.stopped = counters.stopped.load(Ordering::Relaxed)
        || control.as_ref().map(|c| c.is_stopped()).unwrap_or(false);
    stats.error_messages = counters.messages.lock().unwrap().clone();
    let _ = t0;
    if let Some(p) = progress {
        p(total, total);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rawcon-convert-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn jpeg_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([((x * 7) % 256) as u8, ((y * 11) % 256) as u8, 128])
        });
        let mut cur = Cursor::new(Vec::new());
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cur, 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img))
            .unwrap();
        cur.into_inner()
    }

    fn fake_arw_with_preview(dir: &Path, jpeg: &[u8]) -> PathBuf {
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
        let p = dir.join("DSC0001.ARW");
        std::fs::write(&p, b).unwrap();
        p
    }

    #[test]
    fn orientation_rotation_dims() {
        let img = DynamicImage::new_rgb8(4, 2);
        let rotated = correct_orientation(img, 6);
        assert_eq!(rotated.dimensions(), (2, 4));
        let img = DynamicImage::new_rgb8(4, 2);
        assert_eq!(correct_orientation(img, 1).dimensions(), (4, 2));
    }

    #[test]
    fn convert_writes_exif_and_counts_low_res_preview() {
        let root = temp_root("exif");
        let srcdir = root.join("a");
        std::fs::create_dir_all(&srcdir).unwrap();
        // Source JPG with EXIF via our injector (orientation 6 in source meta
        // is written as 1 by the builder; pixel rotation is unit-tested above).
        let meta = crate::exif::Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some("2026-01-15 10:00:00".into()),
            iso: Some(400),
            exposure_time: Some("1/125".into()),
            f_number: Some(2.8),
            lens: Some("RF 24-105".into()),
            orientation: 6,
            ..Default::default()
        };
        let src_jpg = srcdir.join("IMG001.jpg");
        std::fs::write(
            &src_jpg,
            crate::exif::inject_into_jpeg(jpeg_bytes(64, 32), &meta),
        )
        .unwrap();
        let arw = fake_arw_with_preview(&srcdir, &jpeg_bytes(16, 12));

        let journal = WorkJournal::open(&root.join(".photon_work.sqlite")).unwrap();
        let spec = spec_for("UNIVERSAL", None, None).unwrap();
        let stats =
            convert_files(&root, &[arw, src_jpg.clone()], &spec, &journal, None).expect("convert");
        assert_eq!(stats.converted, 2, "{stats:?}");
        assert_eq!(stats.low_res_previews, 1, "{stats:?}");

        let out_jpg = srcdir.join("Img").join("IMG001.jpg");
        let out_bytes = std::fs::read(&out_jpg).unwrap();
        let parsed = crate::exif::parse_metadata_bytes(&out_bytes).expect("output EXIF");
        assert_eq!(parsed.make.as_deref(), Some("Canon"));
        assert_eq!(parsed.model.as_deref(), Some("EOS R5"));
        assert_eq!(parsed.capture_time.as_deref(), Some("2026-01-15 10:00:00"));
        assert_eq!(parsed.orientation, 1);

        // В1-2: with <64 files the writer flushes on job end — both files
        // must be marked DONE in the journal after convert_files returns
        // (this is what makes a resumed run skip them).
        let sig = profile_sig(&spec);
        for rel in ["a/DSC0001.ARW", "a/IMG001.jpg"] {
            let p = root.join(rel);
            let md = std::fs::metadata(&p).unwrap();
            let mtime_ns = crate::scanner::mtime_ns_pub(&p);
            assert!(
                journal
                    .is_conversion_done(rel, md.len(), mtime_ns, &sig)
                    .unwrap()
                    .is_some(),
                "{rel} must be journal-marked after conversion"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_decoder_discovery() {
        let dir = temp_root("extdec");
        assert!(find_external_decoder_in(&dir).is_none());
        let f = dir.join("dcraw_emu.exe");
        std::fs::File::create(&f).unwrap().write_all(b"MZ").unwrap();
        assert_eq!(find_external_decoder_in(&dir), Some(f));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// В1-1: fast verification rejects truncated/empty/non-JPEG buffers and
    /// the SOF parser reads dimensions without decoding pixels.
    #[test]
    fn fast_jpeg_verify_and_dimensions() {
        let good = jpeg_bytes(64, 32);
        assert!(verify_jpeg_bytes(&good).is_ok());
        assert_eq!(jpeg_dimensions(&good), Some((64, 32)));
        // Truncated (EOI cut off) must be rejected.
        let mut trunc = good.clone();
        trunc.truncate(trunc.len() - 2);
        assert!(verify_jpeg_bytes(&trunc).is_err());
        // Head-cut / garbage / empty likewise.
        assert!(verify_jpeg_bytes(&good[2..]).is_err());
        assert!(verify_jpeg_bytes(b"not a jpeg at all").is_err());
        assert!(verify_jpeg_bytes(&[]).is_err());
        assert_eq!(jpeg_dimensions(b"not a jpeg"), None);
    }

    /// P0-2: parallel external decodes must not share a temp file. The old
    /// implementation keyed the name on the PID only, so up to 8 workers
    /// overwrote each other's TIFF/JPG.
    #[test]
    fn external_decoder_tmp_paths_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let p = external_tmp_path("dcraw", "tif");
            assert!(seen.insert(p.clone()), "duplicate tmp path: {p:?}");
        }

        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(|| external_tmp_path("dt", "jpg")))
            .collect();
        let paths: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let unique: std::collections::HashSet<&PathBuf> = paths.iter().collect();
        assert_eq!(
            unique.len(),
            paths.len(),
            "parallel decoders must not share a tmp path"
        );
        assert!(paths.iter().all(|p| p.to_string_lossy().ends_with(".jpg")));
    }
}
