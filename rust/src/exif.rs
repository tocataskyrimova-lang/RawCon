//! Minimal TIFF/EXIF parser (JPEG APP1 and direct TIFF/RAW headers).
//!
//! Extracts camera make/model/serial, lens, ISO, exposure, f-number,
//! orientation and capture time, plus embedded JPEG previews
//! (JPEGInterchangeFormat) for RAW files. No external EXIF crate needed.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::datetime;

#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub lens: Option<String>,
    pub software: Option<String>,
    pub capture_time: Option<String>,
    pub capture_source: String,
    pub capture_confidence: String,
    pub iso: Option<i64>,
    pub exposure_time: Option<String>,
    pub f_number: Option<f64>,
    pub orientation: u32,
}

#[derive(Clone, Debug)]
enum Val {
    Ascii(String),
    Shorts(Vec<u32>),
    Longs(Vec<i64>),
    Rationals(Vec<(i64, i64)>),
    Bytes(()),
}

struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
    /// Set when a read targets bytes outside the supplied buffer (e.g. the
    /// 64 KiB fast head) so callers can retry once with a larger buffer.
    truncated: std::cell::Cell<bool>,
}

impl<'a> Tiff<'a> {
    fn hit(&self, off: usize, len: usize) -> bool {
        let ok = off
            .checked_add(len)
            .map(|e| e <= self.data.len())
            .unwrap_or(false);
        if !ok {
            self.truncated.set(true);
        }
        ok
    }
    fn u16(&self, off: usize) -> Option<u16> {
        if !self.hit(off, 2) {
            return None;
        }
        let b = self.data.get(off..off + 2)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }
    fn u32(&self, off: usize) -> Option<u32> {
        if !self.hit(off, 4) {
            return None;
        }
        let b = self.data.get(off..off + 4)?;
        Some(if self.le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    }
    fn i32(&self, off: usize) -> Option<i32> {
        self.u32(off).map(|v| v as i32)
    }

    fn ifd_tags(&self, offset: usize, out: &mut Vec<(u16, Val)>) -> Vec<usize> {
        let mut sub_ifds = Vec::new();
        let count = match self.u16(offset) {
            Some(c) => c as usize,
            None => return sub_ifds,
        };
        for i in 0..count {
            let e = offset + 2 + i * 12;
            let (Some(tag), Some(typ), Some(cnt)) = (self.u16(e), self.u16(e + 2), self.u32(e + 4))
            else {
                continue;
            };
            if tag == 0x8769 {
                if let Some(v) = self.u32(e + 8) {
                    // ExifIFD past the end of the buffer => truncated head.
                    self.hit(v as usize, 2);
                    sub_ifds.push(v as usize);
                }
                continue;
            }
            if tag == 0x014A {
                // SubIFDs: LONG array of IFD offsets (inline when count == 1).
                if cnt == 1 {
                    if let Some(v) = self.u32(e + 8) {
                        self.hit(v as usize, 2);
                        sub_ifds.push(v as usize);
                    }
                } else if let Some(base) = self.u32(e + 8) {
                    self.hit(base as usize, cnt as usize * 4);
                    for k in 0..cnt as usize {
                        if let Some(v) = self.u32(base as usize + k * 4) {
                            self.hit(v as usize, 2);
                            sub_ifds.push(v as usize);
                        }
                    }
                }
                continue;
            }
            let size: usize = match typ {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => continue,
            };
            let total = size.saturating_mul(cnt as usize);
            let voff = if total <= 4 {
                e + 8
            } else {
                match self.u32(e + 8) {
                    Some(v) => v as usize,
                    None => continue,
                }
            };
            if !self.hit(voff, total) {
                continue;
            }
            let raw = match self.data.get(voff..voff + total) {
                Some(r) => r,
                None => continue,
            };
            let val = match typ {
                2 => Val::Ascii(
                    String::from_utf8_lossy(raw)
                        .trim_end_matches('\0')
                        .to_string(),
                ),
                3 => Val::Shorts(
                    (0..cnt as usize)
                        .filter_map(|k| {
                            let b = raw.get(k * 2..k * 2 + 2)?;
                            Some(if self.le {
                                u16::from_le_bytes([b[0], b[1]]) as u32
                            } else {
                                u16::from_be_bytes([b[0], b[1]]) as u32
                            })
                        })
                        .collect(),
                ),
                4 => Val::Longs(
                    (0..cnt as usize)
                        .filter_map(|k| {
                            let b = raw.get(k * 4..k * 4 + 4)?;
                            Some(if self.le {
                                u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64
                            } else {
                                u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64
                            })
                        })
                        .collect(),
                ),
                5 | 10 => Val::Rationals(
                    (0..cnt as usize)
                        .filter_map(|k| {
                            let o = voff + k * 8;
                            let signed = typ == 10;
                            let n = if signed {
                                self.i32(o)? as i64
                            } else {
                                self.u32(o)? as i64
                            };
                            let d = if signed {
                                self.i32(o + 4)? as i64
                            } else {
                                self.u32(o + 4)? as i64
                            };
                            Some((n, d))
                        })
                        .collect(),
                ),
                _ => Val::Bytes(()),
            };
            out.push((tag, val));
        }
        sub_ifds
    }

    fn parse_all_ifds(&self) -> Vec<(u16, Val)> {
        // Queue-based walk: IFD chain + ExifIFD (0x8769) + SubIFDs (0x014A).
        let mut out: Vec<(u16, Val)> = Vec::new();
        let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
        if let Some(first) = self.u32(4) {
            if first != 0 {
                queue.push_back(first as usize);
            }
        }
        while let Some(offset) = queue.pop_front() {
            if offset == 0 || !seen.insert(offset) {
                continue;
            }
            if seen.len() > 32 {
                break;
            }
            let subs = self.ifd_tags(offset, &mut out);
            for s in subs {
                if !seen.contains(&s) {
                    queue.push_back(s);
                }
            }
            let count = self.u16(offset).unwrap_or(0) as usize;
            let next_pos = offset + 2 + count * 12;
            if let Some(next) = self.u32(next_pos) {
                if next != 0 && !seen.contains(&(next as usize)) {
                    queue.push_back(next as usize);
                }
            }
        }
        out
    }
    fn parse_ifds_with_next(&self) -> Vec<(u16, Val)> {
        // The generic walker above double-visits IFD0; deduplicate by tag
        // keeping the first occurrence, which matches EXIF priority.
        let all = self.parse_all_ifds();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (t, v) in all {
            if seen.insert(t) {
                out.push((t, v));
            }
        }
        out
    }
}

fn get_str(map: &HashMap<u16, Val>, tag: u16) -> Option<String> {
    match map.get(&tag) {
        Some(Val::Ascii(s)) => {
            let t = s.trim().trim_matches('\0').trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    }
}

fn get_long(map: &HashMap<u16, Val>, tag: u16) -> Option<i64> {
    match map.get(&tag) {
        Some(Val::Shorts(v)) => v.first().map(|x| *x as i64),
        Some(Val::Longs(v)) => v.first().copied(),
        _ => None,
    }
}

fn get_rational(map: &HashMap<u16, Val>, tag: u16) -> Option<f64> {
    match map.get(&tag) {
        Some(Val::Rationals(v)) => v.first().and_then(|(n, d)| {
            if *d != 0 {
                Some(*n as f64 / *d as f64)
            } else {
                None
            }
        }),
        Some(Val::Shorts(v)) => v.first().map(|x| *x as f64),
        _ => None,
    }
}

fn meta_from_tags(tags: Vec<(u16, Val)>) -> Meta {
    let map: HashMap<u16, Val> = tags.into_iter().collect();
    let mut meta = Meta {
        orientation: 1,
        ..Default::default()
    };
    meta.make = get_str(&map, 0x010F);
    meta.model = get_str(&map, 0x0110);
    meta.software = get_str(&map, 0x0131);
    meta.lens = get_str(&map, 0xA434).or_else(|| get_str(&map, 0xA433));
    meta.serial = get_str(&map, 0xC623).or_else(|| get_str(&map, 0xA431));
    meta.iso = get_long(&map, 0x8827);
    if let Some((n, d)) = match map.get(&0x829A) {
        Some(Val::Rationals(v)) => v.first().copied(),
        _ => None,
    } {
        meta.exposure_time = Some(if d == 1 {
            format!("{n}")
        } else {
            format!("{n}/{d}")
        });
    }
    meta.f_number = get_rational(&map, 0x829D).map(|v| (v * 100.0).round() / 100.0);
    if let Some(o) = get_long(&map, 0x0112) {
        if (1..=8).contains(&o) {
            meta.orientation = o as u32;
        }
    }
    let dto = get_str(&map, 0x9003);
    let dtd = get_str(&map, 0x9004);
    let dt = get_str(&map, 0x0132);
    if let Some(s) = dto.and_then(|x| datetime::normalize_exif_dt(&x)) {
        meta.capture_time = Some(s);
        meta.capture_source = "EXIF_DATETIME_ORIGINAL".into();
        meta.capture_confidence = "HIGH".into();
    } else if let Some(s) = dtd.and_then(|x| datetime::normalize_exif_dt(&x)) {
        meta.capture_time = Some(s);
        meta.capture_source = "RAW_EXIF_DIGITIZED".into();
        meta.capture_confidence = "MEDIUM".into();
    } else if let Some(s) = dt.and_then(|x| datetime::normalize_exif_dt(&x)) {
        meta.capture_time = Some(s);
        meta.capture_source = "EXIF_DATETIME".into();
        meta.capture_confidence = "MEDIUM".into();
    }
    meta
}

fn read_head(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; max];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Parse metadata from a JPEG APP1 Exif segment or a direct TIFF header.
pub fn parse_metadata_bytes(data: &[u8]) -> Option<Meta> {
    parse_metadata_bytes_trunc(data).0
}

/// Like [`parse_metadata_bytes`], but also reports whether the buffer ran
/// out before all referenced EXIF data could be read (`truncated`), so a
/// caller holding only a short head buffer can retry with a bigger one.
fn parse_metadata_bytes_trunc(data: &[u8]) -> (Option<Meta>, bool) {
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        // JPEG: walk segments looking for APP1 "Exif\0\0"
        let mut i = 2usize;
        while i + 4 <= data.len() {
            if data[i] != 0xFF {
                break;
            }
            let marker = data[i + 1];
            if marker == 0xDA || marker == 0xD9 {
                break;
            }
            let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if len < 2 {
                break;
            }
            if i + 2 + len > data.len() + 2 {
                // Segment extends past the available buffer.
                return (None, true);
            }
            let seg = data.get(i + 4..i + 2 + len).unwrap_or(&[]);
            if marker == 0xE1 && seg.len() >= 6 && &seg[..6] == b"Exif\0\0" {
                return parse_tiff_trunc(&seg[6..]);
            }
            i += 2 + len;
        }
        return (None, false);
    }
    parse_tiff_trunc(data)
}

#[cfg(test)] // convenience wrapper used by unit tests
fn parse_tiff(data: &[u8]) -> Option<Meta> {
    parse_tiff_trunc(data).0
}

fn parse_tiff_trunc(data: &[u8]) -> (Option<Meta>, bool) {
    if data.len() < 8 {
        return (None, false);
    }
    let le = match &data[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return (None, false),
    };
    let t = Tiff {
        data,
        le,
        truncated: std::cell::Cell::new(false),
    };
    if t.u16(2) != Some(42) {
        return (None, t.truncated.get());
    }
    let meta = meta_from_tags(t.parse_ifds_with_next());
    (Some(meta), t.truncated.get())
}

/// P2-5 metric: how often the 64 KiB fast path missed and the 1 MiB
/// retry fired (process-cumulative; surfaced in job snapshots and
/// `bench scan` so the fast-path sizing stays honest).
static EXIF_1MB_FALLBACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn exif_1mb_fallback_count() -> u64 {
    EXIF_1MB_FALLBACKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Full metadata extraction with mtime capture-time fallback (as Python).
pub fn extract_metadata(path: &Path) -> Meta {
    let mut meta = Meta::default();
    // Fast path: 64 KiB head is enough for ~99% of files. A single retry
    // with 1 MiB covers rare files whose EXIF offsets point past 64 KiB.
    if let Ok(head) = read_head(path, 64 * 1024) {
        let (m, truncated) = parse_metadata_bytes_trunc(&head);
        if let Some(m) = m {
            meta = m;
        }
        if truncated {
            EXIF_1MB_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Ok(big) = read_head(path, 1 << 20) {
                if let Some(m) = parse_metadata_bytes(&big) {
                    meta = m;
                }
            }
        }
    }
    if meta.capture_time.is_none() {
        if let Ok(md) = std::fs::metadata(path) {
            if let Ok(mtime) = md.modified() {
                if let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    meta.capture_time =
                        Some(datetime::from_unix_seconds(dur.as_secs() as i64).format());
                    meta.capture_source = "FILE_MTIME".into();
                    meta.capture_confidence = "LOW".into();
                }
            }
        }
    }
    if meta.capture_source.is_empty() {
        meta.capture_source = "UNKNOWN_DATE".into();
        meta.capture_confidence = "NONE".into();
    }
    meta
}

/// Extract the LARGEST embedded JPEG preview from a RAW file.
///
/// Candidates are collected from every IFD, SubIFD (0x014A) and ExifIFD:
/// `JPEGInterchangeFormat` (0x0201) + length (0x0202), and — for Canon CR2
/// full-size previews — `StripOffsets` (0x0111) + `StripByteCounts` (0x0117)
/// when `Compression == 6` (JPEG). The candidate with the greatest total
/// byte length that starts with SOI (FF D8) wins, so a full-size preview
/// beats the 160x120 IFD1 thumbnail.
pub fn extract_embedded_jpeg(path: &Path) -> Option<Vec<u8>> {
    let head = read_head(path, 8 << 20).ok()?;
    if head.len() < 8 {
        return None;
    }
    let le = match &head[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff {
        data: &head,
        le,
        truncated: std::cell::Cell::new(false),
    };

    // Collect candidate range groups per IFD.
    let mut groups: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    if let Some(first) = t.u32(4) {
        if first != 0 {
            queue.push_back(first as usize);
        }
    }
    while let Some(offset) = queue.pop_front() {
        if offset == 0 || !seen.insert(offset) {
            continue;
        }
        if seen.len() > 32 {
            break;
        }
        let mut tags: Vec<(u16, Val)> = Vec::new();
        let subs = t.ifd_tags(offset, &mut tags);
        for s in subs {
            if !seen.contains(&s) {
                queue.push_back(s);
            }
        }
        let count = t.u16(offset).unwrap_or(0) as usize;
        let next_pos = offset + 2 + count * 12;
        if let Some(next) = t.u32(next_pos) {
            if next != 0 && !seen.contains(&(next as usize)) {
                queue.push_back(next as usize);
            }
        }

        let get_longs = |tag: u16| -> Vec<usize> {
            tags.iter()
                .filter(|(tg, _)| *tg == tag)
                .find_map(|(_, v)| match v {
                    Val::Longs(xs) => Some(xs.iter().map(|x| *x as usize).collect::<Vec<_>>()),
                    Val::Shorts(xs) => Some(xs.iter().map(|x| *x as usize).collect::<Vec<_>>()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        let get_first = |tag: u16| -> Option<usize> { get_longs(tag).into_iter().next() };
        let compression = get_first(0x0103);

        if let (Some(off), Some(len)) = (get_first(0x0201), get_first(0x0202)) {
            if len > 0 {
                groups.push(vec![(off, len)]);
            }
        }
        if compression == Some(6) {
            let offs = get_longs(0x0111);
            let lens = get_longs(0x0117);
            if !offs.is_empty() && offs.len() == lens.len() {
                let strips: Vec<(usize, usize)> =
                    offs.into_iter().zip(lens).filter(|(_, l)| *l > 0).collect();
                if !strips.is_empty() {
                    groups.push(strips);
                }
            }
        }
    }

    // Read every candidate group and keep the largest valid JPEG.
    let mut best: Option<Vec<u8>> = None;
    for group in groups {
        let total: usize = group.iter().map(|(_, l)| *l).sum();
        if total == 0 || total > 64 * 1024 * 1024 {
            continue;
        }
        if best.as_ref().map(|b| b.len()).unwrap_or(0) >= total {
            continue;
        }
        let mut f = std::fs::File::open(path).ok()?;
        let mut buf: Vec<u8> = Vec::with_capacity(total);
        let mut ok = true;
        for (off, len) in &group {
            if f.seek(SeekFrom::Start(*off as u64)).is_err() {
                ok = false;
                break;
            }
            let start = buf.len();
            buf.resize(start + *len, 0);
            if f.read_exact(&mut buf[start..]).is_err() {
                ok = false;
                break;
            }
        }
        if ok && buf.len() >= 4 && buf[0] == 0xFF && buf[1] == 0xD8 {
            best = Some(buf);
        }
    }
    best
}

// --- EXIF writing (Task 4) --------------------------------------------------------

enum EntryVal {
    Ascii(String),
    Short(u16),
    Long(u32),
    Rational(u32, u32),
}

struct Entry {
    tag: u16,
    typ: u16,
    count: u32,
    val: EntryVal,
}

impl Entry {
    fn byte_len(&self) -> usize {
        match &self.val {
            EntryVal::Ascii(s) => s.len() + 1,
            EntryVal::Short(_) => 2,
            EntryVal::Long(_) => 4,
            EntryVal::Rational(_, _) => 8,
        }
    }
    fn inline_bytes(&self) -> Vec<u8> {
        match &self.val {
            EntryVal::Ascii(s) => {
                let mut v = s.as_bytes().to_vec();
                v.push(0);
                v
            }
            EntryVal::Short(x) => x.to_le_bytes().to_vec(),
            EntryVal::Long(x) => x.to_le_bytes().to_vec(),
            EntryVal::Rational(n, d) => {
                let mut v = n.to_le_bytes().to_vec();
                v.extend_from_slice(&d.to_le_bytes());
                v
            }
        }
    }
}

fn parse_exposure_rational(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    if let Some((n, d)) = s.split_once('/') {
        let n: i64 = n.trim().parse().ok()?;
        let d: i64 = d.trim().parse().ok()?;
        if n > 0 && d > 0 {
            return Some((n as u32, d as u32));
        }
        return None;
    }
    let v: f64 = s.parse().ok()?;
    if v <= 0.0 {
        return None;
    }
    if v >= 1.0 {
        Some((v.round() as u32, 1))
    } else {
        Some((1, (1.0 / v).round() as u32))
    }
}

/// Build a minimal little-endian TIFF EXIF block from `meta`
/// (Orientation is always written as 1 — pixels are already rotated).
pub fn build_exif_tiff(meta: &Meta) -> Vec<u8> {
    let mut ifd0: Vec<Entry> = Vec::new();
    let mut ifd1: Vec<Entry> = Vec::new();
    let exif_dt = meta.capture_time.as_ref().map(|ct| {
        let mut s = ct.clone();
        if s.len() >= 10 {
            s.replace_range(..10, &s[..10].replace('-', ":"));
        }
        s
    });
    if let Some(v) = &meta.make {
        ifd0.push(Entry {
            tag: 0x010F,
            typ: 2,
            count: (v.len() + 1) as u32,
            val: EntryVal::Ascii(v.clone()),
        });
    }
    if let Some(v) = &meta.model {
        ifd0.push(Entry {
            tag: 0x0110,
            typ: 2,
            count: (v.len() + 1) as u32,
            val: EntryVal::Ascii(v.clone()),
        });
    }
    ifd0.push(Entry {
        tag: 0x0112,
        typ: 3,
        count: 1,
        val: EntryVal::Short(1),
    });
    if let Some(v) = &exif_dt {
        ifd0.push(Entry {
            tag: 0x0132,
            typ: 2,
            count: (v.len() + 1) as u32,
            val: EntryVal::Ascii(v.clone()),
        });
    }
    if let Some(exp) = meta
        .exposure_time
        .as_ref()
        .and_then(|s| parse_exposure_rational(s))
    {
        ifd1.push(Entry {
            tag: 0x829A,
            typ: 5,
            count: 1,
            val: EntryVal::Rational(exp.0, exp.1),
        });
    }
    if let Some(f) = meta.f_number {
        let num = (f * 100.0).round() as u32;
        ifd1.push(Entry {
            tag: 0x829D,
            typ: 5,
            count: 1,
            val: EntryVal::Rational(num, 100),
        });
    }
    if let Some(iso) = meta.iso {
        if (0..=65535).contains(&iso) {
            ifd1.push(Entry {
                tag: 0x8827,
                typ: 3,
                count: 1,
                val: EntryVal::Short(iso as u16),
            });
        }
    }
    if let Some(v) = &exif_dt {
        ifd1.push(Entry {
            tag: 0x9003,
            typ: 2,
            count: (v.len() + 1) as u32,
            val: EntryVal::Ascii(v.clone()),
        });
    }
    if let Some(v) = &meta.lens {
        ifd1.push(Entry {
            tag: 0xA434,
            typ: 2,
            count: (v.len() + 1) as u32,
            val: EntryVal::Ascii(v.clone()),
        });
    }
    ifd0.sort_by_key(|e| e.tag);
    ifd1.sort_by_key(|e| e.tag);

    let has_exif_ifd = !ifd1.is_empty();
    if has_exif_ifd {
        ifd0.push(Entry {
            tag: 0x8769,
            typ: 4,
            count: 1,
            val: EntryVal::Long(0),
        });
        ifd0.sort_by_key(|e| e.tag);
    }
    let ifd0_size = 2 + ifd0.len() * 12 + 4;
    let ifd1_offset = 8 + ifd0_size;
    let ifd1_size = if has_exif_ifd {
        2 + ifd1.len() * 12 + 4
    } else {
        0
    };
    if has_exif_ifd {
        for e in ifd0.iter_mut() {
            if e.tag == 0x8769 {
                e.val = EntryVal::Long(ifd1_offset as u32);
            }
        }
    }
    // Assign external-data offsets in entry order (IFD0 first, then ExifIFD).
    let mut cursor = 8 + ifd0_size + ifd1_size;
    let mut ext_offsets: Vec<(u16, usize)> = Vec::new(); // (tag, offset) — tags unique per IFD set here
    let mut externals: Vec<Vec<u8>> = Vec::new();
    for e in ifd0.iter().chain(ifd1.iter()) {
        if e.byte_len() > 4 {
            ext_offsets.push((e.tag, cursor));
            externals.push(e.inline_bytes());
            cursor += e.byte_len();
        }
    }
    let find_off = |tag: u16| ext_offsets.iter().find(|(t, _)| *t == tag).map(|(_, o)| *o);

    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(b"II");
    out.extend_from_slice(&42u16.to_le_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    let write_ifd = |entries: &[Entry], out: &mut Vec<u8>| {
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for e in entries {
            out.extend_from_slice(&e.tag.to_le_bytes());
            out.extend_from_slice(&e.typ.to_le_bytes());
            out.extend_from_slice(&e.count.to_le_bytes());
            let raw = e.inline_bytes();
            if raw.len() <= 4 {
                let mut field = raw.clone();
                field.resize(4, 0);
                out.extend_from_slice(&field);
            } else {
                let off = find_off(e.tag).unwrap_or(0) as u32;
                out.extend_from_slice(&off.to_le_bytes());
            }
        }
        out.extend_from_slice(&0u32.to_le_bytes());
    };
    write_ifd(&ifd0, &mut out);
    if has_exif_ifd {
        write_ifd(&ifd1, &mut out);
    }
    for ext in externals {
        out.extend_from_slice(&ext);
    }
    out
}

/// Build a JPEG APP1 segment (`FF E1 ... "Exif\0\0" + TIFF`) for `meta`.
pub fn build_exif_app1(meta: &Meta) -> Vec<u8> {
    let tiff = build_exif_tiff(meta);
    let mut payload: Vec<u8> = Vec::new();
    payload.extend_from_slice(b"Exif\0\0");
    payload.extend_from_slice(&tiff);
    let mut seg: Vec<u8> = Vec::new();
    seg.push(0xFF);
    seg.push(0xE1);
    seg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    seg.extend_from_slice(&payload);
    seg
}

/// Insert an APP1 Exif segment right after the JPEG SOI marker.
pub fn inject_into_jpeg(jpeg: Vec<u8>, meta: &Meta) -> Vec<u8> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return jpeg;
    }
    let seg = build_exif_app1(meta);
    let mut out: Vec<u8> = Vec::with_capacity(jpeg.len() + seg.len());
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&seg);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_tiff() -> Vec<u8> {
        // II, IFD0 with Make/Model/DateTime strings stored after the IFD.
        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(b"II");
        b.extend_from_slice(&42u16.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        // IFD at 8: 3 entries
        b.extend_from_slice(&3u16.to_le_bytes());
        let data_start = 8 + 2 + 3 * 12 + 4; // 50
        let mut put_entry = |tag: u16, off: u32, count: u32, val: u32| {
            b.extend_from_slice(&tag.to_le_bytes());
            b.extend_from_slice(&2u16.to_le_bytes()); // ASCII
            b.extend_from_slice(&count.to_le_bytes());
            let _ = off;
            b.extend_from_slice(&val.to_le_bytes());
        };
        put_entry(0x010F, 0, 6, (data_start) as u32); // Make @50 "Canon\0"
        put_entry(0x0110, 0, 7, (data_start + 6) as u32); // Model @56 "EOS R5\0"(7)
        put_entry(0x0132, 0, 20, (data_start + 13) as u32); // DateTime @63
        b.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
        b.extend_from_slice(b"Canon\0");
        b.extend_from_slice(b"EOS R5\0");
        b.extend_from_slice(b"2026:01:15 10:00:00\0");
        b
    }

    #[test]
    fn parses_tiff_metadata() {
        let data = build_tiff();
        assert_eq!(data.len(), 83);
        let m = parse_tiff(&data).expect("parse");
        assert_eq!(m.make.as_deref(), Some("Canon"));
        assert_eq!(m.model.as_deref(), Some("EOS R5"));
        assert_eq!(m.capture_time.as_deref(), Some("2026-01-15 10:00:00"));
    }

    #[test]
    fn exif_write_roundtrip() {
        use std::io::Cursor;
        let meta = Meta {
            make: Some("Canon".into()),
            model: Some("EOS R5".into()),
            capture_time: Some("2026-01-15 10:00:00".into()),
            iso: Some(400),
            exposure_time: Some("1/125".into()),
            f_number: Some(2.8),
            lens: Some("RF 24-105".into()),
            orientation: 6, // written value must be reset to 1
            ..Default::default()
        };
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([200, 120, 40]));
        let mut buf: Vec<u8> = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(Cursor::new(&mut buf), 90);
        enc.encode_image(&image::DynamicImage::ImageRgb8(img))
            .unwrap();
        let injected = inject_into_jpeg(buf, &meta);
        let parsed = parse_metadata_bytes(&injected).expect("re-parse injected EXIF");
        assert_eq!(parsed.make.as_deref(), Some("Canon"));
        assert_eq!(parsed.model.as_deref(), Some("EOS R5"));
        assert_eq!(parsed.capture_time.as_deref(), Some("2026-01-15 10:00:00"));
        assert_eq!(parsed.iso, Some(400));
        assert_eq!(parsed.exposure_time.as_deref(), Some("1/125"));
        assert!((parsed.f_number.unwrap_or(0.0) - 2.8).abs() < 0.01);
        assert_eq!(parsed.lens.as_deref(), Some("RF 24-105"));
        assert_eq!(parsed.orientation, 1);
    }

    #[test]
    fn embedded_jpeg_picks_largest_cr2_strip_over_thumbnail() {
        // Layout: IFD0 { SubIFDs -> SubIFD, 0x0201/0x0202 thumbnail },
        // SubIFD { Compression=6, StripOffsets/StripByteCounts (full JPEG),
        //          Make="Sony" }, then thumb bytes, then big JPEG, then "Sony\0".
        let thumb: Vec<u8> = std::iter::once(0xFF)
            .chain(std::iter::once(0xD8))
            .chain(std::iter::repeat_n(0x11, 18))
            .collect(); // 20 bytes
        let mut big: Vec<u8> = vec![0xFF, 0xD8];
        big.extend(std::iter::repeat_n(0x22, 298)); // 300 bytes total
        let subifd_off = 8 + 2 + 3 * 12 + 4; // 50
        let thumb_off = subifd_off + 2 + 4 * 12 + 4; // 104
        let big_off = thumb_off + thumb.len();
        let make_off = big_off + big.len();

        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(b"II");
        b.extend_from_slice(&42u16.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 (3 entries)
        b.extend_from_slice(&3u16.to_le_bytes());
        let entry = |tag: u16, typ: u16, count: u32, val: u32, buf: &mut Vec<u8>| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };
        entry(0x014A, 4, 1, subifd_off as u32, &mut b);
        entry(0x0201, 4, 1, thumb_off as u32, &mut b);
        entry(0x0202, 4, 1, thumb.len() as u32, &mut b);
        b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(b.len(), subifd_off);
        // SubIFD (4 entries)
        b.extend_from_slice(&4u16.to_le_bytes());
        entry(0x0103, 3, 1, 6, &mut b); // Compression=6 (inline SHORT in low bytes)
        entry(0x0111, 4, 1, big_off as u32, &mut b); // StripOffsets
        entry(0x0117, 4, 1, big.len() as u32, &mut b); // StripByteCounts
        entry(0x010F, 2, 5, make_off as u32, &mut b); // Make -> external "Sony\0"
        b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(b.len(), thumb_off);
        b.extend_from_slice(&thumb);
        b.extend_from_slice(&big);
        b.extend_from_slice(b"Sony\0");
        assert_eq!(b.len(), make_off + 5);

        // Parser walks SubIFD and finds Make there.
        let meta = parse_tiff(&b).expect("parse");
        assert_eq!(meta.make.as_deref(), Some("Sony"));

        // Extraction picks the large strip JPEG, not the thumbnail.
        let dir = std::env::temp_dir().join(format!("rawcon-exif-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("DSC0001.CR2");
        std::fs::write(&path, &b).unwrap();
        let got = extract_embedded_jpeg(&path).expect("embedded jpeg");
        assert_eq!(got, big);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exif_ifd_beyond_64k_triggers_fallback() {
        // TIFF (direct, not JPEG-wrapped) where ExifIFD lives past 64 KiB:
        // IFD0 { Make="Canon", ExifIFD -> 70000 }, ExifIFD { ISO=400,
        // DateTimeOriginal="2026:01:15 10:00:00" }. The 64 KiB fast head
        // must report truncated and miss ISO; extract_metadata must fall
        // back to the 1 MiB read and recover everything.
        const EXIF_OFF: usize = 70_000;
        let mut b: Vec<u8> = Vec::new();
        b.extend_from_slice(b"II");
        b.extend_from_slice(&42u16.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 2 entries, external Make string right after the IFD.
        let ifd0_end = 8 + 2 + 2 * 12 + 4; // 38
        b.extend_from_slice(&2u16.to_le_bytes());
        let entry = |tag: u16, typ: u16, count: u32, val: u32, buf: &mut Vec<u8>| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };
        entry(0x010F, 2, 6, ifd0_end as u32, &mut b); // Make -> @38
        entry(0x8769, 4, 1, EXIF_OFF as u32, &mut b); // ExifIFD -> @70000
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(b"Canon\0");
        assert_eq!(b.len(), ifd0_end + 6);
        b.resize(EXIF_OFF, 0);
        // ExifIFD: ISO (SHORT inline) + DateTimeOriginal (external string).
        let dto_off = EXIF_OFF + 2 + 2 * 12 + 4;
        b.extend_from_slice(&2u16.to_le_bytes());
        entry(0x8827, 3, 1, 400, &mut b);
        entry(0x9003, 2, 20, dto_off as u32, &mut b);
        b.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(b.len(), dto_off);
        b.extend_from_slice(b"2026:01:15 10:00:00\0");
        assert_eq!(b.len(), dto_off + 20);

        // Fast 64 KiB head: truncated, ISO/DateTimeOriginal unreachable.
        let head = &b[..64 * 1024];
        let (fast, truncated) = parse_metadata_bytes_trunc(head);
        assert!(truncated, "64 KiB head must report truncation");
        let fast = fast.expect("IFD0 Make still parses");
        assert_eq!(fast.make.as_deref(), Some("Canon"));
        assert_eq!(fast.iso, None);

        // Full-buffer parse and the file-level fallback both recover EXIF.
        let (full, full_trunc) = parse_metadata_bytes_trunc(&b);
        assert!(!full_trunc);
        assert_eq!(full.expect("full parse").iso, Some(400));

        let dir = std::env::temp_dir().join(format!("rawcon-exif64k-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("DSC0001.ARW");
        std::fs::write(&path, &b).unwrap();
        let fallbacks_before = exif_1mb_fallback_count();
        let meta = extract_metadata(&path);
        // P2-5: the 1 MiB retry must be counted.
        assert!(exif_1mb_fallback_count() > fallbacks_before);
        assert_eq!(meta.make.as_deref(), Some("Canon"));
        assert_eq!(meta.iso, Some(400));
        assert_eq!(meta.capture_time.as_deref(), Some("2026-01-15 10:00:00"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
