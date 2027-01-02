//! Per-format ingestion dispatch.
//!
//! `prepare_file` (writer.rs) detects a file's [`Format`] and routes it to a
//! [`FormatHandler`] that owns the full load → chunk → metadata pipeline for
//! that format. The [`HandlerRegistry`] holds one handler per format and is
//! threaded where the single markdown chunker used to be (`DaemonState::open`).
//!
//! Detection is extension-primary: the file extension picks the format, and
//! `file-format`'s magic-byte sniff is the fallback only for extensionless
//! inputs (a known-but-unsupported extension is decisive, never sniffed).
//! Unsupported types and per-handler extraction failures
//! are graceful per-file skips at the call site, never run-aborting errors.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;

use calamine::{Data, Reader, open_workbook_auto_from_rs};
use file_format::FileFormat;
use pdf_extract::content::Content;
use pdf_extract::{
    Dictionary, Document, Object, ObjectId, PlainTextOutput, Stream, output_doc_page,
};
use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use text_splitter::{ChunkConfig, ChunkSizer, TextSplitter};

use super::chunk::{ChunkStructure, PreparedChunk, PreparedFile};
use crate::common::{CorpusKey, FileRef, HallouminateError, Mtime, Result};
use crate::corpus::{
    Chunk, ChunkLimits, ClaimMark, CorpusChunker, Frontmatter, INDEX_END_MARKER,
    INDEX_START_MARKER, build_line_starts, byte_to_line, extract_claim_marks, extract_keywords,
    extract_page_summary, extract_summary, marks_to_canonical_json, split_frontmatter,
    strip_claim_marks,
};
use crate::embeddings::EMBED_WINDOW_TOKENS;
use crate::footnotes::{FootnoteMode, apply_footnote_mode};

use super::writer::file_ref_string;

/// Most characters of page tags that each chunk repeats in its search text.
const TAGS_CAP: usize = 120;

/// Window tokens that no chunk may use: the special tokens that every model
/// adds and the `passage: ` prefix of the e5 family, plus slack for tokens that
/// merge differently when the prefix and the chunk are joined.
const RESERVED_TOKENS: usize = 8;

/// Chunk limits of the production registry.
const EMBED_CHUNK_LIMITS: ChunkLimits = ChunkLimits {
    body: 384,
    input: EMBED_WINDOW_TOKENS - RESERVED_TOKENS,
};

/// The file-level line of the search text: the summary, then the leading tags
/// that fit in [`TAGS_CAP`].
fn describe_page(summary: &str, tags: &[String]) -> String {
    let mut description = summary.to_string();
    let mut used = 0;
    for tag in tags {
        used += tag.chars().count() + 1;
        if used > TAGS_CAP {
            break;
        }
        description.push(' ');
        description.push_str(tag);
    }
    description
}

fn build_search_text(heading_path: &[String], summary: &str, text: &str) -> String {
    let breadcrumb = heading_path.join(" > ");
    let body = apply_footnote_mode(text, FootnoteMode::Exclude);
    format!("{breadcrumb}\n{summary}\n{body}")
}

fn build_record_search_text(heading_path: &[String], text: &str) -> String {
    let breadcrumb = heading_path.join(" > ");
    let body = apply_footnote_mode(text, FootnoteMode::Exclude);
    format!("{breadcrumb}\n{body}")
}

fn markdown_structures(
    frontmatter_title: Option<String>,
    content: &str,
    chunks: &[Chunk],
) -> Vec<ChunkStructure> {
    let line_starts = build_line_starts(content);
    let lines: Vec<&str> = content.lines().collect();
    let mut heading_lines = vec![false; lines.len() + 1];
    let mut events = Vec::new();
    let mut stack: [Option<String>; 6] = Default::default();
    let mut title = None;
    let mut markers = Vec::new();
    let mut parser = Parser::new(content).into_offset_iter();
    while let Some((event, range)) = parser.next() {
        if let Event::Html(html) = &event {
            let marker = html.trim();
            if marker == INDEX_START_MARKER || marker == INDEX_END_MARKER {
                markers.push((
                    byte_to_line(range.start, &line_starts),
                    marker == INDEX_START_MARKER,
                ));
            }
        }
        let Event::Start(Tag::Heading { level, .. }) = event else {
            continue;
        };
        let level = match level {
            HeadingLevel::H1 => 1,
            HeadingLevel::H2 => 2,
            HeadingLevel::H3 => 3,
            HeadingLevel::H4 => 4,
            HeadingLevel::H5 => 5,
            HeadingLevel::H6 => 6,
        };
        let mut text = String::new();
        let mut heading_end = range.end;
        for (event, range) in parser.by_ref() {
            heading_end = range.end;
            if let Event::End(TagEnd::Heading(_)) = event {
                break;
            }
            if let Event::SoftBreak | Event::HardBreak = event {
                text.push(' ');
            }
            if let Event::Text(part) | Event::Code(part) = event {
                text.push_str(&part);
            }
        }
        let text = text.trim().to_string();
        if level == 1 && title.is_none() && !text.is_empty() {
            title = Some(text.clone());
        }
        for slot in &mut stack[level - 1..] {
            *slot = None;
        }
        stack[level - 1] = Some(text);
        let line = byte_to_line(range.start, &line_starts);
        let end_line = byte_to_line(heading_end.saturating_sub(1), &line_starts);
        for heading_line in &mut heading_lines[line..=end_line] {
            *heading_line = true;
        }
        let mut active = Vec::new();
        for (index, text) in stack.iter().enumerate() {
            if let Some(text) = text {
                active.push(((index + 1) as u8, text.clone()));
            }
        }
        events.push((line, active));
    }
    let mut generated_lines = vec![false; lines.len() + 1];
    let mut marker_lines = vec![false; lines.len() + 1];
    let mut start = None;
    let mut valid_markers = true;
    for (line, is_start) in markers {
        marker_lines[line] = true;
        if is_start {
            if start.replace(line).is_some() {
                valid_markers = false;
            }
        } else {
            let Some(start_line) = start.take() else {
                valid_markers = false;
                continue;
            };
            for generated in &mut generated_lines[start_line + 1..line] {
                *generated = true;
            }
        }
    }
    if start.is_some() || !valid_markers {
        generated_lines.fill(false);
    }
    let mut document_generated = false;
    let mut document_authored = false;
    for line in 1..=lines.len() {
        if marker_lines[line] || lines[line - 1].trim().is_empty() {
            continue;
        }
        if generated_lines[line] {
            document_generated = true;
        } else if !heading_lines[line] {
            document_authored = true;
        }
    }
    let generated_only_document = document_generated && !document_authored;
    let mut structures = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let mut headings = Vec::new();
        for (line, active) in &events {
            if *line <= chunk.line_start {
                headings = active.clone();
            } else if *line <= chunk.line_end {
                if let Some(heading) = active.last()
                    && !headings.contains(heading)
                {
                    headings.push(heading.clone());
                }
            } else {
                break;
            }
        }
        let mut generated = false;
        let mut authored = false;
        for line in chunk.line_start..=chunk.line_end.min(lines.len()) {
            if marker_lines[line] || lines[line - 1].trim().is_empty() {
                continue;
            }
            if generated_lines[line] {
                generated = true;
            } else if !heading_lines[line] {
                authored = true;
            }
        }
        structures.push(ChunkStructure {
            title: title.clone(),
            headings,
            generated_navigation: generated_only_document || (generated && !authored),
            frontmatter_title: frontmatter_title.clone(),
        });
    }
    structures
}

/// The set of formats the indexer can ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    PlainText,
    Rst,
    Spreadsheet,
    Pdf,
    Json,
    Jsonl,
}

