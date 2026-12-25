//! Zzed: where "Add Selection to Thread" sends the selection.
//!
//! Upstream always uses the agent panel's thread. Here the default target is
//! the last-focused thread, a center tab or the panel, and
//! `agent::AddSelectionToThreadPicker` lets the user pick any open thread.
//! The diff review bar's prompts (`git::ZzedAskAgent`) go to the same thread.

use std::sync::Arc;

use fuzzy::{StringMatch, StringMatchCandidate};
use git_ui::zzed_review_view::{ZzedAgentThread, ZzedAskAgent};
use gpui::{
    App, Context, DismissEvent, Entity, Focusable as _, SharedString, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};
use zed_actions::agent::AddSelectionToThreadPicker;

use super::{
    FocusedThread, LastFocusedThread, ZzedThreadTab, ZzedThreadTabRegistry, agent_icon,
    plain_tab_title,
};
use crate::agent_panel::AgentPanel;
use crate::completion_provider::{AgentContextSelection, AgentContextSource};
use crate::message_editor::MessageEditor;
use crate::thread_metadata_store::ThreadMetadataStore;
use crate::{ConversationView, DEFAULT_THREAD_TITLE};

/// Sends `selection` to the last-focused thread tab of `workspace`. Returns
/// the selection back when the panel should take it instead: the last-focused
/// thread was the panel's, or the tab is gone or in another workspace.
pub(crate) fn route_selection_to_last_focused_tab(
    workspace: &mut Workspace,
    panel: &Entity<AgentPanel>,
    source: AgentContextSource,
    selection: AgentContextSelection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<AgentContextSelection> {
    let Some(tab) = last_focused_tab(workspace, cx) else {
        return Some(selection);
    };
    panel.update(cx, |panel, _| panel.last_context_source = Some(source));
    send_to_tab(workspace, &tab, selection, window, cx);
    None
}

/// The title of the thread `AddSelectionToThread` would use, on one line and
/// without Markdown markup. `None` when no thread is open there, or it has no
/// title of its own yet.
pub(crate) fn current_thread_title(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Option<SharedString> {
    let workspace = workspace.read(cx);
    let conversation_view = current_conversation(workspace, cx)?;
    // Until the thread has loaded, its title is a status such as "Loading…".
    conversation_view.read(cx).active_thread()?;
    let title = plain_tab_title(&thread_title(&conversation_view, cx));
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty() && title != DEFAULT_THREAD_TITLE).then(|| title.into())
}

fn last_focused_tab(workspace: &Workspace, cx: &App) -> Option<Entity<ZzedThreadTab>> {
    let Some(FocusedThread::Tab(tab)) = cx
        .try_global::<LastFocusedThread>()
        .and_then(|last_focused| last_focused.0.as_ref())
    else {
        return None;
    };
    let tab = tab.upgrade()?;
    (tab.read(cx).workspace == workspace.weak_handle() && workspace.pane_for(&tab).is_some())
        .then_some(tab)
}

fn send_to_tab(
    workspace: &mut Workspace,
    tab: &Entity<ZzedThreadTab>,
    selection: AgentContextSelection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.activate_item(tab, true, true, window, cx);
    let conversation_view = tab.read(cx).conversation_view.clone();
    insert_selection(&conversation_view, selection, window, cx);
}

fn send_to_panel(
    workspace: &mut Workspace,
    panel: &Entity<AgentPanel>,
    selection: AgentContextSelection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !panel.focus_handle(cx).contains_focused(window, cx) {
        workspace.toggle_panel_focus::<AgentPanel>(window, cx);
    }
    let Some(conversation_view) = panel.read(cx).active_conversation_view().cloned() else {
        return;
    };
    insert_selection(&conversation_view, selection, window, cx);
}

/// Puts the prompt in the composer of the thread a selection would go to,
/// without sending it.
pub(crate) fn ask_agent(
    workspace: &mut Workspace,
    action: &ZzedAskAgent,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let prompt = action.prompt.clone();
    update_message_editor(
        workspace,
        action.thread.as_deref(),
        move |message_editor, window, cx| message_editor.insert_text(&prompt, window, cx),
        window,
        cx,
    );
}

/// Shows the chat `thread` names, or the last used one, then runs `update` on
/// its message box and focuses it.
pub(super) fn update_message_editor(
    workspace: &mut Workspace,
    thread: Option<&str>,
    update: impl FnOnce(&mut MessageEditor, &mut Window, &mut Context<MessageEditor>) + 'static,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let chosen = thread.and_then(|key| {
        open_threads(workspace, &panel, cx)
            .into_iter()
            .find(|entry| thread_key(&entry.target) == key)
    });
    let tab = match chosen.map(|entry| entry.target) {
        Some(ThreadTarget::Tab(tab)) => Some(tab),
        Some(ThreadTarget::Panel) => None,
        None => last_focused_tab(workspace, cx),
    };
    let conversation_view = match tab {
        Some(tab) => {
            workspace.activate_item(&tab, true, true, window, cx);
            tab.read(cx).conversation_view.clone()
        }
        None => {
            let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
                return;
            };
            if !panel.focus_handle(cx).contains_focused(window, cx) {
                workspace.toggle_panel_focus::<AgentPanel>(window, cx);
            }
            let Some(conversation_view) = panel.read(cx).active_conversation_view().cloned() else {
                show_no_thread_toast(workspace, cx);
                return;
            };
            conversation_view
        }
    };
    let workspace = workspace.weak_handle();
    conversation_view.update(cx, |_, cx| {
        cx.defer_in(window, move |conversation_view, window, cx| {
            let Some(thread) = conversation_view.active_thread().cloned() else {
                workspace
                    .update(cx, |workspace, cx| show_no_thread_toast(workspace, cx))
                    .log_err();
                return;
            };
            let message_editor = thread.read(cx).message_editor.clone();
            message_editor.update(cx, |message_editor, cx| update(message_editor, window, cx));
            window.focus(&message_editor.focus_handle(cx), cx);
        });
    });
}

