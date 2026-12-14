//! Lexical fallback for files with no indexed rows.
//!
//! Ripgrep matches files the index does not know yet, for example on a
//! fresh worktree. This module turns those matches into line-window hits
//! so that ground returns something useful before the first catch-up ends.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use crate::common::{CorpusKey, epoch_millis, file_name};
use crate::corpus::sandbox::open_existing_file_no_follow;
use crate::corpus::{is_frontmatter_fence, split_frontmatter};
use crate::indexer::{Format, SearchHit, detect_format};

use super::ripgrep::RipgrepHit;

/// Lines kept on each side of the first matching line.
const WINDOW_RADIUS: usize = 3;

/// Bytes read from the start of one file. A match beyond this offset gets no hit.
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

/// Characters kept from one window line.
const MAX_LINE_CHARS: usize = 512;

struct FileMatch {
    terms: Vec<String>,
    first_line: u64,
}

/// Builds one line-window hit per matched file.
///
/// Files with more distinct matched terms come first. Ties break on path.
/// A file that cannot be read as UTF-8 text is skipped. The returned hits
/// carry `score` `0.0`; the caller assigns the final score.
pub(super) async fn line_window_hits(
    corpus_key: &CorpusKey,
    rg_hits: &[RipgrepHit],
    limit: usize,
) -> Vec<SearchHit> {
    let mut by_file: BTreeMap<&str, FileMatch> = BTreeMap::new();
    for rg_hit in rg_hits {
        let entry = by_file
            .entry(rg_hit.file_ref.as_str())
            .or_insert_with(|| FileMatch {
                terms: Vec::new(),
                first_line: rg_hit.line,
            });
        entry.first_line = entry.first_line.min(rg_hit.line);
        for term in &rg_hit.matched {
            if !entry.terms.contains(term) {
                entry.terms.push(term.clone());
            }
        }
    }
    let mut ordered: Vec<(&str, FileMatch)> = Vec::with_capacity(by_file.len());
    for (file_ref, found) in by_file {
        ordered.push((file_ref, found));
    }
    ordered.sort_by_key(|(_, found)| std::cmp::Reverse(found.terms.len()));

    let mut hits = Vec::new();
    for (file_ref, found) in ordered {
        if hits.len() == limit {
            break;
        }
        let Some(hit) = window_hit(corpus_key, file_ref, found.first_line).await else {
            continue;
        };
        hits.push(hit);
    }
    hits
}

fn truncate_line(text: &str) -> &str {
    match text.char_indices().nth(MAX_LINE_CHARS) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Splits `file_ref` into the directory to open and the path below it. A
/// corpus root that names one file opens through its parent directory.
fn split_under_root<'a>(root: &'a Path, file_ref: &'a Path) -> Option<(&'a Path, &'a Path)> {
    if file_ref == root {
        let name = file_ref.file_name()?;
        return Some((root.parent()?, Path::new(name)));
    }
    let relative = file_ref.strip_prefix(root).ok()?;
    Some((root, relative))
}

struct LineWindow {
    lines: Vec<String>,
    last_line: usize,
    mtime_ms: i64,
}

/// Reads lines `start..=wanted_end` through the no-follow opener. Returns
/// `None` when the file is not a plain readable UTF-8 text file under `root`.
fn read_window(root: &Path, file_ref: &str, start: usize, wanted_end: usize) -> Option<LineWindow> {
    let (base, relative) = split_under_root(root, Path::new(file_ref))?;
    let file = open_existing_file_no_follow(base, relative).ok()?;
    let mtime_ms = match file.metadata() {
        Ok(metadata) => metadata.modified().ok().and_then(epoch_millis).unwrap_or(0),
        Err(error) => {
            tracing::debug!(
                target: "hallouminate::search",
                err = %error,
                file_ref,
                "fallback file metadata unavailable"
            );
            0
        }
    };
    let mut reader = BufReader::new(file.take(MAX_READ_BYTES));
    let mut lines = reader.by_ref().lines();
    let mut window: Vec<String> = Vec::new();
    let mut number = 0;
    let mut header = String::new();
    // The closing fence can fall outside the window for a match inside the header.
    while number < wanted_end || !header.is_empty() {
        let Some(next) = lines.next() else {
            if !header.is_empty() && reader.get_ref().limit() == 0 {
                window.clear();
            }
            break;
        };
        let Ok(text) = next else {
            // The byte limit can split a character after a valid match.
            let capped_header = !header.is_empty() && reader.get_ref().limit() == 0;
            if number < wanted_end && !capped_header {
                return None;
            }
            window.clear();
            break;
        };
        number += 1;
        if (start..=wanted_end).contains(&number) {
            window.push(truncate_line(&text).to_string());
        }
        if number == 1
            && is_frontmatter_fence(&text)
            && detect_format(relative, text.as_bytes()) == Some(Format::Markdown)
        {
            header.push_str("---\n");
        } else if !header.is_empty() {
            header.push_str(&text);
            header.push('\n');
            if is_frontmatter_fence(&text) {
                if !window.is_empty() && split_frontmatter(&header).0.is_some() {
                    window.clear();
                }
                header.clear();
            }
        }
    }
    Some(LineWindow {
        lines: window,
        last_line: number.min(wanted_end),
        mtime_ms,
    })
}

