//! Zzed: by default the Threads Sidebar lists only the threads of the current
//! checkout (the main checkout or one linked git worktree), not every worktree
//! of the project. A header toggle switches back to upstream's "all threads".

use db::kvp::Dismissable;
use gpui::{App, Context, Entity, Global, IntoElement};
use ui::{IconButton, IconName, IconSize, Tooltip, prelude::*};
use workspace::{PathList, ProjectGroupKey, Workspace};

use std::sync::Arc;

use agent_ui::thread_metadata_store::ThreadMetadata;

use crate::{ActiveEntry, Sidebar, ThreadEntry, workspace_path_list};

/// "Show all threads" is stored as a dismissable flag in the key-value store:
/// present means all threads, absent means the current checkout only.
struct ShowAllThreads;

impl Dismissable for ShowAllThreads {
    const KEY: &'static str = "zzed_sidebar_show_all_threads";
}

/// The flag, read once from the database and cached, since the sidebar
/// rebuilds its list often.
struct WorktreeFilterState {
    show_all: bool,
}

impl Global for WorktreeFilterState {}

pub(crate) fn init(cx: &mut App) {
    if !cx.has_global::<WorktreeFilterState>() {
        // Upstream's sidebar tests expect every worktree's threads.
        let show_all = cfg!(test) || ShowAllThreads::dismissed(cx);
        cx.set_global(WorktreeFilterState { show_all });
    }
}

pub(crate) fn show_all_threads(cx: &App) -> bool {
    cx.try_global::<WorktreeFilterState>()
        .is_some_and(|state| state.show_all)
}

/// In current-worktree mode the sidebar lists only the active workspace's
/// project. If the active workspace belongs to no project (nothing open),
/// every project stays so the sidebar isn't empty.
pub(crate) fn hides_project(
    active_project_known: bool,
    group_workspaces: &[Entity<Workspace>],
    active_workspace: Option<&Entity<Workspace>>,
    cx: &App,
) -> bool {
    if show_all_threads(cx) || !active_project_known {
        return false;
    }
    !active_workspace.is_some_and(|active| group_workspaces.contains(active))
}

/// The checkout whose threads a project group shows: the active workspace if
/// it's in this group, else the group's first open workspace, else the
/// group's main checkout. `None` means show everything.
pub(crate) fn current_checkout_paths(
    group_key: &ProjectGroupKey,
    group_workspaces: &[Entity<Workspace>],
    active_workspace: Option<&Entity<Workspace>>,
    cx: &App,
) -> Option<PathList> {
    if show_all_threads(cx) {
        return None;
    }
    let workspace = active_workspace
        .filter(|active| group_workspaces.contains(active))
        .or_else(|| group_workspaces.first());
    let paths = workspace
        .map(|workspace| workspace_path_list(workspace, cx))
        .filter(|paths| !paths.paths().is_empty())
        .unwrap_or_else(|| group_key.path_list().clone());
    Some(paths)
}

/// Whether a row with these folder paths stays in the list. The thread or
/// terminal that's open right now always stays, so opening one from another
/// worktree (archive, search) doesn't hide it.
pub(crate) fn keeps(
    current_checkout: Option<&PathList>,
    folder_paths: &PathList,
    is_active: bool,
) -> bool {
    match current_checkout {
        None => true,
        Some(current_checkout) => is_active || folder_paths == current_checkout,
    }
}

/// Zzed's changes to a project group's thread list: adds sessions synced from
/// other devices, then drops ephemeral tab threads and, unless "show all" is
/// on, other checkouts' threads.
pub(crate) fn adjust_threads(
    threads: &mut Vec<Arc<ThreadEntry>>,
    group_key: &ProjectGroupKey,
    current_checkout: Option<&PathList>,
    active_entry: Option<&ActiveEntry>,
    make_thread_entry: impl Fn(&ThreadMetadata) -> Arc<ThreadEntry>,
    cx: &App,
) {
    for row in agent_ui::zzed_cloud_sync::cloud_threads(group_key, cx) {
        threads.push(make_thread_entry(&row));
    }
    threads.retain(|thread| {
        !agent_ui::zzed_thread_tab::is_ephemeral(thread.metadata.thread_id, cx)
            && keeps(
                current_checkout,
                thread.metadata.folder_paths(),
                is_active_thread(active_entry, &thread.metadata.thread_id),
            )
    });
}

pub(crate) fn is_active_thread(
    active_entry: Option<&ActiveEntry>,
    thread_id: &agent_ui::ThreadId,
) -> bool {
    active_entry.is_some_and(|entry| entry.is_active_thread(thread_id))
}

pub(crate) fn is_active_terminal(
    active_entry: Option<&ActiveEntry>,
    terminal_id: agent_ui::TerminalId,
) -> bool {
    active_entry.is_some_and(|entry| entry.is_active_terminal(terminal_id))
}

pub(crate) fn render_toggle(cx: &mut Context<Sidebar>) -> impl IntoElement {
    let show_all = show_all_threads(cx);
    let tooltip = if show_all {
        "Showing all projects and worktrees"
    } else {
        "Showing this project's current worktree only"
    };
    IconButton::new("zzed-worktree-filter", IconName::GitWorktree)
        .icon_size(IconSize::Small)
        .toggle_state(!show_all)
        .tooltip(Tooltip::text(tooltip))
        .on_click(cx.listener(move |sidebar, _, _window, cx| {
            let show_all = !show_all;
            cx.set_global(WorktreeFilterState { show_all });
            ShowAllThreads::set_dismissed(show_all, cx);
            sidebar.update_entries(cx);
        }))
}
