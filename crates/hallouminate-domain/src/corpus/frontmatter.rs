//! Optional page-level YAML frontmatter (lifecycle, provenance, description).
//!
//! Hallouminate enforces no markdown schema, so frontmatter is *optional*: a
//! leading `---…---` block is parsed when present and stripped before the body
//! reaches the chunker and keyword passes. Only `title`, `description` and
//! `tags` feed retrieval; no other field may pollute it. Absence is the normal
//! case and every recognized field is optional. Parsing is fail-soft: a
//! malformed, unterminated, or non-mapping block is treated as plain body
//! content rather than rejecting the file, since the corpus stores the
//! author's bytes verbatim.
//!
//! Only recognized fields are read; unknown YAML keys are ignored (the file on
//! disk stays the source of truth). The lifecycle and provenance fields are
//! serialized to a single canonical JSON string that the storage layer
//! denormalizes onto every chunk row, where the downstream lint pass (E2) can
//! consume them.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Lifecycle state of a wiki page, with the values of the Open Knowledge Format
/// (OKF). Parsed case-insensitively; an unrecognized value leaves
/// [`Frontmatter::status`] `None` (E2 owns the "unknown status" advisory)
/// rather than failing the whole block.
///
/// The earlier values `reviewed` and `trusted` read as [`Self::Stable`], in a
/// page and in an index row that was stored before the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleStatus {
    Draft,
    #[serde(alias = "reviewed", alias = "trusted")]
    Stable,
    Deprecated,
}

impl LifecycleStatus {
    /// Case-insensitive parse. Returns `None` for any unrecognized value.
    fn from_str_ci(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "draft" => Some(Self::Draft),
            "stable" | "reviewed" | "trusted" => Some(Self::Stable),
            "deprecated" => Some(Self::Deprecated),
            _ => None,
        }
    }
}

/// Recognized frontmatter fields. Every field is optional — absence is normal.
///
/// `#[serde(default)]` at the container level means any missing key falls back
/// to its `Default`, so a partial block (or `{}`) parses cleanly. Unknown keys
/// are ignored by serde, keeping the on-disk file authoritative.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Frontmatter {
    /// Lifecycle state. An unrecognized value parses the block but leaves this
    /// `None`.
    #[serde(deserialize_with = "deserialize_status")]
    pub status: Option<LifecycleStatus>,
    /// Free-form owner (person/team). Stored as-is.
    pub owner: Option<String>,
    /// Display text for the last verification.
    ///
    /// Direct deserialization accepts only a string or null. When
    /// [`split_frontmatter`] recovers a page mapping, it drops other values. It
    /// prefers the time of the latest OKF `verified` event to this key.
    #[serde(deserialize_with = "deserialize_label")]
    pub last_verified: Option<String>,
    /// Free-form confidence label for now; E2 may constrain it.
    pub confidence: Option<String>,
    /// Provenance source list; empty when absent.
    pub sources: Vec<String>,
    /// Page title. The summary uses it in place of the first H1, because a
    /// format such as OKF keeps the title here and uses H1 for sections. A value
    /// that is not text, or is blank, reads as absent. Only
    /// [`split_frontmatter`] sets this field, `description` and `tags`.
    #[serde(skip)]
    pub title: Option<String>,
    /// One-sentence page description. Same value rules as `title`.
    #[serde(skip)]
    pub description: Option<String>,
    /// Page tags: a list, or one text with commas between the tags. Tags that
    /// are not text, or are blank, are dropped.
    #[serde(skip)]
    pub tags: Vec<String>,
}

/// The fields that describe a page to search.
///
/// Other tools own these keys. They are read apart from the other fields, so
/// that a block with one of them twice, or with a number over 64 bits in one,
/// loses only these three.
#[derive(Default, Deserialize)]
#[serde(default)]
struct PageFields {
    #[serde(deserialize_with = "deserialize_text")]
    title: Option<String>,
    #[serde(deserialize_with = "deserialize_text")]
    description: Option<String>,
    #[serde(deserialize_with = "deserialize_tags")]
    tags: Vec<String>,
}

