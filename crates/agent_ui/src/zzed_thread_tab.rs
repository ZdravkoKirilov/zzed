//! Zzed: show an agent thread as a center-pane tab.
//!
//! Declared as a child module of `agent_panel` so it can reach the panel's
//! private state without widening upstream visibility. A thread lives in
//! exactly one place at a time: the panel or a tab. Moving it hands over the
//! same `Entity<ConversationView>`, so a running generation keeps going.

use std::time::Duration;

use std::rc::Rc;

use acp_thread::{AcpThread, AcpThreadEvent};
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent, actions::SelectAll};
use gpui::{
    Action, AnyElement, App, AppContext as _, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, Global, IntoElement, ParentElement, Render, SharedString, Styled, Subscription,
    Task, TaskExt as _, WeakEntity, Window, actions, div,
};
use itertools::Itertools as _;
use project::{AgentId, Project};
use schemars::JsonSchema;
use serde::Deserialize;
use ui::{
    ActiveTheme as _, ButtonCommon as _, Clickable as _, Color, ContextMenu, ContextMenuEntry,
    FluentBuilder as _, Icon, IconButton, IconName, IconSize, InteractiveElement as _, Label,
    LabelCommon as _, Toggleable as _, Tooltip, h_flex,
};
use util::ResultExt as _;
use workspace::item::{Item, ItemEvent, SerializableItem, TabContentParams};
use workspace::notifications::NotificationId;
use workspace::{
    ItemId, SaveIntent, Workspace, WorkspaceId, ZzedNewItemMenuExtension, delete_unloaded_items,
};

use super::{AgentPanel, AgentPanelEvent, BaseView};
use crate::conversation_view::RootThreadUpdated;
use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};
use crate::{Agent, AgentInitialContent, AgentThreadSource, ConversationView};

actions!(
    agent,
    [
        /// Moves the agent panel's active thread into a center tab.
        OpenThreadInTab,
        /// Moves the focused agent thread tab back into the agent panel.
        MoveThreadToPanel,
        /// Renames the agent thread shown in this tab.
        RenameThreadTab,
        /// Switches the thread in this tab between kept (listed in the sidebar
        /// and history) and ephemeral (hidden, deleted when its tab closes).
        ToggleKeepThread,
        /// Copies a link to this thread; pasted into another chat, it brings
        /// in this thread's conversation.
        CopyThreadReference,
    ]
);

/// Starts a new agent thread in a center tab.
#[derive(Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewThreadInTab {
    /// The agent id, e.g. "zed-agent" or an external agent's id. Defaults to
    /// the agent selected in the agent panel.
    #[serde(default)]
    pub agent: Option<SharedString>,
}

/// How long a closed ephemeral thread can be brought back before it's deleted.
/// A little longer than the toast, so Undo can't race the deletion.
const DISCARD_DELAY: Duration = Duration::from_secs(6);

#[path = "zzed_continue_thread.rs"]
pub mod zzed_continue_thread;
pub use zzed_continue_thread::{ContinueInNewThread, ContinueSource, extend_menu_with_continue};

/// The agent panel menu's "Open Thread in Tab" and continue entries, offered
/// for an empty draft too.
pub(crate) fn extend_panel_menu(
    menu: ContextMenu,
    conversation_view: Option<&Entity<ConversationView>>,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> ContextMenu {
    let Some(conversation_view) = conversation_view else {
        return menu;
    };
    let menu = menu.action("Open Thread in Tab", Box::new(OpenThreadInTab));
    let source = ContinueSource::from_open_thread(conversation_view, cx);
    extend_menu_with_continue(menu, workspace, source).separator()
}

#[path = "zzed_explain.rs"]
pub(crate) mod zzed_explain;
#[path = "zzed_thread_target.rs"]
mod zzed_thread_target;

#[path = "zzed_coordination.rs"]
mod zzed_coordination;
#[cfg(test)]
pub(crate) use zzed_thread_target::agent_threads;
pub(crate) use zzed_thread_target::ask_agent;
pub(crate) use zzed_thread_target::{current_thread_title, route_selection_to_last_focused_tab};

const PANEL_WAIT_INTERVAL: Duration = Duration::from_millis(100);
const PANEL_WAIT_ATTEMPTS: usize = 300;

pub(super) fn init(cx: &mut App) {
    zzed_coordination::init(cx);
    cx.set_global(ZzedThreadTabRegistry::default());
    cx.set_global(LastFocusedThread::default());
    let ephemeral_ids = persistence::ZzedThreadTabDb::global(cx)
        .ephemeral_thread_ids()
        .log_err()
        .unwrap_or_default();
    cx.set_global(ZzedEphemeralThreads {
        ids: ephemeral_ids.into_iter().collect(),
        pending_discards: HashMap::default(),
    });
    workspace::register_serializable_item::<ZzedThreadTab>(cx);
    cx.set_global(ZzedNewItemMenuExtension(Rc::new(extend_new_item_menu)));
    cx.set_global(editor::ZzedCurrentThreadTitle(Rc::new(
        current_thread_title,
    )));
    cx.set_global(git_ui::zzed_review_view::ZzedAgentThreads(Rc::new(
        zzed_thread_target::agent_threads,
    )));
    cx.observe_new(
        |workspace: &mut Workspace, _window, _cx: &mut Context<Workspace>| {
            workspace
                .register_action(|workspace, _: &OpenThreadInTab, window, cx| {
                    open_active_panel_thread_in_tab(workspace, window, cx);
                })
                .register_action(|workspace, _: &MoveThreadToPanel, window, cx| {
                    move_active_tab_to_panel(workspace, window, cx);
                })
                .register_action(zzed_thread_target::toggle_picker)
                .register_action(zzed_thread_target::ask_agent)
                .register_action(zzed_explain::explain_code)
                .register_action(zzed_continue_thread::continue_panel_thread)
                .register_action(|workspace, action: &NewThreadInTab, window, cx| {
                    new_thread_in_tab(workspace, action.agent.clone(), window, cx);
                });
        },
    )
    .detach();
}

/// Adds one "new thread in a tab" entry per agent to the tab bar's "+" menu,
/// listing agents the way the agent panel's new-thread menu does.
fn extend_new_item_menu(
    menu: ContextMenu,
    workspace: &WeakEntity<Workspace>,
    _window: &mut Window,
    cx: &mut App,
) -> ContextMenu {
    let Some(workspace) = workspace.upgrade() else {
        return menu;
    };
    let workspace = workspace.read(cx);
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return menu;
    };
    if workspace.project().read(cx).is_via_collab() {
        return menu;
    }
    let selected_agent = panel.read(cx).selected_agent(cx);
    let agents = installed_agents(workspace.project(), cx);

    let mut menu = menu.separator().header("New Agent Thread in Tab");

    for (agent, label, icon_path) in agents {
        // The selected agent's entry carries the argument-less action, so the
        // menu shows its keybinding.
        let action = if agent == selected_agent {
            NewThreadInTab::default()
        } else {
            NewThreadInTab {
                agent: Some(agent.id().0),
            }
        };
        menu = menu.item(new_thread_menu_entry(
            label,
            icon_path,
            Some(action.boxed_clone()),
        ));
    }
    menu
}

