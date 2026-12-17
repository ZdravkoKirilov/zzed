//! Zzed: file paths written as plain text, outside inline code, become links
//! through the same callback that links inline code spans.

use std::ops::Range;

use gpui::App;

use crate::{MarkdownElement, MarkdownElementBuilder};

impl MarkdownElement {
    /// Pushes `text` with its file paths linked. Returns false, pushing
    /// nothing, when no path in it links.
    pub(crate) fn zzed_push_text_with_path_links(
        &self,
        builder: &mut MarkdownElementBuilder,
        text: &str,
        range: Range<usize>,
        cx: &App,
    ) -> bool {
        let Some(callback) = self.code_span_link.as_ref() else {
            return false;
        };
        if !builder.code_block_stack.is_empty()
            || builder.link_depth > 0
            || self.style.prevent_mouse_interaction
            || text.len() != range.len()
        {
            return false;
        }

        let links = path_candidates(text)
            .filter_map(|candidate| {
                callback(&text[candidate.clone()], cx).map(|url| (candidate, url))
            })
            .collect::<Vec<_>>();
        if links.is_empty() {
            return false;
        }

        let mut offset = 0;
        for (candidate, url) in links {
            if offset < candidate.start {
                builder.push_highlighted_text(
                    &text[offset..candidate.start],
                    range.start + offset..range.start + candidate.start,
                    None,
                );
            }
            let source_range = range.start + candidate.start..range.start + candidate.end;
            builder.push_link(url.clone(), source_range.clone());
            let link_style = self
                .style
                .link_callback
                .as_ref()
                .and_then(|callback| callback(url.as_ref(), cx))
                .unwrap_or_else(|| self.style.link.clone());
            builder.push_text_style(link_style);
            builder.push_highlighted_text(&text[candidate.clone()], source_range, None);
            builder.pop_text_style();
            offset = candidate.end;
        }
        if offset < text.len() {
            builder.push_highlighted_text(&text[offset..], range.start + offset..range.end, None);
        }
        true
    }
}

/// Byte ranges of words in `text` that look like a file path with folders,
/// such as `src/main.rs` or `crates/foo/lib.rs:12:4`, without surrounding
/// punctuation. Words with no `/` or no extension are skipped, so prose like
/// "and/or" doesn't cost a lookup.
fn path_candidates(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    text.split_whitespace().filter_map(move |word| {
        let word_start = word.as_ptr() as usize - text.as_ptr() as usize;
        let leading = word.len()
            - word
                .trim_start_matches(['(', '[', '<', '"', '\'', '*', '_'])
                .len();
        let trimmed = word[leading..].trim_end_matches([
            '.', ',', ':', ';', ')', ']', '>', '"', '\'', '!', '?', '*', '_',
        ]);
        if trimmed.contains("://") || !trimmed.contains('/') {
            return None;
        }
        let path = trimmed
            .trim_end_matches(|character: char| character.is_ascii_digit() || character == ':');
        let file_name = path.rsplit('/').next()?;
        let (stem, extension) = file_name.rsplit_once('.')?;
        if stem.is_empty()
            || extension.is_empty()
            || !extension
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        {
            return None;
        }
        let start = word_start + leading;
        Some(start..start + trimmed.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates(text: &str) -> Vec<&str> {
        path_candidates(text).map(|range| &text[range]).collect()
    }

    #[test]
    fn test_path_candidates() {
        assert_eq!(
            candidates("See (app-integrated/app-integrated.tsx:81). Then src/main.rs, done."),
            vec!["app-integrated/app-integrated.tsx:81", "src/main.rs"]
        );
        assert_eq!(
            candidates("and/or https://example.com/a.js main.rs .github/workflows"),
            Vec::<&str>::new()
        );
        assert_eq!(
            candidates("\"crates/foo/lib.rs:12:4\"?"),
            vec!["crates/foo/lib.rs:12:4"]
        );
    }
}
