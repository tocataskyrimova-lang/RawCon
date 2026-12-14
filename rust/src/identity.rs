//! Fast stat identity (no file-body hashing) and ID generators.
//!
//! Rust-native equivalent of the Python `stat_digest` scheme: blake2b-512
//! truncated to 32 bytes for digests. Frame/asset IDs also use blake2b
//! (Rust standalone system; IDs only need internal consistency).

use std::path::Path;

use blake2::{Blake2b512, Digest};

fn blake_hex(data: &[u8]) -> String {
    let out = Blake2b512::digest(data);
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// 64-hex-char identity digest for `(relative_path, size, mtime_ns)`.
pub fn stat_digest(relative_path: &str, file_size: u64, mtime_ns: i128) -> String {
    blake_hex(format!("{relative_path}|{file_size}|{mtime_ns}").as_bytes())[..64].to_string()
}

#[allow(dead_code)] // kept as the canonical stat->id API (tests + parity reference)
pub fn make_photo_id_from_stat(relative_path: &str, file_size: u64, mtime_ns: i128) -> String {
    make_photo_id_from_digest(&stat_digest(relative_path, file_size, mtime_ns))
}

/// Derive the photo id from an already-computed [`stat_digest`] (В1-7:
/// callers that need both must not pay for the digest twice).
pub fn make_photo_id_from_digest(digest: &str) -> String {
    format!("PHO_{}", digest[..16.min(digest.len())].to_uppercase())
}

/// Quick content fingerprint without reading a multi-GB RAW whole:
/// blake2b over `size || first 64 KiB || last 64 KiB`. Reliably separates
/// different frames (even same-named `DSC0001.ARW` from different cards)
/// at a fraction of a millisecond on cached media. Returns an empty
/// string when the file cannot be read — callers treat empty as "no sig"
/// and never dedup on it.
pub fn quick_content_sig(path: &Path, size: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};

    const EDGE: u64 = 64 * 1024;
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut h = Blake2b512::new();
    h.update(size.to_le_bytes());
    let read_edge = |f: &mut std::fs::File, len: usize, h: &mut Blake2b512| -> bool {
        let mut buf = vec![0u8; len];
        let mut done = 0usize;
        while done < len {
            match f.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(_) => return false,
            }
        }
        buf.truncate(done);
        h.update(&buf);
        true
    };
    if !read_edge(&mut f, size.min(EDGE) as usize, &mut h) {
        return String::new();
    }
    if size > EDGE {
        if f.seek(SeekFrom::Start(size - EDGE)).is_err() {
            return String::new();
        }
        if !read_edge(&mut f, EDGE as usize, &mut h) {
            return String::new();
        }
    }
    let out = h.finalize();
    out[..32].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn make_frame_id(seed: &str) -> String {
    format!("FRM_{}", blake_hex(seed.as_bytes())[..16].to_uppercase())
}

pub fn make_asset_id(digest: &str, role: &str) -> String {
    format!(
        "AST_{}",
        blake_hex(format!("{digest}:{role}").as_bytes())[..16].to_uppercase()
    )
}

pub fn blake_hex_short(data: &[u8], n_hex: usize) -> String {
    blake_hex(data)[..n_hex].to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_identity_deterministic() {
        let a = make_photo_id_from_stat("2026/a/DSC1.ARW", 10, 5);
        assert_eq!(a, make_photo_id_from_stat("2026/a/DSC1.ARW", 10, 5));
        assert_ne!(a, make_photo_id_from_stat("2026/a/DSC2.ARW", 10, 5));
        assert!(a.starts_with("PHO_"));
        assert_eq!(stat_digest("x", 1, 2).len(), 64);
        // В1-7: exactly the old algorithm, from a precomputed digest.
        assert_eq!(
            make_photo_id_from_digest(&stat_digest("2026/a/DSC1.ARW", 10, 5)),
            a
        );
    }

    #[test]
    fn quick_sig_same_content_equal_and_middle_differs() {
        let dir = std::env::temp_dir().join(format!("rawcon-quicksig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // >128 KiB so head/tail edges are disjoint. The sig covers size +
        // first 64 KiB + last 64 KiB only: a difference in the tail must
        // change it, a difference in the ignored middle must not (that is
        // the documented trade-off of the quick fingerprint).
        let data = vec![0xABu8; 300_000];
        let p1 = dir.join("a.bin");
        std::fs::write(&p1, &data).unwrap();
        let p2 = dir.join("b.bin");
        std::fs::write(&p2, &data).unwrap();
        let mut tail_changed = data.clone();
        tail_changed[299_000] = 0xCD;
        let p3 = dir.join("c.bin");
        std::fs::write(&p3, &tail_changed).unwrap();
        let mut middle_changed = data.clone();
        middle_changed[150_000] = 0xCD;
        let p4 = dir.join("d.bin");
        std::fs::write(&p4, &middle_changed).unwrap();
        let big = 300_000u64;
        assert_eq!(quick_content_sig(&p1, big), quick_content_sig(&p2, big));
        assert_ne!(quick_content_sig(&p1, big), quick_content_sig(&p3, big));
        assert_eq!(quick_content_sig(&p1, big), quick_content_sig(&p4, big));
        assert_eq!(quick_content_sig(&p1, big).len(), 64);
        // Small file (head == whole file) and missing file.
        let small = dir.join("small.bin");
        std::fs::write(&small, b"tiny").unwrap();
        assert_eq!(quick_content_sig(&small, 4).len(), 64);
        assert!(quick_content_sig(&dir.join("missing.bin"), 10).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