/// Zed Agent first, then the external agents by name: the list the agent
/// panel's new-thread menu shows. The icon is `None` for Zed Agent and
/// `Some(None)` for an external agent without an icon of its own.
fn installed_agents(
    project: &Entity<Project>,
    cx: &App,
) -> Vec<(Agent, SharedString, Option<Option<SharedString>>)> {
    let agent_server_store = project.read(cx).agent_server_store().read(cx);
    let registry_store = project::AgentRegistryStore::try_global(cx);
    let registry_store = registry_store.as_ref().map(|store| store.read(cx));
    let mut agents = vec![(Agent::NativeAgent, SharedString::from("Zed Agent"), None)];
    let external_agents = agent_server_store
        .external_agents()
        .map(|agent_id| {
            let display_name = agent_server_store
                .agent_display_name(agent_id)
                .or_else(|| {
                    registry_store
                        .and_then(|store| store.agent(agent_id))
                        .map(|agent| agent.name().clone())
                })
                .unwrap_or_else(|| agent_id.0.clone());
            let icon_path = agent_server_store.agent_icon(agent_id).or_else(|| {
                registry_store
                    .and_then(|store| store.agent(agent_id))
                    .and_then(|agent| agent.icon_path().cloned())
            });
            (agent_id.clone(), display_name, icon_path)
        })
        .sorted_unstable_by_key(|(_, display_name, _)| display_name.to_lowercase())
        .collect::<Vec<_>>();
    agents.extend(
        external_agents
            .into_iter()
            .map(|(agent_id, display_name, icon_path)| {
                (Agent::from(agent_id), display_name, Some(icon_path))
            }),
    );
    agents
}

/// Whether this device can run `agent` in `project`.
pub(crate) fn is_agent_installed(agent: &Agent, project: &Entity<Project>, cx: &App) -> bool {
    installed_agents(project, cx)
        .iter()
        .any(|(installed, _, _)| installed == agent)
}

/// `icon_path` is `None` for Zed Agent and `Some(None)` for an external agent
/// without an icon of its own.
fn new_thread_menu_entry(
    label: SharedString,
    icon_path: Option<Option<SharedString>>,
    action: Option<Box<dyn Action>>,
) -> ContextMenuEntry {
    let mut entry = ContextMenuEntry::new(label).icon_color(Color::Muted);
    if let Some(action) = action {
        entry = entry
            .action(action.boxed_clone())
            .handler(move |window, cx| window.dispatch_action(action.boxed_clone(), cx));
    }
    match icon_path {
        None => entry.icon(IconName::ZedAgent),
        Some(Some(icon_path)) => entry.custom_icon_svg(icon_path),
        Some(None) => entry.icon(IconName::Sparkle),
    }
}

fn new_thread_in_tab(
    workspace: &mut Workspace,
    agent: Option<SharedString>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let agent = agent.map(|agent_id| Agent::from(AgentId::new(agent_id)));
    let Some(conversation_view) = panel.update(cx, |panel, cx| {
        panel.zzed_new_conversation_view(agent, window, cx)
    }) else {
        return;
    };
    add_tab(workspace, conversation_view, window, cx);
}

/// Threads that live only in a tab: hidden from the sidebar and history, and
/// deleted when the tab closes. The flag is stored in a Zzed table rather than
/// in upstream's thread metadata.
struct ZzedEphemeralThreads {
    ids: HashSet<ThreadId>,
    /// Closed ephemeral threads still inside their Undo window.
    pending_discards: HashMap<ThreadId, PendingDiscard>,
}

struct PendingDiscard {
    conversation_view: Entity<ConversationView>,
    _delete_task: Task<()>,
}

impl Global for ZzedEphemeralThreads {}

pub fn is_ephemeral(thread_id: ThreadId, cx: &App) -> bool {
    cx.try_global::<ZzedEphemeralThreads>()
        .is_some_and(|threads| threads.ids.contains(&thread_id))
}

