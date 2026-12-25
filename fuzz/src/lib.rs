//! Invariants that the fuzz targets check on each input.
//!
//! Each check states a documented contract of a hallouminate-domain parser.
//! A panic, an index-out-of-bounds, or a failed assertion is a finding.

use std::collections::HashSet;
use std::path::{Component, Path};

use hallouminate_domain::corpus::index_md::{INDEX_END_MARKER, INDEX_START_MARKER, inject_block};
use hallouminate_domain::corpus::{
    LineRange, MarkdownChunker, MatchError, Position, RangeError, RstChunker, SlugResolution,
    extract_claim_marks, extract_keywords, extract_summary, find_wikilinks, lint_claim_marks,
    lint_frontmatter, lint_markdown, lint_wikilinks, make_snippet, normalize_slug,
    replace_line_range, replace_unique_match, resolve_slug, safe_relative_path,
    splice_under_heading, split_frontmatter, strip_claim_marks,
};
use hallouminate_domain::footnotes::{FootnoteMode, apply_footnote_mode, extract_footnotes};
use hallouminate_domain::search::phrase::{
    MAX_PHRASE_CHARS, PhraseError, collapse_whitespace, validate_phrase,
};
use hallouminate_domain::search::terms::split_terms;
use text_splitter::Characters;

const MAX_HEADING_DEPTH: usize = 3;
const SNIPPET_CAP: usize = 240;
const SUMMARY_CAP: usize = 280;
const DEFAULT_BODY: &str = "inserted line\n";
const INDEX_BODY: &str = "- [Page](page.md)\n";
const KNOWN_PATHS: [&str; 5] = [
    "index.md",
    "architecture.md",
    "docs/architecture.md",
    "a/b/c.md",
    "Claim-Provenance-Marks.md",
];
const MAX_DERIVED_PATHS: usize = 8;

fn newline_count(text: &str) -> usize {
    text.bytes().filter(|byte| *byte == b'\n').count()
}

fn physical_lines(text: &str) -> usize {
    text.split_inclusive('\n').count()
}

/// `strip_claim_marks` keeps the line count, leaves no claim mark, and is
/// idempotent. Extracted marks point at real body lines in line order.
pub fn check_claim_marks(text: &str) {
    let stripped = strip_claim_marks(text);
    assert_eq!(
        newline_count(&stripped),
        newline_count(text),
        "strip_claim_marks changed the line count"
    );
    assert!(
        stripped.len() <= text.len(),
        "strip_claim_marks grew the text"
    );

    let lines = physical_lines(text);
    let mut previous = 0;
    for mark in extract_claim_marks(text) {
        assert!(
            (1..=lines).contains(&mark.line),
            "claim mark line {} is outside 1..={lines}",
            mark.line
        );
        assert!(mark.line >= previous, "claim marks are out of line order");
        previous = mark.line;
    }

    assert!(
        extract_claim_marks(&stripped).is_empty(),
        "stripped text still has claim marks"
    );
    assert_eq!(
        strip_claim_marks(&stripped),
        stripped,
        "strip_claim_marks is not idempotent"
    );

    lint_claim_marks(text);
}

/// `split_frontmatter` returns a suffix of the body and the exact number of
/// physical lines that it removed.
pub fn check_frontmatter(text: &str) {
    let (frontmatter, rest, lines) = split_frontmatter(text);
    assert!(
        text.ends_with(rest),
        "split_frontmatter rest is not a suffix"
    );
    let removed = &text[..text.len() - rest.len()];
    match frontmatter {
        Some(_) => assert_eq!(
            lines,
            physical_lines(removed),
            "frontmatter line count does not match the removed block"
        ),
        None => {
            assert!(removed.is_empty(), "rejected frontmatter removed text");
            assert_eq!(lines, 0, "rejected frontmatter reported lines");
        }
    }

    lint_frontmatter(text);
}

/// Footnote transforms only remove source text, and `Include` is identity.
pub fn check_footnotes(text: &str) {
    extract_footnotes(text);
    assert_eq!(apply_footnote_mode(text, FootnoteMode::Include), text);
    let excluded = apply_footnote_mode(text, FootnoteMode::Exclude);
    assert!(excluded.len() <= text.len(), "Exclude grew the text");
    let only = apply_footnote_mode(text, FootnoteMode::Only);
    assert!(only.len() <= text.len(), "Only grew the text");
}

/// The chunker a `chunker` or `rst_chunker` input exercises.
#[derive(Clone, Copy)]
pub enum ChunkerKind {
    Markdown,
    Rst,
}