/// The time of the latest OKF `verified` event, read apart for the same reason
/// as [`PageFields`].
#[derive(Default, Deserialize)]
#[serde(default)]
struct VerifiedField {
    #[serde(deserialize_with = "deserialize_verified")]
    verified: Option<String>,
}

impl Frontmatter {
    /// Serialize the lifecycle and provenance fields to a canonical JSON string.
    ///
    /// The shape is fixed (five keys, declaration order, `status` lowercased,
    /// `None` → `null`) so the downstream lint (E2) can rely on a stable
    /// schema. The title, description, and tags are left out, because the
    /// summary and search text already carry them. Serialization of this
    /// plain-data struct cannot fail.
    pub fn to_canonical_json(&self) -> String {
        serde_json::to_string(self).expect("Frontmatter is plain data; serialization cannot fail")
    }
}

fn deserialize_label<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    let Some(label) = value.as_str() else {
        return Err(serde::de::Error::custom("expected a string or null"));
    };
    Ok(Some(label.to_owned()))
}

fn clean_text(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// Reads text and yields `None` for any other value.
fn deserialize_text<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(clean_text))
}

fn deserialize_tags<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    let mut tags = Vec::new();
    if let Some(text) = value.as_str() {
        for tag in text.split(',') {
            tags.extend(clean_text(tag));
        }
    }
    if let Some(items) = value.as_sequence() {
        for item in items {
            tags.extend(item.as_str().and_then(clean_text));
        }
    }
    Ok(tags)
}

/// Reads the latest `at` of the OKF `verified` events: one `{ by, at }` mapping
/// or a list of them. An event without `by` or without a valid `at` does not
/// count.
fn deserialize_verified<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_yaml_ng::Value::deserialize(deserializer)?;
    let events = match value.as_sequence() {
        Some(events) => events.as_slice(),
        None => std::slice::from_ref(&value),
    };
    let mut latest: Option<(DateTime<Utc>, String)> = None;
    for event in events {
        let text = |key: &str| {
            event
                .get(key)
                .and_then(serde_yaml_ng::Value::as_str)
                .and_then(clean_text)
        };
        let (Some(_by), Some(at)) = (text("by"), text("at")) else {
            continue;
        };
        let Some(instant) = parse_okf_time(&at) else {
            continue;
        };
        if latest.as_ref().is_none_or(|(newest, _)| instant > *newest) {
            latest = Some((instant, at));
        }
    }
    Ok(latest.map(|(_, at)| at))
}

/// Parses the two time forms that OKF allows: an RFC 3339 date-time, or a date,
/// which means the start of that day in UTC.
fn parse_okf_time(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(instant) = DateTime::parse_from_rfc3339(text) {
        return Some(instant.to_utc());
    }
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    Some(date.and_time(NaiveTime::MIN).and_utc())
}

/// Custom deserializer for `status`: reads an optional raw string and maps it
/// case-insensitively, yielding `None` for unknown values instead of erroring.
fn deserialize_status<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<LifecycleStatus>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = deserialize_label(deserializer)?;
    Ok(raw.as_deref().and_then(LifecycleStatus::from_str_ci))
}

/// Outcome of inspecting a body for a leading frontmatter block. Shared by
/// [`split_frontmatter`] and [`lint_frontmatter`] so the two agree on what
/// counts as frontmatter.
enum Block<'a> {
    /// No `---` fence on line 1, or an opening fence with no closing fence.
    /// Treated as plain content — not frontmatter.
    Absent,
    /// A delimited `---…---` block whose contents are not valid YAML for the
    /// recognized schema, or exceed [`MAX_FLOW_OPENERS`].
    Malformed,
    /// A delimited block that parsed. `rest` is the body after the closing
    /// fence; `lines` is the number of physical lines the block occupied
    /// (opening fence through closing fence inclusive).
    Parsed {
        fm: Box<Frontmatter>,
        rest: &'a str,
        lines: usize,
        advisory: Option<&'static str>,
    },
}

