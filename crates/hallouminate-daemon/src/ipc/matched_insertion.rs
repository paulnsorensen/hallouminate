//! Send a literal match only once when the proposed text just inserts a fragment.
//! Expand it before dispatch so the normal locked, unique-match edit still applies.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use super::{AddMarkdownRequest, Position};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    #[serde(untagged)]
    enum Write {
        Insert(Insertion<String>),
        Ordinary(AddMarkdownRequest),
    }

    let edit = match Write::deserialize(deserializer)? {
        Write::Ordinary(request) => return Ok(request),
        Write::Insert(edit) => edit,
    };
    let Some((before, after)) = edit.replace_match.split_at_checked(edit.insert_at) else {
        return Err(D::Error::custom("invalid byte offset in replace_match"));
    };
    let content = [before, &edit.insert, after].concat();
    Ok(AddMarkdownRequest {
        corpus: edit.corpus,
        path: edit.path,
        content,
        overwrite: edit.overwrite,
        position: edit.position,
        replace_match: Some(edit.replace_match),
        ..Default::default()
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
