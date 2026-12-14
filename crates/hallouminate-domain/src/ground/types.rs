use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::corpus::{ClaimMark, LifecycleStatus};

/// Selects how `ground` matches the query against indexed chunks.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::GroundMatch;
/// let mode = GroundMatch::Phrase;
/// assert_eq!(mode, GroundMatch::Phrase);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GroundMatch {
    /// Hybrid retrieval: BM25, vector, and literal signals fused by RRF.
    #[default]
    Ranked,
    /// Case-insensitive literal substring match of the whole query against
    /// each chunk's body text, ranked by occurrence count.
    Phrase,
}

/// Selects the unit that `ground` returns within each matched file.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::GroundGroupBy;
/// assert_eq!(GroundGroupBy::default(), GroundGroupBy::Chunk);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GroundGroupBy {
    /// One entry per matched chunk.
    #[default]
    Chunk,
    /// One entry per `page:N` breadcrumb: the best chunk of that page plus
    /// its matched chunk count. Chunks without a page breadcrumb stay single.
    Page,
}

/// Selects what `ground` returns for each matched file.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::GroundOutput;
/// assert_eq!(GroundOutput::default(), GroundOutput::Hits);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum GroundOutput {
    /// Ranked chunks with snippets, bounded by the request caps.
    #[default]
    Hits,
    /// Matched chunk and page counts for every matched file, with no chunks
    /// and no snippets. Phrase mode only.
    Counts,
    /// A ranked file locator. The response puts one [`RankedFile`] per
    /// matched file in [`GroundResponse::files`], ordered by `rank`, and
    /// leaves `docs` empty. Each entry carries the corpus-relative path, the
    /// corpus, the file score, `stale`, and the heading path and line range
    /// of the best chunk. It carries no summary, keywords, snippets, chunk
    /// ids, or provenance. Works with both match modes and honors
    /// `top_files` and `limit`. It ignores `chunks_per_file`,
    /// `snippet_chars`, `footnotes`, and `group_by`. It skips the phrase
    /// rollup `phrase-truncated` warning, but keeps the scan-level
    /// `phrase-truncated` warning that `limit` or the scan cap causes,
    /// because files can then be missing from the list.
    Paths,
}

/// Structured payload of the `ground` MCP tool: one semantic-search query and
/// its per-file ranked results.
///
/// Serialized verbatim as `structuredContent` on the tool result; field names
/// are the wire contract clients read, so they must not change without a
/// matching client update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundResponse {
    /// The free-text query that produced these results, echoed back.
    pub query: String,
    /// Wall-clock time the search took, in milliseconds.
    pub took_ms: u64,
    /// Aggregate counters for the search run.
    pub stats: Stats,
    /// Matched markdown files keyed by absolute path, ordered by the
    /// `BTreeMap`'s path sort. Empty for [`GroundOutput::Paths`].
    pub docs: BTreeMap<String, DocFile>,
    /// Matched files in rank order. Set only for [`GroundOutput::Paths`];
    /// absent from the JSON otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<RankedFile>,
    /// Matched code-repo results keyed by absolute path. Empty unless a
    /// `[[repository]]` is configured; values are opaque to this layer.
    pub code: BTreeMap<String, serde_json::Value>,
    /// Non-fatal advisories (e.g. no code repos configured) attached to the run.
    pub warnings: Vec<Warning>,
}

/// One matched file in a [`GroundOutput::Paths`] response.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::RankedFile;
/// let file = RankedFile {
///     rank: 1,
///     path: "guides/setup.md".into(),
///     corpus: "docs".into(),
///     score: 0.5,
///     stale: false,
///     heading_path: vec!["Setup".into()],
///     line_range: Some([1, 9]),
/// };
/// let json = serde_json::to_value(&file).unwrap();
/// assert_eq!(json["rank"], 1);
/// assert!(json.get("summary").is_none());
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedFile {
    /// 1-based position in the ranking: file score descending, then files
    /// of the priority corpus first, then absolute path ascending.
    pub rank: usize,
    /// Corpus-relative path. It is the absolute path when no corpus root is
    /// a prefix of it, or when two entries of the same response share the
    /// corpus and the relative path.
    pub path: String,
    /// Name of the corpus this file belongs to.
    pub corpus: String,
    /// File-level relevance score, the same value as [`DocFile::score`].
    pub score: f64,
    /// Whether the file changed on disk after it was indexed.
    #[serde(default)]
    pub stale: bool,
    /// Heading breadcrumb of the best chunk. Absent from the JSON when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heading_path: Vec<String>,
    /// Inclusive 1-based line range of the best chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_range: Option<[u32; 2]>,
}