pub(crate) fn is_frontmatter_fence(line: &str) -> bool {
    line.trim_end_matches(['\r', '\n']) == "---"
}

/// Upper bound on `[` plus `{` bytes in one block. libyaml rescans every open
/// flow level on each token, so deep nesting costs far more time than its size
/// suggests. The count includes quoted and commented brackets, so no quoting
/// can evade it.
const MAX_FLOW_OPENERS: usize = 256;

fn exceeds_flow_opener_limit(yaml: &str) -> bool {
    let mut openers = 0usize;
    for byte in yaml.bytes() {
        if byte == b'[' || byte == b'{' {
            openers += 1;
        }
    }
    openers > MAX_FLOW_OPENERS
}

// An invalid field in a valid mapping must not turn metadata into searchable text.
fn recover_mapping(yaml: &str) -> Option<Frontmatter> {
    let mut fields = serde_yaml_ng::from_str::<serde_yaml_ng::Mapping>(yaml).ok()?;
    for key in ["status", "last_verified", "owner", "confidence"] {
        let Some(value) = fields.get(key) else {
            continue;
        };
        if !value.is_null() && !value.is_string() {
            fields.remove(key);
        }
    }
    if fields
        .get("sources")
        .is_some_and(|value| !valid_sources(value))
    {
        fields.remove("sources");
    }
    serde_yaml_ng::from_value(serde_yaml_ng::Value::Mapping(fields)).ok()
}

fn valid_sources(value: &serde_yaml_ng::Value) -> bool {
    let Some(items) = value.as_sequence() else {
        return false;
    };
    for item in items {
        if !item.is_string() {
            return false;
        }
    }
    true
}

/// Detect and parse a leading frontmatter block.
///
/// The opening fence must be exactly `---` on line 1 and the closing fence
/// exactly `---` (matching `read_h1`'s rule); a mid-document `---` is a thematic
/// break, never frontmatter. Byte offsets are tracked so `rest` is a real slice
/// of `body` (no reallocation), which keeps chunk line numbers mappable.
fn parse_block(body: &str) -> Block<'_> {
    let mut parts = body.split_inclusive('\n');

    let Some(first) = parts.next() else {
        return Block::Absent;
    };
    if !is_frontmatter_fence(first) {
        return Block::Absent;
    }

    let mut offset = first.len();
    let yaml_start = offset;
    let mut lines = 1usize; // counts the opening fence
    let mut yaml_end = None;
    for line in parts {
        lines += 1;
        if is_frontmatter_fence(line) {
            yaml_end = Some(offset);
            offset += line.len();
            break;
        }
        offset += line.len();
    }

    let Some(yaml_end) = yaml_end else {
        // Unterminated: an opening `---` with no close is ambiguous (likely a
        // thematic break), so treat the whole body as content.
        return Block::Absent;
    };

    let yaml = &body[yaml_start..yaml_end];
    let rest = &body[offset..];

    if exceeds_flow_opener_limit(yaml) {
        return Block::Malformed;
    }

    let (mut fm, advisory) = if yaml.trim().is_empty() {
        (Frontmatter::default(), None)
    } else {
        match serde_yaml_ng::from_str::<Frontmatter>(yaml) {
            Ok(fm) => (fm, None),
            Err(_error) => {
                let Some(fm) = recover_mapping(yaml) else {
                    return Block::Malformed;
                };
                (
                    fm,
                    Some("ignored mistyped fields in the frontmatter mapping"),
                )
            }
        }
    };
    let PageFields {
        title,
        description,
        tags,
    } = serde_yaml_ng::from_str(yaml).unwrap_or_default();
    fm.title = title;
    fm.description = description;
    fm.tags = tags;
    let VerifiedField { verified } = serde_yaml_ng::from_str(yaml).unwrap_or_default();
    if verified.is_some() {
        fm.last_verified = verified;
    }
    Block::Parsed {
        fm: Box::new(fm),
        rest,
        lines,
        advisory,
    }
}

