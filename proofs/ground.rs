#[path = "../crates/hallouminate-domain/src/ground/phrase.rs"]
mod phrase;
#[allow(dead_code)]
#[path = "../crates/hallouminate/src/cli/ground/request.rs"]
mod request;

// Only the data needed to compile the request and the cross-root selection.
type Format = ();
type GroundGroupBy = ();
type GroundMatch = ();

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, kani::Arbitrary)]
enum GroundOutput {
    #[default]
    Hits,
    Counts,
    Paths,
}

pub(super) mod footnotes {
    pub enum FootnoteMode {
        Include,
    }
}

#[allow(dead_code)]
pub(super) struct GroundRequest {
    query: String,
    corpus: Option<String>,
    top_files: Option<usize>,
    chunks_per_file: Option<usize>,
    limit: Option<usize>,
    snippet_chars: Option<usize>,
    footnote_mode: footnotes::FootnoteMode,
    match_mode: GroundMatch,
    group_by: GroundGroupBy,
    output: GroundOutput,
}

pub(super) mod indexer {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    pub struct CorpusKey {
        pub name: &'static str,
    }

    pub struct SearchHit {
        pub score: f32,
        pub file_ref: u8,
        pub corpus_key: CorpusKey,
    }
}

#[kani::proof]
fn cli_preserves_ground_limit() {
    let limit: Option<usize> = kani::any();
    let args = request::GroundArgs {
        limit,
        top_files: kani::any(),
        chunks_per_file: kani::any(),
        snippet_chars: kani::any(),
        output: kani::any(),
        ..Default::default()
    };
    let req = args.into_request();
    assert!(req.limit == limit);
    kani::cover!(limit.is_none());
    kani::cover!(limit == Some(0));
    kani::cover!(limit == Some(usize::MAX));
}

#[kani::proof]
#[kani::unwind(5)]
fn phrase_limit_spans_roots() {
    let first: u8 = kani::any();
    let second: u8 = kani::any();
    kani::assume(first > 0 && second > 0);
    let first_path: u8 = kani::any();
    let second_path: u8 = kani::any();
    kani::assume(first_path != second_path);
    let mut hits = vec![
        indexer::SearchHit {
            score: f32::from(first),
            file_ref: first_path,
            corpus_key: indexer::CorpusKey { name: "a" },
        },
        indexer::SearchHit {
            score: f32::from(second),
            file_ref: second_path,
            corpus_key: indexer::CorpusKey { name: "b" },
        },
    ];
    let limit: usize = kani::any();
    let output: GroundOutput = kani::any();
    let priority = match kani::any::<Option<bool>>() {
        Some(true) => Some("a"),
        Some(false) => Some("b"),
        None => None,
    };
    let omitted = phrase::limit_hits(&mut hits, output, limit, priority);
    let expected = if output == GroundOutput::Counts {
        2
    } else {
        limit.min(2)
    };
    assert!(hits.len() == expected);
    assert!(omitted == (expected < 2).then_some(2 - expected));
    if expected == 1 {
        let best = if first > second || (first == second && priority == Some("a")) {
            first_path
        } else if second > first || priority == Some("b") {
            second_path
        } else {
            first_path.min(second_path)
        };
        assert!(hits[0].file_ref == best);
    } else if expected == 2 {
        assert!(hits[0].file_ref != hits[1].file_ref);
    }
    kani::cover!(hits.is_empty());
    kani::cover!(output == GroundOutput::Hits && limit == 1 && second > first);
    kani::cover!(
        output == GroundOutput::Paths && limit == 1 && second == first && priority == Some("b")
    );
    kani::cover!(output == GroundOutput::Counts && limit == 0);
}