fn show_no_thread_toast(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    struct NoThreadReady;
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<NoThreadReady>(),
            "No agent chat is ready yet. Open one, or wait for it to load, and try again.",
        )
        .autohide(),
        cx,
    );
}

/// The workspace's open threads for the review bar, keyed so a later
/// [`ZzedAskAgent`] can name one.
pub(crate) fn agent_threads(workspace: &Entity<Workspace>, cx: &App) -> Vec<ZzedAgentThread> {
    threads_in(workspace.read(cx), cx)
}

/// [`agent_threads`] for code that's updating the workspace, which can't read its entity.
pub(super) fn threads_in(workspace: &Workspace, cx: &App) -> Vec<ZzedAgentThread> {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return Vec::new();
    };
    let current = match last_focused_tab(workspace, cx) {
        Some(tab) => thread_key(&ThreadTarget::Tab(tab)),
        None => thread_key(&ThreadTarget::Panel),
    };
    open_threads(workspace, &panel, cx)
        .into_iter()
        .map(|entry| {
            let key = thread_key(&entry.target);
            ZzedAgentThread {
                is_current: key == current,
                key: key.into(),
                title: plain_tab_title(&entry.title),
            }
        })
        .collect()
}

/// The chat `AddSelectionToThread` would use.
pub(super) fn current_conversation(
    workspace: &Workspace,
    cx: &App,
) -> Option<Entity<ConversationView>> {
    match last_focused_tab(workspace, cx) {
        Some(tab) => Some(tab.read(cx).conversation_view.clone()),
        None => workspace
            .panel::<AgentPanel>(cx)?
            .read(cx)
            .active_conversation_view()
            .cloned(),
    }
}

fn thread_key(target: &ThreadTarget) -> String {
    match target {
        ThreadTarget::Tab(tab) => format!("tab-{}", tab.entity_id().as_u64()),
        ThreadTarget::Panel => "panel".to_string(),
    }
}

/// Deferred, as upstream does, so the thread's editor has taken focus first.
fn insert_selection(
    conversation_view: &Entity<ConversationView>,
    selection: AgentContextSelection,
    window: &mut Window,
    cx: &mut App,
) {
    conversation_view.update(cx, |_, cx| {
        cx.defer_in(window, move |conversation_view, window, cx| {
            conversation_view.insert_selection(selection, window, cx);
        });
    });
}

/// Reads the selection the same way upstream's AddSelectionToThread does.
fn read_selection(
    workspace: &Workspace,
    panel: &Entity<AgentPanel>,
    window: &Window,
    cx: &mut App,
) -> Option<(AgentContextSource, AgentContextSelection)> {
    let source = AgentContextSource::from_focused(workspace, window, cx)
        .or_else(|| {
            let cached = panel.read(cx).last_context_source.clone()?;
            cached.exists(workspace, cx).then_some(cached)
        })
        .or_else(|| AgentContextSource::from_active(workspace, cx))?;
    let selection = source.read_selection(workspace, true, cx)?;
    Some((source, selection))
}

pub(super) fn toggle_picker(
    workspace: &mut Workspace,
    _: &AddSelectionToThreadPicker,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(panel) = workspace.panel::<AgentPanel>(cx) else {
        return;
    };
    let Some((source, selection)) = read_selection(workspace, &panel, window, cx) else {
        return;
    };
    panel.update(cx, |panel, _| panel.last_context_source = Some(source));

    let targets = open_threads(workspace, &panel, cx);
    if targets.is_empty() {
        return;
    }
    let delegate = ThreadTargetDelegate {
        workspace: workspace.weak_handle(),
        panel,
        selection: Some(selection),
        matches: initial_matches(&targets),
        targets,
        selected_index: 0,
    };
    workspace.toggle_modal(window, cx, |window, cx| {
        Picker::uniform_list(delegate, window, cx)
    });
}

enum ThreadTarget {
    Tab(Entity<ZzedThreadTab>),
    Panel,
}