/// Resolve a file's [`Format`] from its extension first, falling back to a
/// magic-byte sniff for extensionless names only (a known-but-unsupported
/// extension returns `None`, never a sniff).
///
/// Returns `None` for any type the registry does not handle — the caller logs a
/// warning and skips the file.
pub fn detect_format(path: &Path, bytes: &[u8]) -> Option<Format> {
    match format_from_extension(path) {
        // Extension is decisive: `Some(fmt)` when supported, `None` when a
        // known-but-unsupported extension (never sniffed).
        Some(ext_format) => ext_format,
        // No usable extension: fall back to a magic-byte sniff.
        None => detect_by_magic(bytes),
    }
}

/// Classify a path's extension *without reading its bytes*, so the caller can
/// skip a known-unsupported file before any IO.
///
/// - `Some(Some(fmt))` — extension maps to a supported format.
/// - `Some(None)` — extension is present but unsupported: skip, no read needed.
/// - `None` — no usable extension; bytes are required for a magic-byte sniff.
pub fn format_from_extension(path: &Path) -> Option<Option<Format>> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "md" | "markdown" => Some(Format::Markdown),
        "txt" | "text" | "adoc" | "asciidoc" | "org" => Some(Format::PlainText),
        "rst" => Some(Format::Rst),
        "csv" | "xlsx" | "xls" | "ods" => Some(Format::Spreadsheet),
        "pdf" => Some(Format::Pdf),
        "json" => Some(Format::Json),
        "jsonl" => Some(Format::Jsonl),
        // A known-but-unsupported extension is decisive: do NOT fall through
        // to a magic-byte sniff that might mislabel it (e.g. a `.docx` is a
        // ZIP and could be mistaken for a spreadsheet container).
        _ => None,
    })
}

/// Magic-byte fallback for inputs with no usable extension. Maps `file-format`'s
/// content sniff onto the supported set; everything else is unsupported.
///
/// `file-format` 0.29 detects the binary spreadsheet containers (OOXML xlsx,
/// OLE2 xls, ODF ods) and PDF by magic bytes but has **no CSV variant** — CSV
/// is a plain text shape with no signature, so an extensionless CSV sniffs as
/// `PlainText` and routes to the text handler. Markdown likewise has no variant
/// and sniffs as `PlainText`. Both are acceptable: extensionful files never
/// reach here.
fn detect_by_magic(bytes: &[u8]) -> Option<Format> {
    match FileFormat::from_bytes(bytes) {
        FileFormat::OfficeOpenXmlSpreadsheet
        | FileFormat::MicrosoftExcelSpreadsheet
        | FileFormat::OpendocumentSpreadsheet => Some(Format::Spreadsheet),
        FileFormat::PlainText => Some(Format::PlainText),
        FileFormat::PortableDocumentFormat => Some(Format::Pdf),
        _ => None,
    }
}

/// What a handler needs to build a [`PreparedFile`]: the file's path, its raw
/// bytes (read once by the dispatcher), the precomputed content hash, and the
/// per-run metadata frame.
pub struct PrepareCtx<'a> {
    pub corpus_key: &'a CorpusKey,
    pub file: &'a FileRef,
    pub mtime: Mtime,
    pub bytes: &'a [u8],
    pub content_hash: String,
    pub indexed_at_ms: i64,
}

/// A format owns its full load → chunk → metadata pipeline behind this trait.
/// Returning `Err` is an extraction failure: the dispatcher turns it into a
/// per-file skip, not a run abort.
pub trait FormatHandler: Send + Sync {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile>;
}

// ── Markdown ──────────────────────────────────────────────────────────────

/// The verbatim legacy markdown pipeline, now behind [`FormatHandler`]. Output
/// must remain byte-identical to the pre-dispatch `prepare_file` (golden
/// snapshot regression).
pub struct MarkdownHandler {
    chunker: Box<dyn CorpusChunker>,
}

impl MarkdownHandler {
    pub fn new(chunker: Box<dyn CorpusChunker>) -> Self {
        Self { chunker }
    }
}

