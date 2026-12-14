#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! RawCon native binary (no Python).
//!
//! No arguments (double-click) or `--ui`: embedded local Web UI on
//! 127.0.0.1 with a single-instance mutex. Subcommands (drives, scan,
//! convert, organize, organize-resume, assemble) keep the CLI contract:
//! a single JSON object on stdout.

mod assemble;
mod bench;
mod convert;
mod datetime;
mod exif;
mod identity;
mod job;
mod journal;
mod organize;
mod scanner;
mod sessions;
mod volume;
mod web;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Parser, Subcommand};

/// Build stamp: package version + source revision (see build.rs).
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("RAWCON_COMMIT"));

#[derive(Parser)]
#[command(name = "rawcon", version = VERSION, about = "RawCon — трёхстадийный конвейер фотоархива (native, no Python)")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Launch the embedded Web UI (default when no subcommand is given)
    #[arg(long)]
    ui: bool,
    /// Web UI port (0 = free ephemeral port)
    #[arg(long)]
    port: Option<u16>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List connected volumes (Stage-1 disk picker data)
    Drives,
    /// Stage-1 light scan (no hashing)
    Scan {
        #[arg(long)]
        source: PathBuf,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        /// Phase-2 EXIF pool size (default: auto by media type, В1-5)
        #[arg(long)]
        scan_threads: Option<usize>,
    },
    /// Stage-1 selective conversion of RAW into Img/
    Convert {
        #[arg(long)]
        source: PathBuf,
        /// Relative directory to convert (repeatable; default: all)
        #[arg(long = "dir")]
        dirs: Vec<String>,
        #[arg(long, default_value = "UNIVERSAL")]
        profile: String,
        #[arg(long)]
        quality: Option<u8>,
        #[arg(long)]
        long_edge: Option<u32>,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        /// Prefer an external RAW decoder next to the exe (dcraw_emu/darktable-cli)
        #[arg(long, default_value_t = false)]
        use_external_decoder: bool,
        /// Full-decode every output for verification (slow; default is the
        /// SOI/EOI marker + on-disk length check, ROADMAP В1-1)
        #[arg(long, default_value_t = false)]
        verify_deep: bool,
    },
    /// Stage-2: build + execute the organize move plan
    Organize {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        target: Option<PathBuf>,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        #[arg(long)]
        plan_only: bool,
        /// Disable duplicate protection (quick content fingerprint match)
        #[arg(long, default_value_t = false)]
        no_dedup: bool,
        /// After a verified cross-volume copy, also delete the source file
        /// (default: copies keep the source in place)
        #[arg(long, default_value_t = false)]
        move_cross_volume: bool,
    },
    /// Stage-2: replay pending rows of the unfinished plan
    OrganizeResume {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        target: Option<PathBuf>,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        /// After a verified cross-volume copy, also delete the source file
        #[arg(long, default_value_t = false)]
        move_cross_volume: bool,
    },
    /// Benchmark harness: per-phase timings and a synthetic library generator
    Bench {
        #[command(subcommand)]
        cmd: BenchCmd,
    },
    /// Stage-3: assemble/update the portable RawCon node
    Assemble {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        target: PathBuf,
        #[arg(long, default_value = "UNIVERSAL")]
        profile: String,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        #[arg(long, default_value_t = false)]
        convert_missing: bool,
        /// Also copy rawcon.exe next to the assembled node
        #[arg(long, default_value_t = false)]
        deploy: bool,
        /// Disable duplicate protection (same frame at a second location
        /// gets its own photo instead of sharing the existing one)
        #[arg(long, default_value_t = false)]
        no_dedup: bool,
    },
}

