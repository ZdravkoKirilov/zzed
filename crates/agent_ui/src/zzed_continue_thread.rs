//! Zzed: "Continue in New Chat". Starts a new thread, for the same or another
//! agent, whose message editor already holds the old thread as a chip: its
//! condensed transcript (see `zzed_thread_reference`), or a handoff summary
//! of it when `agent.handoff_summary_model` is set. Nothing is sent until
//! the user adds instructions and sends.
//!
//! Upstream's "New From Summary" does something similar for Zed Agent only,
//! with a model-written summary; it's left as it is.

use std::sync::Arc;
use std::time::Duration;

use acp_thread::AcpThread;
use agent_client_protocol::v2::schema as acp;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result};
use fs::Fs;
use futures::StreamExt as _;
use gpui::{
    Action, App, AsyncWindowContext, Context, Entity, SharedString, Task, TaskExt as _, WeakEntity,
    Window, actions,
};
use language_model::{
    CompletionIntent, LanguageModel, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelRegistry, LanguageModelRequest, LanguageModelRequestMessage, Role,
};
use language_model_selector::{language_model_picker, toggle_in_settings};
use project::{AgentId, Project};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{Settings as _, update_settings_file};
use ui::ContextMenu;
use util::ResultExt as _;
use workspace::Workspace;

use super::{ZzedThreadTab, add_tab, installed_agents, new_thread_menu_entry};
use crate::agent_panel::AgentPanel;
use crate::thread_metadata_store::ThreadMetadataStore;
use crate::zzed_thread_reference::{thread_reference_link, thread_transcript};
use crate::{Agent, AgentInitialContent, AgentThreadSource, ConversationView};

/// Starts a new thread that continues the focused one (a thread tab, else the
/// agent panel's thread), with that thread attached to the message.
#[derive(Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ContinueInNewThread {
    /// The agent for the new thread, e.g. "zed-agent" or an external agent's
    /// id. Defaults to the old thread's agent.
    #[serde(default)]
    pub agent: Option<SharedString>,
}

actions!(
    agent,
    [
        /// Picks the model that writes handoff summaries for "Continue in New
        /// Chat". Without one, the new chat gets the earlier thread's
        /// condensed transcript.
        SelectHandoffSummaryModel,
        /// Makes "Continue in New Chat" use the earlier thread's condensed
        /// transcript instead of a model-written summary.
        UseTranscriptForHandoffs,
    ]
);

const HANDOFF_SUMMARY_PROMPT: &str = "\
Below is the transcript of an earlier conversation between a user and a coding agent. \
Another agent will continue this work in a new conversation and will only see what you \
write. Write a handoff summary in Markdown with these sections:

## Goal
What the user is trying to achieve, in their terms.

## Decisions
Choices made and constraints agreed on, with the reason when one was given.

## Current state
What is done, what was verified, and what is in progress or broken.

## Open tasks
What is left to do, in order.

## Key files
Paths and symbols that matter, each with a few words on why.

Be specific and concise. Don't invent anything that isn't in the transcript.

Transcript:

";

/// The configured handoff model, if any. `Err` when one is configured but
/// isn't available, so the caller can say so.
fn handoff_summary_model(
    cx: &App,
) -> Option<Result<(LanguageModel, Arc<dyn LanguageModelProvider>)>> {
    let selection = AgentSettings::get_global(cx)
        .handoff_summary_model
        .clone()?;
    let provider_id = LanguageModelProviderId(selection.provider.0.clone().into());
    let Some(provider) = LanguageModelRegistry::read_global(cx).provider(&provider_id) else {
        return Some(Err(anyhow::anyhow!(
            "provider \"{}\" isn't available",
            selection.provider.0
        )));
    };
    let model = provider
        .provided_models(cx)
        .into_iter()
        .find(|model| model.id().0.as_ref() == selection.model);
    Some(match model {
        Some(model) => Ok((model, provider)),
        None => Err(anyhow::anyhow!(
            "model \"{}\" isn't available from \"{}\"",
            selection.model,
            selection.provider.0
        )),
    })
}