/// Chunks are trimmed source slices in document order. Only whitespace
/// falls between them, and each line range is the exact span of its slice.
pub fn check_chunks(text: &str, budget: usize, kind: ChunkerKind) {
    let chunks = match kind {
        ChunkerKind::Markdown => MarkdownChunker::new(Characters, budget).chunk(text),
        ChunkerKind::Rst => RstChunker::new(Characters, budget).chunk(text),
    };
    let mut cursor = 0;
    let mut line = 1;
    for (index, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk.ord, index, "chunk ord is not sequential");
        let Some(last) = chunk.text.len().checked_sub(1) else {
            panic!("chunk {index} is empty");
        };
        let Some(offset) = text[cursor..].find(&chunk.text) else {
            panic!("chunk {index} is not a source slice at or after byte {cursor}");
        };
        let start = cursor + offset;
        let skipped = &text[cursor..start];
        assert!(
            skipped.trim().is_empty(),
            "chunker dropped {skipped:?} before chunk {index}"
        );
        line += newline_count(skipped);
        assert_eq!(chunk.line_start, line, "chunk {index} line_start is wrong");
        let (body, tail) = chunk.text.as_bytes().split_at(last);
        for byte in body {
            if *byte == b'\n' {
                line += 1;
            }
        }
        assert_eq!(chunk.line_end, line, "chunk {index} line_end is wrong");
        for byte in tail {
            if *byte == b'\n' {
                line += 1;
            }
        }
        cursor = start + chunk.text.len();
        match kind {
            ChunkerKind::Markdown => assert!(
                chunk.heading_path.len() <= MAX_HEADING_DEPTH,
                "heading path deeper than H{MAX_HEADING_DEPTH}"
            ),
            ChunkerKind::Rst => {}
        }
    }
    let rest = &text[cursor..];
    assert!(
        rest.trim().is_empty(),
        "chunker dropped {rest:?} after the last chunk"
    );
}

/// The section edit a `section_edit` input exercises.
enum EditOp {
    Splice,
    LineRange,
    UniqueMatch,
}

impl EditOp {
    fn from_byte(byte: u8) -> Self {
        match byte % 3 {
            0 => Self::Splice,
            1 => Self::LineRange,
            2.. => Self::UniqueMatch,
        }
    }
}

/// Section edits keep every byte outside the edit and fail only for the
/// documented reasons. `controls` picks the edit and its arguments; a NUL
/// in `input` separates the document from the inserted body.
pub fn check_section_edit(controls: [u8; 3], input: &str) {
    let [op, a, b] = controls;
    let (doc, body) = input.split_once('\0').unwrap_or((input, DEFAULT_BODY));
    match EditOp::from_byte(op) {
        EditOp::Splice => check_splice(doc, body, a, b),
        EditOp::LineRange => check_line_range(doc, body, a, b),
        EditOp::UniqueMatch => check_unique_match(doc, body, a, b),
    }
}

fn check_splice(doc: &str, body: &str, a: u8, b: u8) {
    let mut headings = Vec::new();
    for line in doc.lines() {
        let Some(rest) = line.strip_prefix('#') else {
            continue;
        };
        headings.push(rest.trim_start_matches('#').trim());
    }
    let heading = headings
        .get(usize::from(a) % headings.len().max(1))
        .copied()
        .unwrap_or("missing heading");
    let position = match b % 2 {
        0 => Position::Append,
        1.. => Position::Prepend,
    };
    let Ok(spliced) = splice_under_heading(doc, heading, position, body) else {
        return;
    };
    assert!(
        is_single_insertion(doc, body.trim_matches(['\r', '\n']), &spliced),
        "splice did not insert exactly one block into the unchanged document"
    );
    assert!(
        ends_with_blank_line(doc) || !ends_with_blank_line(&spliced),
        "splice added a blank line at the end of the document"
    );
}

fn ends_with_blank_line(text: &str) -> bool {
    text.replace("\r\n", "\n").ends_with("\n\n")
}

