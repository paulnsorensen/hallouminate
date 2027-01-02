use crate::indexer::SearchHit;

use super::GroundOutput;

/// Apply one chunk budget across roots and report any additional omissions.
pub(super) fn limit_hits(
    hits: &mut Vec<SearchHit>,
    output: GroundOutput,
    limit: usize,
    priority_corpus: Option<&str>,
) -> Option<usize> {
    match output {
        GroundOutput::Counts => return None,
        GroundOutput::Hits | GroundOutput::Paths => {}
    }
    if hits.len() <= limit {
        return None;
    }

    // Each root already broke ties within a file by line and chunk ID.
    // A stable sort keeps that order while comparing occurrence counts across roots.
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| match priority_corpus {
                Some(p) => (b.corpus_key.name == p).cmp(&(a.corpus_key.name == p)),
                None => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.file_ref.cmp(&b.file_ref))
            .then_with(|| a.corpus_key.cmp(&b.corpus_key))
    });
    let omitted = hits.len() - limit;
    hits.truncate(limit);
    Some(omitted)
}