pub(super) fn select_handoff_summary_model(
    workspace: &mut Workspace,
    _: &SelectHandoffSummaryModel,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let fs = workspace.app_state().fs.clone();
    workspace.toggle_modal(window, cx, move |window, cx| {
        let focus_handle = cx.focus_handle();
        language_model_picker(
            |cx| {
                handoff_summary_model(cx)
                    .and_then(|model| model.ok())
                    .map(|(model, _)| model)
            },
            {
                let fs = fs.clone();
                move |model, cx| {
                    let provider = model.provider_id().0.to_string();
                    let model_id = model.id().0.to_string();
                    update_settings_file(fs.clone(), cx, move |settings, _cx| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_handoff_summary_model(provider, model_id);
                    });
                }
            },
            move |model, should_be_favorite, cx| {
                toggle_in_settings(model, should_be_favorite, fs.clone(), cx)
            },
            // The popover style draws the elevated background; the embedded
            // one expects a container that a workspace modal doesn't give.
            true,
            focus_handle,
            window,
            cx,
        )
    });
}

pub(super) fn use_transcript_for_handoffs(
    _: &mut Workspace,
    _: &UseTranscriptForHandoffs,
    _window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    update_settings_file(<dyn Fs>::global(cx), cx, |settings, _cx| {
        if let Some(agent) = settings.agent.as_mut() {
            agent.handoff_summary_model = None;
        }
    });
}

/// Where the new thread opens.
#[derive(Clone, Copy)]
enum Place {
    Tab,
    Panel,
}

/// The thread being continued.
#[derive(Clone)]
pub struct ContinueSource {
    session_id: acp::SessionId,
    title: SharedString,
    agent: Agent,
}

impl ContinueSource {
    pub fn from_open_thread(
        conversation_view: &Entity<ConversationView>,
        cx: &App,
    ) -> Option<Self> {
        let conversation_view_state = conversation_view.read(cx);
        let thread = conversation_view_state.root_thread(cx)?;
        let thread_id = conversation_view_state.thread_id;
        let title = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(thread_id)?.title_override.clone())
            .unwrap_or_else(|| conversation_view_state.title(cx));
        Some(Self {
            session_id: thread.read(cx).session_id().clone(),
            title,
            agent: conversation_view_state.agent_key().clone(),
        })
    }

    /// A thread listed in the sidebar, which may not be open.
    pub fn from_history(
        session_id: acp::SessionId,
        title: SharedString,
        agent_id: AgentId,
    ) -> Self {
        Self {
            session_id,
            title,
            agent: Agent::from(agent_id),
        }
    }
}

/// Workspace action: continues the agent panel's thread. A focused thread tab
/// handles the action itself first (see `ZzedThreadTab::continue_in_new_thread`).
pub(super) fn continue_panel_thread(
    workspace: &mut Workspace,
    action: &ContinueInNewThread,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let Some(source) = panel
        .read(cx)
        .active_conversation_view()
        .and_then(|conversation_view| ContinueSource::from_open_thread(conversation_view, cx))
    else {
        return;
    };
    // Runs inside the workspace's update, so the project is passed in rather
    // than read from the workspace.
    let project = workspace.project().downgrade();
    continue_thread(
        workspace.weak_handle(),
        project,
        source,
        agent_from_action(action),
        Place::Panel,
        window,
        cx,
    );
}

impl ZzedThreadTab {
    pub(super) fn continue_in_new_thread(
        &mut self,
        action: &ContinueInNewThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = ContinueSource::from_open_thread(&self.conversation_view, cx) else {
            return;
        };
        let workspace = self.workspace.clone();
        let agent = agent_from_action(action);
        // Adding a tab reads the other tabs, this one included, which is
        // being updated right now.
        window.defer(cx, move |window, cx| {
            let Some(project) = workspace
                .upgrade()
                .map(|workspace| workspace.read(cx).project().downgrade())
            else {
                return;
            };
            continue_thread(workspace, project, source, agent, Place::Tab, window, cx);
        });
    }
}