/// `edited` is `doc` with `body`, padded by at most two newlines on each
/// side, inserted at one byte offset and separated from the text around it.
/// An empty `body` inserts nothing.
fn is_single_insertion(doc: &str, body: &str, edited: &str) -> bool {
    if body.is_empty() {
        return edited == doc;
    }
    let (doc, body, edited) = (doc.as_bytes(), body.as_bytes(), edited.as_bytes());
    let Some(inserted) = edited.len().checked_sub(doc.len()) else {
        return false;
    };
    let mut prefix = 0;
    for (original, changed) in doc.iter().zip(edited) {
        if original != changed {
            break;
        }
        prefix += 1;
    }
    let mut suffix = 0;
    for (original, changed) in doc.iter().rev().zip(edited.iter().rev()) {
        if original != changed {
            break;
        }
        suffix += 1;
    }
    for offset in doc.len() - suffix..=prefix {
        let block = &edited[offset..offset + inserted];
        for leading in 0..=2 {
            let Some(rest) = block.strip_prefix(&b"\n\n"[..leading]) else {
                continue;
            };
            let Some(trailing) = rest.strip_prefix(body) else {
                continue;
            };
            if !b"\n\n".starts_with(trailing) {
                continue;
            }
            let start = offset + leading;
            if is_separated(&edited[..start], &edited[start + body.len()..]) {
                return true;
            }
        }
    }
    false
}

/// A blank line separates an inserted body from the text on each side. At the
/// end of the document one newline is enough.
fn is_separated(before: &[u8], after: &[u8]) -> bool {
    let (above, _) = line_break_run(before.iter().rev());
    let (below, at_end) = line_break_run(after.iter());
    above >= 2 && (below >= 2 || (at_end && below == 1))
}

/// Counts the newlines before the first other byte, and reports whether the
/// input ended first. A CR is part of its line ending, so it does not count.
fn line_break_run<'a>(bytes: impl Iterator<Item = &'a u8>) -> (usize, bool) {
    let mut newlines = 0;
    for byte in bytes {
        match byte {
            b'\n' => newlines += 1,
            b'\r' => {}
            0..=9 | 11..=12 | 14.. => return (newlines, false),
        }
    }
    (newlines, true)
}

fn check_line_range(doc: &str, body: &str, a: u8, b: u8) {
    let lines: Vec<&str> = doc.split_inclusive('\n').collect();
    let span = lines.len() + 2;
    let start = usize::from(a) % span;
    let end = usize::from(b) % span;
    match replace_line_range(doc, LineRange { start, end }, body) {
        Ok(replaced) => {
            assert!(
                1 <= start && start <= end && end <= lines.len(),
                "accepted invalid range {start}..={end} of {}",
                lines.len()
            );
            let expected = format!(
                "{}{}\n{}",
                lines[..start - 1].concat(),
                body.trim_matches('\n'),
                lines[end..].concat()
            );
            assert_eq!(
                replaced, expected,
                "line replace is not prefix, trimmed body, newline, suffix"
            );
        }
        Err(RangeError::OutOfRange) => assert!(
            start == 0 || end == 0 || end > lines.len(),
            "rejected in-range {start}..={end} of {}",
            lines.len()
        ),
        Err(RangeError::Inverted) => assert!(
            start > end && end >= 1,
            "rejected ordered {start}..={end} as inverted"
        ),
    }
}

fn check_unique_match(doc: &str, body: &str, a: u8, b: u8) {
    let mut boundaries: Vec<usize> = doc.char_indices().map(|(index, _)| index).collect();
    boundaries.push(doc.len());
    let first = usize::from(a) % boundaries.len();
    let last = (first + usize::from(b % 16)).min(boundaries.len() - 1);
    let needle = &doc[boundaries[first]..boundaries[last]];
    let count = match needle.is_empty() {
        true => 0,
        false => doc.matches(needle).count(),
    };
    match replace_unique_match(doc, needle, body) {
        Ok(replaced) => {
            assert_eq!(count, 1, "replaced a needle that is not unique");
            let Some(offset) = doc.find(needle) else {
                panic!("replaced an absent needle");
            };
            let expected = format!("{}{body}{}", &doc[..offset], &doc[offset + needle.len()..]);
            assert_eq!(
                replaced, expected,
                "unique replace did not put the body at the needle"
            );
        }
        Err(MatchError::NotFound) => assert_eq!(count, 0, "missed a present needle"),
        Err(MatchError::Ambiguous(found)) => {
            assert_eq!(found, count, "wrong ambiguity count");
            assert!(found >= 2, "ambiguous with fewer than two matches");
        }
    }
}

/// An accepted relative path has only normal components, so it can never
/// escape the corpus root.
pub fn check_relative_path(raw: &str) {
    let Ok(path) = safe_relative_path(raw) else {
        return;
    };
    assert_eq!(path, Path::new(raw), "accepted path was rewritten");
    assert!(!raw.contains('\0'), "accepted a NUL byte");
    assert!(path.is_relative(), "accepted an absolute path");
    let mut normal = 0;
    for component in path.components() {
        match component {
            Component::Normal(_) => normal += 1,
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => {
                panic!("accepted {raw:?} with component {component:?}")
            }
        }
    }
    assert!(normal >= 1, "accepted a path with no file name");
}