impl FormatHandler for MarkdownHandler {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let body = std::str::from_utf8(ctx.bytes).map_err(|e| {
            HallouminateError::Indexer(format!("non-utf8 file {}: {e}", path.display()))
        })?;
        // Strip an optional leading frontmatter block before every text pass so
        // it never pollutes chunks or keywords. `fm_lines` is added back to
        // each chunk's line numbers so citations point at on-disk lines.
        let (frontmatter, content, fm_lines) = split_frontmatter(body);
        let canonical_frontmatter = frontmatter.as_ref().map(Frontmatter::to_canonical_json);
        let frontmatter = frontmatter.unwrap_or_default();
        let fallback = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = extract_page_summary(&frontmatter, content, &fallback);
        let description = describe_page(&summary, &frontmatter.tags);
        let chunks_raw = self.chunker.chunk_text(content, &|heading_path| {
            build_search_text(heading_path, &description, "")
        });
        let structures = markdown_structures(frontmatter.title.clone(), content, &chunks_raw);
        // Claim marks are parsed once on the (frontmatter-stripped) body; their
        // lines are body-relative, matching the chunker's body-relative chunk
        // line ranges. Each mark is bucketed into exactly one chunk below.
        let marks = extract_claim_marks(content);
        // Assign each mark to exactly ONE chunk. The naive inclusive range test
        // (`line_start <= m.line <= line_end`) double-buckets when a single
        // over-budget line is split across chunks: every sub-chunk then carries
        // `line_start == line_end == N`, so a mark on line N matches all of them
        // and surfaces N times in `ground`. Pick the LAST matching chunk — a
        // mark's `<!--claim:...-->` text sits at the end of its line, so it
        // belongs to the final sub-chunk of a split line. For an unsplit line
        // exactly one chunk matches, so this is identical to the old behaviour.
        let mark_chunk_idx: Vec<Option<usize>> = marks
            .iter()
            .map(|m| {
                chunks_raw
                    .iter()
                    .rposition(|c| m.line >= c.line_start && m.line <= c.line_end)
            })
            .collect();
        let keywords = extract_keywords(content);
        let file_ref_str = file_ref_string(ctx.file)?;
        let mut chunks: Vec<PreparedChunk> = Vec::with_capacity(chunks_raw.len());
        for c in chunks_raw {
            // Take only the marks assigned to this chunk (each mark lands in
            // exactly one chunk via `mark_chunk_idx`), then shift their lines by
            // `fm_lines` for the on-disk citation (same offset the chunk's line
            // numbers get below).
            let chunk_marks: Vec<ClaimMark> = marks
                .iter()
                .enumerate()
                .filter(|(mi, _)| mark_chunk_idx[*mi] == Some(c.ord))
                .map(|(_, m)| ClaimMark {
                    line: m.line + fm_lines,
                    ..m.clone()
                })
                .collect();
            let text = strip_claim_marks(&c.text);
            let search_text = build_search_text(&c.heading_path, &description, &text);
            let structure = Some(structures[c.ord].clone());
            chunks.push(PreparedChunk {
                ord: c.ord,
                heading_path: c.heading_path,
                line_start: c.line_start + fm_lines,
                line_end: c.line_end + fm_lines,
                text,
                search_text,
                claim_marks: marks_to_canonical_json(&chunk_marks),
                structure,
                overlap_bytes: 0,
            });
        }
        Ok(PreparedFile {
            file_ref: file_ref_str,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords,
            frontmatter: canonical_frontmatter,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

// ── reStructuredText ──────────────────────────────────────

/// reStructuredText handler: breadcrumb-bearing chunks from an [`RstChunker`]
/// with the same summary/keyword/search-text metadata as plain text. RST has
/// no frontmatter or claim-mark conventions, so neither is parsed here.
pub struct RstHandler {
    chunker: Box<dyn CorpusChunker>,
}

impl RstHandler {
    pub fn new(chunker: Box<dyn CorpusChunker>) -> Self {
        Self { chunker }
    }
}

impl FormatHandler for RstHandler {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let body = std::str::from_utf8(ctx.bytes).map_err(|e| {
            HallouminateError::Indexer(format!("non-utf8 file {}: {e}", path.display()))
        })?;
        let fallback = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = extract_summary(body, &fallback);
        let keywords = extract_keywords(body);
        let chunks_raw = self.chunker.chunk_text(body, &|heading_path| {
            build_search_text(heading_path, &summary, "")
        });
        let mut chunks: Vec<PreparedChunk> = Vec::with_capacity(chunks_raw.len());
        for c in chunks_raw {
            let search_text = build_search_text(&c.heading_path, &summary, &c.text);
            chunks.push(PreparedChunk {
                ord: c.ord,
                heading_path: c.heading_path,
                line_start: c.line_start,
                line_end: c.line_end,
                text: c.text,
                search_text,
                claim_marks: None,
                structure: None,
                overlap_bytes: 0,
            });
        }
        Ok(PreparedFile {
            file_ref: file_ref_string(ctx.file)?,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords,
            frontmatter: None,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

// ── Plain text ────────────────────────────────────────────────────────────

/// Plain-text handler: budget-bounded chunks via `text-splitter`'s
/// `TextSplitter`. No frontmatter, no claim marks, no heading breadcrumb.
///
/// Generic over the sizer for the same reason `MarkdownChunker<S>` is:
/// `text-splitter`'s `ChunkSizer` blanket impl on `Box<T>` requires `T: Sized`,
/// so a `Box<dyn ChunkSizer>` cannot configure a splitter. The registry erases
/// the parameter by boxing the *handler* (`Box<dyn FormatHandler>`).
pub struct TextHandler<S: ChunkSizer> {
    sizer: S,
    limits: ChunkLimits,
}

impl<S: ChunkSizer> TextHandler<S> {
    pub fn new(sizer: S, limits: ChunkLimits) -> Self {
        Self { sizer, limits }
    }

    fn prepare_body(&self, ctx: &PrepareCtx<'_>, body: &str) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let fallback = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = extract_summary(body, &fallback);
        let splitter = fitted_splitter(&self.sizer, self.limits, &[], &summary);
        let mut chunks: Vec<PreparedChunk> = Vec::new();
        split_into_chunks(&splitter, body, &[], &summary, &mut chunks);
        Ok(PreparedFile {
            file_ref: file_ref_string(ctx.file)?,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords: extract_keywords(body),
            frontmatter: None,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

impl<S: ChunkSizer + Send + Sync> FormatHandler for TextHandler<S> {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let body = std::str::from_utf8(ctx.bytes).map_err(|e| {
            HallouminateError::Indexer(format!("non-utf8 file {}: {e}", path.display()))
        })?;
        self.prepare_body(ctx, body)
    }
}

/// JSON handler: validate the document, then preserve its original UTF-8 text.
pub struct JsonHandler<S: ChunkSizer> {
    text: TextHandler<S>,
}

impl<S: ChunkSizer> JsonHandler<S> {
    pub fn new(sizer: S, limits: ChunkLimits) -> Self {
        Self {
            text: TextHandler::new(sizer, limits),
        }
    }
}

impl<S: ChunkSizer + Send + Sync> FormatHandler for JsonHandler<S> {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let body = std::str::from_utf8(ctx.bytes).map_err(|error| {
            HallouminateError::Indexer(format!("non-utf8 file {}: {error}", path.display()))
        })?;
        serde_json::from_str::<serde_json::Value>(body)
            .map_err(|error| extract_err(path, &error))?;
        self.text.prepare_body(ctx, body)
    }
}

/// JSON Lines handler: validate each nonblank record and retain its line.
pub struct JsonlHandler<S: ChunkSizer> {
    splitter: TextSplitter<S>,
}

impl<S: ChunkSizer> JsonlHandler<S> {
    pub fn new(sizer: S, budget_tokens: usize) -> Self {
        let config: ChunkConfig<S> = ChunkConfig::new(budget_tokens).with_sizer(sizer);
        Self {
            splitter: TextSplitter::new(config),
        }
    }
}

impl<S: ChunkSizer + Send + Sync> FormatHandler for JsonlHandler<S> {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let body = std::str::from_utf8(ctx.bytes).map_err(|error| {
            HallouminateError::Indexer(format!("non-utf8 file {}: {error}", path.display()))
        })?;
        let fallback = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let summary = extract_summary(body, &fallback);
        let mut chunks = Vec::new();
        let mut ordinal = 0;
        for (line_index, line) in body.split('\n').enumerate() {
            let physical_line = line_index + 1;
            let record = line.strip_suffix('\r').unwrap_or(line);
            if record.trim().is_empty() {
                continue;
            }
            serde_json::from_str::<serde_json::Value>(record)
                .map_err(|error| extract_err(path, &error))?;
            ordinal += 1;
            let heading_path = vec![format!("jsonl:row-{ordinal}")];
            split_record_into_chunks(
                &self.splitter,
                record,
                &heading_path,
                physical_line,
                &mut chunks,
            );
        }
        Ok(PreparedFile {
            file_ref: file_ref_string(ctx.file)?,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords: extract_keywords(body),
            frontmatter: None,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

fn split_record_into_chunks<S: ChunkSizer>(
    splitter: &TextSplitter<S>,
    text: &str,
    heading_path: &[String],
    physical_line: usize,
    chunks: &mut Vec<PreparedChunk>,
) {
    for (_, slice) in splitter.chunk_indices(text) {
        if slice.is_empty() {
            continue;
        }
        chunks.push(PreparedChunk {
            ord: chunks.len(),
            search_text: build_record_search_text(heading_path, slice),
            heading_path: heading_path.to_vec(),
            line_start: physical_line,
            line_end: physical_line,
            text: slice.to_string(),
            claim_marks: None,
            structure: None,
            overlap_bytes: 0,
        });
    }
}

/// Share of the chunk budget that consecutive plain-text, JSON, and PDF chunks
/// repeat, as a divisor: 8 gives 12.5 percent. A phrase that crosses a split
/// point and is shorter than the overlap lies whole in one of the two chunks.
const CHUNK_OVERLAP_DIVISOR: usize = 8;

/// Builds a splitter whose consecutive chunks repeat
/// `budget_tokens / CHUNK_OVERLAP_DIVISOR` tokens. A budget too small for a
/// non-zero overlap gets a splitter with no overlap.
fn overlapping_splitter<S: ChunkSizer>(sizer: S, budget_tokens: usize) -> TextSplitter<S> {
    let config = ChunkConfig::new(budget_tokens)
        .with_overlap(budget_tokens / CHUNK_OVERLAP_DIVISOR)
        .unwrap_or_else(|_| ChunkConfig::new(budget_tokens));
    TextSplitter::new(config.with_sizer(sizer))
}

/// Builds an [`overlapping_splitter`] whose chunks leave room for the search
/// text that comes before them.
fn fitted_splitter<'a, S: ChunkSizer>(
    sizer: &'a S,
    limits: ChunkLimits,
    heading_path: &[String],
    summary: &str,
) -> TextSplitter<&'a S> {
    let prefix = sizer.size(&build_search_text(heading_path, summary, ""));
    overlapping_splitter(sizer, limits.body_after(prefix))
}

/// Splits `text` with `splitter`, pushing one [`PreparedChunk`] per non-empty
/// piece. Shared by [`TextHandler`] (whole document, empty `heading_path`) and
/// [`PdfHandler`] (called once per page, so line numbers stay page-local).
/// Each chunk records how many of its leading bytes an earlier chunk from the
/// same call already holds.
fn split_into_chunks<S: ChunkSizer>(
    splitter: &TextSplitter<S>,
    text: &str,
    heading_path: &[String],
    summary: &str,
    chunks: &mut Vec<PreparedChunk>,
) {
    let line_starts = build_line_starts(text);
    let mut covered_end: usize = 0;
    for (byte_off, slice) in splitter.chunk_indices(text) {
        if slice.is_empty() {
            continue;
        }
        let slice_end = byte_off + slice.len();
        let overlap_bytes = covered_end.saturating_sub(byte_off).min(slice.len());
        covered_end = covered_end.max(slice_end);
        let line_start = byte_to_line(byte_off, &line_starts);
        let line_end = byte_to_line(slice_end - 1, &line_starts);
        chunks.push(PreparedChunk {
            ord: chunks.len(),
            search_text: build_search_text(heading_path, summary, slice),
            heading_path: heading_path.to_vec(),
            line_start,
            line_end,
            text: slice.to_string(),
            claim_marks: None,
            structure: None,
            overlap_bytes,
        });
    }
}

// ── PDF ───────────────────────────────────────────────────────────────────

// `pdf_extract`'s own `extract_text_from_mem_by_pages` iterator treats a
// later-page decode error as end-of-document rather than propagating it, so
// this explicit per-page loop with `?` is deliberate: any page's failure must
// fail the whole file. `output_doc_page` re-walks the page tree on each call,
// which is negligible at document scale.
fn extract_pdf_pages(path: &Path, bytes: &[u8]) -> Result<Vec<String>> {
    let doc = Document::load_mem(bytes).map_err(|error| extract_err(path, &error))?;
    if doc.is_encrypted() {
        return Err(extract_err(
            path,
            &"encrypted PDF documents are not supported",
        ));
    }

    let mut pages = Vec::new();
    for (page_num, page_id) in doc.get_pages() {
        reject_pdf_cycles(&doc, page_id).map_err(|reason| extract_err(path, &reason))?;
        let mut page = String::new();
        let mut output = PlainTextOutput::new(&mut page);
        output_doc_page(&doc, &mut output, page_num).map_err(|error| extract_err(path, &error))?;
        pages.push(page);
    }
    Ok(pages)
}

// `pdf_extract` follows `/Parent` links and form XObject `Do` calls by
// recursion with no cycle check, so a cycle overflows the stack or never
// returns. Neither can be caught, so reject the page before extraction.
fn reject_pdf_cycles(doc: &Document, page_id: ObjectId) -> std::result::Result<(), &'static str> {
    let Some(resources) = inherited_resources(doc, page_id)? else {
        return Ok(());
    };
    let Ok(content) = doc.get_page_content(page_id) else {
        return Ok(());
    };
    let mut stack = vec![(None, form_calls(doc, &content, resources).into_iter())];
    let mut on_path = HashSet::new();
    let mut done = HashSet::new();
    while let Some((caller, calls)) = stack.last_mut() {
        let Some((form, resources)) = calls.next() else {
            if let Some(caller) = caller.take() {
                on_path.remove(&caller);
                done.insert(caller);
            }
            stack.pop();
            continue;
        };
        let key = (std::ptr::from_ref(form), std::ptr::from_ref(resources));
        if on_path.contains(&key) {
            return Err("form XObjects invoke each other in a cycle");
        }
        if done.contains(&key) {
            continue;
        }
        on_path.insert(key);
        let content = match form.decompressed_content() {
            Ok(content) => content,
            Err(_error) => form.content.clone(),
        };
        stack.push((Some(key), form_calls(doc, &content, resources).into_iter()));
    }
    Ok(())
}

/// Walks the page's whole `/Parent` chain and returns the nearest `Resources`.
fn inherited_resources(
    doc: &Document,
    page_id: ObjectId,
) -> std::result::Result<Option<&Dictionary>, &'static str> {
    let mut seen = HashSet::from([page_id]);
    let mut next = doc.get_dictionary(page_id);
    let mut resources = None;
    while let Ok(node) = next {
        if resources.is_none() {
            resources = dict_entry(doc, node, b"Resources");
        }
        let Ok(parent) = node.get(b"Parent").and_then(Object::as_reference) else {
            break;
        };
        if !seen.insert(parent) {
            return Err("page /Parent chain forms a cycle");
        }
        next = doc.get_dictionary(parent);
    }
    Ok(resources)
}

/// Lists the XObjects that `content` invokes with `Do`, each with the
/// resources that `pdf_extract` would run it under.
fn form_calls<'a>(
    doc: &'a Document,
    content: &[u8],
    resources: &'a Dictionary,
) -> Vec<(&'a Stream, &'a Dictionary)> {
    let mut calls = Vec::new();
    let Some(xobjects) = dict_entry(doc, resources, b"XObject") else {
        return calls;
    };
    let Ok(content) = Content::decode(content) else {
        return calls;
    };
    for operation in content.operations {
        if operation.operator != "Do" {
            continue;
        }
        let Some(Ok(name)) = operation.operands.first().map(Object::as_name) else {
            continue;
        };
        let Ok(form) = xobjects.get_deref(name, doc).and_then(Object::as_stream) else {
            continue;
        };
        let resources = dict_entry(doc, &form.dict, b"Resources").unwrap_or(resources);
        calls.push((form, resources));
    }
    calls
}

fn dict_entry<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Dictionary> {
    dict.get_deref(key, doc).and_then(Object::as_dict).ok()
}

/// Prefix of the one-element breadcrumb that marks a PDF chunk's page, as in
/// `page:3`. `ground` groups and counts pages by this breadcrumb.
pub const PAGE_BREADCRUMB_PREFIX: &str = "page:";
/// Text-layer PDF handler: split each extracted page independently and retain
/// page-local line ranges. Empty pages are skipped, while a wholly empty
/// document is an extraction failure.
pub struct PdfHandler<S: ChunkSizer> {
    sizer: S,
    limits: ChunkLimits,
}

impl<S: ChunkSizer> PdfHandler<S> {
    pub fn new(sizer: S, limits: ChunkLimits) -> Self {
        Self { sizer, limits }
    }
}

impl<S: ChunkSizer + Send + Sync> FormatHandler for PdfHandler<S> {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let pages = extract_pdf_pages(path, ctx.bytes)?;
        let mut empty_pages = Vec::new();
        let mut text_pages = Vec::new();
        for (page_idx, page) in pages.iter().enumerate() {
            if page.trim().is_empty() {
                empty_pages.push(page_idx + 1);
            } else {
                text_pages.push(page_idx);
            }
        }
        if text_pages.is_empty() {
            return Err(extract_err(
                path,
                &"PDF has no extractable text (all pages empty)",
            ));
        }
        if !empty_pages.is_empty() {
            tracing::warn!(
                target: "hallouminate::indexer",
                file = %path.display(),
                empty_pages = ?empty_pages,
                "PDF contains empty pages; indexing text-bearing pages only"
            );
        }

        let fallback = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let extracted = pages.join("\n");
        let summary = extract_summary(&extracted, &fallback);
        let keywords = extract_keywords(&extracted);
        let mut chunks = Vec::new();
        for page_idx in text_pages {
            let page = &pages[page_idx];
            let heading_path = vec![format!("{PAGE_BREADCRUMB_PREFIX}{}", page_idx + 1)];
            let splitter = fitted_splitter(&self.sizer, self.limits, &heading_path, &summary);
            split_into_chunks(&splitter, page, &heading_path, &summary, &mut chunks);
        }
        Ok(PreparedFile {
            file_ref: file_ref_string(ctx.file)?,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords,
            frontmatter: None,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

// ── Spreadsheet ───────────────────────────────────────────────────────────

/// Spreadsheet handler: one self-describing chunk per data row. The first row
/// of each sheet is treated as the header (neither calamine nor the CSV reader
/// auto-detects headers); each data row renders as `col: val` lines so the
/// chunk carries its own column context. Breadcrumb is `sheet:row-N`.
pub struct SpreadsheetHandler;

impl FormatHandler for SpreadsheetHandler {
    fn prepare(&self, ctx: &PrepareCtx<'_>) -> Result<PreparedFile> {
        let path = ctx.file.as_path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let mut chunks = match ext.as_deref() {
            Some("csv") => csv_chunks(ctx.bytes, path)?,
            _ => workbook_chunks(ctx.bytes, path)?,
        };
        let fallback = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Summary/keywords over the concatenated chunk text so a spreadsheet is
        // still lexically discoverable; cheap and bounded by the row text.
        let joined: String = chunks
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let summary = extract_summary(&joined, &fallback);
        let keywords = extract_keywords(&joined);
        for chunk in &mut chunks {
            chunk.search_text = build_search_text(&chunk.heading_path, &summary, &chunk.text);
        }
        Ok(PreparedFile {
            file_ref: file_ref_string(ctx.file)?,
            corpus_key: ctx.corpus_key.clone(),
            mtime_ms: ctx.mtime.0,
            content_hash: ctx.content_hash.clone(),
            summary,
            keywords,
            frontmatter: None,
            indexed_at_ms: ctx.indexed_at_ms,
            chunks,
        })
    }
}

/// Render one CSV file as per-row chunks. The header record names every column;
/// each subsequent record becomes one `col: val` chunk under breadcrumb
/// `csv:row-N` (N is the 1-based data-row index).
fn csv_chunks(bytes: &[u8], path: &Path) -> Result<Vec<PreparedChunk>> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(bytes);
    // `headers()` borrows `&mut self`; clone so the `records()` loop can reborrow.
    let headers = rdr.headers().map_err(|e| extract_err(path, &e))?.clone();
    let header_vec = header_strs(&headers);
    let mut chunks: Vec<PreparedChunk> = Vec::new();
    for (row_idx, record) in rdr.records().enumerate() {
        let record = record.map_err(|e| extract_err(path, &e))?;
        let cells: Vec<String> = record.iter().map(|s| s.to_string()).collect();
        let text = row_text(&header_vec, &cells);
        if text.is_empty() {
            continue;
        }
        // On-disk line where this record starts, from the reader's own
        // position tracking. Deriving it as `row_idx + 2` drifts after any
        // record with a quoted embedded newline (one logical record spanning
        // several physical lines).
        let line = record
            .position()
            .map(|p| p.line() as usize)
            .unwrap_or(row_idx + 2);
        push_row_chunk(&mut chunks, "csv", row_idx + 1, line, text);
    }
    Ok(chunks)
}

/// Render an xlsx/xls/ods workbook as per-row chunks across every sheet. The
/// first row of each sheet is the header; each later row becomes one `col: val`
/// chunk under breadcrumb `{sheet}:row-N`.
fn workbook_chunks(bytes: &[u8], path: &Path) -> Result<Vec<PreparedChunk>> {
    let cursor = Cursor::new(bytes);
    let mut workbook = open_workbook_auto_from_rs(cursor).map_err(|e| extract_err(path, &e))?;
    let sheet_names = workbook.sheet_names().to_vec();
    let mut chunks: Vec<PreparedChunk> = Vec::new();
    for name in &sheet_names {
        let range = workbook
            .worksheet_range(name)
            .map_err(|e| extract_err(path, &e))?;
        let mut rows = range.rows();
        let Some(header_row) = rows.next() else {
            continue;
        };
        let headers: Vec<String> = header_row.iter().map(cell_to_string).collect();
        for (row_idx, row) in rows.enumerate() {
            let cells: Vec<String> = row.iter().map(cell_to_string).collect();
            let text = row_text(&headers, &cells);
            if text.is_empty() {
                continue;
            }
            // No on-disk line for binary formats: `line` is the per-sheet row ordinal.
            push_row_chunk(&mut chunks, name, row_idx + 1, row_idx + 1, text);
        }
    }
    Ok(chunks)
}

fn header_strs(headers: &csv::StringRecord) -> Vec<String> {
    headers.iter().map(|s| s.to_string()).collect()
}

/// One self-describing row: `col: val` per non-empty column, newline-joined.
/// A value with no matching header falls back to a positional `col_N` key so no
/// cell is silently dropped.
fn row_text(headers: &[String], cells: &[String]) -> String {
    let mut lines: Vec<String> = Vec::with_capacity(cells.len());
    for (i, val) in cells.iter().enumerate() {
        if val.trim().is_empty() {
            continue;
        }
        let key = headers
            .get(i)
            .filter(|h| !h.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("col_{}", i + 1));
        lines.push(format!("{key}: {val}"));
    }
    lines.join("\n")
}

fn push_row_chunk(
    chunks: &mut Vec<PreparedChunk>,
    sheet: &str,
    row: usize,
    line: usize,
    text: String,
) {
    let ord = chunks.len();
    chunks.push(PreparedChunk {
        ord,
        heading_path: vec![format!("{sheet}:row-{row}")],
        line_start: line,
        line_end: line,
        text,
        search_text: String::new(),
        claim_marks: None,
        structure: None,
        overlap_bytes: 0,
    });
}

/// Display a single spreadsheet cell as a string. `Data` implements `Display`,
/// so empty cells render as `""` and every scalar gets its natural rendering.
fn cell_to_string(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        other => other.to_string(),
    }
}

pub(super) fn extract_err(path: &Path, e: &dyn std::fmt::Display) -> HallouminateError {
    HallouminateError::Indexer(format!("extract {}: {e}", path.display()))
}

// ── Registry ──────────────────────────────────────────────────────────────

/// Holds one [`FormatHandler`] per [`Format`]. Constructed fresh per indexing
/// operation via the daemon's `make_registry` (cheap: a cloned tokenizer and
/// thin handler wrappers), then threaded through the indexer where the single
/// markdown chunker used to be. Handlers are boxed behind `dyn FormatHandler`
/// so the registry is not generic over the sizer (which would ripple `<S>` into
/// every indexer signature).
pub struct HandlerRegistry {
    markdown: Box<dyn FormatHandler>,
    text: Box<dyn FormatHandler>,
    rst: Box<dyn FormatHandler>,
    spreadsheet: Box<dyn FormatHandler>,
    pdf: Box<dyn FormatHandler>,
    json: Box<dyn FormatHandler>,
    jsonl: Box<dyn FormatHandler>,
}

impl HandlerRegistry {
    /// Build a registry over a single shared sizer (cloned into each text
    /// handler). `S: Clone` so each format handler can own a copy. Chunks hold
    /// at most `budget_tokens` of document text, with no limit on the embedder
    /// input; the daemon uses [`Self::for_embedding`].
    pub fn new<S>(sizer: S, budget_tokens: usize) -> Self
    where
        S: ChunkSizer + Clone + Send + Sync + 'static,
    {
        Self::with_limits(sizer, ChunkLimits::body_only(budget_tokens))
    }

    /// Build the production registry. `sizer` is the tokenizer of the embedding
    /// model. A chunk holds at most 384 tokens of document text, and fewer on a
    /// page whose headings, summary and tags are long, so that the embedder does
    /// not truncate it. Spreadsheet rows are never split and can still be
    /// longer.
    pub fn for_embedding<S>(sizer: S) -> Self
    where
        S: ChunkSizer + Clone + Send + Sync + 'static,
    {
        Self::with_limits(sizer, EMBED_CHUNK_LIMITS)
    }

    fn with_limits<S>(sizer: S, limits: ChunkLimits) -> Self
    where
        S: ChunkSizer + Clone + Send + Sync + 'static,
    {
        let markdown_chunker: Box<dyn CorpusChunker> = Box::new(
            crate::corpus::MarkdownChunker::with_limits(sizer.clone(), limits),
        );
        let rst_chunker: Box<dyn CorpusChunker> = Box::new(crate::corpus::RstChunker::with_limits(
            sizer.clone(),
            limits,
        ));
        Self {
            markdown: Box::new(MarkdownHandler::new(markdown_chunker)),
            rst: Box::new(RstHandler::new(rst_chunker)),
            spreadsheet: Box::new(SpreadsheetHandler),
            text: Box::new(TextHandler::new(sizer.clone(), limits)),
            pdf: Box::new(PdfHandler::new(sizer.clone(), limits)),
            json: Box::new(JsonHandler::new(sizer.clone(), limits)),
            jsonl: Box::new(JsonlHandler::new(sizer, limits.body)),
        }
    }

    /// The handler for a detected format. Total over the supported set.
    pub fn handler(&self, format: Format) -> &dyn FormatHandler {
        match format {
            Format::Markdown => self.markdown.as_ref(),
            Format::PlainText => self.text.as_ref(),
            Format::Rst => self.rst.as_ref(),
            Format::Spreadsheet => self.spreadsheet.as_ref(),
            Format::Pdf => self.pdf.as_ref(),
            Format::Json => self.json.as_ref(),
            Format::Jsonl => self.jsonl.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct WholeDocumentChunker;

    impl CorpusChunker for WholeDocumentChunker {
        fn chunk_text(
            &self,
            text: &str,
            _prefix: crate::corpus::ChunkPrefix<'_>,
        ) -> Vec<crate::corpus::Chunk> {
            vec![crate::corpus::Chunk {
                ord: 0,
                heading_path: vec!["Topic".into()],
                line_start: 1,
                line_end: text.lines().count().max(1),
                text: text.to_string(),
            }]
        }
    }

    #[test]
    fn markdown_structure_uses_real_heading_levels_and_full_source_markers() {
        let content = "## H2 only\n\nAuthored answer.\n<!-- HALLOUMINATE:INDEX-START -->\n- [Nav](./nav.md)\n- [More](./more.md)\n<!-- HALLOUMINATE:INDEX-END -->\nAuthored close.\n";
        let chunks = vec![
            Chunk {
                ord: 0,
                heading_path: vec!["H2 only".into()],
                line_start: 1,
                line_end: 3,
                text: String::new(),
            },
            Chunk {
                ord: 1,
                heading_path: vec!["H2 only".into()],
                line_start: 4,
                line_end: 5,
                text: String::new(),
            },
            Chunk {
                ord: 2,
                heading_path: vec!["H2 only".into()],
                line_start: 6,
                line_end: 7,
                text: String::new(),
            },
            Chunk {
                ord: 3,
                heading_path: vec!["H2 only".into()],
                line_start: 8,
                line_end: 8,
                text: String::new(),
            },
        ];
        let structures = markdown_structures(None, content, &chunks);
        assert_eq!(structures[0].title, None);
        assert_eq!(structures[0].headings, vec![(2, "H2 only".into())]);
        let expected = [false, true, true, false];
        for (structure, expected) in structures.iter().zip(expected) {
            assert_eq!(structure.generated_navigation, expected);
        }
    }

    #[test]
    fn markdown_structure_ignores_code_markers_and_setext_rule() {
        let content = "Setext title\n============\n\n```html\n<!-- HALLOUMINATE:INDEX-START -->\n```\nAuthored answer.\n<!-- HALLOUMINATE:INDEX-START -->\n- [Nav](./nav.md)\n<!-- HALLOUMINATE:INDEX-END -->\n";
        let chunks = vec![
            Chunk {
                ord: 0,
                heading_path: vec!["Setext title".into()],
                line_start: 1,
                line_end: 2,
                text: String::new(),
            },
            Chunk {
                ord: 1,
                heading_path: vec!["Setext title".into()],
                line_start: 7,
                line_end: 7,
                text: String::new(),
            },
            Chunk {
                ord: 2,
                heading_path: vec!["Setext title".into()],
                line_start: 8,
                line_end: 10,
                text: String::new(),
            },
        ];
        let structures = markdown_structures(None, content, &chunks);
        assert_eq!(structures[0].title.as_deref(), Some("Setext title"));
        assert!(!structures[0].generated_navigation);
        assert!(!structures[1].generated_navigation);
        assert!(structures[2].generated_navigation);
    }

    #[test]
    fn markdown_handler_marks_every_generated_only_index_chunk() {
        let bytes = b"# Cache recovery\n\n## Files\n\n<!-- HALLOUMINATE:INDEX-START -->\n- [Cache recovery restores the archive](./answer.md)\n- [Cache recovery restores the archive again](./answer.md)\n- [Cache recovery restores the archive safely](./answer.md)\n<!-- HALLOUMINATE:INDEX-END -->\n";
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("index.md"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes,
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        let handler = MarkdownHandler::new(Box::new(crate::corpus::MarkdownChunker::new(
            text_splitter::Characters,
            75,
        )));
        let prepared = handler.prepare(&ctx).expect("prepare generated index");
        let mut title_only_chunk = false;
        for chunk in &prepared.chunks {
            if chunk.text.trim() == "# Cache recovery" {
                title_only_chunk = true;
            }
            let Some(structure) = &chunk.structure else {
                panic!("Markdown chunk lacks structure: {chunk:?}");
            };
            assert!(
                structure.generated_navigation,
                "a generated-only file must not expose a non-generated chunk: {chunk:?}"
            );
        }
        assert!(
            title_only_chunk,
            "the real chunker must produce a title-only chunk: {:?}",
            prepared.chunks
        );
    }

    #[test]
    fn markdown_handler_multiline_setext_heading_does_not_make_generated_links_authored() {
        let bytes = b"Cache recovery\nfiles and references\n====================\n\n<!-- HALLOUMINATE:INDEX-START -->\n- [Cache recovery guide](./guide.md)\n- [Cache recovery answer](./answer.md)\n<!-- HALLOUMINATE:INDEX-END -->\n";
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("index.md"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes,
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        let handler = MarkdownHandler::new(Box::new(crate::corpus::MarkdownChunker::new(
            text_splitter::Characters,
            90,
        )));
        let prepared = handler.prepare(&ctx).expect("prepare Setext index");
        assert!(
            prepared.chunks.len() > 1,
            "fixture must split: {:?}",
            prepared.chunks
        );
        for chunk in &prepared.chunks {
            let Some(structure) = &chunk.structure else {
                panic!("Markdown chunk lacks structure: {chunk:?}");
            };
            assert_eq!(
                structure.title.as_deref(),
                Some("Cache recovery files and references"),
                "multiline Setext title must preserve word boundaries: {chunk:?}"
            );
            assert!(
                structure.generated_navigation,
                "multiline Setext heading must not make generated-only index authored: {chunk:?}"
            );
        }
    }

    #[test]
    fn search_text_composes_breadcrumb_summary_and_body_in_order() {
        let heading_path = vec!["Guide".into(), "Install".into()];

        let search_text = build_search_text(&heading_path, "File summary.", "Display body.");

        assert_eq!(search_text, "Guide > Install\nFile summary.\nDisplay body.");
    }

    fn prepare_page(markdown: &str) -> PreparedFile {
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("page.md"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes: markdown.as_bytes(),
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        MarkdownHandler::new(Box::new(WholeDocumentChunker))
            .prepare(&ctx)
            .expect("prepare page")
    }

    #[test]
    fn frontmatter_title_description_and_tags_reach_the_search_text_but_not_the_body() {
        let prepared = prepare_page(
            "---\nstatus: draft\ntitle: Falcon rota\ndescription: Who flies when.\ntags: wetland, reedbed\n---\n# Kestrel rotation\n\nWeekly.\n",
        );
        let chunk = &prepared.chunks[0];
        assert_eq!(prepared.summary, "Falcon rota — Who flies when.");
        assert!(
            chunk
                .search_text
                .starts_with("Topic\nFalcon rota — Who flies when. wetland reedbed\n"),
            "{}",
            chunk.search_text
        );
        assert_eq!(chunk.text, "# Kestrel rotation\n\nWeekly.\n");
        assert_eq!(
            prepared.frontmatter.as_deref(),
            Some(
                r#"{"status":"draft","owner":null,"last_verified":null,"confidence":null,"sources":[]}"#
            )
        );
        let structure = chunk.structure.as_ref().expect("Markdown structure");
        assert_eq!(structure.title.as_deref(), Some("Kestrel rotation"));
        assert_eq!(structure.frontmatter_title.as_deref(), Some("Falcon rota"));
    }

    #[test]
    fn only_whole_tags_within_the_cap_join_the_page_description() {
        // Two bytes for each character: the cap counts characters.
        let first = "é".repeat(60);
        let second = "b".repeat(TAGS_CAP - 62);
        let tags = vec![first.clone(), second.clone(), "c".into()];
        assert_eq!(
            describe_page("Summary", &tags),
            format!("Summary {first} {second}")
        );
    }

    #[test]
    fn markdown_search_text_excludes_footnotes_without_changing_display_text() {
        let bytes =
            b"# Topic\nClaim[^source] stays. <!--claim:confirmed-->\n\n[^source]: Citation.\n";
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("topic.md"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes,
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        let handler = MarkdownHandler::new(Box::new(WholeDocumentChunker));

        let prepared = handler.prepare(&ctx).expect("prepare markdown");
        let chunk = &prepared.chunks[0];

        assert!(chunk.text.contains("Claim[^source] stays."));
        assert!(chunk.text.contains("[^source]: Citation."));
        assert!(!chunk.text.contains("<!--claim:confirmed-->"));
        assert!(!chunk.search_text.contains("[^source]"));
        assert!(!chunk.search_text.contains("Citation."));
        assert!(!chunk.search_text.contains("<!--claim:confirmed-->"));
    }

    fn numbered_words(words: std::ops::Range<usize>) -> String {
        let mut text = String::new();
        for word in words {
            text.push_str(&format!("w{word:04} "));
        }
        text.trim_end().to_string()
    }

    fn prepare_with_registry(
        registry: &HandlerRegistry,
        format: Format,
        bytes: &[u8],
    ) -> PreparedFile {
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("page"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes,
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        registry
            .handler(format)
            .prepare(&ctx)
            .expect("prepare page")
    }

    fn prepare_with_limits(format: Format, bytes: &[u8], limits: ChunkLimits) -> PreparedFile {
        let registry = HandlerRegistry::with_limits(text_splitter::Characters, limits);
        prepare_with_registry(&registry, format, bytes)
    }

    /// A page in each format whose chunks repeat the page summary. The text is
    /// [`numbered_words`] from 0 to 400.
    fn pages_with_a_long_prefix() -> [(Format, Vec<u8>); 5] {
        let intro = numbered_words(0..60);
        let rest = numbered_words(60..400);
        [
            (
                Format::Markdown,
                format!("# Falcon rota\n\n{intro}\n\n## Winter\n\n{rest}\n").into_bytes(),
            ),
            (
                Format::Rst,
                format!("Falcon rota\n===========\n\n{intro}\n\nWinter\n------\n\n{rest}\n")
                    .into_bytes(),
            ),
            (
                Format::PlainText,
                format!("{intro}\n\n{rest}\n").into_bytes(),
            ),
            (
                Format::Json,
                format!("{{\"intro\": \"{intro}\", \"rest\": \"{rest}\"}}").into_bytes(),
            ),
            (
                Format::Pdf,
                pdf_bytes(
                    &format!("BT /F1 12 Tf ({intro} {rest}) Tj ET"),
                    "",
                    "",
                    |_, _, _| {},
                ),
            ),
        ]
    }

    #[test]
    fn the_production_registry_keeps_every_split_format_inside_the_embed_window() {
        let registry = HandlerRegistry::for_embedding(text_splitter::Characters);
        let record = format!("{{\"rest\": \"{}\"}}\n", numbered_words(0..400));
        let mut pages = Vec::from(pages_with_a_long_prefix());
        pages.push((Format::Jsonl, record.into_bytes()));
        for (format, bytes) in pages {
            let prepared = prepare_with_registry(&registry, format, &bytes);
            assert!(prepared.chunks.len() > 1, "{format:?}: page must split");
            for chunk in &prepared.chunks {
                let size = chunk.search_text.chars().count();
                assert!(
                    size <= EMBED_WINDOW_TOKENS - RESERVED_TOKENS,
                    "{format:?}: chunk {} has {size} characters",
                    chunk.ord
                );
            }
        }
    }

    #[test]
    fn a_repeated_page_summary_shrinks_chunks_to_the_input_limit_and_loses_no_text() {
        let limits = ChunkLimits {
            body: 400,
            input: 500,
        };
        for (format, bytes) in pages_with_a_long_prefix() {
            let prepared = prepare_with_limits(format, &bytes, limits);
            let mut longest = 0;
            let mut all_text = String::new();
            for chunk in &prepared.chunks {
                longest = longest.max(chunk.search_text.chars().count());
                all_text.push_str(&chunk.text);
                all_text.push(' ');
            }
            assert!(longest <= limits.input, "{format:?}: {longest} characters");
            assert!(
                longest > limits.input - 50,
                "{format:?}: chunks must use the room: {longest}"
            );
            for word in numbered_words(0..400).split(' ') {
                assert!(all_text.contains(word), "{format:?}: {word} is lost");
            }
        }
    }

    #[test]
    fn a_prefix_that_fits_beside_a_full_chunk_moves_no_chunk_boundary() {
        let page = format!(
            "# Rota\n\nShort.\n\n## Winter\n\n{}\n",
            numbered_words(0..400)
        );
        let limits = ChunkLimits {
            body: 400,
            input: 500,
        };
        let limited = prepare_with_limits(Format::Markdown, page.as_bytes(), limits);
        let unlimited = prepare_with_limits(
            Format::Markdown,
            page.as_bytes(),
            ChunkLimits::body_only(400),
        );
        assert_eq!(limited.chunks.len(), unlimited.chunks.len());
        for (limited, unlimited) in limited.chunks.iter().zip(&unlimited.chunks) {
            assert_eq!(limited.text, unlimited.text);
        }
    }

    #[test]
    fn rst_handler_attaches_section_breadcrumb_and_omits_frontmatter() {
        let bytes = b"Overview\n========\n\nThe melange flows.\n";
        let corpus_key = CorpusKey::from_configured_root("docs", "/tmp/docs");
        let file = FileRef::new(std::path::PathBuf::from("guide.rst"));
        let ctx = PrepareCtx {
            corpus_key: &corpus_key,
            file: &file,
            mtime: Mtime(1),
            bytes,
            content_hash: "hash".into(),
            indexed_at_ms: 2,
        };
        let chunker: Box<dyn CorpusChunker> = Box::new(crate::corpus::RstChunker::new(
            text_splitter::Characters,
            2000,
        ));
        let handler = RstHandler::new(chunker);

        let prepared = handler.prepare(&ctx).expect("prepare rst");
        assert!(prepared.frontmatter.is_none(), "RST has no frontmatter");
        let chunk = &prepared.chunks[0];
        assert_eq!(chunk.heading_path, vec!["Overview".to_string()]);
        assert!(chunk.text.contains("The melange flows."));
        assert!(chunk.claim_marks.is_none());
        assert!(chunk.structure.is_none());
    }

    #[test]
    fn csv_line_range_tracks_physical_lines_across_quoted_newlines() {
        // `alice`'s note contains a quoted newline, so her record spans
        // physical lines 2-3 and `bob` starts on physical line 4. The
        // `push_row_chunk` contract says CSV `line` is the true on-disk
        // line — deriving it from the logical record ordinal drifts every
        // record that follows a multi-line record.
        let bytes = b"name,note\nalice,\"hello\nworld\"\nbob,ok\n";
        let chunks = csv_chunks(bytes, Path::new("t.csv")).expect("parse csv");
        assert_eq!(chunks.len(), 2, "two data rows");
        assert_eq!(
            (chunks[0].line_start, chunks[0].line_end),
            (2, 2),
            "alice's record starts on line 2"
        );
        assert_eq!(
            (chunks[1].line_start, chunks[1].line_end),
            (4, 4),
            "bob is on physical line 4, not logical-record line 3"
        );
    }

    /// One page under a `Pages` root that inherits `Resources` and `MediaBox`.
    /// Form XObjects `/A` and `/B` hold `form_a` and `form_b`.
    fn pdf_bytes(
        page_content: &str,
        form_a: &str,
        form_b: &str,
        edit: impl FnOnce(&mut Document, ObjectId, ObjectId),
    ) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font = doc.add_object(pdf_dict([
            ("Type", pdf_name("Font")),
            ("Subtype", pdf_name("Type1")),
            ("BaseFont", pdf_name("Helvetica")),
        ]));
        let mut forms = Vec::new();
        for content in [form_a, form_b] {
            let form = Stream::new(
                pdf_dict([("Subtype", pdf_name("Form"))]),
                content.as_bytes().to_vec(),
            );
            forms.push(Object::Reference(doc.add_object(form)));
        }
        let resources = pdf_dict([
            ("Font", pdf_dict([("F1", Object::Reference(font))]).into()),
            (
                "XObject",
                pdf_dict([("A", forms[0].clone()), ("B", forms[1].clone())]).into(),
            ),
        ]);
        let contents = doc.add_object(Stream::new(
            Dictionary::new(),
            page_content.as_bytes().to_vec(),
        ));
        let page_id = doc.add_object(pdf_dict([
            ("Type", pdf_name("Page")),
            ("Parent", Object::Reference(pages_id)),
            ("Contents", Object::Reference(contents)),
        ]));
        let media_box = [0, 0, 612, 792].map(Object::Integer).to_vec();
        let pages = pdf_dict([
            ("Type", pdf_name("Pages")),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
            ("Resources", resources.into()),
            ("MediaBox", Object::Array(media_box)),
        ]);
        doc.objects.insert(pages_id, pages.into());
        let catalog = doc.add_object(pdf_dict([
            ("Type", pdf_name("Catalog")),
            ("Pages", Object::Reference(pages_id)),
        ]));
        doc.trailer.set("Root", Object::Reference(catalog));
        edit(&mut doc, page_id, pages_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("serialize the PDF");
        bytes
    }

    fn pdf_dict<const N: usize>(entries: [(&str, Object); N]) -> Dictionary {
        let mut dict = Dictionary::new();
        for (key, value) in entries {
            dict.set(key, value);
        }
        dict
    }

    fn pdf_name(name: &str) -> Object {
        Object::Name(name.as_bytes().to_vec())
    }

    fn set_parent(doc: &mut Document, node: ObjectId, parent: ObjectId) {
        let dict = doc.get_dictionary_mut(node).expect("page tree node");
        dict.set("Parent", Object::Reference(parent));
    }

    fn drop_inherited(doc: &mut Document, pages_id: ObjectId) {
        let pages = doc.get_dictionary_mut(pages_id).expect("Pages node");
        pages.remove(b"Resources");
        pages.remove(b"MediaBox");
    }

    /// Extracts on a separate thread so that a loop fails the test instead of
    /// hanging the suite.
    fn extract_within_timeout(bytes: Vec<u8>) -> Result<Vec<String>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(extract_pdf_pages(Path::new("t.pdf"), &bytes)));
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("PDF extraction did not finish")
    }

    fn assert_extraction_rejects(bytes: Vec<u8>, reason: &str) {
        let error = extract_within_timeout(bytes).expect_err("a cyclic PDF must be rejected");
        let message = error.to_string();
        assert!(message.contains("extract t.pdf"), "{message}");
        assert!(message.contains(reason), "{message}");
    }

    #[test]
    fn pdf_page_that_is_its_own_parent_is_rejected() {
        let bytes = pdf_bytes("", "", "", |doc, page_id, pages_id| {
            drop_inherited(doc, pages_id);
            set_parent(doc, page_id, page_id);
        });
        assert_extraction_rejects(bytes, "/Parent chain forms a cycle");
    }

    #[test]
    fn pdf_parent_cycle_through_two_nodes_is_rejected() {
        let bytes = pdf_bytes("", "", "", |doc, page_id, pages_id| {
            drop_inherited(doc, pages_id);
            set_parent(doc, pages_id, page_id);
        });
        assert_extraction_rejects(bytes, "/Parent chain forms a cycle");
    }

    #[test]
    fn pdf_form_xobject_that_invokes_itself_is_rejected() {
        let bytes = pdf_bytes("/A Do", "/A Do", "", |_, _, _| {});
        assert_extraction_rejects(bytes, "form XObjects invoke each other in a cycle");
    }

    #[test]
    fn pdf_form_xobjects_that_invoke_each_other_are_rejected() {
        let bytes = pdf_bytes("/A Do", "/B Do", "/A Do", |_, _, _| {});
        assert_extraction_rejects(bytes, "form XObjects invoke each other in a cycle");
    }

    #[test]
    fn pdf_with_inherited_resources_and_reused_forms_extracts_text() {
        let bytes = pdf_bytes(
            "/A Do /A Do",
            "/B Do",
            "BT /F1 12 Tf (melange) Tj ET",
            |_, _, _| {},
        );
        let pages = extract_within_timeout(bytes).expect("an acyclic PDF extracts");
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].matches("melange").count(), 2, "{:?}", pages[0]);
    }

    #[test]
    fn split_into_chunks_records_the_prefix_each_chunk_repeats() {
        let mut words = Vec::new();
        for index in 0..60 {
            words.push(format!("w{index:03}"));
        }
        let text = words.join(" ");
        let splitter = overlapping_splitter(text_splitter::Characters, 80);
        let mut chunks = Vec::new();
        split_into_chunks(&splitter, &text, &[], "", &mut chunks);

        assert!(chunks.len() > 2, "fixture must split: {}", chunks.len());
        assert_eq!(chunks[0].overlap_bytes, 0);
        for pair in chunks.windows(2) {
            let [previous, current] = pair else {
                panic!("windows(2) yields pairs");
            };
            assert!(current.overlap_bytes > 0, "{:?}", current.text);
            let repeated = &current.text[..current.overlap_bytes];
            assert!(
                previous.text.ends_with(repeated),
                "{repeated:?} must end {:?}",
                previous.text
            );
        }
    }

    #[test]
    fn overlapping_splitter_keeps_no_overlap_for_a_tiny_budget() {
        let splitter = overlapping_splitter(text_splitter::Characters, 7);
        let mut chunks = Vec::new();
        split_into_chunks(&splitter, "aaaa bbbb cccc dddd", &[], "", &mut chunks);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert_eq!(chunk.overlap_bytes, 0, "{:?}", chunk.text);
        }
    }
}