fn set_ephemeral(thread_id: ThreadId, ephemeral: bool, cx: &mut App) {
    let Some(threads) = cx.try_global::<ZzedEphemeralThreads>() else {
        return;
    };
    if threads.ids.contains(&thread_id) == ephemeral {
        return;
    }
    let threads = cx.global_mut::<ZzedEphemeralThreads>();
    if ephemeral {
        threads.ids.insert(thread_id);
    } else {
        threads.ids.remove(&thread_id);
    }
    let db = persistence::ZzedThreadTabDb::global(cx);
    cx.background_spawn(async move {
        if ephemeral {
            db.mark_thread_ephemeral(thread_id).await
        } else {
            db.unmark_thread_ephemeral(thread_id).await
        }
    })
    .detach_and_log_err(cx);
    // The sidebar and history rebuild when the metadata store notifies.
    if let Some(store) = ThreadMetadataStore::try_global(cx) {
        store.update(cx, |_, cx| cx.notify());
    }
}

/// Called when an ephemeral thread's tab is closed: keeps the thread alive for
/// a few seconds behind an Undo toast, then deletes it.
fn schedule_discard(
    workspace: Entity<Workspace>,
    thread_id: ThreadId,
    conversation_view: Entity<ConversationView>,
    cx: &mut App,
) {
    struct EphemeralThreadDiscarded;

    let delete_task = cx.spawn(async move |cx| {
        cx.background_executor().timer(DISCARD_DELAY).await;
        cx.update(|cx| discard_thread(thread_id, cx));
    });
    cx.global_mut::<ZzedEphemeralThreads>()
        .pending_discards
        .insert(
            thread_id,
            PendingDiscard {
                conversation_view,
                _delete_task: delete_task,
            },
        );

    let weak_workspace = workspace.downgrade();
    let toast = workspace::Toast::new(
        NotificationId::composite::<EphemeralThreadDiscarded>(thread_id.to_key_string()),
        "Ephemeral thread discarded",
    )
    .on_click("Undo", move |window, cx| {
        let Some(pending) = cx
            .global_mut::<ZzedEphemeralThreads>()
            .pending_discards
            .remove(&thread_id)
        else {
            return;
        };
        weak_workspace
            .update(cx, |workspace, cx| {
                add_tab(workspace, pending.conversation_view, window, cx);
            })
            .ok();
    })
    .autohide();
    workspace.update(cx, |workspace, cx| workspace.show_toast(toast, cx));
}

/// Deletes a closed ephemeral thread: the agent's own session where the agent
/// supports deleting sessions (Zed Agent does), and Zzed's metadata row.
fn discard_thread(thread_id: ThreadId, cx: &mut App) {
    let Some(pending) = cx
        .global_mut::<ZzedEphemeralThreads>()
        .pending_discards
        .remove(&thread_id)
    else {
        return;
    };
    if let Some(thread) = pending.conversation_view.read(cx).root_thread(cx) {
        let (session_id, connection) = {
            let thread = thread.read(cx);
            (thread.session_id().clone(), thread.connection().clone())
        };
        if let Some(session_list) = connection
            .session_list(cx)
            .filter(|session_list| session_list.supports_delete())
        {
            session_list
                .delete_session(&session_id, cx)
                .detach_and_log_err(cx);
        }
    }
    if let Some(store) = ThreadMetadataStore::try_global(cx) {
        store.update(cx, |store, cx| store.delete(thread_id, cx));
    }
    set_ephemeral(thread_id, false, cx);
}

/// Where each tabbed thread is shown, keyed by thread id. Kept as a global so
/// callers deep inside other entity updates (thread mentions, the sidebar)
/// can ask without reading the workspace, which may be mid-update.
#[derive(Default)]
struct ZzedThreadTabRegistry {
    tabs: HashMap<ThreadId, RegisteredTab>,
}

struct RegisteredTab {
    workspace: WeakEntity<Workspace>,
    tab: WeakEntity<ZzedThreadTab>,
}

impl Global for ZzedThreadTabRegistry {}

/// Whether `thread_id` is open as a tab, for the sidebar's marker.
pub fn is_open_in_tab(thread_id: ThreadId, cx: &App) -> bool {
    cx.try_global::<ZzedThreadTabRegistry>()
        .and_then(|registry| registry.tabs.get(&thread_id))
        .is_some_and(|registered| registered.tab.upgrade().is_some())
}

/// The conversations open as tabs of `workspace`. The agent panel no longer
/// lists them, so the sidebar asks here to see which of them are working.
pub fn conversation_views_in_tabs(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Vec<Entity<ConversationView>> {
    let Some(registry) = cx.try_global::<ZzedThreadTabRegistry>() else {
        return Vec::new();
    };
    let workspace = workspace.downgrade();
    registry
        .tabs
        .values()
        .filter(|registered| registered.workspace == workspace)
        .filter_map(|registered| registered.tab.upgrade())
        .map(|tab| tab.read(cx).conversation_view.clone())
        .collect()
}

/// The sidebar rebuilds when the metadata store notifies. Deferred because
/// tabs open and close while other entities are being updated.
fn notify_tabs_changed(cx: &mut App) {
    cx.defer(|cx| {
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            store.update(cx, |_, cx| cx.notify());
        }
    });
}

/// If `thread_id` is open in a tab of `workspace`, activates that tab and
/// returns true. Activation is deferred because callers may be inside an
/// update of the workspace or the thread itself.
pub fn activate_thread_tab(
    workspace: &WeakEntity<Workspace>,
    thread_id: ThreadId,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some(registered) = cx
        .try_global::<ZzedThreadTabRegistry>()
        .and_then(|registry| registry.tabs.get(&thread_id))
    else {
        return false;
    };
    if registered.workspace != *workspace {
        return false;
    }
    let (Some(tab), Some(workspace)) = (registered.tab.upgrade(), workspace.upgrade()) else {
        return false;
    };
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.activate_item(&tab, true, focus, window, cx);
        });
    });
    true
}

