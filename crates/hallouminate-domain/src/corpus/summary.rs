use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};

use super::frontmatter::Frontmatter;

const SUMMARY_CAP: usize = 280;

/// Derive a one-line summary for a markdown document.
///
/// Uses the first H1 as the title (falling back to `fallback_filename` when
/// the document has none) and joins it with the first prose paragraph as
/// `"{title} — {paragraph}"`. The result is truncated to the first 280
/// characters (counted by `char`, not byte, so multibyte text is never split
/// mid-codepoint).
pub fn extract_summary(text: &str, fallback_filename: &str) -> String {
    extract_page_summary(&Frontmatter::default(), text, fallback_filename)
}

/// Derive the summary of a page whose frontmatter may describe it.
///
/// The frontmatter title replaces the first H1, and the frontmatter description
/// replaces the first paragraph. Each one that is absent falls back to the
/// source that [`extract_summary`] uses, and the same length limit applies.
pub fn extract_page_summary(
    frontmatter: &Frontmatter,
    text: &str,
    fallback_filename: &str,
) -> String {
    let (heading, paragraph) = walk(text);
    let title = frontmatter
        .title
        .clone()
        .or(heading)
        .unwrap_or_else(|| fallback_filename.to_string());
    let combined = match frontmatter.description.clone().or(paragraph) {
        Some(description) => format!("{title} — {description}"),
        None => title,
    };
    combined.chars().take(SUMMARY_CAP).collect()
}

fn walk(text: &str) -> (Option<String>, Option<String>) {
    let mut title: Option<String> = None;
    let mut paragraph_before_title: Option<String> = None;
    let mut paragraph_after_title: Option<String> = None;
    let mut iter = Parser::new(text);
    while let Some(event) = iter.next() {
        match event {
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) if title.is_none() => {
                title = Some(collect_until_end_heading(&mut iter));
            }
            Event::Start(Tag::Paragraph) => {
                let p = collect_until_end_paragraph(&mut iter);
                if title.is_some() {
                    paragraph_after_title = Some(p);
                    break;
                }
                if paragraph_before_title.is_none() {
                    paragraph_before_title = Some(p);
                }
            }
            // Only the first H1 and the first prose paragraph feed the
            // summary; every other markdown event (lists, code, emphasis,
            // breaks, future pulldown-cmark variants) is irrelevant here and
            // safe to skip.
            _ => {}
        }
    }
    let paragraph = if title.is_some() {
        paragraph_after_title
    } else {
        paragraph_before_title
    };
    (title, paragraph)
}

fn collect_until_end_heading(iter: &mut Parser<'_>) -> String {
    let mut buf = String::new();
    for event in iter.by_ref() {
        match event {
            Event::End(TagEnd::Heading(_)) => break,
            Event::Text(t) | Event::Code(t) => buf.push_str(&t),
            _ => {}
        }
    }
    buf.trim().to_string()
}

fn collect_until_end_paragraph(iter: &mut Parser<'_>) -> String {
    let mut buf = String::new();
    for event in iter.by_ref() {
        match event {
            Event::End(TagEnd::Paragraph) => break,
            Event::Text(t) | Event::Code(t) => buf.push_str(&t),
            Event::SoftBreak | Event::HardBreak => buf.push(' '),
            _ => {}
        }
    }
    buf.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_summary_uses_h1_and_first_paragraph() {
        let text = "# Hallouminate\nA hybrid doc-search CLI.\nMore text.\n\n## Section\nbody\n";
        let summary = extract_summary(text, "ignored.md");
        assert_eq!(
            summary,
            "Hallouminate — A hybrid doc-search CLI. More text."
        );
    }

    #[test]
    fn extract_summary_falls_back_to_filename_when_no_h1() {
        let text = "Just some content.\nMore stuff.\n";
        let summary = extract_summary(text, "notes.md");
        assert_eq!(summary, "notes.md — Just some content. More stuff.");
    }

    #[test]
    fn extract_summary_caps_at_280_chars() {
        let long_para = "alpha ".repeat(200);
        let text = format!("# Title\n{long_para}");
        let summary = extract_summary(&text, "f.md");
        assert_eq!(summary.chars().count(), SUMMARY_CAP);
        assert!(summary.starts_with("Title — alpha"));
    }

    #[test]
    fn extract_summary_returns_just_title_when_no_paragraph() {
        let text = "# Only Heading\n";
        let summary = extract_summary(text, "f.md");
        assert_eq!(summary, "Only Heading");
    }

    #[test]
    fn extract_summary_skips_h2_and_uses_first_h1() {
        let text = "## H2 first\nignored?\n\n# Real Title\nbody.\n";
        let summary = extract_summary(text, "f.md");
        assert_eq!(summary, "Real Title — body.");
    }

    #[test]
    fn extract_summary_ignores_h1_inside_code_fence() {
        let text = "```\n# Not Title\n```\n# Real\nbody.\n";
        let summary = extract_summary(text, "f.md");
        assert_eq!(summary, "Real — body.");
    }

    #[test]
    fn extract_summary_skips_code_fence_in_paragraph_search() {
        let text = "# Title\n```\nfn fenced() {}\n```\nreal paragraph.\n";
        let summary = extract_summary(text, "f.md");
        assert_eq!(summary, "Title — real paragraph.");
    }

    #[test]
    fn extract_summary_terminates_paragraph_at_code_fence() {
        let text = "# Title\nintro line\n```\nfn fenced() {}\n```\nafter line.\n";
        let summary = extract_summary(text, "f.md");
        assert_eq!(summary, "Title — intro line");
    }

    #[test]
    fn frontmatter_replaces_only_the_summary_parts_it_holds() {
        let text = "# Heading\nFirst paragraph.\n";
        for (title, description, expected) in [
            (Some("Title"), Some("About."), "Title — About."),
            (Some("Title"), None, "Title — First paragraph."),
            (None, Some("About."), "Heading — About."),
            (None, None, "Heading — First paragraph."),
        ] {
            let frontmatter = Frontmatter {
                title: title.map(str::to_string),
                description: description.map(str::to_string),
                ..Frontmatter::default()
            };
            assert_eq!(extract_page_summary(&frontmatter, text, "f.md"), expected);
        }
    }

    #[test]
    fn a_long_frontmatter_title_keeps_the_summary_cap() {
        let frontmatter = Frontmatter {
            title: Some("é".repeat(SUMMARY_CAP * 2)),
            ..Frontmatter::default()
        };
        let summary = extract_page_summary(&frontmatter, "body\n", "f.md");
        assert_eq!(summary.chars().count(), SUMMARY_CAP);
    }
}
