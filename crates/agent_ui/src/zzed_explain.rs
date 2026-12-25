//! Zzed: handles `agent::ExplainCode`, from the editor's "Explain Selection"
//! or a diff view's review bar, and "Explain" for text selected in a chat. The
//! user picks a style, and a chat unless the text is from one; the request then
//! waits as a chip in that chat's message box, as "Reply" does.
//!
//! Also asks in side tabs, ephemeral chats forked from the current one where
//! its agent can fork, which the pattern journal's "Discuss" uses.

use std::collections::HashSet;

use agent_client_protocol::v2::schema as acp;
use editor::Editor;
use editor::zzed_explain::{
    ExplainCode, ExplainScope, explain_style_instruction, explain_styles, last_explain_style,
    remember_explain_style,
};
use feature_flags::{AcpBetaFeatureFlag, FeatureFlagAppExt as _};
use git_ui::zzed_ask_menu::{AskStyles, build_ask_menu};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global,
    Pixels, Point, SharedString, Subscription, TaskExt as _, Window, anchored, px,
};
use language::ToPoint as _;
use ui::{ContextMenu, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Item as _, ModalView, Toast, Workspace, notifications::NotificationId};

use super::zzed_thread_target::{threads_in, update_message_editor};
use super::{add_tab, set_ephemeral};
use crate::agent_panel::AgentPanel;
use crate::agent_panel::zzed_fork_thread::start_fork;
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::thread_metadata_store::ThreadId;
use crate::zzed_quote::{chip_label, insert_chip, quote_chip_text};
use crate::{Agent, AgentInitialContent, AgentThreadSource, ConversationView};

/// Side tabs opened by [`ask_in_side_tab`], which get "explain again" buttons.
#[derive(Default)]
struct ExplainThreads(HashSet<ThreadId>);

impl Global for ExplainThreads {}

const OVERVIEW_INSTRUCTION: &str = "If it spans several files or parts, start with a short \
    overview, then go through it part by part.";

pub(crate) fn explain_code(
    workspace: &mut Workspace,
    action: &ExplainCode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let selected = match action.scope.clone() {
        Some(scope) => Some((scope, None)),
        None => selected_code(workspace, window, cx),
    };
    let Some((scope, position)) = selected else {
        struct NothingToExplain;
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<NothingToExplain>(),
                "Select some code to explain first.",
            )
            .autohide(),
            cx,
        );
        return;
    };
    if let Some((style, thread)) = action.style.as_deref().zip(action.thread.as_deref()) {
        add_explain_chip_to_thread(workspace, scope, style, thread, window, cx);
        return;
    }

    let weak_workspace = workspace.weak_handle();
    let menu = build_ask_menu(
        threads_in(workspace, cx),
        AskStyles::Explain,
        action.style.clone(),
        move |choice, window, cx| {
            weak_workspace
                .update(cx, |workspace, cx| {
                    add_explain_chip_to_thread(
                        workspace,
                        scope.clone(),
                        &choice.style,
                        &choice.thread,
                        window,
                        cx,
                    );
                })
                .log_err();
        },
        window,
        cx,
    );
    workspace.toggle_modal(window, cx, |_, cx| {
        ExplainMenuModal::new(menu, position, cx)
    });
}

/// The style and chat menu when no button opens it: at the cursor of the
/// editor whose selection it's about, or centered.
struct ExplainMenuModal {
    menu: Entity<ContextMenu>,
    position: Option<Point<Pixels>>,
    _dismiss_subscription: Subscription,
}

impl ExplainMenuModal {
    fn new(
        menu: Entity<ContextMenu>,
        position: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let dismiss_subscription =
            cx.subscribe(&menu, |_, _, _: &DismissEvent, cx| cx.emit(DismissEvent));
        Self {
            menu,
            position,
            _dismiss_subscription: dismiss_subscription,
        }
    }
}

impl EventEmitter<DismissEvent> for ExplainMenuModal {}
impl ModalView for ExplainMenuModal {}

impl Focusable for ExplainMenuModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.menu.focus_handle(cx)
    }
}

impl Render for ExplainMenuModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        match self.position {
            Some(position) => anchored()
                .position(position)
                .snap_to_window_with_margin(px(8.))
                .child(self.menu.clone())
                .into_any_element(),
            None => self.menu.clone().into_any_element(),
        }
    }
}