/// Aggregate counters describing a `ground` search run.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Stats {
    /// Number of raw index hits before per-file rollup.
    pub hits: usize,
}

/// One matched file in a [`GroundResponse`], with its file-level metadata and
/// the chunks that matched the query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocFile {
    /// File gloss: its first H1 plus lead paragraph, or `None` when the file
    /// has no H1 to summarize.
    pub summary: Option<String>,
    /// Keywords extracted for the file.
    pub keywords: Vec<String>,
    /// Lifecycle status from the indexed page frontmatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<LifecycleStatus>,
    /// Last verification label from the indexed page frontmatter, as display text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified: Option<String>,
    /// File-level relevance score (the best of its chunk scores after rollup).
    pub score: f64,
    /// Per-query z-score of `score`: std-devs above this query's candidate
    /// mean. `None` unless the cross-encoder ran (RRF scores are rank-derived
    /// and don't normalize), or for degenerate pools (n < 5, all-equal).
    /// A per-query RELATIVE score, not a calibrated 0-1 probability.
    #[serde(default)]
    pub z_score: Option<f64>,
    /// File modification time as an RFC 3339 timestamp.
    pub mtime: String,
    /// Name of the corpus this file belongs to.
    pub corpus: String,
    /// Corpus-relative path: the file's path with the corpus root prefix
    /// stripped. Accepted directly by `read_markdown` and `add_markdown`
    /// (which reject absolute paths). `None` when no corpus root is a
    /// prefix of the absolute path (e.g. a global corpus or symlinked root).
    #[serde(default)]
    pub path: Option<String>,
    /// Whether the file has been modified on disk since it was last indexed.
    /// `true` means the on-disk mtime is newer than the indexed mtime (or the
    /// file is missing); the index may not reflect current content. Always
    /// `false` until the stale-check runs; `#[serde(default)]` lets older
    /// serialized responses that are missing this field deserialize without error.
    #[serde(default)]
    pub stale: bool,
    /// Matching chunks within the file, ranked by `score` descending.
    pub chunks: Vec<DocChunk>,
    /// Complete match counts for the file. Set only for `output: counts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<FileCoverage>,
}

/// Match counts for one file in a counts-only `ground` response.
///
/// # Examples
///
/// ```
/// use hallouminate_domain::ground::FileCoverage;
/// let coverage = FileCoverage { chunks: 3, pages: Some(2) };
/// assert_eq!(coverage.chunks, 3);
/// assert_eq!(coverage.pages, Some(2));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCoverage {
    /// Number of chunks that match, after overlap deduplication.
    pub chunks: usize,
    /// Number of distinct `page:N` breadcrumbs among the matched chunks, or
    /// `None` when the file has no page breadcrumbs.
    pub pages: Option<usize>,
}

/// One matched chunk within a [`DocFile`]: a heading-delimited span of the file
/// that the query scored against.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocChunk {
    /// Stable identifier for the chunk in the index.
    pub chunk_id: String,
    /// Breadcrumb of heading titles from the file's H1 down to this chunk.
    pub heading_path: Vec<String>,
    /// Inclusive `[start, end]` 1-based line range the chunk spans.
    pub line_range: [u32; 2],
    /// Chunk-level relevance score.
    pub score: f64,
    /// Same semantics as DocFile.z_score, computed per chunk.
    #[serde(default)]
    pub z_score: Option<f64>,
    /// Chunk text, trimmed to the request's `snippet_chars` when set.
    pub snippet: String,
    /// Per-chunk provenance: which corpus this chunk came from (#106), and the
    /// extension point for #88's claim-status marks. `#[serde(default)]` so a
    /// strict-schema client reading a payload that predates this field (or one
    /// that omits it) still deserializes, with `corpus` defaulting to empty.
    #[serde(default)]
    pub provenance: ChunkProvenance,
    /// Number of matched chunks that this entry stands for. Set only for
    /// `group_by: page`, where one entry represents a whole page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<usize>,
}

