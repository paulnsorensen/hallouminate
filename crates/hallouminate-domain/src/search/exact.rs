//! Exact evidence for ranked search.
//!
//! BM25 splits an identifier such as `queue-depth` into words, and a short
//! section can sit inside a chunk that carries another heading. Both then
//! miss the candidate pool or lose to pages that repeat the words. This
//! module finds the chunks that hold an identifier of the query verbatim, and
//! the chunks that hold a heading equal to the query.

use std::collections::HashMap;

use futures_util::future::try_join_all;
use pulldown_cmark::{Event, Parser, Tag};

use crate::common::{CorpusKey, Result};
use crate::corpus::collect_heading_text;
use crate::indexer::SearchHit;

use super::phrase::{body_occurrence_count, collapse_whitespace};
use super::terms::split_terms;
use super::{ChunkRetrieval, RootHandle};

/// Most identifiers of one query that get their own store scan.
const MAX_IDENTIFIERS: usize = 4;

/// Longest query topic, in words, that can equal a heading.
const MAX_HEADING_WORDS: usize = 8;

/// Most rows one heading scan reads. The scan also returns the later chunks
/// of a section, so it needs more rows than the pool has.
const HEADING_SCAN_ROWS: usize = 500;

/// The parts of a query that can match exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ExactQuery {
    /// Lowercased query without the function words around its topic.
    topic: Option<String>,
    /// Lowercased query words that hold punctuation between letters or digits.
    identifiers: Vec<String>,
    /// Whether the topic is one identifier and nothing else.
    sole_identifier: bool,
}

/// How strongly a chunk matches the query exactly, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ExactMatch {
    /// Holds one identifier of the query, or a heading equal to its topic.
    Partial,
    /// Belongs to a page whose title equals the topic, and is not generated
    /// navigation.
    Title,
    /// Holds the identifier that is the whole query, or the glossary entry
    /// for its topic.
    Whole,
}

impl ExactQuery {
    pub(super) fn parse(query: &str) -> Self {
        let query = collapse_whitespace(&query.to_lowercase());
        let mut words = Vec::new();
        for word in query.split(' ') {
            let word = word.trim_matches(|ch: char| !ch.is_alphanumeric());
            if !word.is_empty() {
                words.push(word);
            }
        }
        let mut identifiers = Vec::new();
        for word in &words {
            let identifier = (*word).to_string();
            if is_identifier(word)
                && !identifiers.contains(&identifier)
                && identifiers.len() < MAX_IDENTIFIERS
            {
                identifiers.push(identifier);
            }
        }
        let mut words = words.as_slice();
        while let [first, rest @ ..] = words {
            if !split_terms(first).is_empty() {
                break;
            }
            words = rest;
        }
        while let [rest @ .., last] = words {
            if !split_terms(last).is_empty() {
                break;
            }
            words = rest;
        }
        let topic = if words.is_empty() || words.len() > MAX_HEADING_WORDS {
            None
        } else {
            Some(words.join(" "))
        };
        let sole_identifier = words.len() == 1 && identifiers.len() == 1;
        Self {
            topic,
            identifiers,
            sole_identifier,
        }
    }

    /// Rates one chunk, or returns `None` when it holds no exact match.
    pub(super) fn rate(&self, hit: &SearchHit) -> Option<ExactMatch> {
        let mut best = None;
        for identifier in &self.identifiers {
            if body_occurrence_count(&hit.text, identifier) > 0 {
                best = Some(if self.sole_identifier {
                    ExactMatch::Whole
                } else {
                    ExactMatch::Partial
                });
                break;
            }
        }
        let Some(topic) = &self.topic else {
            return best;
        };
        let mut title_matches = false;
        let mut glossary = false;
        let mut navigation = false;
        if let Some(structure) = &hit.structure {
            navigation = structure.generated_navigation;
            for title in structure.titles() {
                title_matches |= same_words(title, topic);
                glossary |= is_glossary(title);
            }
        }
        let found = if title_matches && !navigation {
            Some(ExactMatch::Title)
        } else if title_matches {
            Some(ExactMatch::Partial)
        } else if !holds_heading(&hit.text, topic) {
            None
        } else if glossary {
            Some(ExactMatch::Whole)
        } else {
            Some(ExactMatch::Partial)
        };
        best.max(found)
    }
}

/// Finds the chunks of one root that match `query` exactly, whether or not
/// BM25 or the vector search returns them.
///
/// A part of the query that matches more than `limit` chunks does not tell
/// pages apart, so the returned query leaves it out.
pub(super) async fn retrieve_exact(
    store: &dyn ChunkRetrieval,
    corpus_key: &CorpusKey,
    query: ExactQuery,
    limit: usize,
    handle: Option<&RootHandle>,
) -> Result<(ExactQuery, Vec<SearchHit>)> {
    let ExactQuery {
        topic,
        identifiers,
        sole_identifier,
    } = query;
    let mut scans = Vec::with_capacity(identifiers.len());
    for identifier in &identifiers {
        scans.push(store.retrieve_phrase_in(corpus_key, identifier, limit + 1, handle));
    }
    let heading_scan = async {
        let Some(topic) = &topic else {
            return Ok(Vec::new());
        };
        store
            .retrieve_heading_in(corpus_key, singular(topic), HEADING_SCAN_ROWS, handle)
            .await
    };
    let (scanned, headed) = tokio::try_join!(try_join_all(scans), heading_scan)?;

    let mut found = HashMap::new();
    let mut distinctive = Vec::new();
    for (identifier, mut hits) in identifiers.into_iter().zip(scanned) {
        hits.retain(|hit| body_occurrence_count(&hit.text, &identifier) > 0);
        if hits.len() > limit {
            continue;
        }
        distinctive.push(identifier);
        for hit in hits {
            found.insert(hit.chunk_id.clone(), hit);
        }
    }
    let mut kept = None;
    if let Some(topic) = topic {
        let equal = equal_headings(headed, &topic);
        if equal.len() <= limit {
            kept = Some(topic);
            for hit in equal {
                found.insert(hit.chunk_id.clone(), hit);
            }
        }
    }
    let query = ExactQuery {
        topic: kept,
        identifiers: distinctive,
        sole_identifier,
    };
    Ok((query, found.into_values().collect()))
}