/// The sidebar thread menu's Zzed entries: Copy Thread Reference, then Continue in New Chat
/// and Open in Tab when the thread's workspace is open.
pub fn extend_sidebar_thread_menu(
    mut menu: ContextMenu,
    thread_workspace: Option<&Entity<Workspace>>,
    thread_id: ThreadId,
    session_id: agent_client_protocol::v2::schema::SessionId,
    title: SharedString,
    agent_id: AgentId,
) -> ContextMenu {
    menu = menu.entry("Copy Thread Reference", None, {
        let session_id = session_id.clone();
        let title = title.clone();
        move |_window, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                crate::zzed_thread_reference::thread_reference_markdown(
                    session_id.clone(),
                    title.clone(),
                ),
            ));
        }
    });
    let Some(thread_workspace) = thread_workspace.cloned() else {
        return menu;
    };
    menu = extend_menu_with_continue(
        menu,
        &thread_workspace.downgrade(),
        Some(ContinueSource::from_history(session_id, title, agent_id)),
    );
    menu.entry("Open in Tab", None, move |window, cx| {
        open_thread_in_tab(&thread_workspace, thread_id, window, cx);
    })
}

/// Opens a thread from history (the sidebar's "Open in Tab") as a center tab,
/// taking it from the agent panel when the panel holds it.
pub fn open_thread_in_tab(
    workspace: &Entity<Workspace>,
    thread_id: ThreadId,
    window: &mut Window,
    cx: &mut App,
) {
    if activate_thread_tab(&workspace.downgrade(), thread_id, true, window, cx) {
        return;
    }
    workspace.update(cx, |workspace, cx| {
        let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
            return;
        };
        let conversation_view = panel.update(cx, |panel, cx| {
            panel.zzed_take_or_load_conversation_view(thread_id, None, window, cx)
        });
        add_tab(workspace, conversation_view, window, cx);
    });
}

pub(super) fn open_active_panel_thread_in_tab(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let Some(conversation_view) = panel.update(cx, |panel, cx| {
        panel.zzed_take_active_conversation_view(window, cx)
    }) else {
        return;
    };
    add_tab(workspace, conversation_view, window, cx);
}

fn add_tab(
    workspace: &mut Workspace,
    conversation_view: Entity<ConversationView>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = workspace.weak_handle();
    let tab = cx.new(|cx| ZzedThreadTab::new(conversation_view, workspace_handle, cx));
    tab.update(cx, |tab, cx| tab.watch_focus(window, cx));
    if !workspace.add_item_to_center(Box::new(tab.clone()), window, cx) {
        workspace.add_item_to_active_pane(Box::new(tab), None, true, window, cx);
    }
}

fn move_active_tab_to_panel(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(tab) = workspace.active_item_as::<ZzedThreadTab>(cx) else {
        return;
    };
    move_tab_to_panel(workspace, tab, window, cx);
}

fn move_tab_to_panel(
    workspace: &mut Workspace,
    tab: Entity<ZzedThreadTab>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let Some(pane) = workspace.pane_for(&tab) else {
        return;
    };
    let (thread_id, conversation_view) = {
        let tab = tab.read(cx);
        (tab.thread_id, tab.conversation_view.clone())
    };
    unregister_tab(thread_id, tab.entity_id(), cx);
    // The panel has no discard-on-close, so a thread moved there is kept.
    set_ephemeral(thread_id, false, cx);

    let close_task = pane.update(cx, |pane, cx| {
        pane.close_item_by_id(tab.entity_id(), SaveIntent::Skip, window, cx)
    });
    // Hand the thread to the panel only once the tab is gone, so the same view
    // is never laid out in two places in one frame.
    cx.spawn_in(window, async move |workspace, cx| {
        close_task.await?;
        panel.update_in(cx, |panel, window, cx| {
            panel.zzed_show_conversation_view(conversation_view, window, cx);
        })?;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        })?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn unregister_tab(thread_id: ThreadId, tab_id: EntityId, cx: &mut App) {
    let registry = cx.default_global::<ZzedThreadTabRegistry>();
    if registry
        .tabs
        .get(&thread_id)
        .is_some_and(|registered| registered.tab.entity_id() == tab_id)
    {
        registry.tabs.remove(&thread_id);
        notify_tabs_changed(cx);
    }
}

pub struct ZzedThreadTab {
    thread_id: ThreadId,
    conversation_view: Entity<ConversationView>,
    workspace: WeakEntity<Workspace>,
    title: SharedString,
    root_thread: Option<Entity<AcpThread>>,
    self_handle: WeakEntity<Self>,
    rename_editor: Option<Entity<Editor>>,
    _rename_editor_subscription: Option<Subscription>,
    _root_thread_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl ZzedThreadTab {
    fn new(
        conversation_view: Entity<ConversationView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let thread_id = conversation_view.read(cx).thread_id;
        let title = conversation_view.read(cx).title(cx);
        let tab = cx.weak_entity();
        cx.default_global::<ZzedThreadTabRegistry>().tabs.insert(
            thread_id,
            RegisteredTab {
                workspace: workspace.clone(),
                tab,
            },
        );
        notify_tabs_changed(cx);
        let mut subscriptions = vec![
            cx.observe(&conversation_view, |this, _, cx| this.refresh(cx)),
            cx.subscribe(&conversation_view, |this, _, _: &RootThreadUpdated, cx| {
                this.refresh(cx)
            }),
        ];
        // A rename is stored as the thread's title override, which agents
        // that can't rename sessions (Claude Code, Droid) never echo back.
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            subscriptions.push(cx.observe(&store, |this, _, cx| this.refresh(cx)));
        }
        let mut this = Self {
            thread_id,
            conversation_view,
            workspace,
            title,
            root_thread: None,
            self_handle: cx.weak_entity(),
            rename_editor: None,
            _rename_editor_subscription: None,
            _root_thread_subscription: None,
            _subscriptions: subscriptions,
        };
        this.refresh(cx);
        this
    }

    /// Re-reads the title and follows the root thread, which is replaced once
    /// the agent connection finishes loading.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let root_thread = self.conversation_view.read(cx).root_thread(cx);
        let root_thread_changed = root_thread.as_ref().map(Entity::entity_id)
            != self.root_thread.as_ref().map(Entity::entity_id);
        if root_thread_changed {
            self._root_thread_subscription = root_thread.as_ref().map(|thread| {
                cx.subscribe(thread, |this, _, event: &AcpThreadEvent, cx| {
                    if matches!(event, AcpThreadEvent::TitleUpdated) {
                        this.refresh(cx);
                    }
                    // The sidebar's worktree list shows which worktrees have
                    // a thread working or waiting, tabs included.
                    if matches!(
                        event,
                        AcpThreadEvent::StatusChanged
                            | AcpThreadEvent::Stopped { .. }
                            | AcpThreadEvent::Error
                            | AcpThreadEvent::ToolAuthorizationRequested(_)
                            | AcpThreadEvent::ToolAuthorizationReceived(_)
                            | AcpThreadEvent::ElicitationRequested(_)
                            | AcpThreadEvent::ElicitationResponded(_)
                    ) {
                        notify_tabs_changed(cx);
                    }
                })
            });
            self.root_thread = root_thread;
        }

        let title_override = ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry(self.thread_id)
                .and_then(|metadata| metadata.title_override.clone())
        });
        let title = title_override.unwrap_or_else(|| self.conversation_view.read(cx).title(cx));
        let title = plain_tab_title(&title);
        if title != self.title {
            self.title = title;
            cx.emit(ItemEvent::UpdateTab);
        }
    }
}