fn add_explain_chip_to_thread(
    workspace: &mut Workspace,
    scope: ExplainScope,
    style: &str,
    thread: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let style = style.to_string();
    update_message_editor(
        workspace,
        Some(thread),
        move |message_editor, window, cx| {
            let editor = message_editor.editor().clone();
            insert_explain_chip(&editor, &scope, &style, window, cx);
        },
        window,
        cx,
    );
}

/// Adds the chip for explaining `quote` to the chat it was selected in.
pub(crate) fn insert_chat_explain_chip(
    editor: &Entity<Editor>,
    quote: &str,
    style: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let scope = ExplainScope {
        prompt: format!(
            "Explain this part of this chat:\n\n{}",
            quote_chip_text(quote, "")
        ),
        label: quote.to_string(),
    };
    insert_explain_chip(editor, &scope, style, window, cx);
}

fn insert_explain_chip(
    editor: &Entity<Editor>,
    scope: &ExplainScope,
    style: &str,
    window: &mut Window,
    cx: &mut App,
) {
    remember_explain_style(style, cx);
    let prompt = format!(
        "{}\n\n{} {OVERVIEW_INSTRUCTION}",
        scope.prompt,
        explain_style_instruction(style, cx)
    );
    let label = chip_label(&format!("Explain ({style}): {}", scope.label));
    insert_chip(editor, prompt, label, IconName::ZedAssistant, window, cx);
}

/// The selection as Markdown code blocks headed by their file and lines, and
/// where to open a menu about it.
fn selected_code(
    workspace: &Workspace,
    window: &Window,
    cx: &mut App,
) -> Option<(ExplainScope, Option<Point<Pixels>>)> {
    let source = AgentContextSource::from_focused(workspace, window, cx)
        .or_else(|| AgentContextSource::from_active(workspace, cx))?;
    let position = match &source {
        AgentContextSource::Editor(editor) => editor
            .upgrade()
            .and_then(|editor| editor.read(cx).pixel_position_of_cursor(cx)),
        AgentContextSource::TerminalView(_) | AgentContextSource::TerminalPanel => None,
    }
    .map(|position| position + gpui::point(px(0.), window.line_height()));
    let blocks = match source.read_selection(workspace, false, cx)? {
        AgentContextSelection::Editor(ranges) => ranges
            .into_iter()
            .filter_map(|(buffer, range)| {
                let buffer = buffer.read(cx);
                let start = range.start.to_point(buffer);
                let end = range.end.to_point(buffer);
                if start == end {
                    return None;
                }
                let text = buffer.text_for_range(range).collect::<String>();
                let path = buffer
                    .file()
                    .map(|file| file.path().display(file.path_style(cx)).to_string())
                    .unwrap_or_else(|| "untitled".to_string());
                let lines = line_label(start, end);
                let file_name = path.rsplit(['/', '\\']).next().unwrap_or(&path);
                Some((
                    format!("{file_name}, {lines}"),
                    format!("`{path}` {lines}:\n```\n{}\n```", text.trim_end()),
                ))
            })
            .collect::<Vec<_>>(),
        AgentContextSelection::Terminal(texts) => texts
            .into_iter()
            .map(|text| {
                (
                    "terminal output".to_string(),
                    format!("Terminal output:\n```\n{}\n```", text.trim_end()),
                )
            })
            .collect(),
    };
    let label = match blocks.as_slice() {
        [] => return None,
        [(label, _)] => label.clone(),
        blocks => format!("{} selections", blocks.len()),
    };
    let blocks = blocks
        .into_iter()
        .map(|(_, block)| block)
        .collect::<Vec<_>>();
    let scope = ExplainScope {
        prompt: format!("Explain this code:\n\n{}", blocks.join("\n\n")),
        label,
    };
    Some((scope, position))
}

fn line_label(start: language::Point, end: language::Point) -> String {
    // A selection that ends at the start of a line doesn't include that line.
    let last_row = if end.column == 0 && end.row > start.row {
        end.row - 1
    } else {
        end.row
    };
    if last_row == start.row {
        format!("line {}", start.row + 1)
    } else {
        format!("lines {}–{}", start.row + 1, last_row + 1)
    }
}

