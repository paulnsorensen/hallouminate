//! Marks a crates.io build as a release build.
//!
//! `cargo package` writes `.cargo_vcs_info.json` into every packaged crate,
//! so its presence means that this source came from a published package, not
//! from a git checkout. An explicit `HALLOUMINATE_RELEASE_CHANNEL` wins.

use std::path::PathBuf;

#[path = "src/release_marker.rs"]
mod release_marker;

use release_marker::{SourceOrigin, crates_io_marker};

const MARKER: &str = "HALLOUMINATE_RELEASE_CHANNEL";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/release_marker.rs");
    println!("cargo:rerun-if-env-changed={MARKER}");
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        return;
    };
    let origin = if PathBuf::from(manifest_dir)
        .join(".cargo_vcs_info.json")
        .is_file()
    {
        SourceOrigin::Packaged
    } else {
        SourceOrigin::Checkout
    };
    let explicit = std::env::var_os(MARKER);
    let Some(marker) = crates_io_marker(explicit.as_deref(), origin) else {
        return;
    };
    println!("cargo:rustc-env={MARKER}={marker}");
}