/// About 25 characters, close to a typical file tab; the full title is in
/// the tab's tooltip.
const MAX_TAB_TITLE_WIDTH: gpui::Pixels = gpui::px(200.);

/// Agents often title threads with their first line of Markdown, such as
/// "# Deep review: **Bookie** card". Tabs show it without the markup.
fn plain_tab_title(title: &SharedString) -> SharedString {
    let without_heading = title.trim_start().trim_start_matches('#').trim_start();
    let mut plain = String::with_capacity(without_heading.len());
    let characters: Vec<char> = without_heading.chars().collect();
    for (index, character) in characters.iter().enumerate() {
        let previous = index.checked_sub(1).and_then(|index| characters.get(index));
        let next = characters.get(index + 1);
        let is_markup = match character {
            '*' | '`' => true,
            // Underscores inside words (snake_case) are kept; only those
            // that open or close an emphasized span are dropped.
            '_' => {
                let is_word = |character: Option<&char>| {
                    character.is_some_and(|character| character.is_alphanumeric())
                };
                !(is_word(previous) && is_word(next))
            }
            _ => false,
        };
        if !is_markup {
            plain.push(*character);
        }
    }
    let plain = plain.trim();
    if plain.is_empty() || plain == title.as_ref() {
        title.clone()
    } else {
        plain.to_string().into()
    }
}

impl ZzedThreadTab {
    /// Same inline editor as renaming a terminal tab.
    fn start_renaming(&mut self, _: &RenameThreadTab, window: &mut Window, cx: &mut Context<Self>) {
        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        let rename_editor_subscription = cx.subscribe_in(&rename_editor, window, {
            let rename_editor = rename_editor.clone();
            move |_this, _, event, window, cx| {
                if let EditorEvent::Blurred = event {
                    // Defer to let focus settle (avoids canceling during double-click).
                    let rename_editor = rename_editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let still_current = this
                            .rename_editor
                            .as_ref()
                            .is_some_and(|current| current == &rename_editor);
                        if still_current && !rename_editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(false, window, cx);
                        }
                    });
                }
            }
        });
        let current_title = self.title.clone();
        rename_editor.update(cx, |editor, cx| {
            editor.set_text(current_title, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        self.rename_editor = Some(rename_editor);
        self._rename_editor_subscription = Some(rename_editor_subscription);
        cx.notify();
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self._rename_editor_subscription = None;
        let new_title = editor.read(cx).text(cx).trim().to_string();
        if save && !new_title.is_empty() && new_title != self.title.as_ref() {
            let new_title = SharedString::from(new_title);
            // The thread view's rename updates the panel header, the stored
            // title override and, where the agent supports it, the session.
            match self.conversation_view.read(cx).root_thread_view() {
                Some(thread_view) => thread_view.update(cx, |thread_view, cx| {
                    thread_view.rename(new_title, window, cx);
                }),
                None => {
                    if let Some(store) = ThreadMetadataStore::try_global(cx) {
                        let thread_id = self.thread_id;
                        store.update(cx, |store, cx| {
                            store.set_title_override(thread_id, new_title, cx);
                        });
                    }
                }
            }
            self.refresh(cx);
        }
        cx.notify();
        self.conversation_view.focus_handle(cx).focus(window, cx);
    }
}

impl ZzedThreadTab {
    /// Handles "Move to Agent Panel" for this tab, which needn't be the active
    /// one when it comes from the tab's right-click menu. Deferred because
    /// closing the tab reads it, and it's mid-update here.
    /// Takes the workspace rather than reading it from `tab`: the menu action
    /// arrives while the tab is being updated, and reading it then panics.
    fn move_to_panel(
        workspace: WeakEntity<Workspace>,
        tab: Entity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    move_tab_to_panel(workspace, tab, window, cx)
                })
                .ok();
        });
    }
}

impl ZzedThreadTab {
    fn toggle_keep(&mut self, _: &ToggleKeepThread, _window: &mut Window, cx: &mut Context<Self>) {
        let ephemeral = is_ephemeral(self.thread_id, cx);
        set_ephemeral(self.thread_id, !ephemeral, cx);
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }
}

