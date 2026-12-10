//! One tracing event per error response that the daemon sends to a client.

use std::borrow::Cow;

use super::ipc::{DaemonResponse, ErrorKind};

/// Writes one tracing event for an error response that the daemon sends to a
/// client. `op` is the request's operation name when the request parsed.
///
/// Only Internal responses include the escaped response message. INFO and
/// DEBUG events omit it because it can contain request values. A batch item
/// event names the escaped item path at every level.
pub(crate) fn log_error_response(op: Option<&'static str>, response: &DaemonResponse) {
    log_item_error_response(op, None, response);
}

/// One item of a batch request, named in the failure event.
pub(crate) struct BatchItem<'a> {
    pub(crate) index: usize,
    pub(crate) path: &'a str,
}

/// Like [`log_error_response`], with the failing batch item as structured fields.
pub(crate) fn log_item_error_response(
    op: Option<&'static str>,
    item: Option<BatchItem<'_>>,
    response: &DaemonResponse,
) {
    let (kind, message) = match response {
        DaemonResponse::Ok { .. } => return,
        DaemonResponse::Err { kind, message } => (kind, message),
    };
    let mut item_index = None;
    let mut item_path = None;
    if let Some(BatchItem { index, path }) = item {
        item_index = Some(index);
        item_path = Some(escape_controls(path).into_owned());
    }
    match kind {
        ErrorKind::Internal => tracing::error!(
            target: "hallouminate::daemon",
            op,
            item_index,
            item_path,
            kind = ?kind,
            "request failed: {}", escape_controls(message),
        ),
        ErrorKind::Retryable => tracing::info!(
            target: "hallouminate::daemon",
            op,
            item_index,
            item_path,
            kind = ?kind,
            "request failed",
        ),
        ErrorKind::InvalidParams => tracing::debug!(
            target: "hallouminate::daemon",
            op,
            item_index,
            item_path,
            kind = ?kind,
            "request failed",
        ),
    }
}

fn needs_escape(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{2066}'..='\u{2069}'
        )
}

pub(super) fn escape_controls(message: &str) -> Cow<'_, str> {
    let Some(first_escape) = message.find(needs_escape) else {
        return Cow::Borrowed(message);
    };
    let (prefix, suffix) = message.split_at(first_escape);
    let mut escaped = String::with_capacity(message.len());
    escaped.push_str(prefix);
    for character in suffix.chars() {
        if character.is_control() {
            escaped.extend(character.escape_debug());
        } else if needs_escape(character) {
            escaped.extend(character.escape_unicode());
        } else {
            escaped.push(character);
        }
    }
    Cow::Owned(escaped)
}

#[cfg(test)]
mod tests {
    use super::escape_controls;

    #[test]
    fn escape_controls_escapes_bidi_and_line_separators() {
        let hostile = "a\u{202E}b\u{2066}c\u{2028}d\u{2029}e\u{200F}f\ng";
        let escaped = escape_controls(hostile);
        assert_eq!(
            escaped,
            r"a\u{202e}b\u{2066}c\u{2028}d\u{2029}e\u{200f}f\ng"
        );
    }

    #[test]
    fn escape_controls_borrows_plain_text() {
        assert!(matches!(
            escape_controls("plain text é"),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
