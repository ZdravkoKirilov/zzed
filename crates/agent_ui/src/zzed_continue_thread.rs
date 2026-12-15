//! Zzed: "Continue in New Chat". Starts a new thread, for the same or another
//! agent, whose message editor already holds the old thread as a chip: its
//! condensed transcript (see `zzed_thread_reference`). Nothing is sent until
//! the user adds instructions and sends.
//!
//! Upstream's "New From Summary" does something similar for Zed Agent only,
//! with a model-written summary; it's left as it is.

use agent_client_protocol::v2::schema as acp;
use gpui::{Action, App, Context, Entity, SharedString, Task, TaskExt as _, WeakEntity, Window};
use project::{AgentId, Project};
use schemars::JsonSchema;
use serde::Deserialize;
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
    menu.submenu(
        "Continue in New Chat With",
        move |mut menu, _window, _cx| {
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
            menu
        },
    )
}

/// The transcript is ready at once for an open thread; a thread that isn't
/// open is loaded first.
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
    let agent = agent.unwrap_or_else(|| source.agent.clone());
    window
        .spawn(cx, async move |cx| {
            let transcript = transcript.await;
            cx.update(|window, cx| {
                open_continuation(&workspace, &source, transcript, agent, place, window, cx)
            })
        })
        .detach_and_log_err(cx);
}

fn open_continuation(
    workspace: &WeakEntity<Workspace>,
    source: &ContinueSource,
    context: String,
    agent: Agent,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) {
    let link = thread_reference_link(source.session_id.clone(), source.title.clone());
    let blocks = vec![
        acp::ContentBlock::Text(acp::TextContent::new(
            "Continue from this earlier thread:\n\n".to_string(),
        )),
        acp::ContentBlock::Resource(acp::EmbeddedResource::new(
            acp::EmbeddedResourceResource::TextResourceContents(acp::TextResourceContents::new(
                context, link,
            )),
        )),
    ];
    let initial_content = AgentInitialContent::ContentBlock {
        blocks,
        auto_submit: false,
    };
    workspace
        .update(cx, |workspace, cx| {
            let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                return;
            };
            let Some(conversation_view) = panel.update(cx, |panel, cx| {
                panel.zzed_new_conversation_view_with_content(
                    Some(agent),
                    Some(initial_content),
                    window,
                    cx,
                )
            }) else {
                return;
            };
            match place {
                Place::Tab => add_tab(workspace, conversation_view, window, cx),
                Place::Panel => {
                    panel.update(cx, |panel, cx| {
                        panel.zzed_show_conversation_view(conversation_view, window, cx)
                    });
                    workspace.focus_panel::<AgentPanel>(window, cx);
                }
            }
        })
        .log_err();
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
