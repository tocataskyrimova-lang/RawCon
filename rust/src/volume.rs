//! Windows physical volume detection (GUID/serial/device serial) + registry.

use std::path::{Component, Path};

use rusqlite::{params, Connection, OptionalExtension};

use crate::datetime;
use crate::identity::blake_hex_short;

#[derive(Clone, Debug)]
pub struct VolumeInfo {
    pub volume_id: String,
    pub volume_guid: Option<String>,
    pub volume_serial: Option<String>,
    pub device_serial: Option<String>,
    pub label: Option<String>,
    pub filesystem: Option<String>,
    pub mount_point: String,
    pub capacity_bytes: i64,
    pub free_bytes: i64,
    pub status: String,
}

pub fn root_string(path: &Path) -> String {
    for c in path.components() {
        match c {
            Component::Prefix(p) => {
                let s = p.as_os_str().to_string_lossy().to_string();
                return format!("{}\\", s.trim_end_matches('\\'));
            }
            Component::RootDir => return "\\".to_string(),
            _ => {}
        }
    }
    "\\".to_string()
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
pub fn win32_volume_info(drive_root: &str) -> (Option<String>, Option<String>, String, String) {
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
    };

    let root_w = wide(drive_root);
    let mut guid_buf = vec![0u16; 50];
    let guid_ok = unsafe {
        GetVolumeNameForVolumeMountPointW(
            root_w.as_ptr(),
            guid_buf.as_mut_ptr(),
            guid_buf.len() as u32,
        )
    };
    // The PWSTR cast above is expressed via raw pointer in windows-sys 0.61;
    // simpler: use the typed buffer pointer directly below.
    let _ = guid_ok;
    let guid: Option<String> = {
        let end = guid_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(guid_buf.len());
        let s = String::from_utf16_lossy(&guid_buf[..end])
            .trim()
            .to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    };
    let mut label_buf = vec![0u16; 261];
    let mut fs_buf = vec![0u16; 261];
    let mut serial: u32 = 0;
    let mut max_comp: u32 = 0;
    let mut flags: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            root_w.as_ptr(),
            label_buf.as_mut_ptr(),
            label_buf.len() as u32,
            &mut serial,
            &mut max_comp,
            &mut flags,
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    if ok == 0 {
        return (guid, None, String::new(), String::new());
    }
    let read_str = |b: &[u16]| {
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf16_lossy(&b[..end])
    };
    (
        guid,
        Some(format!("{:08X}", serial)),
        read_str(&label_buf),
        read_str(&fs_buf),
    )
}

#[cfg(not(windows))]
pub fn win32_volume_info(_drive_root: &str) -> (Option<String>, Option<String>, String, String) {
    (None, None, String::new(), String::new())
}

#[cfg(windows)]
fn disk_space(root: &str) -> (i64, i64) {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let w = wide(root);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok == 0 {
        (0, 0)
    } else {
        (total as i64, free as i64)
    }
}

#[cfg(not(windows))]
fn disk_space(_root: &str) -> (i64, i64) {
    (0, 0)
}

/// Drive-type codes (Win32 DRIVE_*): unknown=0, no_root=1, removable=2,
/// fixed=3, remote=4, cdrom=5, ramdisk=6.
pub const DRIVE_REMOVABLE: u32 = 2;
pub const DRIVE_FIXED: u32 = 3;

/// Media type of the volume hosting `path` via GetDriveTypeW (В1-4/В1-5:
/// removable media gets a small thread budget so parallel walks don't
/// queue up on a single USB device; fixed media may parallelise freely).
/// Falls back to DRIVE_FIXED off-Windows / on error.
pub fn drive_type_for_path(path: &Path) -> u32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let root = root_string(path);
        let w = wide(&root);
        let t = unsafe { GetDriveTypeW(w.as_ptr()) };
        if t == 0 || t == 1 {
            return DRIVE_FIXED;
        }
        return t;
    }
    #[allow(unreachable_code)]
    DRIVE_FIXED
}