struct ThreadTargetEntry {
    target: ThreadTarget,
    title: SharedString,
    icon: Icon,
}

/// Every thread tab of the workspace plus the panel's thread, with the
/// last-focused one first.
fn open_threads(
    workspace: &Workspace,
    panel: &Entity<AgentPanel>,
    cx: &App,
) -> Vec<ThreadTargetEntry> {
    let weak_workspace = workspace.weak_handle();
    let mut entries = Vec::new();

    if let Some(conversation_view) = panel.read(cx).active_conversation_view() {
        entries.push(ThreadTargetEntry {
            target: ThreadTarget::Panel,
            title: thread_title(conversation_view, cx),
            icon: agent_icon(conversation_view, workspace.project(), cx),
        });
    }

    let tabs = cx
        .try_global::<ZzedThreadTabRegistry>()
        .map(|registry| {
            registry
                .tabs
                .values()
                .filter(|registered| registered.workspace == weak_workspace)
                .filter_map(|registered| registered.tab.upgrade())
                .filter(|tab| workspace.pane_for(tab).is_some())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for tab in tabs {
        let (title, icon) = {
            let tab_state = tab.read(cx);
            (
                tab_state.title.clone(),
                agent_icon(&tab_state.conversation_view, workspace.project(), cx),
            )
        };
        entries.push(ThreadTargetEntry {
            target: ThreadTarget::Tab(tab),
            title,
            icon,
        });
    }

    let last_focused = cx
        .try_global::<LastFocusedThread>()
        .and_then(|last_focused| last_focused.0.as_ref());
    if let Some(position) = entries
        .iter()
        .position(|entry| match (&entry.target, last_focused) {
            (ThreadTarget::Panel, Some(FocusedThread::Panel)) => true,
            (ThreadTarget::Tab(tab), Some(FocusedThread::Tab(focused))) => {
                tab.downgrade() == *focused
            }
            _ => false,
        })
    {
        let entry = entries.remove(position);
        entries.insert(0, entry);
    }
    entries
}

fn thread_title(conversation_view: &Entity<ConversationView>, cx: &App) -> SharedString {
    let thread_id = conversation_view.read(cx).thread_id;
    ThreadMetadataStore::try_global(cx)
        .and_then(|store| store.read(cx).entry(thread_id)?.title_override.clone())
        .unwrap_or_else(|| conversation_view.read(cx).title(cx))
}

fn initial_matches(targets: &[ThreadTargetEntry]) -> Vec<StringMatch> {
    targets
        .iter()
        .enumerate()
        .map(|(index, entry)| StringMatch {
            candidate_id: index,
            score: 0.0,
            positions: Vec::new(),
            string: entry.title.to_string(),
        })
        .collect()
}

struct ThreadTargetDelegate {
    workspace: WeakEntity<Workspace>,
    panel: Entity<AgentPanel>,
    /// Taken when the user confirms; a picker confirms at most once.
    selection: Option<AgentContextSelection>,
    targets: Vec<ThreadTargetEntry>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl PickerDelegate for ThreadTargetDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "add selection to thread picker"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Add selection to thread…".into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.trim();
        if query.is_empty() {
            self.matches = initial_matches(&self.targets);
        } else {
            let candidates = self
                .targets
                .iter()
                .enumerate()
                .map(|(index, entry)| StringMatchCandidate::new(index, &entry.title))
                .collect::<Vec<_>>();
            let smart_case = query.chars().any(|character| character.is_uppercase());
            self.matches = fuzzy::match_strings_sync(
                &candidates,
                query,
                smart_case,
                true,
                100,
                &Default::default(),
            );
        }
        self.selected_index = 0;
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self
            .matches
            .get(self.selected_index)
            .and_then(|string_match| self.targets.get(string_match.candidate_id))
        else {
            return;
        };
        let Some(selection) = self.selection.take() else {
            return;
        };
        let target = match &entry.target {
            ThreadTarget::Tab(tab) => ThreadTarget::Tab(tab.clone()),
            ThreadTarget::Panel => ThreadTarget::Panel,
        };
        let workspace = self.workspace.clone();
        let panel = self.panel.clone();
        cx.emit(DismissEvent);
        // After the modal has closed and handed focus back.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| match target {
                    ThreadTarget::Tab(tab) => send_to_tab(workspace, &tab, selection, window, cx),
                    ThreadTarget::Panel => send_to_panel(workspace, &panel, selection, window, cx),
                })
                .ok();
        });
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let string_match = self.matches.get(ix)?;
        let entry = self.targets.get(string_match.candidate_id)?;
        let location = match entry.target {
            ThreadTarget::Tab(_) => "Tab",
            ThreadTarget::Panel => "Panel",
        };
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(entry.icon.clone().color(Color::Muted))
                .child(HighlightedLabel::new(
                    entry.title.clone(),
                    string_match.positions.clone(),
                ))
                .end_slot(
                    Label::new(location)
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                ),
        )
    }
}
