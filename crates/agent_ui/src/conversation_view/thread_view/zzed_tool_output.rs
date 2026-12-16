//! Zzed: long tool output (command output, file reads, search results) is
//! shown as a short preview with a "Show all" toggle. Every ACP agent's tool
//! calls render through `ThreadView`, so this covers all of them at once.

use super::*;
use terminal::terminal_settings::TerminalSettings;

/// Lines a trimmed preview shows.
const PREVIEW_LINES: usize = 6;
/// Output this short is shown whole: trimming it would hide only a few lines
/// and add a click.
const MAX_UNTRIMMED_LINES: usize = 10;
/// Height of `PREVIEW_LINES` of tool output markdown (`text_xs`, plus the code
/// block padding a file read is wrapped in).
const MARKDOWN_PREVIEW_HEIGHT: f32 = 8.5;

impl ThreadView {
    /// Trims a finished command's output. Running and failed commands stay
    /// whole, so progress and errors are never hidden.
    pub(super) fn zzed_trim_terminal_output(
        &self,
        output: AnyElement,
        terminal: &Entity<acp_thread::Terminal>,
        tool_call: &ToolCall,
        show_whole: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let line_count = terminal
            .read(cx)
            .output()
            .map(|output| output.content.trim_end().lines().count())
            .unwrap_or(0);
        if show_whole || line_count <= MAX_UNTRIMMED_LINES {
            return output;
        }

        // The terminal sizes its rows from the `text_ui_sm` the tool card sets
        // and the terminal's own line height, so the preview uses the same.
        let line_height =
            TextSize::Small.rems(cx).0 * TerminalSettings::get_global(cx).line_height.value();
        let preview_height =
            rems(TERMINAL_CONTENT_TOP_PADDING + PREVIEW_LINES as f32 * line_height);
        let key = SharedString::from(format!(
            "{}-terminal-{}",
            tool_call.id.0,
            terminal.entity_id()
        ));
        self.zzed_render_trimmable_output(key, output, line_count, preview_height, cx)
    }

    /// Trims a finished tool call's text output. Edits are left alone: their
    /// diffs are what the user reviews.
    pub(super) fn zzed_trim_markdown_output(
        &self,
        output: AnyElement,
        markdown: &Entity<Markdown>,
        context_ix: usize,
        tool_call: &ToolCall,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_finished = matches!(tool_call.status(), ToolCallStatus::Completed);
        let is_edit = matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
            || tool_call.diffs().next().is_some()
            || tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }));
        let line_count = markdown.read(cx).source().trim_end().lines().count();
        if !is_finished || is_edit || line_count <= MAX_UNTRIMMED_LINES {
            return output;
        }

        let key = SharedString::from(format!("{}-output-{context_ix}", tool_call.id.0));
        self.zzed_render_trimmable_output(
            key,
            output,
            line_count,
            rems(MARKDOWN_PREVIEW_HEIGHT),
            cx,
        )
    }

    fn zzed_render_trimmable_output(
        &self,
        key: SharedString,
        output: AnyElement,
        line_count: usize,
        preview_height: Rems,
        cx: &Context<Self>,
    ) -> AnyElement {
        let shown_whole = self.zzed_whole_tool_outputs.contains(&key);
        let (label, icon) = if shown_whole {
            (SharedString::from("Show less"), IconName::ChevronUp)
        } else {
            (
                SharedString::from(format!("Show all {line_count} lines")),
                IconName::ChevronDown,
            )
        };

        v_flex()
            .w_full()
            .child(
                div()
                    .w_full()
                    .debug_selector(|| "zzed-tool-output-body".into())
                    .when(!shown_whole, |this| {
                        this.max_h(preview_height).overflow_hidden()
                    })
                    .child(output),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_1()
                    .py_0p5()
                    .debug_selector(|| "zzed-tool-output-toggle".into())
                    .child(
                        Button::new(SharedString::from(format!("zzed-show-all-{key}")), label)
                            .label_size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .end_icon(Icon::new(icon).size(IconSize::XSmall).color(Color::Muted))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.zzed_whole_tool_outputs.remove(&key) {
                                    this.zzed_whole_tool_outputs.insert(key.clone());
                                }
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}
