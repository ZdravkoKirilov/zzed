//! Zzed: "Reply to selection" for agent threads.
//!
//! Select text in an agent reply, click "Reply", type an optional comment and
//! press Enter. The quote (as a Markdown blockquote) plus the comment are put
//! into the message editor as a removable chip. Nothing is sent until the user
//! sends the message, so several quotes can be collected first.
//!
//! How it works: the chip is an editor *crease* (a fold with a custom look)
//! over the real text `> quoted line\n\ncomment`. Because the crease isn't a
//! registered mention, sending the message keeps that text as plain text, so
//! the agent simply sees a Markdown blockquote followed by the comment.

use std::{ops::Range, sync::Arc};

use editor::{
    Anchor, Editor, FoldPlaceholder, ToOffset,
    display_map::{Crease, CreaseMetadata, FoldId},
};
use gpui::{Entity, Focusable, SharedString, WeakEntity};
use ui::prelude::*;

use crate::ui::MentionCrease;

/// Longest label shown on a chip before it is cut with "…".
const MAX_LABEL_CHARS: usize = 40;

/// Turns the selected markdown and the user's comment into the text that will
/// be sent to the agent.
pub(crate) fn quote_chip_text(quote: &str, comment: &str) -> String {
    let mut text = String::new();
    for line in quote.trim().lines() {
        let line = line.trim_end();
        if line.is_empty() {
            text.push_str(">\n");
        } else {
            text.push_str("> ");
            text.push_str(line);
            text.push('\n');
        }
    }
    let comment = comment.trim();
    if !comment.is_empty() {
        text.push('\n');
        text.push_str(comment);
        text.push('\n');
    }
    // The chip covers the text without its final newline, so the cursor can
    // sit on the line after it.
    text.truncate(text.trim_end().len());
    text
}

/// Short one-line label for the chip: the comment if there is one, otherwise
/// the start of the quote.
pub(crate) fn quote_chip_label(quote: &str, comment: &str) -> SharedString {
    let source = if comment.trim().is_empty() {
        quote
    } else {
        comment
    };
    chip_label(source)
}

/// `text` on one line, cut to fit a chip.
pub(crate) fn chip_label(text: &str) -> SharedString {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut label: String = one_line.chars().take(MAX_LABEL_CHARS).collect();
    if one_line.chars().count() > MAX_LABEL_CHARS {
        label.push('…');
    }
    label.into()
}

/// Appends a quote chip to the end of `editor` and moves the cursor after it.
pub(crate) fn insert_quote_chip(
    editor: &Entity<Editor>,
    quote: &str,
    comment: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let chip_text = quote_chip_text(quote, comment);
    if chip_text.is_empty() {
        return;
    }
    let label = quote_chip_label(quote, comment);
    insert_chip(editor, chip_text, label, IconName::Quote, window, cx);
}

/// Appends `chip_text` to the end of `editor`, shown as a removable chip, and
/// moves the cursor after it. The text mustn't end in whitespace.
pub(crate) fn insert_chip(
    editor: &Entity<Editor>,
    chip_text: String,
    label: SharedString,
    icon: IconName,
    window: &mut Window,
    cx: &mut App,
) {
    let tooltip: SharedString = chip_text.clone().into();
    let weak_editor = editor.downgrade();

    editor.update(cx, |editor, cx| {
        // Put the cursor at the very end of the draft.
        let end = editor.buffer().read(cx).snapshot(cx).len();
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([end..end]);
        });

        // Start the chip on its own line.
        let existing = editor.text(cx);
        if !existing.is_empty() && !existing.ends_with('\n') {
            editor.insert("\n", window, cx);
        }

        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let start_offset = snapshot.len();

        editor.insert(&chip_text, window, cx);
        editor.insert("\n", window, cx);

        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let start = snapshot.anchor_after(start_offset);
        let end = snapshot.anchor_before(start_offset + chip_text.len());

        let placeholder = FoldPlaceholder {
            render: render_chip(label.clone(), icon, tooltip, weak_editor),
            merge_adjacent: false,
            ..Default::default()
        };
        let crease = Crease::Inline {
            range: start..end,
            placeholder,
            render_toggle: None,
            render_trailer: None,
            metadata: Some(CreaseMetadata {
                label,
                icon_path: icon.path().into(),
            }),
        };
        editor.insert_creases(vec![crease.clone()], cx);
        editor.fold_creases(vec![crease], false, window, cx);
    });
}

/// Builds the function the editor calls to draw the chip in place of the text.
fn render_chip(
    label: SharedString,
    icon: IconName,
    tooltip: SharedString,
    editor: WeakEntity<Editor>,
) -> Arc<dyn Send + Sync + Fn(FoldId, Range<Anchor>, &mut App) -> AnyElement> {
    Arc::new(move |fold_id, fold_range, cx| {
        let is_selected = editor
            .update(cx, |editor, cx| editor.is_range_selected(&fold_range, cx))
            .unwrap_or_default();
        let editor = editor.clone();

        MentionCrease::new(fold_id, icon.path(), label.clone())
            .is_toggled(is_selected)
            .tooltip(tooltip.clone())
            .on_remove(move |window, cx| {
                remove_chip(&editor, fold_range.clone(), window, cx);
            })
            .into_any_element()
    })
}

/// Deletes the chip's text (and the newline after it) from the editor.
fn remove_chip(
    editor: &WeakEntity<Editor>,
    range: Range<Anchor>,
    window: &mut Window,
    cx: &mut App,
) {
    editor
        .update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let start = range.start.to_offset(&snapshot);
            let mut end = range.end.to_offset(&snapshot);
            if snapshot.chars_at(end).next() == Some('\n') {
                end = end + 1usize;
            }
            editor.edit([(start..end, "")], cx);
            window.focus(&editor.focus_handle(cx), cx);
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_chip_text() {
        assert_eq!(quote_chip_text("hello\nworld", ""), "> hello\n> world");
        assert_eq!(
            quote_chip_text("a\n\nb\n", "  why?  "),
            "> a\n>\n> b\n\nwhy?"
        );
        assert_eq!(quote_chip_text("   ", ""), "");
    }

    #[test]
    fn test_quote_chip_label() {
        assert_eq!(
            quote_chip_label("short  quote\ntext", ""),
            "short quote text"
        );
        assert_eq!(quote_chip_label("quote", "my comment"), "my comment");
        let long = "x".repeat(50);
        assert_eq!(
            quote_chip_label(&long, "").to_string(),
            format!("{}…", "x".repeat(40))
        );
    }
}
