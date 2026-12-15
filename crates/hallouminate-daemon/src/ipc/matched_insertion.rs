//! Send a literal match only once when the proposed text just inserts a fragment.
//! Expand it before dispatch so the normal locked, unique-match edit still applies.

use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, IgnoredAny},
};

use super::{AddMarkdownRequest, LineRange, Position};

#[derive(Serialize)]
struct Insertion<T> {
    corpus: T,
    path: T,
    overwrite: bool,
    position: Position,
    replace_match: T,
    insert_at: usize,
    insert: T,
}

fn insertion<'a>(original: &str, proposed: &'a str) -> Option<(usize, &'a str)> {
    if original.is_empty() || proposed.len() <= original.len() {
        return None;
    }
    let mut at = 0;
    for (old, new) in original.chars().zip(proposed.chars()) {
        if old != new {
            break;
        }
        at += old.len_utf8();
    }
    let insert = proposed[at..].strip_suffix(&original[at..])?;
    Some((at, insert))
}

pub(super) fn serialize<S: Serializer>(
    request: &AddMarkdownRequest,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if let AddMarkdownRequest {
        corpus,
        path,
        content,
        overwrite,
        under_heading: None,
        position,
        replace_lines: None,
        replace_match: Some(original),
    } = request
        && let Some((insert_at, insert)) = insertion(original, content)
    {
        return Insertion {
            corpus: corpus.as_str(),
            path: path.as_str(),
            overwrite: *overwrite,
            position: *position,
            replace_match: original.as_str(),
            insert_at,
            insert,
        }
        .serialize(serializer);
    }
    request.serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<AddMarkdownRequest, D::Error> {
    #[derive(Deserialize)]
    struct Compact {
        insert_at: usize,
        insert: String,
    }

    #[derive(Deserialize)]
    struct Wire {
        corpus: String,
        path: String,
        #[serde(default, deserialize_with = "present")]
        content: Option<String>,
        #[serde(default, deserialize_with = "present")]
        overwrite: Option<bool>,
        #[serde(default, deserialize_with = "present")]
        position: Option<Position>,
        #[serde(default, deserialize_with = "present")]
        under_heading: Option<Option<String>>,
        #[serde(default, deserialize_with = "present")]
        replace_lines: Option<Option<LineRange>>,
        replace_match: Option<String>,
        #[serde(flatten)]
        compact: Option<Compact>,
        #[serde(flatten)]
        extra: BTreeMap<String, IgnoredAny>,
    }

    fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        T::deserialize(deserializer).map(Some)
    }

    let Wire {
        corpus,
        path,
        content,
        overwrite,
        position,
        under_heading,
        replace_lines,
        replace_match,
        compact,
        extra,
    } = Wire::deserialize(deserializer)?;
    let content = match content {
        Some(content) => content,
        None => {
            let Some(Compact { insert_at, insert }) = compact else {
                return Err(D::Error::missing_field("content"));
            };
            if under_heading.is_some() || replace_lines.is_some() || !extra.is_empty() {
                return Err(D::Error::custom("unexpected field in compact insertion"));
            }
            if overwrite.is_none() {
                return Err(D::Error::missing_field("overwrite"));
            }
            if position.is_none() {
                return Err(D::Error::missing_field("position"));
            }
            let Some(original) = replace_match.as_deref() else {
                return Err(D::Error::missing_field("replace_match"));
            };
            let Some((before, after)) = original.split_at_checked(insert_at) else {
                return Err(D::Error::custom("invalid byte offset in replace_match"));
            };
            [before, &insert, after].concat()
        }
    };
    Ok(AddMarkdownRequest {
        corpus,
        path,
        content,
        overwrite: overwrite.unwrap_or_default(),
        position: position.unwrap_or_default(),
        under_heading: under_heading.flatten(),
        replace_lines: replace_lines.flatten(),
        replace_match,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonRequestPayload;

    #[test]
    fn insertions_round_trip_without_a_second_copy_of_the_match() {
        for proposed in ["Añéé", "ñëéé", "ñééé", "ñééA"] {
            let request = AddMarkdownRequest {
                corpus: "wiki".into(),
                path: "note.md".into(),
                content: proposed.into(),
                replace_match: Some("ñéé".into()),
                ..Default::default()
            };
            let payload = DaemonRequestPayload::AddMarkdown(request);
            let wire = serde_json::to_value(&payload).expect("encode insertion");
            assert!(wire.get("content").is_none());
            assert_eq!(wire["replace_match"], "ñéé");
            let DaemonRequestPayload::AddMarkdown(decoded) =
                serde_json::from_value(wire).expect("decode insertion")
            else {
                panic!("expected a single write");
            };
            assert_eq!(decoded.content, proposed);
            assert_eq!(decoded.replace_match.as_deref(), Some("ñéé"));
        }
    }

    #[test]
    fn ordinary_content_keeps_its_owned_allocation() {
        let wire = serde_json::json!({
            "op": "add_markdown", "corpus": "wiki", "path": "note.md",
            "content": "First line\nSecond line\n".repeat(4096)
        });
        let content_ptr = wire["content"].as_str().expect("owned content").as_ptr();
        let DaemonRequestPayload::AddMarkdown(decoded) =
            serde_json::from_value(wire).expect("decode ordinary write")
        else {
            panic!("expected a single write");
        };
        assert_eq!(decoded.content.as_ptr(), content_ptr);
    }

    #[test]
    fn ordinary_replacements_and_conflicting_selectors_stay_intact() {
        for (content, heading) in [("a longer replacement", None), ("aXb", Some("Title"))] {
            let request = AddMarkdownRequest {
                content: content.into(),
                replace_match: Some("ab".into()),
                under_heading: heading.map(str::to_owned),
                ..Default::default()
            };
            let wire = serde_json::to_value(DaemonRequestPayload::AddMarkdown(request))
                .expect("encode ordinary edit");
            assert_eq!(wire["content"], content);
            assert_eq!(wire["under_heading"].as_str(), heading);
        }
    }

    #[test]
    fn ordinary_edits_ignore_unknown_fields_and_default_omitted_fields() {
        let wire = r#"{
            "op": "add_markdown", "corpus": "wiki", "path": "note.md", "content": "",
            "insert_at": 1, "insert_at": false, "unknown": {"nested": true}
        }"#;
        let DaemonRequestPayload::AddMarkdown(decoded) =
            serde_json::from_str(wire).expect("decode ordinary edit")
        else {
            panic!("expected a single write");
        };
        assert!(decoded.content.is_empty());
        assert!(!decoded.overwrite);
        assert_eq!(decoded.position, Position::default());
        assert_eq!(decoded.under_heading, None);
        assert_eq!(decoded.replace_lines, None);
        assert_eq!(decoded.replace_match, None);
    }

    #[test]
    fn malformed_writes_cannot_omit_required_fields_or_repeat_known_fields() {
        for wire in [
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md"}"#,
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md","content":null}"#,
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md","content":"a","content":"b"}"#,
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md",
                "position":"append","replace_match":"ab","insert_at":1,"insert":"X"}"#,
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md",
                "overwrite":false,"replace_match":"ab","insert_at":1,"insert":"X"}"#,
            r#"{"op":"add_markdown","corpus":"wiki","path":"note.md","overwrite":false,
                "position":"append","replace_match":"ab","insert_at":1,"insert":"X","insert":"Y"}"#,
        ] {
            assert!(
                serde_json::from_str::<DaemonRequestPayload>(wire).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn insertion_with_a_line_selector_stays_ordinary() {
        let lines = LineRange { start: 1, end: 2 };
        let request = AddMarkdownRequest {
            content: "aXb".into(),
            replace_lines: Some(lines),
            replace_match: Some("ab".into()),
            ..Default::default()
        };
        let wire = serde_json::to_value(DaemonRequestPayload::AddMarkdown(request))
            .expect("encode ordinary edit");
        assert_eq!(wire["content"], "aXb");
        assert_eq!(
            wire["replace_lines"],
            serde_json::json!({"start": 1, "end": 2})
        );
        assert_eq!(wire["replace_match"], "ab");
        let DaemonRequestPayload::AddMarkdown(decoded) =
            serde_json::from_value(wire).expect("decode ordinary edit")
        else {
            panic!("expected a single write");
        };
        assert_eq!(decoded.content, "aXb");
        assert_eq!(decoded.replace_lines, Some(lines));
        assert_eq!(decoded.replace_match.as_deref(), Some("ab"));
    }

    #[test]
    fn compact_insertion_rejects_extra_selectors() {
        for (field, value) in [
            ("replace_lines", serde_json::json!({"start": 1, "end": 2})),
            ("under_heading", serde_json::Value::Null),
        ] {
            let mut wire = serde_json::json!({
                "op": "add_markdown", "corpus": "wiki", "path": "note.md",
                "overwrite": false, "position": "append",
                "replace_match": "ab", "insert_at": 1, "insert": "X"
            });
            wire[field] = value;
            let err = serde_json::from_value::<DaemonRequestPayload>(wire)
                .expect_err("unexpected selector in compact insertion");
            assert!(
                err.to_string()
                    .contains("unexpected field in compact insertion")
            );
        }
    }

    #[test]
    fn invalid_offsets_cannot_split_a_character_or_exceed_the_match() {
        for at in [1, 3] {
            let wire = serde_json::json!({
                "op": "add_markdown", "corpus": "wiki", "path": "note.md",
                "overwrite": false, "position": "append",
                "replace_match": "é", "insert_at": at, "insert": "note"
            });
            let err = serde_json::from_value::<DaemonRequestPayload>(wire)
                .expect_err("invalid byte offset");
            assert!(err.to_string().contains("invalid byte offset"));
        }
    }
}
