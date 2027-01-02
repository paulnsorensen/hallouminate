mod chunker;
mod claim_marks;
mod frontmatter;
mod hasher;
pub mod index_md;
mod keywords;
pub mod sandbox;
pub mod section;
mod snippet;
mod summary;
mod validate;
mod walker;

use pulldown_cmark::{Event, OffsetIter, TagEnd};

/// Collect rendered text for the current heading by consuming events through
/// the matching `End(Heading)`. Used by both `section.rs` and `chunker.rs`.
pub(crate) fn collect_heading_text(iter: &mut OffsetIter<'_>) -> String {
    let mut buf = String::new();
    for (event, _) in iter.by_ref() {
        match event {
            Event::End(TagEnd::Heading(_)) => break,
            Event::Text(t) | Event::Code(t) => buf.push_str(&t),
            _ => {}
        }
    }
    buf.trim().to_string()
}

pub use chunker::{
    Chunk, ChunkLimits, ChunkPrefix, ChunkSizer, CorpusChunker, MarkdownChunker, RstChunker,
    Tokenizer, chunk_markdown, load_tokenizer,
};
pub(crate) use chunker::{build_line_starts, byte_to_line};
pub use claim_marks::{
    ClaimMark, ClaimStatus, extract_claim_marks, lint_claim_marks, marks_to_canonical_json,
    strip_claim_marks,
};
pub(crate) use frontmatter::is_frontmatter_fence;
pub use frontmatter::{Frontmatter, LifecycleStatus, lint_frontmatter, split_frontmatter};
pub use hasher::{blake3_bytes, blake3_file};
pub use index_md::{
    INDEX_END_MARKER, INDEX_FILENAME, INDEX_START_MARKER, RewriteOutcome, ancestor_dirs,
    compose_index_md, is_index_md,
};
pub use keywords::extract_keywords;
pub(crate) use keywords::normalized_words;
pub use sandbox::{
    CorpusPatterns, FileEntry, SandboxError, TreeNode, WriteError, WriteErrorKind,
    atomic_write_no_follow, build_corpus_tree, delete_no_follow, ensure_corpus_allows_file,
    ensure_corpus_allows_relative, first_corpus_root, list_corpus_files, pick_corpus,
    read_no_follow, read_no_follow_with_mtime, resolve_read_root, safe_relative_path,
};
pub use section::{
    LineRange, MatchError, Position, RangeError, SectionError, replace_line_range,
    replace_unique_match, splice_under_heading,
};
pub use snippet::make_snippet;
pub use summary::{extract_page_summary, extract_summary};
pub use validate::{
    SlugResolution, find_wikilinks, lint_markdown, lint_wikilinks, normalize_slug, resolve_slug,
};
pub use walker::{
    RuleKind, ScannedFile, SelectionWarning, missing_roots, reachable_paths, scan,
    selection_warnings,
};
