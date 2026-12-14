//! Output formatters for `GroundResponse`. One render path, multiple
//! transports (CLI today, MCP tomorrow). Format choice and snippet trim are
//! orthogonal: every format honours `RenderOpts::snippet_chars`.

use std::fmt::Write as _;

use crate::corpus::LifecycleStatus;
use crate::ground::types::{DocFile, FileCoverage, GroundResponse, RankedFile};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Outline,
    Json,
    JsonPretty,
}

#[derive(Debug, Clone, Default)]
pub struct RenderOpts {
    /// Trim each chunk's snippet to N chars (ending with `…` if truncated).
    /// `None` preserves the chunker's output (~200 chars).
    pub snippet_chars: Option<usize>,
    /// If set, strip this prefix from every doc path in the rendered output.
    /// Only applied to the outline format; JSON formats always emit the full
    /// absolute path so structured consumers don't lose information.
    pub path_prefix_strip: Option<String>,
}

pub fn render(response: &GroundResponse, fmt: Format, opts: &RenderOpts) -> String {
    // Avoid the unconditional clone — the common case (CLI + MCP defaults)
    // is `snippet_chars == None`, where the response can be serialized
    // straight from the borrow.
    match opts.snippet_chars {
        None => render_format(response, fmt, opts.path_prefix_strip.as_deref()),
        Some(limit) => {
            let trimmed = trim_snippets(response, limit);
            render_format(&trimmed, fmt, opts.path_prefix_strip.as_deref())
        }
    }
}

fn render_format(response: &GroundResponse, fmt: Format, strip_prefix: Option<&str>) -> String {
    match fmt {
        Format::Outline => render_outline(response, strip_prefix),
        Format::Json => serde_json::to_string(response).expect("serialize GroundResponse"),
        Format::JsonPretty => {
            serde_json::to_string_pretty(response).expect("serialize GroundResponse pretty")
        }
    }
}

/// Trim every chunk's snippet down to `limit` chars. Public so that
/// callers (e.g. the MCP adapter) can apply the same trim to the
/// structured payload they hand back, keeping the `snippet_chars`
/// contract consistent across both views.
pub fn trim_snippets(response: &GroundResponse, limit: usize) -> GroundResponse {
    let mut out = response.clone();
    for doc in out.docs.values_mut() {
        for chunk in &mut doc.chunks {
            chunk.snippet = truncate(&chunk.snippet, limit);
        }
    }
    out
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    if n == 0 {
        return String::new();
    }
    let head: String = s.chars().take(n.saturating_sub(1)).collect();
    format!("{head}…")
}

fn render_outline(response: &GroundResponse, strip_prefix: Option<&str>) -> String {
    let mut buf = String::with_capacity(2048);
    writeln!(
        buf,
        "{query}  {took}ms  {hits} hits",
        query = response.query,
        took = response.took_ms,
        hits = response.stats.hits,
    )
    .expect("write header");

    // The header is always followed by a blank separator when there is any
    // body content — docs OR warnings. Warnings on a zero-doc response
    // (e.g. `code-repos-empty`) must still surface; the previous
    // early-return on empty docs dropped them silently.
    let has_body =
        !response.docs.is_empty() || !response.files.is_empty() || !response.warnings.is_empty();
    if !has_body {
        return buf;
    }

    writeln!(buf).expect("blank");
    for warning in &response.warnings {
        writeln!(buf, "warning [{}]: {}", warning.code, warning.message).expect("warning");
    }
    // Render in relevance order (score desc, path asc tiebreak) — `docs` is a
    // `BTreeMap` keyed by path for O(log n) lookup, so its iteration order is
    // alphabetical and must not be used directly for display.
    let mut ranked: Vec<(&String, &DocFile)> = response.docs.iter().collect();
    ranked.sort_by(|(a_path, a_doc), (b_path, b_doc)| {
        b_doc
            .score
            .partial_cmp(&a_doc.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a_path.cmp(b_path))
    });
    for (path, doc) in ranked {
        write_doc_block(&mut buf, path, doc, strip_prefix);
    }
    for file in &response.files {
        write_ranked_file_line(&mut buf, file, strip_prefix);
    }

    buf
}