/// Wikilink targets are trimmed and closed, and `lint_wikilinks` flags
/// exactly the targets that `resolve_slug` cannot resolve uniquely. A NUL
/// in `input` separates the document from newline-separated extra corpus
/// paths, so inputs can make slugs collide.
pub fn check_wikilinks(input: &str) {
    const MAX_EXTRA_PATHS: usize = 16;
    let (content, extra) = input.split_once('\0').unwrap_or((input, ""));
    lint_markdown(content);
    let targets = find_wikilinks(content);
    let mut paths: Vec<String> = KNOWN_PATHS.iter().map(|path| path.to_string()).collect();
    let mut added = 0;
    for path in extra.split('\n') {
        if added == MAX_EXTRA_PATHS {
            break;
        }
        if path.is_empty() {
            continue;
        }
        paths.push(path.to_string());
        added += 1;
    }
    for target in targets.iter().take(MAX_DERIVED_PATHS) {
        let path = format!("{target}.md");
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let mut expected = Vec::new();
    for target in &targets {
        assert!(!target.is_empty(), "empty wikilink target");
        assert_eq!(target.trim(), target, "untrimmed wikilink target");
        assert!(!target.contains("]]"), "wikilink target spans a close");
        assert!(!target.contains('|'), "wikilink target keeps its alias");
        assert!(
            !normalize_slug(target).contains('\\'),
            "slug keeps a backslash"
        );
        match resolve_slug(target, &paths) {
            SlugResolution::Unique(_) => {}
            SlugResolution::Missing => expected.push(format!(
                "wikilink [[{target}]] has no matching page in the corpus"
            )),
            SlugResolution::Ambiguous(candidates) => expected.push(format!(
                "wikilink [[{target}]] is ambiguous \u{2014} matches {}",
                candidates.join(", ")
            )),
        }
    }
    let warnings = lint_wikilinks(content, &paths);
    assert_eq!(
        warnings, expected,
        "lint_wikilinks and resolve_slug disagree"
    );
}

/// Snippet, summary, query, and index helpers keep their documented caps
/// and shapes.
pub fn check_text_helpers(text: &str) {
    assert!(
        make_snippet(text).chars().count() <= SNIPPET_CAP,
        "snippet over cap"
    );
    assert!(
        extract_summary(text, "fallback.md").chars().count() <= SUMMARY_CAP,
        "summary over cap"
    );
    extract_keywords(text);

    let terms = split_terms(text);
    let distinct: HashSet<&String> = terms.iter().collect();
    assert_eq!(distinct.len(), terms.len(), "split_terms kept a duplicate");

    let collapsed = collapse_whitespace(text);
    assert_eq!(
        collapse_whitespace(&collapsed),
        collapsed,
        "collapse_whitespace is not idempotent"
    );
    let mut previous_whitespace = false;
    for ch in collapsed.chars() {
        let whitespace = ch.is_whitespace();
        assert!(
            !(whitespace && previous_whitespace),
            "collapse_whitespace left a run"
        );
        previous_whitespace = whitespace;
    }
    assert!(
        collapsed
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .eq(text.chars().filter(|ch| !ch.is_whitespace())),
        "collapse_whitespace changed non-whitespace text"
    );

    match validate_phrase(text) {
        Ok(()) => assert!(
            !text.trim().is_empty() && text.chars().count() <= MAX_PHRASE_CHARS,
            "accepted an invalid phrase"
        ),
        Err(PhraseError::Blank) => assert!(text.trim().is_empty(), "rejected a non-blank phrase"),
        Err(PhraseError::TooLong { chars }) => {
            assert_eq!(chars, text.chars().count(), "wrong phrase length");
            assert!(chars > MAX_PHRASE_CHARS, "rejected a short phrase");
        }
    }

    let markers = text.find(INDEX_START_MARKER).and_then(|start| {
        text[start..]
            .find(INDEX_END_MARKER)
            .map(|offset| (start, start + offset))
    });
    match (inject_block(text, INDEX_BODY), markers) {
        (Some(injected), Some((start, end))) => {
            assert!(
                injected.starts_with(&text[..start]),
                "index inject changed prose before the block"
            );
            assert!(
                injected.ends_with(&text[end..]),
                "index inject changed prose after the block"
            );
        }
        (None, None) => {}
        (Some(_), None) => panic!("index inject without markers"),
        (None, Some(_)) => panic!("index inject skipped present markers"),
    }
}

mod format_handlers;

pub use format_handlers::check_format_handlers;
