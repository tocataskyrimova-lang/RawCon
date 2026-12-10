//! Fast stat identity (no file-body hashing) and ID generators.
//!
//! Rust-native equivalent of the Python `stat_digest` scheme: blake2b-512
//! truncated to 32 bytes for digests. Frame/asset IDs also use blake2b
//! (Rust standalone system; IDs only need internal consistency).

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
    format!("PHO_{}", &digest[..16.min(digest.len())].to_uppercase())
}

pub fn make_frame_id(seed: &str) -> String {
    format!("FRM_{}", &blake_hex(seed.as_bytes())[..16].to_uppercase())
}

pub fn make_asset_id(digest: &str, role: &str) -> String {
    format!(
        "AST_{}",
        &blake_hex(format!("{digest}:{role}").as_bytes())[..16].to_uppercase()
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
}