pub fn query_device_serial(drive_root: &str) -> Option<String> {
    let dl = drive_root.chars().next()?.to_ascii_uppercase();
    if !dl.is_ascii_alphabetic() {
        return None;
    }
    let ps = format!(
        "$p = Get-Partition -DriveLetter '{dl}' -ErrorAction SilentlyContinue; if ($p) {{ (Get-Disk -Number $p.DiskNumber -ErrorAction SilentlyContinue).SerialNumber }}"
    );
    let mut cmd = std::process::Command::new("powershell");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.args(["-NoProfile", "-Command", &ps]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn inspect_path_volume(path: &Path, include_device_serial: bool) -> VolumeInfo {
    let resolved =
        crate::scanner::strip_verbatim(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    let anchor = root_string(&resolved);
    let (guid, vol_serial, label, fs) = win32_volume_info(&anchor);
    // Fast path (disk listing / UI startup) must NOT spawn PowerShell.
    let dev_serial = if include_device_serial {
        query_device_serial(&anchor)
    } else {
        None
    };
    let (cap, free) = disk_space(&anchor);
    let seed = guid
        .clone()
        .or_else(|| vol_serial.clone())
        .unwrap_or_else(|| format!("UNKNOWN_{anchor}"));
    let volume_id = format!("VOL_{}", blake_hex_short(seed.as_bytes(), 12));
    VolumeInfo {
        volume_id,
        volume_guid: guid,
        volume_serial: vol_serial,
        device_serial: dev_serial,
        label: if label.is_empty() { None } else { Some(label) },
        filesystem: if fs.is_empty() { None } else { Some(fs) },
        mount_point: anchor,
        capacity_bytes: cap,
        free_bytes: free,
        status: if resolved.exists() {
            "ONLINE"
        } else {
            "OFFLINE"
        }
        .to_string(),
    }
}

pub fn list_connected_volumes() -> Vec<VolumeInfo> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        // Bitmask enumeration avoids exists() probes on every letter
        // (disconnected network drives can stall those for ~100ms+ each).
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        for i in 0..26u32 {
            if mask & (1u32 << i) != 0 {
                let root = format!("{}:\\", (b'A' + i as u8) as char);
                out.push(inspect_path_volume(Path::new(&root), false));
            }
        }
        return out;
    }
    #[allow(unreachable_code)]
    for ch in 'A'..='Z' {
        let root = format!("{ch}:\\");
        if Path::new(&root).exists() {
            out.push(inspect_path_volume(Path::new(&root), false));
        }
    }
    out
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    datetime::from_unix_seconds(secs).format()
}

/// Register or match a volume. Simplified equivalent of the Python registry:
/// GUID match (device-serial mismatch => IDENTITY_CONFLICT row), else
/// unique-serial+label match, else insert.
pub fn register_or_match(
    conn: &Connection,
    info: &VolumeInfo,
) -> rusqlite::Result<(String, String)> {
    let now = now_iso();
    if let Some(guid) = &info.volume_guid {
        let row = conn
            .query_row(
                "SELECT volume_id, device_serial FROM volumes WHERE volume_guid=?1",
                params![guid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        if let Some((vid, stored_dev)) = row {
            if let (Some(sd), Some(nd)) = (&stored_dev, &info.device_serial) {
                if sd != nd {
                    let seed = format!(
                        "{}:{}",
                        guid,
                        info.device_serial.clone().unwrap_or_default()
                    );
                    let conflict_id = format!("VOL_{}", blake_hex_short(seed.as_bytes(), 12));
                    conn.execute(
                        "INSERT OR REPLACE INTO volumes (volume_id,volume_guid,volume_serial,device_serial,label,filesystem,mount_point,capacity_bytes,free_bytes,status,last_seen_at,notes)
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'IDENTITY_CONFLICT',?10,?11)",
                        params![
                            conflict_id, info.volume_guid, info.volume_serial, info.device_serial,
                            info.label, info.filesystem, info.mount_point, info.capacity_bytes,
                            info.free_bytes, now, format!("Cloned GUID conflict with {vid}"),
                        ],
                    )?;
                    return Ok((conflict_id, "IDENTITY_CONFLICT".into()));
                }
            }
            conn.execute(
                "UPDATE volumes SET mount_point=?1,label=?2,capacity_bytes=?3,free_bytes=?4,status='ONLINE',last_seen_at=?5 WHERE volume_id=?6",
                params![info.mount_point, info.label, info.capacity_bytes, info.free_bytes, now, vid],
            )?;
            return Ok((vid, "ONLINE".into()));
        }
    }
    if let Some(serial) = &info.volume_serial {
        let mut st = conn.prepare("SELECT volume_id,label FROM volumes WHERE volume_serial=?1")?;
        let rows: Vec<(String, Option<String>)> = st
            .query_map(params![serial], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        if rows.len() == 1 {
            let (vid, label) = &rows[0];
            if label.as_deref() == info.label.as_deref() || label.is_none() {
                conn.execute(
                    "UPDATE volumes SET mount_point=?1,capacity_bytes=?2,free_bytes=?3,status='ONLINE',last_seen_at=?4 WHERE volume_id=?5",
                    params![info.mount_point, info.capacity_bytes, info.free_bytes, now, vid],
                )?;
                return Ok((vid.clone(), "ONLINE".into()));
            }
        }
    }
    conn.execute(
        "INSERT OR REPLACE INTO volumes (volume_id,volume_guid,volume_serial,device_serial,label,filesystem,mount_point,capacity_bytes,free_bytes,status,last_seen_at,notes)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            info.volume_id, info.volume_guid, info.volume_serial, info.device_serial, info.label,
            info.filesystem, info.mount_point, info.capacity_bytes, info.free_bytes, info.status, now,
            Option::<String>::None,
        ],
    )?;
    Ok((info.volume_id.clone(), info.status.clone()))
}