async fn window_hit(corpus_key: &CorpusKey, file_ref: &str, line: u64) -> Option<SearchHit> {
    let line = usize::try_from(line).ok()?;
    if line == 0 {
        return None;
    }
    let start = line.saturating_sub(WINDOW_RADIUS).max(1);
    let wanted_end = line + WINDOW_RADIUS;
    let root = corpus_key.canonical_root.clone();
    let owned_ref = file_ref.to_string();
    let read =
        tokio::task::spawn_blocking(move || read_window(&root, &owned_ref, start, wanted_end))
            .await
            .ok()??;
    let LineWindow {
        lines,
        last_line,
        mtime_ms,
    } = read;
    if last_line < line {
        return None;
    }
    let start = last_line + 1 - lines.len();
    let (start, last_line, text) = if start > line {
        // The only known match was in the header, not the body after it.
        (line, line, String::new())
    } else {
        (start, last_line, lines.join("\n"))
    };
    Some(SearchHit {
        chunk_id: format!("lexical-fallback:{file_ref}:{start}"),
        corpus_key: corpus_key.clone(),
        file_ref: file_ref.to_string(),
        heading_path: Vec::new(),
        line_start: start,
        line_end: last_line,
        search_text: text.clone(),
        text,
        summary: file_name(file_ref),
        keywords: Vec::new(),
        status: None,
        last_verified: None,
        score: 0.0,
        mtime_ms,
        claim_marks: Vec::new(),
        structure: None,
        overlap_bytes: 0,
        z_score: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{MAX_READ_BYTES, read_window};

    #[test]
    fn fallback_uses_the_same_fences_as_indexing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("page.md");
        for (body, expected) in [
            ("---\r\r\nowner: private\n---\n# Match\n", &["# Match"][..]),
            ("---\nowner: private\n---\r\r\n# Match\n", &["# Match"]),
            ("---\nowner: private\n---\r", &[]),
            ("---\nowner: [private]\n---\n# Match\n", &["# Match"]),
        ] {
            std::fs::write(&file, body).expect("write header");
            let window =
                read_window(dir.path(), file.to_str().expect("path"), 1, 4).expect("keep hit");
            assert_eq!(window.lines, expected, "{body:?}");
            assert!(super::split_frontmatter(body).0.is_some());
        }
    }

    #[test]
    fn fallback_withholds_unresolved_header_but_keeps_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("page.md");
        let window = || {
            read_window(dir.path(), file.to_str().expect("path"), 1, 4)
                .expect("keep the hit")
                .lines
        };
        let prefix = "---\nowner: private\nother: value\nmore: detail\n";
        std::fs::write(&file, prefix).expect("plain Markdown");
        assert_eq!(window()[1], "owner: private");

        let padding = "x".repeat(usize::try_from(MAX_READ_BYTES).expect("read limit"));
        std::fs::write(&file, format!("{prefix}padding: {padding}\n---\n# Title\n"))
            .expect("oversized header");
        assert!(window().is_empty());

        std::fs::write(&file, [prefix.as_bytes(), b"\xff"].concat()).expect("invalid lookahead");
        assert!(window().is_empty());

        let prefix = "---\nowner: private\nnotes: ";
        let padding = &padding[..padding.len() - prefix.len() - 1];
        std::fs::write(&file, format!("{prefix}{padding}é\n---\n")).expect("split character");
        assert!(window().is_empty());
    }
}