/// Keeps the hits that hold a heading equal to `topic`, and one hit of each
/// page whose frontmatter title equals it.
///
/// The frontmatter title is on every chunk of its page, so the best hit stands
/// for the page: authored text before generated navigation, then a hit that
/// holds an equal heading, then the first hit in the file.
fn equal_headings(headed: Vec<SearchHit>, topic: &str) -> Vec<SearchHit> {
    let mut equal = Vec::new();
    let mut titled = HashMap::new();
    for hit in headed {
        let heading = holds_heading(&hit.text, topic);
        let mut page_titled = false;
        let mut navigation = false;
        if let Some(structure) = &hit.structure {
            navigation = structure.generated_navigation;
            if let Some(title) = &structure.frontmatter_title {
                page_titled = same_words(title, topic);
            }
        }
        if page_titled {
            let order = (navigation, !heading, hit.line_start);
            let best = titled
                .entry(hit.file_ref.clone())
                .or_insert_with(|| (order, hit.clone()));
            if order < best.0 {
                *best = (order, hit);
            }
        } else if heading {
            equal.push(hit);
        }
    }
    for (_order, hit) in titled.into_values() {
        equal.push(hit);
    }
    equal
}

/// Whether punctuation joins letters or digits inside `word`, so that word
/// segmentation can split it. An apostrophe does not count.
fn is_identifier(word: &str) -> bool {
    for ch in word.chars() {
        if !ch.is_alphanumeric() && ch != '\'' && ch != '\u{2019}' {
            return true;
        }
    }
    false
}

/// Whether a Markdown heading of `text` equals `topic`.
fn holds_heading(text: &str, topic: &str) -> bool {
    let mut events = Parser::new(text).into_offset_iter();
    while let Some((event, _range)) = events.next() {
        let Event::Start(Tag::Heading { .. }) = event else {
            continue;
        };
        if same_words(&collect_heading_text(&mut events), topic) {
            return true;
        }
    }
    false
}

/// Whether both texts hold the same content words in the same order, with
/// singular and plural equal.
fn same_words(left: &str, right: &str) -> bool {
    let left = split_terms(left);
    let right = split_terms(right);
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    for (left, right) in left.iter().zip(&right) {
        if singular(left) != singular(right) {
            return false;
        }
    }
    true
}

fn is_glossary(title: &str) -> bool {
    same_words(title, "glossary")
}

/// Drops the plural `s` of the last word.
pub(super) fn singular(text: &str) -> &str {
    let Some(stem) = text.strip_suffix('s') else {
        return text;
    };
    if stem.ends_with('s') || stem.chars().count() < 3 {
        return text;
    }
    stem
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(query: &str) -> (Option<String>, Vec<String>, bool) {
        let ExactQuery {
            topic,
            identifiers,
            sole_identifier,
        } = ExactQuery::parse(query);
        (topic, identifiers, sole_identifier)
    }

    #[test]
    fn a_question_reduces_to_its_topic() {
        for (query, topic) in [
            ("What is a lantern?", Some("lantern")),
            ("what are lanterns", Some("lanterns")),
            ("state of the art", Some("state of the art")),
            ("what is the", None),
            ("", None),
        ] {
            assert_eq!(parts(query).0.as_deref(), topic, "{query}");
        }
    }

    #[test]
    fn only_words_with_inner_punctuation_are_identifiers() {
        assert_eq!(
            parts("`Queue-Depth`"),
            (Some("queue-depth".into()), vec!["queue-depth".into()], true)
        );
        assert_eq!(
            parts("why does Date.now break a workflow?").1,
            vec!["date.now".to_string()]
        );
        assert!(!parts("why does Date.now break a workflow?").2);
        assert!(parts("don't stop, now.").1.is_empty());
    }

    #[test]
    fn a_heading_must_hold_every_word_and_no_more() {
        let text = "## Hook report\n\nBody.\n\n## Lanterns\n\nBody.\n";
        assert!(holds_heading(text, "lantern"));
        assert!(!holds_heading("## Lantern list\n", "lantern"));
        assert!(!holds_heading("A lantern is a light.\n", "lantern"));
        assert!(!holds_heading("```sh\n# lantern\n```\n", "lantern"));
        assert!(!holds_heading("~~~md\n## Lantern\n~~~\n", "lantern"));
    }

    #[test]
    fn every_markdown_heading_form_counts() {
        for text in [
            "# Queue *drain*\n",
            "Queue drain\n===========\n",
            "## `Queue` drain ##\n",
        ] {
            assert!(holds_heading(text, "queue drain"), "{text}");
        }
    }
}