/// Subcommands of `rawcon.exe bench`.
#[derive(Subcommand)]
enum BenchCmd {
    /// Timed two-phase scan of a directory (per-phase breakdown)
    Scan {
        #[arg(long)]
        source: PathBuf,
        #[arg(long, default_value_t = 90)]
        gap_minutes: i64,
        /// Output a JSON object (the default; accepted for scripting parity)
        #[arg(long)]
        json: bool,
        /// Phase-2 EXIF pool size override (default: auto by media type)
        #[arg(long)]
        scan_threads: Option<usize>,
    },
    /// Timed conversion of every RAW under a directory (per-stage breakdown)
    Convert {
        #[arg(long)]
        source: PathBuf,
        #[arg(long, default_value = "UNIVERSAL")]
        profile: String,
        #[arg(long)]
        quality: Option<u8>,
        #[arg(long)]
        long_edge: Option<u32>,
        /// Output a JSON object (the default; accepted for scripting parity)
        #[arg(long)]
        json: bool,
        /// Full-decode verification instead of the SOI/EOI fast check
        #[arg(long, default_value_t = false)]
        verify_deep: bool,
    },
    /// Generate a deterministic synthetic photo library to measure on
    Gen {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 500)]
        files: usize,
        #[arg(long, default_value_t = 20)]
        dirs: usize,
    },
}

fn print_json(v: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    );
}

fn under_dirs(rel: &str, dirs: &[String]) -> bool {
    if dirs.is_empty() {
        return true;
    }
    dirs.iter().any(|d| {
        let d = d.trim_end_matches('/');
        d == "." || rel == d || rel.starts_with(&format!("{d}/"))
    })
}

fn main() {
    // Release builds are WINDOWS-subsystem (no console on double-click).
    // When launched from a terminal with CLI args, attach to the parent
    // console so JSON stdout/stderr work as usual.
    #[cfg(windows)]
    if std::env::args().len() > 1 {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(0xFFFF_FFFF);
        }
    }
    let cli = Cli::parse();
    let port = cli.port.unwrap_or(0);
    let code = if cli.ui {
        run_ui(port)
    } else {
        match cli.cmd {
            Some(cmd) => run(cmd),
            None => run_ui(port),
        }
    };
    std::process::exit(code);
}

fn lock_file_path() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_default();
    exe_dir.join(".rawcon.lock")
}

/// Named-mutex single instance. Returns false when another instance runs.
fn acquire_single_instance() -> bool {
    #[cfg(windows)]
    unsafe {
        use std::sync::OnceLock;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        static HANDLE: OnceLock<usize> = OnceLock::new();
        let name: Vec<u16> = "Global\\RawCon_WebUI_Lock"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() {
            return false;
        }
        if GetLastError() == 183 {
            // ERROR_ALREADY_EXISTS
            let _ = CloseHandle(h);
            return false;
        }
        HANDLE.get_or_init(|| h as usize);
        true
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// В1-9: swap in a staged `rawcon.new.exe` (written when the node binary
/// was locked at deploy time). Best effort: any failure leaves the
/// current binary untouched. The renamed-out old image cannot be deleted
/// while running, so it is cleaned up here on the next start.
fn apply_pending_update() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let exe = scanner::strip_verbatim(&exe);
    let pending = assemble::pending_exe_path(&exe);
    if !pending.exists() {
        return;
    }
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "rawcon".into());
    let ext = exe
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let old = exe.with_file_name(if ext.is_empty() {
        format!("{stem}.old")
    } else {
        format!("{stem}.old.{ext}")
    });
    let _ = std::fs::remove_file(&old); // stale image from a previous swap
    if std::fs::rename(&exe, &old).is_err() {
        return;
    }
    if std::fs::rename(&pending, &exe).is_err() {
        let _ = std::fs::rename(&old, &exe); // restore
    }
}