impl ZzedThreadTab {
    /// Records this tab as the last-focused thread, the default target of
    /// "Add Selection to Thread".
    fn watch_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = self.conversation_view.focus_handle(cx);
        self._subscriptions
            .push(cx.on_focus_in(&focus_handle, window, |_this, _window, cx| {
                let tab = cx.weak_entity();
                cx.set_global(LastFocusedThread(Some(FocusedThread::Tab(tab))));
            }));
    }
}

/// The agent thread the user worked in last: a thread tab or the agent
/// panel's thread.
#[derive(Default)]
struct LastFocusedThread(Option<FocusedThread>);

enum FocusedThread {
    Panel,
    Tab(WeakEntity<ZzedThreadTab>),
}

impl Global for LastFocusedThread {}

pub(crate) fn note_panel_thread_focused(cx: &mut App) {
    cx.set_global(LastFocusedThread(Some(FocusedThread::Panel)));
}

/// The agent's icon, from the same sources as the agent panel's new-thread
/// menu: the installed agent server first, then the ACP registry. Takes the
/// project rather than the workspace, because callers may be running inside a
/// workspace update, where reading the workspace panics.
fn agent_icon(
    conversation_view: &Entity<ConversationView>,
    project: &Entity<Project>,
    cx: &App,
) -> Icon {
    let agent_id = match conversation_view.read(cx).agent_key() {
        Agent::Custom { id } => id.clone(),
        _ => return Icon::new(IconName::ZedAgent),
    };
    let icon_path = project
        .read(cx)
        .agent_server_store()
        .read(cx)
        .agent_icon(&agent_id)
        .or_else(|| {
            project::AgentRegistryStore::try_global(cx)?
                .read(cx)
                .agent(&agent_id)?
                .icon_path()
                .cloned()
        });
    match icon_path {
        Some(icon_path) => Icon::from_external_svg(icon_path),
        None => Icon::new(IconName::Sparkle),
    }
}

impl ZzedThreadTab {
    fn copy_thread_reference(
        &mut self,
        _: &CopyThreadReference,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root_thread) = &self.root_thread else {
            return;
        };
        let session_id = root_thread.read(cx).session_id().clone();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            crate::zzed_thread_reference::thread_reference_markdown(session_id, self.title.clone()),
        ));
    }
}

impl EventEmitter<ItemEvent> for ZzedThreadTab {}

impl Focusable for ZzedThreadTab {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.conversation_view.focus_handle(cx)
    }
}

impl Render for ZzedThreadTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("ZzedThreadTab")
            .on_action(cx.listener(Self::start_renaming))
            .on_action(cx.listener(Self::toggle_keep))
            .on_action(cx.listener(Self::copy_thread_reference))
            .on_action(cx.listener(Self::continue_in_new_thread))
            .on_action(cx.listener(|this, _: &MoveThreadToPanel, window, cx| {
                Self::move_to_panel(this.workspace.clone(), cx.entity(), window, cx)
            }))
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.conversation_view.clone())
    }
}

