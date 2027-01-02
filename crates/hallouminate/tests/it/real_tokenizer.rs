//! Spec §8.1 #9: chunker budget compliance with the actual BGE-small
//! tokenizer. `#[ignore]`-gated because it downloads ~few-MB of tokenizer
//! files from HuggingFace on first run; opt-in via `cargo test -- --ignored`.

use std::path::{Path, PathBuf};

use hallouminate_adapters::{EmbedRole, instruction_prefix};
use hallouminate_domain::common::{CorpusKey, FileRef, Mtime};
use hallouminate_domain::corpus::{MarkdownChunker, Tokenizer, load_tokenizer};
use hallouminate_domain::embeddings::{EMBED_WINDOW_TOKENS, SUPPORTED_MODELS};
use hallouminate_domain::indexer::{HandlerRegistry, PrepareCtx, detect_format};

const BGE_MODEL: &str = "BAAI/bge-small-en-v1.5";
const BGE_BUDGET_TOKENS: usize = 480; // 90% cushion under BGE-small's 512 max

/// A page whose title, first paragraph and headings put a long prefix on each
/// chunk. `word` repeats in the prose, so the caller picks the script.
fn page_with_a_long_prefix(word: &str) -> String {
    let phrase = [word; 12].join(" ");
    let prose = [word; 900].join(" ");
    format!(
        "# {phrase}\n\n{phrase} {phrase} {phrase}.\n\n## {phrase}\n\n{prose}\n\n### {phrase}\n\n{prose}\n"
    )
}

#[test]
#[ignore = "downloads tokenizer files on first run; opt-in via --ignored"]
fn no_production_chunk_exceeds_the_window_of_any_supported_model() {
    let corpus_key = CorpusKey {
        name: "docs".into(),
        canonical_root: PathBuf::from("/docs"),
    };
    for model in SUPPORTED_MODELS {
        let tokenizer = load_tokenizer(model).expect("load tokenizer");
        let registry = HandlerRegistry::for_embedding(tokenizer.clone());
        let mut whole = tokenizer;
        whole.with_truncation(None).expect("turn truncation off");
        whole.with_padding(None);
        for word in ["retrieval", "Käserei-Übersicht", "検索品質"] {
            let page = page_with_a_long_prefix(word);
            for name in ["page.md", "page.txt"] {
                let Some(format) = detect_format(Path::new(name), page.as_bytes()) else {
                    panic!("{name} has no handler");
                };
                let file = FileRef::new(PathBuf::from(name));
                let prepared = registry
                    .handler(format)
                    .prepare(&PrepareCtx {
                        corpus_key: &corpus_key,
                        file: &file,
                        mtime: Mtime(0),
                        bytes: page.as_bytes(),
                        content_hash: String::new(),
                        indexed_at_ms: 0,
                    })
                    .expect("prepare page");
                assert!(prepared.chunks.len() > 1, "{model} {name}: page must split");
                for chunk in &prepared.chunks {
                    let input = format!(
                        "{}{}",
                        instruction_prefix(model, EmbedRole::Passage),
                        chunk.search_text
                    );
                    let tokens = whole.encode(input, true).expect("tokenize chunk").len();
                    assert!(
                        tokens <= EMBED_WINDOW_TOKENS,
                        "{model} {name} {word}: chunk {} has {tokens} tokens",
                        chunk.ord
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "downloads tokenizer files on first run; opt-in via --ignored"]
fn chunker_with_real_bge_tokenizer_respects_token_budget() {
    let tok: Tokenizer = load_tokenizer(BGE_MODEL).expect("load BGE tokenizer");
    let chunker = MarkdownChunker::new(tok.clone(), BGE_BUDGET_TOKENS);

    // A markdown document large enough to force splitting on the BGE budget.
    let big_text = include_str!("fixtures/large.md");
    let chunks = chunker.chunk(big_text);
    assert!(!chunks.is_empty(), "must produce at least one chunk");

    for (i, c) in chunks.iter().enumerate() {
        let encoded = tok
            .encode(c.text.clone(), false)
            .expect("tokenize chunk for verification");
        assert!(
            encoded.len() <= BGE_BUDGET_TOKENS,
            "chunk {i} exceeded budget: {} tokens > {}\n--text--\n{}",
            encoded.len(),
            BGE_BUDGET_TOKENS,
            c.text
        );
    }
}

#[test]
#[ignore = "downloads tokenizer files on first run; opt-in via --ignored"]
fn chunker_with_real_bge_tokenizer_preserves_headings() {
    let tok = load_tokenizer(BGE_MODEL).expect("load BGE tokenizer");
    let chunker = MarkdownChunker::new(tok, BGE_BUDGET_TOKENS);
    let text = "# Top Section\n\nintro paragraph.\n\n## Subsection\n\nmore content.\n";
    let chunks = chunker.chunk(text);
    assert!(!chunks.is_empty());
    // first chunk should carry the H1 in its heading_path
    assert!(
        chunks
            .iter()
            .any(|c| c.heading_path.contains(&"Top Section".to_string())),
        "no chunk carried the H1 heading path: {:?}",
        chunks
            .iter()
            .map(|c| c.heading_path.clone())
            .collect::<Vec<_>>()
    );
}
