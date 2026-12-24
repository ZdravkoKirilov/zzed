//! Zzed: handles `agent::ExplainCode`, from the editor's "Explain Selection"
//! or a diff view's review bar, and "Explain" for text selected in a chat. The answer goes to a side tab, an ephemeral
//! chat forked from the current one where its agent can fork (so the agent
//! still knows why it made the change), or to a chat itself, where the prompt
//! waits to be sent. Side tabs offer to explain again in another style.

use std::collections::HashSet;

use agent_client_protocol::v2::schema as acp;
use editor::zzed_explain::{
    ExplainAnswerIn, ExplainChoices, ExplainCode, explain_choices, explain_style_instruction,
    explain_styles, remember_explain_choices,
};
use feature_flags::{AcpBetaFeatureFlag, FeatureFlagAppExt as _};
use gpui::{AnyElement, App, Context, Entity, Global, SharedString, TaskExt as _, Window};
use language::{Point, ToPoint as _};
use ui::{Tooltip, prelude::*};
use workspace::{Toast, Workspace, notifications::NotificationId};

use super::{add_tab, set_ephemeral};
use crate::agent_panel::AgentPanel;
use crate::agent_panel::zzed_fork_thread::start_fork;
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::thread_metadata_store::ThreadId;
use crate::zzed_quote::quote_chip_text;
use crate::{Agent, AgentInitialContent, AgentThreadSource, ConversationView};

/// Side tabs that hold an explanation, which get "explain again" buttons.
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
    let choices = choose(action.style.clone(), action.answer_in, cx);
    let Some(scope) = action
        .scope
        .clone()
        .or_else(|| selected_code(workspace, window, cx))
    else {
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
    explain(
        workspace,
        scope,
        None,
        choices,
        action.thread.clone(),
        window,
        cx,
    );
}

/// Explains `quote`, selected in `message` of `conversation`.
pub(crate) fn explain_chat_selection(
    workspace: &mut Workspace,
    conversation: &Entity<ConversationView>,
    quote: &str,
    message: &str,
    action: &ExplainCode,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let choices = choose(action.style.clone(), action.answer_in, cx);
    let thread = super::zzed_thread_target::key_for_conversation(workspace, conversation, cx);
    explain(
        workspace,
        chat_selection_scope(quote),
        chat_selection_context(quote, message),
        choices,
        thread,
        window,
        cx,
    );
}

fn chat_selection_scope(quote: &str) -> String {
    format!(
        "Explain this part of an agent's reply:\n\n{}",
        quote_chip_text(quote, "")
    )
}

/// The message around the quote, for an agent that can't see the chat.
fn chat_selection_context(quote: &str, message: &str) -> Option<String> {
    (quote.trim() != message.trim()).then(|| {
        format!(
            "For context, the message it's from:\n\n{}",
            quote_chip_text(message, "")
        )
    })
}

/// Fills in what the user didn't pick with their last choices, and remembers the result.
fn choose(
    style: Option<String>,
    answer_in: Option<ExplainAnswerIn>,
    cx: &mut App,
) -> ExplainChoices {
    let remembered = explain_choices(cx);
    let choices = ExplainChoices {
        style: style.unwrap_or(remembered.style),
        answer_in: answer_in.unwrap_or(remembered.answer_in),
    };
    remember_explain_choices(choices.clone(), cx);
    choices
}

/// `context` is only sent to an agent that starts without the chat's history.
fn explain(
    workspace: &mut Workspace,
    scope: String,
    context: Option<String>,
    choices: ExplainChoices,
    thread: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let prompt = format!(
        "{scope}\n\n{} {OVERVIEW_INSTRUCTION}",
        explain_style_instruction(&choices.style, cx)
    );
    match choices.answer_in {
        ExplainAnswerIn::Chat => {
            let action = git_ui::zzed_review_view::ZzedAskAgent { prompt, thread };
            super::zzed_thread_target::ask_agent(workspace, &action, window, cx);
        }
        ExplainAnswerIn::SideTab => explain_in_side_tab(
            workspace,
            None,
            prompt,
            context,
            thread.as_deref(),
            window,
            cx,
        ),
    }
}

/// The selection as Markdown code blocks headed by their file and lines.
fn selected_code(workspace: &Workspace, window: &Window, cx: &mut App) -> Option<String> {
    let source = AgentContextSource::from_focused(workspace, window, cx)
        .or_else(|| AgentContextSource::from_active(workspace, cx))?;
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
                Some(format!("`{path}` {lines}:\n```\n{}\n```", text.trim_end()))
            })
            .collect::<Vec<_>>(),
        AgentContextSelection::Terminal(texts) => texts
            .into_iter()
            .map(|text| format!("Terminal output:\n```\n{}\n```", text.trim_end()))
            .collect(),
    };
    (!blocks.is_empty()).then(|| format!("Explain this code:\n\n{}", blocks.join("\n\n")))
}

fn line_label(start: Point, end: Point) -> String {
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

/// The chat `thread` names, as the review bar keys it, or the last used one.
fn source_conversation(
    workspace: &Workspace,
    thread: Option<&str>,
    cx: &App,
) -> Option<Entity<ConversationView>> {
    let threads = super::zzed_thread_target::threads_in(workspace, cx);
    let key = thread
        .filter(|key| {
            threads
                .iter()
                .any(|candidate| candidate.key.as_ref() == *key)
        })
        .map(str::to_string)
        .or_else(|| {
            threads
                .iter()
                .find(|candidate| candidate.is_current)
                .map(|candidate| candidate.key.to_string())
        })?;
    super::zzed_thread_target::conversation_for_key(workspace, &key, cx)
}

/// Titled after the chat it's about if `title` is none. `context` is added to
/// the prompt when the side tab can't get the chat's history.
pub(crate) fn explain_in_side_tab(
    workspace: &mut Workspace,
    title: Option<SharedString>,
    prompt: String,
    context: Option<String>,
    thread: Option<&str>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let source = source_conversation(workspace, thread, cx);
    let agent = source
        .as_ref()
        .map(|source| source.read(cx).agent_key().clone());
    let root_thread = source
        .as_ref()
        .and_then(|source| source.read(cx).root_thread(cx));
    let title = title
        .or_else(|| {
            let title = root_thread.as_ref()?.read(cx).title()?;
            Some(format!("Explain: {title}").into())
        })
        .unwrap_or_else(|| "Explain".into());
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
        let prompt = match context {
            Some(context) => format!("{prompt}\n\n{context}"),
            None => prompt,
        };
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
    let current = explain_choices(cx).style;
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
    let mut choices = explain_choices(cx);
    choices.style = style.to_string();
    remember_explain_choices(choices, cx);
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

    #[test]
    fn quotes_the_message_only_when_the_selection_is_part_of_it() {
        assert_eq!(
            chat_selection_scope("one\ntwo"),
            "Explain this part of an agent's reply:\n\n> one\n> two"
        );
        assert_eq!(chat_selection_context("all of it", "all of it\n"), None);
        assert_eq!(
            chat_selection_context("part", "part of it").as_deref(),
            Some("For context, the message it's from:\n\n> part of it")
        );
    }

    #[test]
    fn labels_selected_lines() {
        assert_eq!(line_label(Point::new(4, 2), Point::new(4, 9)), "line 5");
        assert_eq!(line_label(Point::new(4, 0), Point::new(7, 0)), "lines 5–7");
        assert_eq!(line_label(Point::new(4, 0), Point::new(7, 3)), "lines 5–8");
    }
}