impl Item for ZzedThreadTab {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let self_handle = self.self_handle.clone();
        let workspace = self.workspace.clone();
        let ephemeral = is_ephemeral(self.thread_id, cx);
        div()
            .relative()
            // An inactive tab's content isn't rendered, so the tab itself
            // handles the rename action dispatched from its context menu.
            .when(!params.selected, |this| {
                this.track_focus(&self.conversation_view.focus_handle(cx))
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &RenameThreadTab, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.start_renaming(action, window, cx))
                        .ok();
                }
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &ToggleKeepThread, window, cx| {
                    self_handle
                        .update(cx, |this, cx| this.toggle_keep(action, window, cx))
                        .ok();
                }
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &ContinueInNewThread, window, cx| {
                    self_handle
                        .update(cx, |this, cx| {
                            this.continue_in_new_thread(action, window, cx)
                        })
                        .ok();
                }
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |action: &CopyThreadReference, window, cx| {
                    self_handle
                        .update(cx, |this, cx| {
                            this.copy_thread_reference(action, window, cx)
                        })
                        .ok();
                }
            })
            .on_action({
                let self_handle = self_handle.clone();
                move |_: &MoveThreadToPanel, window, cx| {
                    if let Some(tab) = self_handle.upgrade() {
                        Self::move_to_panel(workspace.clone(), tab, window, cx);
                    }
                }
            })
            .child(
                h_flex()
                    .gap_1()
                    // Kept is the normal state, so only the selected tab offers
                    // the switch; an ephemeral tab always shows its marker.
                    .when(ephemeral || params.selected, |this| {
                        this.child(
                            IconButton::new("zzed-keep-thread", IconName::CountdownTimer)
                                .icon_size(IconSize::XSmall)
                                .icon_color(Color::Muted)
                                .toggle_state(ephemeral)
                                .selected_icon_color(Color::Warning)
                                .tooltip(Tooltip::text(if ephemeral {
                                    "Ephemeral: deleted when this tab closes. Click to keep it."
                                } else {
                                    "Make ephemeral: delete this chat when its tab closes."
                                }))
                                .on_click(move |event, window, cx| {
                                    // The button appears under the pointer when a
                                    // double-click selects a tab; its second click
                                    // must not mark the chat for deletion.
                                    if event.click_count() > 1 {
                                        return;
                                    }
                                    self_handle
                                        .update(cx, |this, cx| {
                                            this.toggle_keep(&ToggleKeepThread, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    })
                    .max_w(MAX_TAB_TITLE_WIDTH)
                    .child(
                        Label::new(self.title.clone())
                            .single_line()
                            .truncate()
                            .color(params.text_color())
                            .when(ephemeral, |label| label.italic())
                            .when(self.rename_editor.is_some(), |label| label.alpha(0.)),
                    ),
            )
            .when_some(self.rename_editor.clone(), |this, editor| {
                let confirm_handle = self.self_handle.clone();
                let cancel_handle = self.self_handle.clone();
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .child(editor)
                        .on_action(move |_: &menu::Confirm, window, cx| {
                            confirm_handle
                                .update(cx, |this, cx| this.finish_renaming(true, window, cx))
                                .ok();
                        })
                        .on_action(move |_: &menu::Cancel, window, cx| {
                            cancel_handle
                                .update(cx, |this, cx| this.finish_renaming(false, window, cx))
                                .ok();
                        }),
                )
            })
            .into_any_element()
    }

    // The pane opens the rename editor on double-click when this entry exists.
    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn Action>)> {
        let keep_label = if is_ephemeral(self.thread_id, cx) {
            "Keep Thread"
        } else {
            "Make Ephemeral"
        };
        vec![
            ("Rename".into(), Box::new(RenameThreadTab)),
            (keep_label.into(), Box::new(ToggleKeepThread)),
            (
                "Copy Thread Reference".into(),
                Box::new(CopyThreadReference),
            ),
            (
                "Continue in New Chat…".into(),
                Box::new(ContinueInNewThread::default()),
            ),
            ("Move to Agent Panel".into(), Box::new(MoveThreadToPanel)),
        ]
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.title.clone())
    }

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        let workspace = self.workspace.upgrade()?;
        let project = workspace.read(cx).project();
        Some(agent_icon(&self.conversation_view, project, cx))
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn on_removed(&self, cx: &mut Context<Self>) {
        // Dragging a tab to another pane also removes it, so wait a tick and
        // only treat it as closed if no pane holds it any more. A closed tab
        // parks its thread in the panel's background threads, so a running
        // generation is not cancelled by closing the tab.
        let thread_id = self.thread_id;
        let conversation_view = self.conversation_view.clone();
        let workspace = self.workspace.clone();
        cx.spawn(async move |this, cx| {
            cx.update(|cx| {
                let Some(workspace) = workspace.upgrade() else {
                    return;
                };
                let tab = this.upgrade();
                if tab
                    .as_ref()
                    .is_some_and(|tab| workspace.read(cx).pane_for(tab).is_some())
                {
                    return;
                }
                if let Some(tab) = tab {
                    unregister_tab(thread_id, tab.entity_id(), cx);
                } else {
                    let registry = cx.default_global::<ZzedThreadTabRegistry>();
                    if registry
                        .tabs
                        .get(&thread_id)
                        .is_some_and(|registered| registered.tab.upgrade().is_none())
                    {
                        registry.tabs.remove(&thread_id);
                        notify_tabs_changed(cx);
                    }
                }
                if is_ephemeral(thread_id, cx) {
                    schedule_discard(workspace, thread_id, conversation_view, cx);
                } else if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.zzed_adopt_closed_tab_thread(conversation_view, cx)
                    });
                }
            });
        })
        .detach();
    }
}

impl SerializableItem for ZzedThreadTab {
    fn serialized_item_kind() -> &'static str {
        "ZzedThreadTab"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = persistence::ZzedThreadTabDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "zzed_thread_tabs", &db, cx)
    }

    fn deserialize(
        _project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = persistence::ZzedThreadTabDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (thread_id, saved_agent_id) = db
                .get_thread_tab(item_id, workspace_id)?
                .context("no saved agent thread tab")?;
            let saved_agent = saved_agent_id.map(|agent_id| Agent::from(AgentId::new(agent_id)));

            if let Some(reload_task) = cx.update(|_window, cx| {
                ThreadMetadataStore::try_global(cx).map(|store| store.read(cx).reload_task())
            })? {
                reload_task.await;
            }

            // Items are restored while the workspace is still loading its
            // panels, so the agent panel may not exist yet.
            let mut panel = None;
            for _ in 0..PANEL_WAIT_ATTEMPTS {
                panel =
                    workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))?;
                if panel.is_some() {
                    break;
                }
                cx.background_executor().timer(PANEL_WAIT_INTERVAL).await;
            }
            let panel = panel.context("agent panel did not load")?;

            cx.update(|window, cx| {
                let conversation_view = panel.update(cx, |panel, cx| {
                    panel.zzed_take_or_load_conversation_view(thread_id, saved_agent, window, cx)
                });
                let tab = cx.new(|cx| ZzedThreadTab::new(conversation_view, workspace, cx));
                tab.update(cx, |tab, cx| tab.watch_focus(window, cx));
                tab
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let thread_id = self.thread_id;
        let agent_id = self
            .conversation_view
            .read(cx)
            .agent_key()
            .id()
            .0
            .to_string();
        let db = persistence::ZzedThreadTabDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_thread_tab(item_id, workspace_id, thread_id, agent_id)
                .await
        }))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        false
    }
}

impl AgentPanel {
    /// Detaches the active thread from the panel so a tab can own it, and
    /// shows a fresh draft in its place.
    fn zzed_take_active_conversation_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ConversationView>> {
        let BaseView::AgentThread { conversation_view } = &self.base_view else {
            return None;
        };
        let conversation_view = conversation_view.clone();
        if self
            .draft_thread
            .as_ref()
            .is_some_and(|draft| draft.entity_id() == conversation_view.entity_id())
        {
            self.draft_thread = None;
            self._draft_editor_observation = None;
        }
        // Not routed through set_base_view, which would park the thread in
        // retained_threads and leave the panel holding it too.
        self.base_view = BaseView::Uninitialized;
        self.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
        self.serialize(cx);
        cx.emit(AgentPanelEvent::ActiveViewChanged);
        cx.notify();
        Some(conversation_view)
    }