/// Split a leading `---\n…\n---` block from `body`.
///
/// Returns `(parsed, body_without_frontmatter, frontmatter_line_count)`.
/// Fail-soft: no leading block, an unterminated block, or unparseable YAML all
/// yield `(None, body, 0)` — the original body is left intact so it is indexed
/// verbatim. This never errors; indexing must not reject content.
///
/// The returned line count is the number of physical lines the block occupied,
/// so the caller can add it back to each chunk's line numbers and keep
/// citations pointing at the correct on-disk source lines.
pub fn split_frontmatter(body: &str) -> (Option<Frontmatter>, &str, usize) {
    match parse_block(body) {
        Block::Parsed {
            fm,
            rest,
            lines,
            advisory: _,
        } => (Some(*fm), rest, lines),
        Block::Absent | Block::Malformed => (None, body, 0),
    }
}

/// Advisory lint over a body's frontmatter block.
///
/// Warns when a delimited block is malformed or contains fields that had
/// to be discarded. Absent and unterminated blocks add no warning.
pub fn lint_frontmatter(body: &str) -> Vec<String> {
    match parse_block(body) {
        Block::Malformed => vec![format!(
            "frontmatter block present but not valid YAML, or it holds more than \
                 {MAX_FLOW_OPENERS} `[` and `{{` characters; it was indexed as body text \
                 (fix the leading `---` block or remove it)"
        )],
        Block::Parsed {
            fm: _,
            rest: _,
            lines: _,
            advisory,
        } => match advisory {
            Some(message) => vec![message.to_owned()],
            None => Vec::new(),
        },
        Block::Absent => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_leading_block_returns_body_unchanged() {
        let body = "# Heading\n\nbody text\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert!(fm.is_none());
        assert_eq!(rest, body);
        assert_eq!(lines, 0);
    }

    #[test]
    fn mid_document_thematic_break_is_not_frontmatter() {
        let body = "# Heading\n\n---\n\nmore\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert!(fm.is_none());
        assert_eq!(rest, body);
        assert_eq!(lines, 0);
    }

    #[test]
    fn parses_recognized_fields_and_strips_block() {
        let body = "---\nstatus: reviewed\nowner: cheese-lord\nlast_verified: 2026-01-02\nconfidence: high\nsources:\n  - https://example.com/a\n  - https://example.com/b\n---\n# Heading\n\nbody\n";
        let (fm, rest, lines) = split_frontmatter(body);
        let fm = fm.expect("block parses");
        assert_eq!(fm.status, Some(LifecycleStatus::Stable));
        assert_eq!(fm.owner.as_deref(), Some("cheese-lord"));
        assert_eq!(fm.last_verified.as_deref(), Some("2026-01-02"));
        assert_eq!(fm.confidence.as_deref(), Some("high"));
        assert_eq!(
            fm.sources,
            vec!["https://example.com/a", "https://example.com/b"]
        );
        assert_eq!(rest, "# Heading\n\nbody\n");
        // opening fence + 7 content lines + closing fence = 9 physical lines.
        assert_eq!(lines, 9);
    }

    #[test]
    fn line_count_lets_caller_recover_on_disk_line_numbers() {
        // The heading sits on physical line 5 (1:---, 2:status, 3:owner, 4:---, 5:# H).
        let body = "---\nstatus: draft\nowner: x\n---\n# H\n";
        let (_, rest, lines) = split_frontmatter(body);
        assert_eq!(lines, 4);
        // The stripped body's first line is the heading; adding `lines` to its
        // 1-indexed position (1) recovers the on-disk line (5).
        assert_eq!(rest.lines().next(), Some("# H"));
        assert_eq!(1 + lines, 5);
    }

    #[test]
    fn unknown_keys_are_ignored_but_block_still_parses() {
        let body = "---\nunknown_key: whatever\nanother: 3\n---\nbody\n";
        let (fm, rest, lines) = split_frontmatter(body);
        let fm = fm.expect("unknown-only block still parses as frontmatter");
        assert_eq!(fm, Frontmatter::default());
        assert_eq!(rest, "body\n");
        assert_eq!(lines, 4);
    }

    #[test]
    fn unrecognized_status_value_parses_block_with_none_status() {
        let body = "---\nstatus: bananas\nowner: y\n---\nbody\n";
        let (fm, _, _) = split_frontmatter(body);
        let fm = fm.expect("block parses despite unknown status");
        assert_eq!(fm.status, None);
        assert_eq!(fm.owner.as_deref(), Some("y"));
    }

    #[test]
    fn page_labels_keep_valid_sibling_and_strip_unusable_date() {
        let body = "---\nstatus: trusted\nlast_verified: [now]\nowner: hidden\n---\n# Title\n";
        let (fm, rest, lines) = split_frontmatter(body);
        let fm = fm.expect("a mistyped label is not malformed YAML");
        assert_eq!(fm.status, Some(LifecycleStatus::Stable));
        assert_eq!(fm.last_verified, None);
        assert_eq!(rest, "# Title\n");
        assert_eq!(lines, 5);
        assert_eq!(lint_frontmatter(body).len(), 1);
    }

    #[test]
    fn page_labels_keep_valid_sibling_and_strip_unusable_status() {
        let body =
            "---\nstatus: [reviewed]\nlast_verified: yesterday\nowner: hidden\n---\n# Title\n";
        let (fm, rest, lines) = split_frontmatter(body);
        let fm = fm.expect("a mistyped label is not malformed YAML");
        assert_eq!(fm.status, None);
        assert_eq!(fm.last_verified.as_deref(), Some("yesterday"));
        assert_eq!(fm.owner.as_deref(), Some("hidden"));
        assert_eq!((rest, lines), ("# Title\n", 5));
        assert_eq!(lint_frontmatter(body).len(), 1);
    }

    #[test]
    fn multiple_mistyped_page_labels_share_one_advisory() {
        let body = "---\nstatus: [reviewed]\nlast_verified: [now]\n---\n# Title\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert_eq!(fm, Some(Frontmatter::default()));
        assert_eq!((rest, lines), ("# Title\n", 4));
        assert_eq!(lint_frontmatter(body).len(), 1);
    }

    #[test]
    fn absent_and_null_page_labels_leave_no_advisory() {
        for fields in ["", "status: null\nlast_verified: null\n"] {
            let body = format!("---\nowner: hidden\n{fields}---\n# Title\n");
            let (fm, rest, _) = split_frontmatter(&body);
            let fm = fm.expect("valid mapping");
            assert_eq!(fm.status, None);
            assert_eq!(fm.last_verified, None);
            assert_eq!(fm.owner.as_deref(), Some("hidden"));
            assert_eq!(rest, "# Title\n");
            assert!(lint_frontmatter(&body).is_empty());
        }
    }

    #[test]
    fn page_labels_survive_mistyped_siblings_with_an_advisory() {
        for field in [
            "owner: [private]",
            "sources: null",
            "sources: [ok, [private]]",
            "confidence: {level: high}",
        ] {
            let body =
                format!("---\nstatus: reviewed\nlast_verified: yesterday\n{field}\n---\n# Page\n");
            let (fm, rest, lines) = split_frontmatter(&body);
            let fm = fm.expect("valid mapping");
            assert_eq!(fm.status, Some(LifecycleStatus::Stable));
            assert_eq!(fm.last_verified.as_deref(), Some("yesterday"));
            assert_eq!((rest, lines), ("# Page\n", 5));
            let warnings = lint_frontmatter(&body);
            assert_eq!(warnings.len(), 1);
            assert!(!warnings[0].contains("indexed as body"));
        }
    }

    #[test]
    fn status_parses_case_insensitively() {
        for raw in ["DRAFT", "Draft", "dRaFt", "  draft  "] {
            let body = format!("---\nstatus: {raw}\n---\nbody\n");
            let (fm, _, _) = split_frontmatter(&body);
            assert_eq!(
                fm.expect("parses").status,
                Some(LifecycleStatus::Draft),
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn malformed_yaml_is_fail_soft_and_left_in_body() {
        // A delimited block whose contents are not a YAML mapping.
        let body = "---\n: : : not valid : :\n  - dangling\n---\n# H\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert!(fm.is_none(), "malformed YAML yields no frontmatter");
        assert_eq!(rest, body, "body is left intact so it indexes verbatim");
        assert_eq!(lines, 0);
    }

    #[test]
    fn yaml_sequence_is_malformed_for_the_mapping_schema() {
        let body = "---\n- a\n- b\n---\nbody\n";
        let (fm, rest, _) = split_frontmatter(body);
        assert!(fm.is_none());
        assert_eq!(rest, body);
    }

    #[test]
    fn unterminated_block_is_treated_as_content() {
        let body = "---\nstatus: draft\nno closing fence here\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert!(fm.is_none());
        assert_eq!(rest, body);
        assert_eq!(lines, 0);
    }

    #[test]
    fn empty_block_parses_to_default_and_strips() {
        let body = "---\n---\n# H\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert_eq!(fm, Some(Frontmatter::default()));
        assert_eq!(rest, "# H\n");
        assert_eq!(lines, 2);
    }

    #[test]
    fn body_that_is_only_frontmatter_yields_empty_rest() {
        let body = "---\nstatus: trusted\n---\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert_eq!(fm.expect("parses").status, Some(LifecycleStatus::Stable));
        assert_eq!(rest, "");
        assert_eq!(lines, 3);
    }

    #[test]
    fn crlf_line_endings_are_handled() {
        let body = "---\r\nstatus: draft\r\n---\r\n# H\r\n";
        let (fm, rest, lines) = split_frontmatter(body);
        assert_eq!(fm.expect("parses").status, Some(LifecycleStatus::Draft));
        assert_eq!(rest, "# H\r\n");
        assert_eq!(lines, 3);
    }

    #[test]
    fn lone_fence_with_no_newline_is_content() {
        let (fm, rest, lines) = split_frontmatter("---");
        assert!(fm.is_none());
        assert_eq!(rest, "---");
        assert_eq!(lines, 0);
    }

    #[test]
    fn canonical_json_has_fixed_shape_and_lowercase_status() {
        let fm = Frontmatter {
            status: Some(LifecycleStatus::Deprecated),
            owner: Some("team".into()),
            last_verified: None,
            confidence: None,
            sources: vec!["s1".into()],
            title: Some("left out".into()),
            description: Some("left out".into()),
            tags: vec!["left out".into()],
        };
        assert_eq!(
            fm.to_canonical_json(),
            r#"{"status":"deprecated","owner":"team","last_verified":null,"confidence":null,"sources":["s1"]}"#
        );
    }

    #[test]
    fn canonical_json_round_trips_default() {
        let json = Frontmatter::default().to_canonical_json();
        assert_eq!(
            json,
            r#"{"status":null,"owner":null,"last_verified":null,"confidence":null,"sources":[]}"#
        );
    }

    fn page_fields(yaml: &str) -> (Option<String>, Option<String>, Vec<String>) {
        let body = format!("---\n{yaml}\n---\nbody\n");
        assert!(lint_frontmatter(&body).is_empty(), "{yaml}");
        let (fm, rest, _lines) = split_frontmatter(&body);
        assert_eq!(rest, "body\n", "{yaml}");
        let fm = fm.expect("block parses");
        (fm.title, fm.description, fm.tags)
    }

    #[test]
    fn title_description_and_tags_are_read_with_single_spaces() {
        let yaml = "title: '  Falcon   rota '\ndescription: >\n  Who flies\n  when.\ntags: [wetland, ' reed   bed ']";
        assert_eq!(
            page_fields(yaml),
            (
                Some("Falcon rota".into()),
                Some("Who flies when.".into()),
                vec!["wetland".into(), "reed bed".into()]
            )
        );
    }

    #[test]
    fn a_tags_string_splits_on_commas_and_a_list_item_does_not() {
        for (yaml, expected) in [
            ("tags: wetland, reed bed", vec!["wetland", "reed bed"]),
            ("tags: wetland", vec!["wetland"]),
            ("tags: ', wetland,, '", vec!["wetland"]),
            ("tags: ' , '", vec![]),
            (
                "tags: ['wetland, reedbed', marsh]",
                vec!["wetland, reedbed", "marsh"],
            ),
        ] {
            assert_eq!(page_fields(yaml).2, expected, "{yaml}");
        }
    }

    #[test]
    fn title_description_and_tags_of_another_type_read_as_absent() {
        for yaml in [
            "title: 2024\ndescription: 3\ntags: 7",
            "title: [a, b]\ndescription: {a: b}\ntags: {a: b}",
            "title: ' '\ndescription: ''\ntags: []",
            "title:\ndescription:\ntags:",
            "tags: [1, ' ', [a]]",
        ] {
            assert_eq!(page_fields(yaml), (None, None, Vec::new()), "{yaml}");
        }
    }

    #[test]
    fn one_unusable_page_field_leaves_the_others() {
        let yaml = "title: 3\ndescription: About.\ntags: [1, marsh]";
        assert_eq!(
            page_fields(yaml),
            (None, Some("About.".into()), vec!["marsh".into()])
        );
    }

    #[test]
    fn unreadable_page_fields_never_discard_the_block() {
        for yaml in [
            "tags: [a]\ntags: [b]",
            "title: a\ntitle: b",
            "description: {a: 1, a: 2}",
            "title: 99999999999999999999",
            "tags: [99999999999999999999]",
        ] {
            let body = format!("---\nstatus: draft\n{yaml}\n---\nbody\n");
            let (fm, rest, _lines) = split_frontmatter(&body);
            assert_eq!(rest, "body\n", "{yaml}");
            let fm = fm.expect("block parses");
            assert_eq!(fm.status, Some(LifecycleStatus::Draft), "{yaml}");
            assert!(lint_frontmatter(&body).is_empty(), "{yaml}");
        }
    }

    #[test]
    fn old_review_status_values_read_as_stable() {
        for raw in ["stable", "Stable", "reviewed", "Trusted"] {
            let (fm, _, _) = split_frontmatter(&format!("---\nstatus: {raw}\n---\nbody\n"));
            let fm = fm.expect("parses");
            assert_eq!(fm.status, Some(LifecycleStatus::Stable), "{raw}");
            assert!(fm.to_canonical_json().contains(r#""status":"stable""#));
        }
        for stored in [r#""stable""#, r#""reviewed""#, r#""trusted""#] {
            let status: LifecycleStatus = serde_json::from_str(stored).expect("old index row");
            assert_eq!(status, LifecycleStatus::Stable, "{stored}");
        }
    }

    #[test]
    fn latest_complete_verified_event_sets_last_verified() {
        for (yaml, expected) in [
            (
                "verified: { by: 'human:ada', at: 2026-06-25 }",
                Some("2026-06-25"),
            ),
            (
                "verified:\n  - { by: 'human:ada', at: '2026-06-26T02:00:00Z' }\n  - { by: 'process:nightly', at: '2026-06-25' }",
                Some("2026-06-26T02:00:00Z"),
            ),
            (
                "last_verified: 2026-01-02\nverified: { by: 'human:ada', at: '2026-06-25' }",
                Some("2026-06-25"),
            ),
            (
                "last_verified: 2026-01-02\nverified: [{ at: '2026-06-25' }, { by: ' ', at: '2026-06-25' }, { by: 'human:ada' }, 3]",
                Some("2026-01-02"),
            ),
            ("verified: yes", None),
        ] {
            let body = format!("---\n{yaml}\n---\nbody\n");
            let (fm, _, _) = split_frontmatter(&body);
            let fm = fm.expect("block parses");
            assert_eq!(fm.last_verified.as_deref(), expected, "{yaml}");
            assert!(lint_frontmatter(&body).is_empty(), "{yaml}");
        }
    }

    #[test]
    fn verified_events_sort_by_time_and_need_a_valid_one() {
        for (events, expected) in [
            (
                ["2026-06-25T12:00:00Z", "2026-06-25T12:00:00.500Z"],
                Some("2026-06-25T12:00:00.500Z"),
            ),
            (
                ["2026-06-25T09:00:00+02:00", "2026-06-25T08:00:00Z"],
                Some("2026-06-25T08:00:00Z"),
            ),
            (["yesterday", "2026-06-25"], Some("2026-06-25")),
            (["yesterday", "2026-13-01"], None),
        ] {
            let [first, second] = events;
            let (fm, _, _) = split_frontmatter(&format!(
                "---\nverified: [{{ by: 'human:ada', at: '{first}' }}, {{ by: 'human:ada', at: '{second}' }}]\n---\nbody\n"
            ));
            let fm = fm.expect("block parses");
            assert_eq!(fm.last_verified.as_deref(), expected, "{events:?}");
        }
    }

    #[test]
    fn unreadable_verified_and_page_fields_do_not_affect_each_other() {
        let event = "verified: { by: 'human:ada', at: '2026-06-25' }";
        let (fm, _, _) = split_frontmatter(&format!(
            "---\nlast_verified: 2026-01-02\ntitle: Marsh\ntags: [reed]\n{event}\n{event}\n---\nbody\n"
        ));
        let fm = fm.expect("block parses");
        assert_eq!(fm.title.as_deref(), Some("Marsh"));
        assert_eq!(fm.tags, ["reed"]);
        assert_eq!(fm.last_verified.as_deref(), Some("2026-01-02"));

        let (fm, _, _) =
            split_frontmatter(&format!("---\ntitle: a\ntitle: b\n{event}\n---\nbody\n"));
        let fm = fm.expect("block parses");
        assert_eq!(fm.title, None);
        assert_eq!(fm.last_verified.as_deref(), Some("2026-06-25"));
    }

    #[test]
    fn lint_warns_only_on_malformed_block() {
        assert!(lint_frontmatter("# just a body\n").is_empty(), "absent");
        assert!(
            lint_frontmatter("---\nstatus: draft\n---\nbody\n").is_empty(),
            "well-formed"
        );
        assert!(
            lint_frontmatter("---\nopen but never closed\n").is_empty(),
            "unterminated → no warning"
        );
        let warnings = lint_frontmatter("---\n: : : not valid : :\n---\nbody\n");
        assert_eq!(warnings.len(), 1, "malformed → exactly one advisory");
        assert!(warnings[0].contains("frontmatter"), "{warnings:?}");
    }

    /// Valid YAML with exactly `openers` flow-collection openers (`[` or `{`).
    fn page_with_flow_openers(openers: usize) -> String {
        let lists = "[],".repeat(openers - 3);
        format!("---\nstatus: draft\nsources: []\nextra: {{k: [{lists}]}}\n---\nbody\n")
    }

    fn assert_degrades_to_body_text(body: &str) {
        assert_eq!(split_frontmatter(body), (None, body, 0));
        let warnings = lint_frontmatter(body);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("frontmatter"), "{warnings:?}");
    }

    #[test]
    fn block_at_the_flow_opener_limit_parses() {
        let body = page_with_flow_openers(256);
        let (fm, rest, _lines) = split_frontmatter(&body);
        assert_eq!(fm.map(|fm| fm.status), Some(Some(LifecycleStatus::Draft)));
        assert_eq!(rest, "body\n");
        assert!(lint_frontmatter(&body).is_empty());
    }

    #[test]
    fn block_over_the_flow_opener_limit_is_malformed() {
        assert_degrades_to_body_text(&page_with_flow_openers(257));
    }

    #[test]
    fn unclosed_flow_openers_degrade_to_body_text() {
        for opener in ["[", "{"] {
            let body = format!("---\n{}\n---\nbody\n", opener.repeat(2_000));
            assert_degrades_to_body_text(&body);
        }
    }
}
