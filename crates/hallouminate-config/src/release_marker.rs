//! Decides the release marker that `build.rs` emits.
//!
//! `build.rs` includes this file with `#[path]`. The crate includes it under
//! `cfg(test)`, because Cargo cannot run tests that sit in a build script.

use std::ffi::OsStr;

/// Where the crate source came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceOrigin {
    /// `cargo package` wrote `.cargo_vcs_info.json` into the source.
    Packaged,
    /// A git checkout or any other source without that file.
    Checkout,
}

/// Returns the marker that `build.rs` must emit, or `None` to emit nothing.
///
/// A non-empty explicit marker wins, and `build.rs` then emits nothing. Else
/// a packaged source gets `crates-io`.
pub fn crates_io_marker(explicit: Option<&OsStr>, origin: SourceOrigin) -> Option<&'static str> {
    if explicit.is_some_and(|value| !value.is_empty()) {
        return None;
    }
    match origin {
        SourceOrigin::Packaged => Some("crates-io"),
        SourceOrigin::Checkout => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_source_without_explicit_marker_gets_crates_io() {
        assert_eq!(
            crates_io_marker(None, SourceOrigin::Packaged),
            Some("crates-io")
        );
    }

    #[test]
    fn empty_explicit_marker_does_not_block_crates_io() {
        assert_eq!(
            crates_io_marker(Some(OsStr::new("")), SourceOrigin::Packaged),
            Some("crates-io")
        );
    }

    #[test]
    fn explicit_marker_wins_over_a_packaged_source() {
        assert_eq!(
            crates_io_marker(Some(OsStr::new("stable")), SourceOrigin::Packaged),
            None
        );
    }

    #[test]
    fn checkout_gets_no_marker() {
        assert_eq!(crates_io_marker(None, SourceOrigin::Checkout), None);
        assert_eq!(
            crates_io_marker(Some(OsStr::new("")), SourceOrigin::Checkout),
            None
        );
    }
}