    /// Returns the panel's in-memory view of `thread_id` (detaching it from
    /// the panel), or loads it from history the way the sidebar does. An empty
    /// draft has no history row, so it comes back as a fresh draft for
    /// `fallback_agent`.
    fn zzed_take_or_load_conversation_view(
        &mut self,
        thread_id: ThreadId,
        fallback_agent: Option<Agent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ConversationView> {
        if self.active_thread_id(cx) == Some(thread_id)
            && let Some(conversation_view) = self.zzed_take_active_conversation_view(window, cx)
        {
            return conversation_view;
        }
        if let Some(conversation_view) = self.remove_retained_thread(&thread_id) {
            return conversation_view;
        }

        let metadata = ThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).entry(thread_id).cloned());
        let agent = metadata
            .as_ref()
            .map(|metadata| Agent::from(metadata.agent_id.clone()))
            .or(fallback_agent)
            .unwrap_or_else(|| self.selected_agent.clone());
        let work_dirs = metadata
            .as_ref()
            .map(|metadata| metadata.folder_paths().clone());
        let title = metadata
            .as_ref()
            .and_then(|metadata| metadata.title.clone());
        let is_draft = metadata
            .as_ref()
            .is_some_and(|metadata| metadata.is_draft());
        let initial_content = is_draft
            .then(|| crate::draft_prompt_store::read(thread_id, cx))
            .flatten()
            .map(|blocks| AgentInitialContent::ContentBlock {
                blocks,
                auto_submit: false,
            });

        // Creating a thread makes its agent the panel's selected agent; a
        // tab should not change what the panel's "new thread" starts.
        let previously_selected_agent = self.selected_agent.clone();
        let thread = self.create_agent_thread_with_server(
            agent,
            None,
            Some(thread_id),
            work_dirs,
            title,
            initial_content,
            None,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
        self.set_selected_agent_and_persist(previously_selected_agent, cx);
        thread.conversation_view
    }

    /// A new, empty thread that no panel slot holds, for a tab to own.
    fn zzed_new_conversation_view(
        &mut self,
        agent: Option<Agent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ConversationView>> {
        if !self.has_open_project(cx) {
            return None;
        }
        self.zzed_new_conversation_view_with_content(agent, None, window, cx)
    }

    fn zzed_show_conversation_view(
        &mut self,
        conversation_view: Entity<ConversationView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = conversation_view.read(cx).thread_id;
        self.remove_retained_thread(&thread_id);
        self.set_base_view(
            BaseView::AgentThread { conversation_view },
            true,
            window,
            cx,
        );
        cx.notify();
    }

    fn zzed_adopt_closed_tab_thread(
        &mut self,
        conversation_view: Entity<ConversationView>,
        cx: &mut Context<Self>,
    ) {
        if self
            .active_conversation_view()
            .is_some_and(|active| active.entity_id() == conversation_view.entity_id())
        {
            return;
        }
        let thread_id = conversation_view.read(cx).thread_id;
        if self.retained_threads.contains_key(&thread_id) {
            return;
        }
        self.insert_retained_thread(thread_id, conversation_view, cx);
        self.cleanup_retained_threads(cx);
        cx.emit(AgentPanelEvent::EntryChanged);
    }
}

mod persistence {
    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    use crate::thread_metadata_store::ThreadId;

    pub struct ZzedThreadTabDb(ThreadSafeConnection);

    impl Domain for ZzedThreadTabDb {
        const NAME: &str = stringify!(ZzedThreadTabDb);

        const MIGRATIONS: &[&str] = &[
            sql!(
                CREATE TABLE zzed_thread_tabs (
                    workspace_id INTEGER,
                    item_id INTEGER,
                    thread_id BLOB NOT NULL,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
            ),
            sql!(ALTER TABLE zzed_thread_tabs ADD COLUMN agent_id TEXT;),
            sql!(
                CREATE TABLE zzed_ephemeral_threads (
                    thread_id BLOB NOT NULL PRIMARY KEY
                ) STRICT;
            ),
        ];
    }

    db::static_connection!(ZzedThreadTabDb, [WorkspaceDb]);

    impl ZzedThreadTabDb {
        query! {
            pub async fn save_thread_tab(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                thread_id: ThreadId,
                agent_id: String
            ) -> Result<()> {
                INSERT OR REPLACE INTO zzed_thread_tabs(item_id, workspace_id, thread_id, agent_id)
                VALUES (?, ?, ?, ?)
            }
        }

        query! {
            pub fn ephemeral_thread_ids() -> Result<Vec<ThreadId>> {
                SELECT thread_id FROM zzed_ephemeral_threads
            }
        }

        query! {
            pub async fn mark_thread_ephemeral(thread_id: ThreadId) -> Result<()> {
                INSERT OR IGNORE INTO zzed_ephemeral_threads(thread_id) VALUES (?)
            }
        }

        query! {
            pub async fn unmark_thread_ephemeral(thread_id: ThreadId) -> Result<()> {
                DELETE FROM zzed_ephemeral_threads WHERE thread_id = ?
            }
        }

        query! {
            pub fn get_thread_tab(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<(ThreadId, Option<String>)>> {
                SELECT thread_id, agent_id
                FROM zzed_thread_tabs
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod zzed_tab_title_tests {
    use super::plain_tab_title;

    #[test]
    fn strips_markdown_from_tab_titles() {
        let cases = [
            (
                "# Deep review: Bookie card-sized image derivatives (read-only)",
                "Deep review: Bookie card-sized image derivatives (read-only)",
            ),
            ("## **Fix** the `parser`", "Fix the parser"),
            ("_Refactor_ zzed_thread_tab", "Refactor zzed_thread_tab"),
            ("Tell me a joke", "Tell me a joke"),
            ("#", "#"),
        ];
        for (title, expected) in cases {
            assert_eq!(plain_tab_title(&title.into()).as_ref(), expected, "{title}");
        }
    }
}