fn display_path(path: &str, strip_prefix: Option<&str>) -> String {
    match strip_prefix {
        Some(prefix) => match std::path::Path::new(path).strip_prefix(prefix) {
            // A corpus root that is one file equals the document path.
            Ok(relative) if relative.as_os_str().is_empty() => path.to_string(),
            Ok(relative) => relative.display().to_string(),
            Err(_error) => path.to_string(),
        },
        None => path.to_string(),
    }
}

fn write_ranked_file_line(buf: &mut String, file: &RankedFile, strip_prefix: Option<&str>) {
    let RankedFile {
        rank,
        path,
        corpus,
        score,
        stale,
        heading_path,
        line_range,
    } = file;
    let path = display_path(path, strip_prefix);
    write!(buf, "{rank}. [{corpus}] {path}  ({score:.3})").expect("paths line");
    if let Some([start, end]) = line_range {
        write!(buf, "  L{start}-{end}").expect("paths line range");
    }
    if !heading_path.is_empty() {
        write!(buf, "  {}", heading_path.join(" > ")).expect("paths heading");
    }
    if *stale {
        write!(buf, "  [stale]").expect("paths stale");
    }
    writeln!(buf).expect("paths line end");
}

fn write_page_labels(
    buf: &mut String,
    status: Option<LifecycleStatus>,
    last_verified: Option<&str>,
) {
    if let Some(status) = status {
        let status = match status {
            LifecycleStatus::Draft => "draft",
            LifecycleStatus::Reviewed => "reviewed",
            LifecycleStatus::Trusted => "trusted",
            LifecycleStatus::Deprecated => "deprecated",
        };
        writeln!(buf, "  status: {status}").expect("page status");
    }
    if let Some(last_verified) = last_verified {
        buf.push_str("  last_verified: ");
        for ch in last_verified.chars() {
            if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' {
                buf.extend(ch.escape_default());
            } else {
                buf.push(ch);
            }
        }
        buf.push('\n');
    }
}

