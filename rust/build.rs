//! Build script: stamp the binary with the source revision.
//!
//! No external crates: the commit is read with the `git` CLI when the crate
//! lives inside a checkout and falls back to "unknown" otherwise (e.g. a
//! source tarball). The stamp lets the Web UI and `--deploy` compare the
//! binary in a portable node against the one that produced it.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rerun-if-changed=../.git/refs");

    let commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=RAWCON_COMMIT={commit}");
}
