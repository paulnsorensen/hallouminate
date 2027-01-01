use crate::common::CorpusKey;
use crate::corpus::{ClaimMark, LifecycleStatus};

// TEMPORARY (Stage 2b bridge, removed in Stage 2c when PreparedFile.embeddings
// drops): sourced from the adapter's true home for the embedding dimension.

/// Parsed Markdown evidence for one chunk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChunkStructure {
    /// Text of the first parsed H1, if the file has one.
    pub title: Option<String>,
    /// Active parsed headings as level (1 through 6) and text pairs.
    pub headings: Vec<(u8, String)>,
    /// Whether this chunk is generated navigation, including heading-only chunks
    /// in generated-only files.
    pub generated_navigation: bool,
    /// Page title from the frontmatter. The stored JSON leaves it out when it is
    /// absent, so rows from before this field keep their shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter_title: Option<String>,
}

impl ChunkStructure {
    /// Every title of the page: the frontmatter title and the first H1.
    pub fn titles(&self) -> impl Iterator<Item = &str> {
        self.frontmatter_title
            .iter()
            .chain(&self.title)
            .map(String::as_str)
    }
}

/// One chunk of a prepared file, ready to be written as a row in the `chunks`
/// table.
#[derive(Debug, Clone)]
pub struct PreparedChunk {
    pub ord: usize,
    pub heading_path: Vec<String>,
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
    /// Deterministic retrieval text: heading breadcrumb, file summary, then
    /// display body with footnote markers and definition blocks removed.
    pub search_text: String,
    /// Canonical JSON of the claim marks anchored within this chunk's line
    /// range, or `None` when the chunk has no marks. Per-chunk (positional),
    /// unlike the page-level `frontmatter` denormalized identically onto every
    /// row. Stored in the nullable `claim_marks` column.
    pub claim_marks: Option<String>,
    /// Parsed Markdown evidence, or `None` for formats without this metadata.
    pub structure: Option<ChunkStructure>,
    /// Length in bytes of the leading part of `text` that an earlier chunk of
    /// the same section also holds. Zero when the splitter adds no overlap.
    pub overlap_bytes: usize,
}

/// A single source file plus all of its chunks, ready for `apply_batch`.
///
/// File-level metadata (`summary`, `keywords`, `mtime_ms`, …) is denormalized
/// onto every chunk row when the batch is built.
#[derive(Debug, Clone)]
pub struct PreparedFile {
    pub file_ref: String,
    pub corpus_key: CorpusKey,
    pub mtime_ms: i64,
    pub content_hash: String,
    pub summary: String,
    pub keywords: Vec<String>,
    /// Canonical JSON of the page's parsed frontmatter, or `None` when the file
    /// has no frontmatter block (or it was malformed). Denormalized onto every
    /// chunk row, like `summary`/`keywords`.
    pub frontmatter: Option<String>,
    pub indexed_at_ms: i64,
    pub chunks: Vec<PreparedChunk>,
}

/// One retrieved chunk row.
///
/// Carries the chunk's text and location plus its parent file's `summary`,
/// `keywords`, and `mtime_ms`. `score` is the fused RRF score once
/// `domain::search` has ranked it; per-signal scores from the store are not
/// comparable.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub chunk_id: String,
    pub corpus_key: CorpusKey,
    pub file_ref: String,
    pub heading_path: Vec<String>,
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
    /// Deterministic retrieval text used by every ranking stage.
    pub search_text: String,
    pub summary: String,
    pub keywords: Vec<String>,
    /// Lifecycle status from the indexed page frontmatter.
    pub status: Option<LifecycleStatus>,
    /// Last verification label from the indexed page frontmatter, as display text.
    pub last_verified: Option<String>,
    /// `0.0` until `domain::search` fuses this hit's per-signal ranks and
    /// overwrites it with the RRF score. Never a raw per-signal score.
    pub score: f32,
    pub mtime_ms: i64,
    /// Claim marks decoded from the chunk's `claim_marks` JSON column. Empty
    /// when the chunk carried no marks (a null column value).
    pub claim_marks: Vec<ClaimMark>,
    /// Stored Markdown evidence, or `None` for neutral and legacy rows.
    pub structure: Option<ChunkStructure>,
    /// Length in bytes of the leading part of `text` that an earlier chunk of
    /// the same section also holds. Phrase mode does not count an occurrence
    /// inside this prefix again.
    pub overlap_bytes: usize,
    /// Per-query z-score of `score`, stamped by the orchestrator after rerank.
    /// TRANSIENT: not decoded from or persisted to a Lance column; defaults to
    /// `None` at decode and only the cross-encoder path populates it.
    pub z_score: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_structure_without_a_frontmatter_title_keeps_its_shape() {
        let stored = r#"{"title":"Hello","headings":[[1,"Hello"]],"generated_navigation":false}"#;
        let structure: ChunkStructure = serde_json::from_str(stored).expect("older row decodes");
        assert_eq!(structure.frontmatter_title, None);
        assert_eq!(
            serde_json::to_string(&structure).expect("plain data"),
            stored
        );
    }
}