/// Sends `prompt` in a new side tab, forked from the last used chat where its
/// agent can fork, so the agent keeps what it knows.
pub(crate) fn ask_in_side_tab(
    workspace: &mut Workspace,
    title: SharedString,
    prompt: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let source = super::zzed_thread_target::current_conversation(workspace, cx);
    let agent = source
        .as_ref()
        .map(|source| source.read(cx).agent_key().clone());
    let root_thread = source
        .as_ref()
        .and_then(|source| source.read(cx).root_thread(cx));
    let fork = root_thread.as_ref().and_then(|thread| {
        let last_entry = thread.read(cx).entries().len().checked_sub(1)?;
        if !cx.has_flag::<AcpBetaFeatureFlag>() {
            return None;
        }
        start_fork(thread, last_entry, cx)
    });

    let Some((fork, work_dirs)) = fork else {
        // No chat to fork from, or its agent can't fork: a fresh chat with
        // the same agent reads the code without the chat's history.
        let conversation_view = panel.update(cx, |panel, cx| {
            panel.zzed_explain_conversation_view(agent, None, None, title, prompt, window, cx)
        });
        if let Some(conversation_view) = conversation_view {
            open_side_tab(workspace, conversation_view, window, cx);
        }
        return;
    };
    let Some(agent) = agent else {
        return;
    };
    cx.spawn_in(window, async move |workspace, cx| {
        let session = fork.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            let conversation_view = panel.update(cx, |panel, cx| {
                panel.zzed_explain_conversation_view(
                    Some(agent),
                    Some(session),
                    Some(work_dirs),
                    title,
                    prompt,
                    window,
                    cx,
                )
            });
            if let Some(conversation_view) = conversation_view {
                open_side_tab(workspace, conversation_view, window, cx);
            }
        })
    })
    .detach_and_log_err(cx);
}

fn open_side_tab(
    workspace: &mut Workspace,
    conversation_view: Entity<ConversationView>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let thread_id = conversation_view.read(cx).thread_id;
    set_ephemeral(thread_id, true, cx);
    cx.default_global::<ExplainThreads>().0.insert(thread_id);
    add_tab(workspace, conversation_view, window, cx);
}

/// "Explain again" buttons for the last turn of an explanation side tab: each
/// sends the request again in another style.
pub(crate) fn render_explain_again(
    thread_id: ThreadId,
    is_last_turn: bool,
    on_style: impl Fn(&str, &mut Window, &mut App) + Clone + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let is_explain_thread = cx
        .try_global::<ExplainThreads>()
        .is_some_and(|threads| threads.0.contains(&thread_id));
    if !is_explain_thread || !is_last_turn {
        return None;
    }
    let current = last_explain_style(cx);
    Some(
        h_flex()
            .gap_1()
            .children(
                explain_styles(cx)
                    .into_iter()
                    .enumerate()
                    .filter(|(_, style)| style.name != current)
                    .map(|(index, style)| {
                        let on_style = on_style.clone();
                        let name = style.name;
                        Button::new(("zzed-explain-again", index), name.clone())
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text(format!("Explain it again: {name}")))
                            .on_click(move |_, window, cx| on_style(&name, window, cx))
                    }),
            )
            .into_any_element(),
    )
}

/// The follow-up prompt for explaining again in `style`.
pub(crate) fn explain_again_prompt(style: &str, cx: &mut App) -> String {
    remember_explain_style(style, cx);
    format!(
        "Explain that again. {} {OVERVIEW_INSTRUCTION}",
        explain_style_instruction(style, cx)
    )
}

impl AgentPanel {
    /// A chat for a side tab that sends `prompt` as soon as it's ready; no
    /// panel slot holds it.
    fn zzed_explain_conversation_view(
        &mut self,
        agent: Option<Agent>,
        session: Option<acp_thread::ExistingSession>,
        work_dirs: Option<workspace::PathList>,
        title: SharedString,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ConversationView>> {
        if !self.has_open_project(cx) {
            return None;
        }
        let previously_selected_agent = self.selected_agent.clone();
        let agent = agent.unwrap_or_else(|| previously_selected_agent.clone());
        let initial_content = AgentInitialContent::ContentBlock {
            blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(prompt))],
            auto_submit: true,
        };
        let thread = self.create_agent_thread_inner(
            agent,
            None,
            None,
            session,
            work_dirs,
            Some(title),
            Some(initial_content),
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_selected_agent_and_persist(previously_selected_agent, cx);
        Some(thread.conversation_view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use language::Point;

    #[test]
    fn labels_selected_lines() {
        assert_eq!(line_label(Point::new(4, 2), Point::new(4, 9)), "line 5");
        assert_eq!(line_label(Point::new(4, 0), Point::new(7, 0)), "lines 5–7");
        assert_eq!(line_label(Point::new(4, 0), Point::new(7, 3)), "lines 5–8");
    }
}