/// Provenance of a [`DocChunk`]: where it came from and (later) how trustworthy
/// it is.
///
/// A nested sub-struct rather than flat fields on `DocChunk` so #88 extends
/// *here* (`claim_status: Option<ClaimStatus>`) without a breaking wire-contract
/// change to `DocChunk` itself. `#[serde(default)]` at the `DocChunk.provenance`
/// site plus `Default` here keeps strict-schema clients from hard-breaking when
/// the field is absent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChunkProvenance {
    /// Name of the corpus this chunk's file belongs to. In a single-corpus
    /// ground it mirrors the parent [`DocFile::corpus`]; in a cross-repo union
    /// ground (#106) it attributes each chunk to its source wiki.
    #[serde(default)]
    pub corpus: String,
    /// Claim-level provenance marks (#88) anchored within this chunk's line
    /// range. A chunk can tag several claims, so this is a `Vec` (empty when the
    /// chunk carries none). `#[serde(default)]` keeps a strict-schema client
    /// reading a payload that predates the field from hard-breaking.
    #[serde(default)]
    pub claim_marks: Vec<ClaimMark>,
}

/// A non-fatal advisory attached to a [`GroundResponse`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Warning {
    /// Machine-readable warning code (e.g. `code-repos-empty`).
    pub code: String,
    /// Human-readable explanation of the warning.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::ClaimStatus;
    use serde_json::json;

    fn fixture_response() -> GroundResponse {
        let mut docs = BTreeMap::new();
        docs.insert(
            "/abs/path/to/file.md".into(),
            DocFile {
                summary: Some("First H1 plus first paragraph (or AI-generated later).".into()),
                keywords: vec!["fts5".into(), "rrf".into(), "vector".into()],
                status: None,
                last_verified: None,
                score: 0.873,
                z_score: None,
                mtime: "2026-04-30T10:11:23Z".into(),
                corpus: "tern-docs".into(),
                path: Some("path/to/file.md".into()),
                stale: false,
                chunks: vec![DocChunk {
                    chunk_id: "abc123".into(),
                    heading_path: vec!["Indexing pipeline".into(), "Phase B".into()],
                    line_range: [134, 198],
                    score: 0.91,
                    z_score: None,
                    snippet: "first ~200 chars of chunk text\u{2026}".into(),
                    provenance: ChunkProvenance {
                        corpus: "tern-docs".into(),
                        claim_marks: vec![ClaimMark {
                            status: ClaimStatus::Confirmed,
                            line: 140,
                            reference: None,
                            note: None,
                        }],
                    },
                    chunk_count: None,
                }],
                coverage: None,
            },
        );
        GroundResponse {
            query: "tokio task spawning".into(),
            took_ms: 47,
            stats: Stats { hits: 22 },
            docs,
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![],
        }
    }

    #[test]
    fn serialize_response_matches_documented_spec_shape() {
        let actual = serde_json::to_value(fixture_response()).expect("serialize");
        let expected = json!({
            "query": "tokio task spawning",
            "took_ms": 47,
            "stats": { "hits": 22 },
            "docs": {
                "/abs/path/to/file.md": {
                    "summary": "First H1 plus first paragraph (or AI-generated later).",
                    "keywords": ["fts5", "rrf", "vector"],
                    "score": 0.873,
                    "z_score": null,
                    "mtime": "2026-04-30T10:11:23Z",
                    "corpus": "tern-docs",
                    "path": "path/to/file.md",
                    "stale": false,
                    "chunks": [{
                        "chunk_id": "abc123",
                        "heading_path": ["Indexing pipeline", "Phase B"],
                        "line_range": [134, 198],
                        "score": 0.91,
                        "z_score": null,
                        "snippet": "first ~200 chars of chunk text\u{2026}",
                        "provenance": {
                            "corpus": "tern-docs",
                            "claim_marks": [{
                                "status": "confirmed",
                                "line": 140,
                                "reference": null,
                                "note": null
                            }]
                        }
                    }]
                }
            },
            "code": {},
            "warnings": []
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn serialize_null_summary_when_file_lacks_h1() {
        let file = DocFile {
            summary: None,
            keywords: vec![],
            status: None,
            last_verified: None,
            score: 0.0,
            z_score: None,
            mtime: "2026-04-30T10:11:23Z".into(),
            corpus: "docs".into(),
            path: None,
            stale: false,
            chunks: vec![],
            coverage: None,
        };
        let actual = serde_json::to_value(&file).expect("serialize");
        assert_eq!(actual["summary"], json!(null));
    }

    #[test]
    fn serialize_warning_uses_code_and_message_fields() {
        let warning = Warning {
            code: "code-repos-empty".into(),
            message: "no [[code_repo]] configured".into(),
        };
        let actual = serde_json::to_value(&warning).expect("serialize");
        assert_eq!(
            actual,
            json!({ "code": "code-repos-empty", "message": "no [[code_repo]] configured" })
        );
    }

    #[test]
    fn serialize_empty_docs_and_code_render_as_objects_not_arrays() {
        let response = GroundResponse {
            query: String::new(),
            took_ms: 0,
            stats: Stats::default(),
            docs: BTreeMap::new(),
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![],
        };
        let actual = serde_json::to_value(&response).expect("serialize");
        assert!(actual["docs"].is_object());
        assert!(actual["code"].is_object());
        assert!(actual["warnings"].is_array());
    }

    #[test]
    fn deserialize_chunk_without_provenance_defaults_corpus_to_empty() {
        // #106 wire-contract guarantee: a payload predating `provenance` (or a
        // strict-schema client that omits it) must still deserialize — the
        // `#[serde(default)]` fills an empty-corpus provenance rather than
        // hard-erroring. This is what makes #88's later `claim_status`
        // extension non-breaking.
        let legacy = json!({
            "chunk_id": "abc123",
            "heading_path": ["A", "B"],
            "line_range": [1, 9],
            "score": 0.5,
            "snippet": "text"
        });
        let chunk: DocChunk = serde_json::from_value(legacy).expect("must deserialize");
        assert_eq!(
            chunk.provenance.corpus, "",
            "absent provenance must default to an empty corpus, not error"
        );
    }

    // --- #137: corpus-relative path ---

    #[test]
    fn optional_file_fields_absent_in_legacy_payload_deserialize_as_none() {
        // Wire-contract backward-compat: a client reading a payload that
        // predates the `path` field must not hard-error — `#[serde(default)]`
        // fills `None` so the contract stays additive.
        let legacy = json!({
            "summary": null,
            "keywords": [],
            "score": 0.5,
            "mtime": "2026-01-01T00:00:00Z",
            "corpus": "docs",
            "chunks": []
        });
        let doc: DocFile = serde_json::from_value(legacy).expect("must deserialize");
        assert!(
            doc.path.is_none(),
            "absent path field must default to None, not error"
        );
        assert_eq!(doc.status, None);
        assert_eq!(doc.last_verified, None);
    }

    #[test]
    fn path_none_serializes_as_null() {
        let file = DocFile {
            summary: None,
            keywords: vec![],
            status: None,
            last_verified: None,
            score: 0.0,
            z_score: None,
            mtime: "2026-01-01T00:00:00Z".into(),
            corpus: "docs".into(),
            path: None,
            stale: false,
            chunks: vec![],
            coverage: None,
        };
        let actual = serde_json::to_value(&file).expect("serialize");
        assert_eq!(actual["path"], json!(null));
    }

    #[test]
    fn path_some_serializes_as_string() {
        let file = DocFile {
            summary: None,
            keywords: vec![],
            status: None,
            last_verified: None,
            score: 0.0,
            z_score: None,
            mtime: "2026-01-01T00:00:00Z".into(),
            corpus: "docs".into(),
            path: Some("wiki/concepts.md".into()),
            stale: false,
            chunks: vec![],
            coverage: None,
        };
        let actual = serde_json::to_value(&file).expect("serialize");
        assert_eq!(actual["path"], json!("wiki/concepts.md"));
    }

    #[test]
    fn coverage_and_chunk_count_serialize_only_when_set() {
        let mut response = fixture_response();
        let plain = serde_json::to_value(&response).expect("serialize");
        let doc = &plain["docs"]["/abs/path/to/file.md"];
        assert!(doc.get("coverage").is_none(), "{doc}");
        assert!(doc["chunks"][0].get("chunk_count").is_none(), "{doc}");

        let Some(file) = response.docs.get_mut("/abs/path/to/file.md") else {
            panic!("fixture file");
        };
        file.coverage = Some(FileCoverage {
            chunks: 48,
            pages: Some(20),
        });
        file.chunks[0].chunk_count = Some(4);
        let set = serde_json::to_value(&response).expect("serialize");
        let doc = &set["docs"]["/abs/path/to/file.md"];
        assert_eq!(doc["coverage"], json!({ "chunks": 48, "pages": 20 }));
        assert_eq!(doc["chunks"][0]["chunk_count"], json!(4));

        let round_trip: GroundResponse = serde_json::from_value(set).expect("deserialize");
        let Some(file) = round_trip.docs.get("/abs/path/to/file.md") else {
            panic!("round-trip file");
        };
        assert_eq!(
            file.coverage,
            Some(FileCoverage {
                chunks: 48,
                pages: Some(20)
            })
        );
    }
}