fn write_doc_block(buf: &mut String, path: &str, doc: &DocFile, strip_prefix: Option<&str>) {
    let display_path = display_path(path, strip_prefix);
    if let Some(FileCoverage { chunks, pages }) = doc.coverage {
        write!(
            buf,
            "{display_path}  ({score:.3})  {chunks} matched chunks",
            score = doc.score,
        )
        .expect("counts line");
        match pages {
            Some(pages) => writeln!(buf, " on {pages} pages"),
            None => writeln!(buf),
        }
        .expect("counts line end");
        write_page_labels(buf, doc.status, doc.last_verified.as_deref());
        return;
    }
    writeln!(buf, "{display_path}  ({score:.3})", score = doc.score,).expect("doc header");
    write_page_labels(buf, doc.status, doc.last_verified.as_deref());
    if let Some(z) = doc.z_score {
        writeln!(buf, "  z={z:.3}").expect("doc z_score");
    }
    if let Some(summary) = &doc.summary {
        writeln!(buf, "  {summary}").expect("summary");
    }
    for chunk in &doc.chunks {
        let heading = chunk.heading_path.join(" > ");
        let z_suffix = match chunk.z_score {
            Some(z) => format!("  z={z:.3}"),
            None => String::new(),
        };
        let count_suffix = match chunk.chunk_count {
            Some(count) => format!("  chunks={count}"),
            None => String::new(),
        };
        writeln!(
            buf,
            "  L{start}-{end}  {heading}  ({score:.3}){z_suffix}{count_suffix}",
            start = chunk.line_range[0],
            end = chunk.line_range[1],
            score = chunk.score,
        )
        .expect("chunk header");
        writeln!(buf, "    {snippet}", snippet = chunk.snippet).expect("snippet");
    }
    writeln!(buf).expect("doc trailer");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::ground::types::{ChunkProvenance, DocChunk, Stats, Warning};

    fn fixture() -> GroundResponse {
        let mut docs = BTreeMap::new();
        docs.insert(
            "/home/u/.cheese/research/cheese-flow/INDEX.md".into(),
            DocFile {
                summary: Some("Planner Cognition Research".into()),
                keywords: vec!["planner".into(), "plan".into()],
                status: None,
                last_verified: None,
                score: 0.873,
                z_score: None,
                mtime: "2026-04-30T10:11:23Z".into(),
                corpus: "cheese".into(),
                path: None,
                stale: false,
                chunks: vec![
                    DocChunk {
                        chunk_id: "abc123".into(),
                        heading_path: vec!["Planner Cognition Research".into()],
                        line_range: [26, 28],
                        score: 0.91,
                        z_score: None,
                        snippet: "Three research rounds on planning LLMs handling code.".into(),
                        provenance: ChunkProvenance {
                            corpus: "cheese".into(),
                            ..Default::default()
                        },
                        chunk_count: None,
                    },
                    DocChunk {
                        chunk_id: "def456".into(),
                        heading_path: vec!["Planner Cognition Research".into(), "Open Gaps".into()],
                        line_range: [44, 52],
                        score: 0.84,
                        z_score: None,
                        snippet: "Signature-graph planning is unexplored in detail.".into(),
                        provenance: ChunkProvenance {
                            corpus: "cheese".into(),
                            ..Default::default()
                        },
                        chunk_count: None,
                    },
                ],
                coverage: None,
            },
        );
        GroundResponse {
            query: "planner cognition".into(),
            took_ms: 48,
            stats: Stats { hits: 50 },
            docs,
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![],
        }
    }

    #[test]
    fn outline_format_renders_header_path_and_chunks() {
        let response = fixture();
        let out = render(&response, Format::Outline, &RenderOpts::default());
        assert_eq!(
            out,
            concat!(
                "planner cognition  48ms  50 hits\n\n",
                "/home/u/.cheese/research/cheese-flow/INDEX.md  (0.873)\n",
                "  Planner Cognition Research\n",
                "  L26-28  Planner Cognition Research  (0.910)\n",
                "    Three research rounds on planning LLMs handling code.\n",
                "  L44-52  Planner Cognition Research > Open Gaps  (0.840)\n",
                "    Signature-graph planning is unexplored in detail.\n\n",
            )
        );
    }

    #[test]
    fn outline_format_strips_path_prefix_when_supplied() {
        let response = fixture();
        let opts = RenderOpts {
            path_prefix_strip: Some("/home/u/.cheese/research/".into()),
            ..Default::default()
        };
        let out = render(&response, Format::Outline, &opts);
        assert!(
            out.contains("cheese-flow/INDEX.md  (0.873)"),
            "prefix stripped: {out}"
        );
        assert!(
            !out.contains("/home/u/.cheese/research/cheese-flow/"),
            "no residual prefix: {out}"
        );
    }

    #[test]
    fn outline_keeps_the_path_when_the_prefix_is_the_document() {
        let response = fixture();
        let document = "/home/u/.cheese/research/cheese-flow/INDEX.md";
        let opts = RenderOpts {
            path_prefix_strip: Some(document.into()),
            ..Default::default()
        };
        let out = render(&response, Format::Outline, &opts);
        assert!(
            out.contains(&format!("{document}  (0.873)")),
            "a corpus root that is one file keeps its path: {out}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn outline_strips_windows_prefix_with_mixed_separators() {
        let mut response = fixture();
        let (_path, doc) = response.docs.pop_first().expect("fixture document");
        response.docs.insert(r"C:\wiki\INDEX.md".to_string(), doc);
        let opts = RenderOpts {
            path_prefix_strip: Some("C:\\wiki/".into()),
            ..Default::default()
        };
        let out = render(&response, Format::Outline, &opts);
        assert!(out.contains("INDEX.md  (0.873)"), "{out}");
        assert!(!out.contains(r"C:\wiki"), "{out}");
    }

    #[test]
    fn json_format_round_trips_through_serde() {
        let response = fixture();
        let out = render(&response, Format::Json, &RenderOpts::default());
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("parse json");
        assert_eq!(parsed["query"], "planner cognition");
        assert_eq!(parsed["stats"]["hits"], 50);
        assert!(parsed["docs"].is_object());
    }

    #[test]
    fn json_pretty_format_includes_indentation_and_newlines() {
        let response = fixture();
        let out = render(&response, Format::JsonPretty, &RenderOpts::default());
        assert!(out.contains("\n  \"query\""), "indentation present: {out}");
        assert!(out.contains("\"chunks\": ["), "pretty key spacing: {out}");
    }

    #[test]
    fn snippet_chars_trims_snippets_in_outline_format() {
        let response = fixture();
        let opts = RenderOpts {
            snippet_chars: Some(20),
            ..Default::default()
        };
        let out = render(&response, Format::Outline, &opts);
        // Original snippet is longer than 20 chars; truncation yields head + '…'.
        assert!(
            out.contains("    Three research roun…\n"),
            "snippet truncated with ellipsis: {out}"
        );
        // Verify no full snippet leaks through.
        assert!(
            !out.contains("rounds on planning"),
            "untrimmed text must not appear: {out}"
        );
    }

    #[test]
    fn snippet_chars_trims_snippets_in_json_format_too() {
        let response = fixture();
        let opts = RenderOpts {
            snippet_chars: Some(15),
            ..Default::default()
        };
        let out = render(&response, Format::Json, &opts);
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("parse json");
        let snippet = parsed["docs"]["/home/u/.cheese/research/cheese-flow/INDEX.md"]["chunks"][0]
            ["snippet"]
            .as_str()
            .expect("snippet present");
        assert!(
            snippet.chars().count() <= 15,
            "snippet must be ≤ 15 chars: got {} chars in {snippet:?}",
            snippet.chars().count()
        );
        assert!(snippet.ends_with('…'), "ellipsis on truncation: {snippet}");
    }

    #[test]
    fn outline_empty_docs_renders_header_line_only() {
        let response = GroundResponse {
            query: "no hits".into(),
            took_ms: 5,
            stats: Stats { hits: 0 },
            docs: BTreeMap::new(),
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![],
        };
        let out = render(&response, Format::Outline, &RenderOpts::default());
        assert_eq!(
            out, "no hits  5ms  0 hits\n",
            "header only, no body: {out:?}"
        );
    }

    #[test]
    fn outline_renders_one_line_per_ranked_file() {
        let response = GroundResponse {
            query: "lantern".into(),
            took_ms: 3,
            stats: Stats { hits: 4 },
            docs: BTreeMap::new(),
            files: vec![
                RankedFile {
                    rank: 1,
                    path: "guides/a.md".into(),
                    corpus: "docs".into(),
                    score: 0.5,
                    stale: false,
                    heading_path: vec!["Guide".into(), "Steps".into()],
                    line_range: Some([3, 9]),
                },
                RankedFile {
                    rank: 2,
                    path: "guides/b.md".into(),
                    corpus: "docs".into(),
                    score: 0.25,
                    stale: true,
                    heading_path: Vec::new(),
                    line_range: None,
                },
            ],
            code: BTreeMap::new(),
            warnings: vec![Warning {
                code: "rerank-timeout".into(),
                message: "slow".into(),
            }],
        };
        let out = render(&response, Format::Outline, &RenderOpts::default());
        assert_eq!(
            out,
            concat!(
                "lantern  3ms  4 hits\n\n",
                "warning [rerank-timeout]: slow\n",
                "1. [docs] guides/a.md  (0.500)  L3-9  Guide > Steps\n",
                "2. [docs] guides/b.md  (0.250)  [stale]\n",
            )
        );
    }

    #[test]
    fn outline_renders_warnings_before_doc_blocks() {
        let mut response = fixture();
        response.warnings = vec![
            Warning {
                code: "code-repos-empty".into(),
                message: "no [[code_repo]] configured".into(),
            },
            Warning {
                code: "index-coverage".into(),
                message: "/home/u/.cheese/research/wiki has no indexed files".into(),
            },
        ];
        for doc in response.docs.values_mut() {
            for chunk in &mut doc.chunks {
                chunk.snippet = "Long document snippet. ".repeat(100);
            }
        }
        let doc = response
            .docs
            .values()
            .next()
            .expect("fixture document")
            .clone();
        response
            .docs
            .insert("/home/u/.cheese/research/second.md".into(), doc);
        let expected = concat!(
            "planner cognition  48ms  50 hits\n\n",
            "warning [code-repos-empty]: no [[code_repo]] configured\n",
            "warning [index-coverage]: /home/u/.cheese/research/wiki has no indexed files\n",
        );
        for snippet_chars in [None, Some(0), Some(20)] {
            for path_prefix_strip in [None, Some("/home/u/.cheese/research/".into())] {
                let opts = RenderOpts {
                    snippet_chars,
                    path_prefix_strip,
                };
                let out = render(&response, Format::Outline, &opts);
                assert!(out.starts_with(expected), "warnings follow header: {out}");
                for warning in &response.warnings {
                    let line = format!("warning [{}]: {}\n", warning.code, warning.message);
                    assert_eq!(out.matches(&line).count(), 1, "one warning line");
                    let warning_position = out.find(&line).expect("warning line");
                    for path in response.docs.keys() {
                        let path = match &opts.path_prefix_strip {
                            Some(prefix) => path.strip_prefix(prefix).expect("fixture prefix"),
                            None => path.as_str(),
                        };
                        let document_position =
                            out.find(&format!("{path}  (")).expect("document header");
                        assert!(
                            warning_position < document_position,
                            "warning precedes document"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn outline_rendering_preserves_structured_response_and_json() {
        let mut response = fixture();
        response.warnings.push(Warning {
            code: "code-repos-empty".into(),
            message: "no [[code_repo]] configured".into(),
        });
        let expected = serde_json::to_value(&response).expect("response value");
        let opts = RenderOpts {
            path_prefix_strip: Some("/home/u/.cheese/research/".into()),
            ..Default::default()
        };
        let outline = render(&response, Format::Outline, &opts);
        assert!(outline.contains("warning [code-repos-empty]: no [[code_repo]] configured"));
        assert_eq!(
            serde_json::to_value(&response).expect("response value"),
            expected
        );
        for format in [Format::Json, Format::JsonPretty] {
            let out = render(&response, format, &opts);
            let actual: serde_json::Value = serde_json::from_str(&out).expect("parse json");
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn snippet_chars_zero_yields_empty_snippet() {
        let response = fixture();
        let opts = RenderOpts {
            snippet_chars: Some(0),
            ..Default::default()
        };
        let out = render(&response, Format::Outline, &opts);
        // An empty snippet still emits the leading 4-space prefix + newline.
        assert!(out.contains("\n    \n"), "zero-char snippet line: {out}");
    }

    #[test]
    fn outline_renders_warnings_even_when_docs_is_empty() {
        // Regression: the empty-docs early return previously dropped the
        // warnings loop entirely, hiding `code-repos-empty` and similar
        // diagnostics from anyone running a query that returned zero docs.
        let response = GroundResponse {
            query: "no hits".into(),
            took_ms: 5,
            stats: Stats { hits: 0 },
            docs: BTreeMap::new(),
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![Warning {
                code: "code-repos-empty".into(),
                message: "no [[code_repo]] configured".into(),
            }],
        };
        let out = render(&response, Format::Outline, &RenderOpts::default());
        assert_eq!(
            out,
            "no hits  5ms  0 hits\n\nwarning [code-repos-empty]: no [[code_repo]] configured\n"
        );
    }

    #[test]
    fn outline_omits_summary_line_when_doc_lacks_summary() {
        // Without a summary, the doc header line is followed directly by
        // the first chunk header — no orphan blank line, no leftover text
        // from a stale render.
        let mut response = fixture();
        for doc in response.docs.values_mut() {
            doc.summary = None;
        }
        let out = render(&response, Format::Outline, &RenderOpts::default());
        // Doc header is still present.
        assert!(
            out.contains("/home/u/.cheese/research/cheese-flow/INDEX.md  (0.873)"),
            "doc header present: {out}"
        );
        // The next non-blank line is the first chunk header, not a summary line.
        assert!(
            out.contains("(0.873)\n  L26-28"),
            "first chunk follows doc header directly (no summary line): {out}"
        );
    }

    #[test]
    fn truncate_handles_multibyte_chars_at_boundary() {
        // Defensive: snippet trim must count chars, not bytes, or it can
        // slice a multi-byte UTF-8 codepoint and produce invalid output.
        let s = "Plänner cögnitiön";
        let t = truncate(s, 5);
        assert_eq!(t.chars().count(), 5);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn outline_renders_z_score_when_some() {
        // WHY: the PR contract (spec ground-zscore-normalization) states z_score
        // must appear in human-readable output alongside score.  A None z_score
        // must not produce any output (cross-encoder absent / small-n / sigma~0).
        let mut response = fixture();
        for doc in response.docs.values_mut() {
            doc.z_score = Some(1.234);
            for chunk in &mut doc.chunks {
                chunk.z_score = Some(-0.567);
            }
        }
        let out = render(&response, Format::Outline, &RenderOpts::default());
        assert!(
            out.contains("  z=1.234"),
            "doc-level z_score must appear in outline: {out}"
        );
        assert!(
            out.contains("  z=-0.567"),
            "chunk-level z_score must appear in outline: {out}"
        );
        // None path: the default fixture has z_score: None everywhere.
        let out_none = render(&fixture(), Format::Outline, &RenderOpts::default());
        assert!(
            !out_none.contains("z="),
            "None z_score must not render in outline: {out_none}"
        );
    }

    #[test]
    fn outline_renders_coverage_and_page_chunk_counts_only_when_set() {
        let plain = render(&fixture(), Format::Outline, &RenderOpts::default());
        assert!(!plain.contains("matched chunks"), "{plain}");
        assert!(!plain.contains("chunks="), "{plain}");

        let mut paged = fixture();
        for doc in paged.docs.values_mut() {
            doc.chunks[0].chunk_count = Some(4);
        }
        let out = render(&paged, Format::Outline, &RenderOpts::default());
        assert!(out.contains("(0.910)  chunks=4"), "{out}");

        let mut counted = fixture();
        for doc in counted.docs.values_mut() {
            doc.chunks.clear();
            doc.coverage = Some(crate::ground::types::FileCoverage {
                chunks: 48,
                pages: Some(20),
            });
        }
        let out = render(&counted, Format::Outline, &RenderOpts::default());
        assert!(out.contains("  48 matched chunks on 20 pages"), "{out}");

        for doc in counted.docs.values_mut() {
            doc.coverage = Some(crate::ground::types::FileCoverage {
                chunks: 2,
                pages: None,
            });
        }
        let out = render(&counted, Format::Outline, &RenderOpts::default());
        assert!(out.contains("  2 matched chunks\n"), "{out}");
        assert!(
            !out.contains("Planner Cognition Research"),
            "a counts doc is one line without the summary: {out}"
        );
    }

    #[test]
    fn outline_orders_docs_by_score_not_path() {
        // Regression: `docs` is a `BTreeMap` keyed by absolute path, so
        // iterating it directly yields alphabetical order. A higher-scored
        // file with a later-alphabetical path must still render before a
        // lower-scored file with an earlier-alphabetical path.
        let mut docs = BTreeMap::new();
        docs.insert(
            "/a-low-score.md".into(),
            DocFile {
                summary: None,
                keywords: vec![],
                status: None,
                last_verified: None,
                score: 0.1,
                z_score: None,
                mtime: "2026-04-30T10:11:23Z".into(),
                corpus: "cheese".into(),
                path: None,
                stale: false,
                chunks: vec![],
                coverage: None,
            },
        );
        docs.insert(
            "/z-high-score.md".into(),
            DocFile {
                summary: None,
                keywords: vec![],
                status: None,
                last_verified: None,
                score: 0.9,
                z_score: None,
                mtime: "2026-04-30T10:11:23Z".into(),
                corpus: "cheese".into(),
                path: None,
                stale: false,
                chunks: vec![],
                coverage: None,
            },
        );
        let response = GroundResponse {
            query: "ranked".into(),
            took_ms: 5,
            stats: Stats { hits: 2 },
            docs,
            files: Vec::new(),
            code: BTreeMap::new(),
            warnings: vec![],
        };
        let out = render(&response, Format::Outline, &RenderOpts::default());
        let high_pos = out
            .find("/z-high-score.md")
            .expect("high-score doc present");
        let low_pos = out.find("/a-low-score.md").expect("low-score doc present");
        assert!(
            high_pos < low_pos,
            "higher-scored, later-alphabetical doc must render first: {out}"
        );
    }
}