fn agent_from_action(action: &ContinueInNewThread) -> Option<Agent> {
    action
        .agent
        .clone()
        .map(|agent_id| Agent::from(AgentId::new(agent_id)))
}

/// Adds "Continue in New Chat" and a "Continue in New Chat With" submenu of
/// agents to a menu. The new thread opens in the agent panel.
pub fn extend_menu_with_continue(
    menu: ContextMenu,
    workspace: &WeakEntity<Workspace>,
    source: Option<ContinueSource>,
    cx: &App,
) -> ContextMenu {
    let Some(source) = source else {
        return menu;
    };
    let Some(strong_workspace) = workspace.upgrade() else {
        return menu;
    };
    let project = strong_workspace.read(cx).project().clone();
    let agents = installed_agents(&project, cx);
    let project = project.downgrade();
    let menu = menu.entry("Continue in New Chat", None, {
        let workspace = workspace.clone();
        let project = project.clone();
        let source = source.clone();
        move |window, cx| {
            continue_thread(
                workspace.clone(),
                project.clone(),
                source.clone(),
                None,
                Place::Panel,
                window,
                cx,
            );
        }
    });
    let workspace = workspace.clone();
    menu.submenu("Continue in New Chat With", move |mut menu, _window, cx| {
        for (agent, label, icon_path) in &agents {
            let workspace = workspace.clone();
            let project = project.clone();
            let source = source.clone();
            let agent = agent.clone();
            menu = menu.item(
                new_thread_menu_entry(label.clone(), icon_path.clone(), None).handler(
                    move |window, cx| {
                        continue_thread(
                            workspace.clone(),
                            project.clone(),
                            source.clone(),
                            Some(agent.clone()),
                            Place::Panel,
                            window,
                            cx,
                        );
                    },
                ),
            );
        }
        let summary_label = match handoff_summary_model(cx) {
            Some(Ok((model, _))) => format!("Handoff Summary: {}…", model.name().0),
            Some(Err(_)) => "Handoff Summary: unavailable model…".to_string(),
            None => "Handoff Summary: transcript…".to_string(),
        };
        menu = menu
            .separator()
            .action(summary_label, Box::new(SelectHandoffSummaryModel));
        if handoff_summary_model(cx).is_some() {
            menu = menu.action("Use Transcript Instead", Box::new(UseTranscriptForHandoffs));
        }
        menu
    })
}

/// The transcript is ready at once for an open thread; a thread that isn't
/// open is loaded first. With a handoff model, the new thread opens at once
/// with a progress note in its editor, replaced by the summary when it's done.
fn continue_thread(
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    source: ContinueSource,
    agent: Option<Agent>,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) {
    let transcript = thread_transcript(&source.session_id, &project, cx).unwrap_or_else(|| {
        Task::ready(format!("[Thread \"{}\" could not be found]", source.title))
    });
    continue_with_transcript(workspace, source, transcript, agent, place, window, cx);
}

/// Zzed "Fork into" another agent: a new chat whose message editor holds `thread`
/// up to and including `entry_index`, in full. Unlike "Continue in New Chat", a fork
/// never uses the handoff summary model. Nothing reaches the agent until it's sent.
pub(crate) fn fork_into_agent(
    workspace: WeakEntity<Workspace>,
    source: ContinueSource,
    thread: &Entity<AcpThread>,
    entry_index: usize,
    agent: Agent,
    window: &mut Window,
    cx: &mut App,
) {
    let handover = thread.read(cx).zzed_fork_handover(entry_index, cx);
    let mut blocks = continuation_blocks(&source, FORKED_FROM_THREAD, handover.transcript);
    blocks.extend(handover.images);
    open_continuation(&workspace, blocks, agent, Place::Panel, window, cx);
}

