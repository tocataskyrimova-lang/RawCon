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
    Bytes(Vec<u8>),
}

struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn u16(&self, off: usize) -> Option<u16> {
        let b = self.data.get(off..off + 2)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }
    fn u32(&self, off: usize) -> Option<u32> {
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
            let (Some(tag), Some(typ), Some(cnt)) = (self.u16(e), self.u16(e + 2), self.u32(e + 4)) else {
                continue;
            };
            if tag == 0x8769 {
                if let Some(v) = self.u32(e + 8) {
                    sub_ifds.push(v as usize);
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
                            let n = if signed { self.i32(o)? as i64 } else { self.u32(o)? as i64 };
                            let d = if signed { self.i32(o + 4)? as i64 } else { self.u32(o + 4)? as i64 };
                            Some((n, d))
                        })
                        .collect(),
                ),
                _ => Val::Bytes(raw.to_vec()),
            };
            out.push((tag, val));
        }
        sub_ifds
    }

    fn parse_all_ifds(&self) -> Vec<(u16, Val)> {
        let mut out: Vec<(u16, Val)> = Vec::new();
        let mut offset = match self.u32(4) {
            Some(v) => v as usize,
            None => return out,
        };
        let mut seen: Vec<usize> = Vec::new();
        for _ in 0..6 {
            if offset == 0 || seen.contains(&offset) {
                break;
            }
            seen.push(offset);
            let subs = self.ifd_tags(offset, &mut out);
            for s in subs {
                if !seen.contains(&s) {
                    self.ifd_tags(s, &mut out);
                }
            }
            offset = match self.u16(offset + 2 + 12 * (self.u16(offset).unwrap_or(0) as usize)) {
                Some(v) => v as usize,
                None => break,
            };
            // next-IFD offset is u32 at entries end; handled below via direct read
            break;
        }
        // Walk subsequent IFDs properly (u32 next offset after entries).
        let mut offset = self.u32(4).unwrap_or(0) as usize;
        let mut guard = 0;
        while offset != 0 && guard < 6 {
            guard += 1;
            let count = self.u16(offset).unwrap_or(0) as usize;
            let next_pos = offset + 2 + count * 12;
            offset = self.u32(next_pos).unwrap_or(0) as usize;
            if offset == 0 {
                break;
            }
            if seen.contains(&offset) {
                break;
            }
            seen.push(offset);
            let subs = self.ifd_tags(offset, &mut out);
            for s in subs {
                if !seen.contains(&s) {
                    self.ifd_tags(s, &mut out);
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

fn get_str<'m>(map: &'m HashMap<u16, Val>, tag: u16) -> Option<String> {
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
            if len < 2 || i + 2 + len > data.len() + 2 {
                break;
            }
            let seg = data.get(i + 4..i + 2 + len).unwrap_or(&[]);
            if marker == 0xE1 && seg.len() >= 6 && &seg[..6] == b"Exif\0\0" {
                return parse_tiff(&seg[6..]);
            }
            i += 2 + len;
        }
        return None;
    }
    parse_tiff(data)
}

fn parse_tiff(data: &[u8]) -> Option<Meta> {
    if data.len() < 8 {
        return None;
    }
    let le = match &data[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff { data, le };
    if t.u16(2)? != 42 {
        return None;
    }
    Some(meta_from_tags(t.parse_ifds_with_next()))
}

/// Full metadata extraction with mtime capture-time fallback (as Python).
pub fn extract_metadata(path: &Path) -> Meta {
    let mut meta = Meta::default();
    if let Ok(head) = read_head(path, 1 << 20) {
        if let Some(m) = parse_metadata_bytes(&head) {
            meta = m;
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

/// Extract an embedded JPEG preview (TIFF JPEGInterchangeFormat) if present.
pub fn extract_embedded_jpeg(path: &Path) -> Option<Vec<u8>> {
    let head = read_head(path, 1 << 20).ok()?;
    if head.len() < 8 {
        return None;
    }
    let le = match &head[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let t = Tiff { data: &head, le };
    // Scan all IFDs for 0x0201/0x0202 pair.
    let mut offset = t.u32(4)? as usize;
    let mut guard = 0;
    while offset != 0 && guard < 8 {
        guard += 1;
        let count = t.u16(offset)? as usize;
        let mut jpeg_off: Option<usize> = None;
        let mut jpeg_len: Option<usize> = None;
        for i in 0..count {
            let e = offset + 2 + i * 12;
            match t.u16(e) {
                Some(0x0201) => jpeg_off = t.u32(e + 8).map(|v| v as usize),
                Some(0x0202) => jpeg_len = t.u32(e + 8).map(|v| v as usize),
                _ => {}
            }
        }
        if let (Some(off), Some(len)) = (jpeg_off, jpeg_len) {
            if len > 0 && len < 64 * 1024 * 1024 {
                let mut f = std::fs::File::open(path).ok()?;
                f.seek(SeekFrom::Start(off as u64)).ok()?;
                let mut buf = vec![0u8; len];
                if f.read_exact(&mut buf).is_ok()
                    && buf.len() >= 4
                    && buf[0] == 0xFF
                    && buf[1] == 0xD8
                {
                    return Some(buf);
                }
            }
        }
        let next_pos = offset + 2 + count * 12;
        offset = t.u32(next_pos)? as usize;
    }
    None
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
}
