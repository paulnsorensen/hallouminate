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
    lines: Vec<usize>,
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
        let Ok(line) = usize::try_from(rg_hit.line) else {
            continue;
        };
        let entry = by_file
            .entry(rg_hit.file_ref.as_str())
            .or_insert_with(|| FileMatch {
                terms: Vec::new(),
                lines: Vec::new(),
            });
        entry.lines.push(line);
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
        let FileMatch {
            terms: _,
            mut lines,
        } = found;
        lines.sort_unstable();
        let Some(hit) = window_hit(corpus_key, file_ref, lines).await else {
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
    matched_line: usize,
    last_line: usize,
    mtime_ms: i64,
}

enum BoundedLine<'a> {
    Text(&'a str),
    Eof,
    ByteLimit,
    SplitCodePoint,
    Invalid,
}

fn read_bounded_line<'a>(
    reader: &mut BufReader<std::io::Take<impl Read>>,
    bytes: &'a mut Vec<u8>,
) -> BoundedLine<'a> {
    bytes.clear();
    let Ok(count) = reader.read_until(b'\n', bytes) else {
        return BoundedLine::Invalid;
    };
    let capped = reader.get_ref().limit() == 0;
    if count == 0 {
        return if capped {
            BoundedLine::ByteLimit
        } else {
            BoundedLine::Eof
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            let text = match text.strip_suffix('\n') {
                Some(text) => text.strip_suffix('\r').unwrap_or(text),
                None => text,
            };
            BoundedLine::Text(text)
        }
        Err(error) if capped && error.error_len().is_none() => BoundedLine::SplitCodePoint,
        Err(_error) => BoundedLine::Invalid,
    }
}

/// Reads one window without following symlinks. Match lines must be sorted.
fn read_window(root: &Path, file_ref: &str, match_lines: &[usize]) -> Option<LineWindow> {
    let &first_line = match_lines.first()?;
    if first_line == 0 {
        return None;
    }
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
    let mut bytes = Vec::new();
    let mut window: Vec<String> = Vec::new();
    let mut number = 0;
    let mut header = String::new();
    let mut matched_line = first_line;
    let mut start = first_line.saturating_sub(WINDOW_RADIUS).max(1);
    let mut wanted_end = first_line.saturating_add(WINDOW_RADIUS);
    // The closing fence can fall outside the window for a match inside the header.
    while number < wanted_end || !header.is_empty() {
        let text = match read_bounded_line(&mut reader, &mut bytes) {
            BoundedLine::Text(text) => text,
            BoundedLine::Eof => break,
            BoundedLine::ByteLimit => {
                if !header.is_empty() {
                    window.clear();
                }
                break;
            }
            BoundedLine::SplitCodePoint if matched_line != first_line => break,
            BoundedLine::SplitCodePoint | BoundedLine::Invalid => {
                let capped = reader.get_ref().limit() == 0;
                let capped_header = capped && !header.is_empty();
                let capped_before_body =
                    capped && matched_line != first_line && number < matched_line;
                if number < wanted_end && !capped_header && !capped_before_body {
                    return None;
                }
                window.clear();
                break;
            }
        };
        number += 1;
        if (start..=wanted_end).contains(&number) {
            window.push(truncate_line(text).to_string());
        }
        if number == 1
            && is_frontmatter_fence(text)
            && detect_format(relative, text.as_bytes()) == Some(Format::Markdown)
        {
            header.push_str("---\n");
        } else if !header.is_empty() {
            header.push_str(text);
            header.push('\n');
            if !is_frontmatter_fence(text) {
                continue;
            }
            let parsed = !window.is_empty() && split_frontmatter(&header).0.is_some();
            header.clear();
            if !parsed {
                continue;
            }
            window.clear();
            if first_line > number {
                continue;
            }
            let next_match = match_lines.partition_point(|&line| line <= number);
            let Some(&line) = match_lines.get(next_match) else {
                continue;
            };
            matched_line = line;
            start = line.saturating_sub(WINDOW_RADIUS).max(number + 1);
            wanted_end = line.saturating_add(WINDOW_RADIUS);
        }
    }
    let last_line = if matched_line != first_line && number < matched_line {
        window.clear();
        matched_line = first_line;
        first_line
    } else {
        number.min(wanted_end)
    };
    Some(LineWindow {
        lines: window,
        matched_line,
        last_line,
        mtime_ms,
    })
}

async fn window_hit(
    corpus_key: &CorpusKey,
    file_ref: &str,
    match_lines: Vec<usize>,
) -> Option<SearchHit> {
    let root = corpus_key.canonical_root.clone();
    let owned_ref = file_ref.to_string();
    let read = tokio::task::spawn_blocking(move || read_window(&root, &owned_ref, &match_lines))
        .await
        .ok()??;
    let LineWindow {
        lines,
        matched_line: line,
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
                read_window(dir.path(), file.to_str().expect("path"), &[1]).expect("keep hit");
            assert_eq!(window.lines, expected, "{body:?}");
            assert!(super::split_frontmatter(body).0.is_some());
        }
    }

    #[test]
    fn fallback_withholds_unresolved_header_but_keeps_hit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("page.md");
        let window = || {
            read_window(dir.path(), file.to_str().expect("path"), &[1])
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

    #[test]
    fn fallback_keeps_the_best_completed_match_when_the_byte_cap_splits_utf8() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("page.md");
        let prefix = "---\nowner: Match\n---\n# Match\nContext\n";
        let cap = usize::try_from(MAX_READ_BYTES).expect("read limit");
        let padding = "x".repeat(cap - prefix.len() - 1);
        std::fs::write(&file, format!("{prefix}{padding}é\n# Later\n")).expect("split character");
        let path = file.to_str().expect("path");

        let window = read_window(dir.path(), path, &[2, 4]).expect("keep body match");
        assert_eq!(window.lines, ["# Match", "Context"]);
        assert_eq!(window.matched_line, 4);
        assert_eq!(window.last_line, 5);

        let window = read_window(dir.path(), path, &[2, 7]).expect("keep header match");
        assert!(window.lines.is_empty());
        assert_eq!(window.matched_line, 2);
        assert_eq!(window.last_line, 2);
    }
}