const FORKED_FROM_THREAD: &str = "Continue from this earlier thread, forked at its last turn:\n\n";

/// Zzed: the agents a chat can be forked into or continued with.
pub(crate) fn agents_for_menu(
    project: &Entity<Project>,
    cx: &App,
) -> Vec<(Agent, SharedString, Option<Option<SharedString>>)> {
    installed_agents(project, cx)
}

pub(crate) fn agent_menu_entry(
    label: SharedString,
    icon_path: Option<Option<SharedString>>,
) -> ui::ContextMenuEntry {
    new_thread_menu_entry(label, icon_path, None)
}

fn continue_with_transcript(
    workspace: WeakEntity<Workspace>,
    source: ContinueSource,
    transcript: Task<String>,
    agent: Option<Agent>,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) {
    let agent = agent.unwrap_or_else(|| source.agent.clone());
    let summary_model = match handoff_summary_model(cx) {
        Some(Ok(model)) => Some(model),
        Some(Err(error)) => {
            show_handoff_error(&workspace, format!("Using the transcript: {error}"), cx);
            None
        }
        None => None,
    };
    window
        .spawn(cx, async move |cx| {
            let Some((model, provider)) = summary_model else {
                let transcript = transcript.await;
                let blocks = continuation_blocks(&source, CONTINUE_FROM_THREAD, transcript);
                cx.update(|window, cx| {
                    open_continuation(&workspace, blocks, agent, place, window, cx);
                })?;
                return Ok(());
            };

            let progress = format!("Summarizing \"{}\" with {}…", source.title, model.name().0);
            let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
                progress.clone(),
            ))];
            let conversation_view = cx.update(|window, cx| {
                open_continuation(&workspace, blocks, agent, place, window, cx)
            })?;
            let transcript = transcript.await;
            let blocks = match summarize(&provider, &model, &transcript, cx).await {
                Ok(summary) => summary_blocks(&source, summary),
                Err(error) => {
                    log::warn!("handoff summary failed: {error:#}");
                    cx.update(|_, cx| {
                        show_handoff_error(
                            &workspace,
                            format!("Summary failed, using the transcript: {error}"),
                            cx,
                        )
                    })?;
                    continuation_blocks(&source, CONTINUE_FROM_THREAD, transcript)
                }
            };
            if let Some(conversation_view) = conversation_view {
                fill_editor_when_ready(conversation_view, progress, blocks, cx).await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

const CONTINUE_FROM_THREAD: &str = "Continue from this earlier thread:\n\n";

fn continuation_blocks(
    source: &ContinueSource,
    intro: &str,
    context: String,
) -> Vec<acp::ContentBlock> {
    let link = thread_reference_link(source.session_id.clone(), source.title.clone());
    vec![
        acp::ContentBlock::Text(acp::TextContent::new(intro.to_string())),
        acp::ContentBlock::Resource(acp::EmbeddedResource::new(
            acp::EmbeddedResourceResource::TextResourceContents(acp::TextResourceContents::new(
                context, link,
            )),
        )),
    ]
}

/// The summary goes in as plain text, so it can be read and edited before
/// sending. The earlier thread is named in plain text too: a chip would look
/// like one that carries the transcript, and the summary already stands in
/// for it.
fn summary_blocks(source: &ContinueSource, summary: String) -> Vec<acp::ContentBlock> {
    vec![acp::ContentBlock::Text(acp::TextContent::new(format!(
        "Continue from the earlier thread \"{}\". Handoff summary:\n\n{}\n",
        source.title,
        summary.trim()
    )))]
}

async fn summarize(
    provider: &Arc<dyn LanguageModelProvider>,
    model: &LanguageModel,
    transcript: &str,
    cx: &mut AsyncWindowContext,
) -> Result<String> {
    let authenticate =
        cx.update(|_, cx| (!provider.is_authenticated(cx)).then(|| provider.authenticate(cx)))?;
    if let Some(authenticate) = authenticate {
        authenticate
            .await
            .context("signing in to the model's provider")?;
    }
    let request = LanguageModelRequest {
        intent: Some(CompletionIntent::ThreadSummarization),
        messages: vec![LanguageModelRequestMessage {
            role: Role::User,
            content: vec![format!("{HANDOFF_SUMMARY_PROMPT}{transcript}").into()],
            cache: false,
            reasoning_details: None,
        }],
        ..Default::default()
    };
    let mut stream = provider.stream_completion_text(model, request, cx).await?;
    let mut summary = String::new();
    while let Some(chunk) = stream.stream.next().await {
        summary.push_str(&chunk?);
    }
    anyhow::ensure!(
        !summary.trim().is_empty(),
        "the model returned an empty summary"
    );
    Ok(summary)
}

/// The new thread's editor appears once its agent has connected, which may
/// take a while for an external agent.
async fn fill_editor_when_ready(
    conversation_view: Entity<ConversationView>,
    progress: String,
    blocks: Vec<acp::ContentBlock>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    const ATTEMPTS: usize = 120;
    for _ in 0..ATTEMPTS {
        let filled = cx.update(|window, cx| {
            let Some(thread_view) = conversation_view.read(cx).root_thread_view() else {
                return false;
            };
            let message_editor = thread_view.read(cx).message_editor.clone();
            message_editor.update(cx, |message_editor, cx| {
                let typed = message_editor.editor().read(cx).text(cx);
                let mut blocks = blocks.clone();
                // Keep whatever the user typed while the summary was written.
                let typed = typed.replacen(&progress, "", 1);
                if !typed.trim().is_empty() {
                    blocks.push(acp::ContentBlock::Text(acp::TextContent::new(format!(
                        "\n\n{}",
                        typed.trim()
                    ))));
                }
                message_editor.set_message(blocks, window, cx);
            });
            true
        })?;
        if filled {
            return Ok(());
        }
        cx.background_executor()
            .timer(Duration::from_millis(250))
            .await;
    }
    anyhow::bail!("the new thread didn't open in time for its handoff summary")
}

fn show_handoff_error(workspace: &WeakEntity<Workspace>, message: String, cx: &mut App) {
    workspace
        .update(cx, |workspace, cx| {
            workspace.show_error(format!("Continue in New Chat: {message}"), cx);
        })
        .log_err();
}

fn open_continuation(
    workspace: &WeakEntity<Workspace>,
    blocks: Vec<acp::ContentBlock>,
    agent: Agent,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ConversationView>> {
    let initial_content = AgentInitialContent::ContentBlock {
        blocks,
        auto_submit: false,
    };
    workspace
        .update(cx, |workspace, cx| {
            let panel = workspace.panel::<AgentPanel>(cx)?;
            let conversation_view = panel.update(cx, |panel, cx| {
                panel.zzed_new_conversation_view_with_content(
                    Some(agent),
                    Some(initial_content),
                    window,
                    cx,
                )
            })?;
            match place {
                Place::Tab => add_tab(workspace, conversation_view.clone(), window, cx),
                Place::Panel => {
                    panel.update(cx, |panel, cx| {
                        panel.zzed_show_conversation_view(conversation_view.clone(), window, cx)
                    });
                    workspace.focus_panel::<AgentPanel>(window, cx);
                }
            }
            Some(conversation_view)
        })
        .log_err()
        .flatten()
}

impl AgentPanel {
    pub(super) fn zzed_new_conversation_view_with_content(
        &mut self,
        agent: Option<Agent>,
        initial_content: Option<AgentInitialContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ConversationView>> {
        if !self.has_open_project(cx) {
            return None;
        }
        let previously_selected_agent = self.selected_agent.clone();
        let agent = agent.unwrap_or_else(|| previously_selected_agent.clone());
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            None,
            None,
            None,
            initial_content,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_selected_agent_and_persist(previously_selected_agent, cx);
        Some(thread.conversation_view)
    }
}