fn run_ui(port: u16) -> i32 {
    apply_pending_update();
    if !acquire_single_instance() {
        // Second launch: open the already-running instance and exit.
        if let Ok(txt) = std::fs::read_to_string(lock_file_path()) {
            if let Ok(p) = txt.trim().parse::<u16>() {
                web::open_browser(&format!("http://127.0.0.1:{p}/"));
                return 0;
            }
        }
        eprintln!("RawCon Web UI is already running");
        return 2;
    }
    let (listener, actual_port) = match web::bind(port) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("failed to bind Web UI server: {e}");
            return 1;
        }
    };
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_default();
    let _ = std::fs::write(lock_file_path(), actual_port.to_string());
    let state = Arc::new(web::AppState::new(exe_dir));
    web::open_browser(&format!("http://127.0.0.1:{actual_port}/"));
    let shutdown = Arc::new(AtomicBool::new(false));
    web::serve_listener(listener, state, shutdown);
    let _ = std::fs::remove_file(lock_file_path());
    0
}

fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Drives => {
            let vols: Vec<serde_json::Value> = volume::list_connected_volumes()
                .iter()
                .map(|v| {
                    serde_json::json!({
                        "volume_id": v.volume_id,
                        "mount_point": v.mount_point,
                        "label": v.label,
                        "filesystem": v.filesystem,
                        "volume_guid": v.volume_guid,
                        "volume_serial": v.volume_serial,
                        "capacity_bytes": v.capacity_bytes,
                        "free_bytes": v.free_bytes,
                        "drive_type": volume::drive_type_for_path(PathBuf::from(&v.mount_point).as_path()),
                        "status": v.status,
                    })
                })
                .collect();
            print_json(&serde_json::json!({"volumes": vols}));
            0
        }
        Cmd::Scan {
            source,
            gap_minutes,
            scan_threads,
        } => {
            let root = source.canonicalize().unwrap_or(source.clone());
            match scanner::scan_light_with(
                &root,
                gap_minutes,
                scanner::ScanOptions {
                    scan_threads,
                    ..Default::default()
                },
            ) {
                Ok(r) => {
                    print_json(&serde_json::json!({
                        "source": r.source_root.to_string_lossy(),
                        "files": r.files.len(),
                        "rejected_jpgs": r.rejected_jpgs,
                        "cache_hits": r.cache_hits,
                        "excluded": r.excluded,
                        "access_errors": r.access_errors,
                        "cameras": r.cameras.iter().map(|c| serde_json::json!({
                            "make": c.make, "model": c.model,
                            "counts": {"ARW": c.arw, "CR2": c.cr2, "OTHER_RAW": c.other_raw, "JPG": c.jpg},
                            "shoots_estimate": c.shoots_estimate,
                        })).collect::<Vec<_>>(),
                        "raw_tree": r.raw_tree.as_ref().map(scanner::tree_to_json),
                    }));
                    0
                }
                Err(e) => {
                    print_json(&serde_json::json!({"error": e.to_string()}));
                    1
                }
            }
        }
        Cmd::Convert {
            source,
            dirs,
            profile,
            quality,
            long_edge,
            gap_minutes,
            use_external_decoder,
            verify_deep,
        } => {
            let root =
                scanner::strip_verbatim(&source.canonicalize().unwrap_or_else(|_| source.clone()));
            let spec = match convert::spec_for(&profile, quality, long_edge) {
                Ok(s) => s,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    return 1;
                }
            };
            let scan = match scanner::scan_light(&root, gap_minutes) {
                Ok(s) => s,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e.to_string()}));
                    return 1;
                }
            };
            let files: Vec<PathBuf> = scan
                .files
                .iter()
                .filter(|f| f.kind == scanner::Kind::Raw && under_dirs(&f.rel_path, &dirs))
                .map(|f| f.path.clone())
                .collect();
            let journal = match journal::WorkJournal::open(&journal::work_journal_path(&root)) {
                Ok(j) => j,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e.to_string()}));
                    return 1;
                }
            };
            let mut prog = |done: usize, total: usize| {
                eprintln!("[convert] {done}/{total}");
            };
            let stats = match convert::convert_files_ctrl(
                &root,
                &files,
                &spec,
                &journal,
                Some(&mut prog),
                None,
                use_external_decoder,
                None,
                verify_deep,
            ) {
                Ok(s) => s,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    return 1;
                }
            };
            print_json(&serde_json::json!({
                "source": root.to_string_lossy(),
                "profile": profile,
                "converted": stats.converted,
                "skipped_done": stats.skipped_done,
                "errors": stats.errors,
                "bytes_in": stats.bytes_in,
                "bytes_out": stats.bytes_out,
                "low_res_previews": stats.low_res_previews,
                "developed": stats.developed,
                "profile_note": stats.profile_note,
                "stopped": stats.stopped,
                "external_decoder_used": stats.external_decoder_used,
                "error_messages": stats.error_messages,
            }));
            if stats.errors == 0 {
                0
            } else {
                1
            }
        }
        Cmd::Organize {
            source,
            target,
            gap_minutes,
            plan_only,
            no_dedup,
            move_cross_volume,
        } => {
            let org = match organize::Organizer::new(&source, target.as_deref(), gap_minutes) {
                Ok(o) => o,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    return 1;
                }
            };
            let plan = match org.build_plan(None, !no_dedup) {
                Ok(p) => p,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    return 1;
                }
            };
            let plan_json = serde_json::json!({
                "plan_id": plan.plan_id,
                "duplicates_skipped": plan.duplicates_skipped,
                "items": plan.items.iter().map(|i| serde_json::json!({
                    "src": i.src.to_string_lossy(), "dst": i.dst.to_string_lossy(), "kind": i.kind,
                })).collect::<Vec<_>>(),
                "shoots": plan.shoots.iter().map(|s| serde_json::json!({
                    "session_id": s.session_id, "rel_dir": s.rel_dir,
                    "started_at": s.started_at, "ended_at": s.ended_at,
                    "raw_count": s.raw_count, "img_count": s.img_count,
                })).collect::<Vec<_>>(),
            });
            print_json(&serde_json::json!({"plan": plan_json}));
            if plan_only {
                return 0;
            }
            let res = org.execute_plan_ctrl(Some(&plan.plan_id), None, None, move_cross_volume);
            print_json(&serde_json::json!({"result": res}));
            0
        }
        Cmd::OrganizeResume {
            source,
            target,
            gap_minutes,
            move_cross_volume,
        } => {
            let org = match organize::Organizer::new(&source, target.as_deref(), gap_minutes) {
                Ok(o) => o,
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    return 1;
                }
            };
            let res = org.execute_plan_ctrl(None, None, None, move_cross_volume);
            print_json(&serde_json::json!({"result": res}));
            0
        }
        Cmd::Bench { cmd } => {
            let v = match cmd {
                BenchCmd::Scan {
                    source,
                    gap_minutes,
                    json: _,
                    scan_threads,
                } => bench::bench_scan(&source, gap_minutes, scan_threads),
                BenchCmd::Convert {
                    source,
                    profile,
                    quality,
                    long_edge,
                    json: _,
                    verify_deep,
                } => bench::bench_convert(&source, &profile, quality, long_edge, verify_deep),
                BenchCmd::Gen { out, files, dirs } => bench::bench_gen(&out, files, dirs),
            };
            print_json(&v);
            if v.get("error").is_some() {
                1
            } else {
                0
            }
        }
        Cmd::Assemble {
            source,
            target,
            profile,
            gap_minutes,
            convert_missing,
            deploy,
            no_dedup,
        } => {
            let mut prog = |done: usize, total: usize| {
                eprintln!("[assemble] {done}/{total}");
            };
            match assemble::assemble(
                &source,
                &target,
                &profile,
                convert_missing,
                deploy,
                gap_minutes,
                Some(&mut prog),
                None,
                !no_dedup,
            ) {
                Ok(v) => {
                    print_json(&v);
                    0
                }
                Err(e) => {
                    print_json(&serde_json::json!({"error": e}));
                    1
                }
            }
        }
    }
}
