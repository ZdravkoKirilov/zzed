//! Zzed: notices agent threads that finish or wait on the user in a workspace
//! other than the active one, and lists this window's projects and worktrees
//! below the current checkout's threads, with the current one marked, so the
//! user can switch to another with a click. The list starts last opened first,
//! then keeps its order: rows that show up later go at the end of their group.

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
};

use util::{
    ResultExt as _,
    paths::{PathExt, PathStyle},
};

use agent_client_protocol::v2::schema as acp;
use chrono::{DateTime, Utc};
use collections::{HashMap, HashSet};
use git_ui_core::worktree_labels::workspace_menu_worktree_labels;
use gpui::{AnyElement, App, Context, Entity, EntityId, Task, Window};
use remote::{RemoteConnectionIdentity, RemoteConnectionOptions};
use ui::{
    AgentThreadStatus, CommonAnimationExt, ListItem, ListItemSpacing, ListSubHeader, Tooltip,
    prelude::*,
};
use workspace::{
    MultiWorkspace, PathList, ProjectGroupKey, SerializedWorkspaceLocation, Workspace, WorkspaceDb,
    WorktreeAttention,
};
use zed_actions::SwitchWorktree;

use crate::{
    Sidebar, all_thread_infos_for_workspace, linked_worktree_path_lists_for_workspaces,
    workspace_path_list, zzed_worktree_filter,
};

/// A checkout's folders and the host they are on. It outlives the workspace, so
/// a checkout keeps its place in the list after it's closed.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CheckoutKey {
    host: Option<RemoteConnectionIdentity<'static>>,
    paths: PathList,
}

impl CheckoutKey {
    fn new(host: Option<&RemoteConnectionOptions>, paths: PathList) -> Self {
        Self {
            host: host.map(|host| host.identity().into_owned()),
            paths,
        }
    }
}

/// When a checkout was last opened, later being greater.
///
/// The database's time is also bumped for every workspace of a window that gets
/// focus, so it can't order what was opened in this session. A counter does
/// that, and always ranks above the database's times.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LastOpened {
    BeforeThisSession(DateTime<Utc>),
    InThisSession(u64),
}

#[derive(Default)]
pub(crate) struct AttentionTracker {
    previous_statuses: HashMap<(EntityId, acp::SessionId), AgentThreadStatus>,
    unread: HashSet<(EntityId, acp::SessionId)>,
    /// Workspaces with an agent thread that is working right now.
    busy: HashSet<EntityId>,
    last_opened: HashMap<CheckoutKey, LastOpened>,
    current_checkout: Option<CheckoutKey>,
    open_count: u64,
    load_last_opened_task: Option<Task<()>>,
    /// Set once the earlier sessions' times are in, which is when the order is
    /// first remembered.
    last_opened_loaded: bool,
    /// The order rows keep once listed, so switching or late rows don't move them.
    project_order: Vec<ProjectGroupKey>,
    checkout_order: HashMap<ProjectGroupKey, Vec<CheckoutKey>>,
}

impl AttentionTracker {
    fn record_current_checkout(&mut self, multi_workspace: &MultiWorkspace, cx: &App) {
        let workspace = multi_workspace.workspace();
        let paths = workspace_path_list(workspace, cx);
        if paths.paths().is_empty() {
            return;
        }
        let key = CheckoutKey::new(workspace.read(cx).project_group_key(cx).host(), paths);
        if self.current_checkout.as_ref() == Some(&key) {
            return;
        }
        self.open_count += 1;
        self.last_opened
            .insert(key.clone(), LastOpened::InThisSession(self.open_count));
        self.current_checkout = Some(key);
    }

    fn remember_order(&mut self, multi_workspace: &MultiWorkspace, cx: &App) {
        if !self.last_opened_loaded {
            return;
        }
        for project in other_projects(multi_workspace, self, cx) {
            if !self.project_order.contains(&project.key) {
                self.project_order.push(project.key.clone());
            }
            let order = self.checkout_order.entry(project.key).or_default();
            for checkout in project.checkouts {
                if !order.contains(&checkout.key) {
                    order.push(checkout.key);
                }
            }
        }
    }

    /// Updates from the live threads of every workspace in the window. The
    /// active workspace never needs attention: the user is looking at it, and
    /// switching to a workspace clears what it had.
    pub(crate) fn refresh(
        &mut self,
        multi_workspace: &MultiWorkspace,
        cx: &App,
    ) -> HashMap<EntityId, WorktreeAttention> {
        self.record_current_checkout(multi_workspace, cx);
        let active_workspace_id = multi_workspace.workspace().entity_id();
        let mut statuses = HashMap::default();
        let mut unread = HashSet::default();
        let mut attention: HashMap<EntityId, WorktreeAttention> = HashMap::default();
        let mut busy = HashSet::default();
        for workspace in multi_workspace.workspaces() {
            let workspace_id = workspace.entity_id();
            let panel_threads = all_thread_infos_for_workspace(workspace, cx)
                .map(|info| (info.session_id, info.status));
            for (session_id, status) in panel_threads.chain(tab_thread_statuses(workspace, cx)) {
                let key = (workspace_id, session_id);
                let is_settled = matches!(
                    status,
                    AgentThreadStatus::Completed | AgentThreadStatus::Error
                );
                let just_finished = is_settled
                    && self.previous_statuses.get(&key) == Some(&AgentThreadStatus::Running);
                if workspace_id != active_workspace_id {
                    if is_settled && (just_finished || self.unread.contains(&key)) {
                        unread.insert(key.clone());
                        raise(&mut attention, workspace_id, WorktreeAttention::Unread);
                    }
                    if status == AgentThreadStatus::WaitingForConfirmation {
                        raise(
                            &mut attention,
                            workspace_id,
                            WorktreeAttention::WaitingOnYou,
                        );
                    }
                }
                if status == AgentThreadStatus::Running {
                    busy.insert(workspace_id);
                }
                statuses.insert(key, status);
            }
        }
        self.previous_statuses = statuses;
        self.unread = unread;
        self.busy = busy;
        self.remember_order(multi_workspace, cx);
        attention
    }
}

impl Sidebar {
    /// Loads, once, when each checkout was last open in earlier sessions.
    pub(crate) fn load_last_opened_checkouts(&mut self, cx: &mut Context<Self>) {
        if self.zzed_attention.load_last_opened_task.is_some() {
            return;
        }
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        let fs = workspace.read(cx).app_state().fs.clone();
        let db = WorkspaceDb::global(cx);
        self.zzed_attention.load_last_opened_task = Some(cx.spawn(async move |this, cx| {
            let recent_workspaces = db
                .recent_project_workspaces_ungrouped(fs.as_ref())
                .await
                .log_err()
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                for recent in recent_workspaces {
                    let host = match &recent.location {
                        SerializedWorkspaceLocation::Local => None,
                        SerializedWorkspaceLocation::Remote(options) => Some(options),
                    };
                    let key = CheckoutKey::new(host, recent.paths);
                    let opened = LastOpened::BeforeThisSession(recent.timestamp);
                    let entry = this.zzed_attention.last_opened.entry(key).or_insert(opened);
                    *entry = (*entry).max(opened);
                }
                this.zzed_attention.last_opened_loaded = true;
                if let Some(multi_workspace) = this.multi_workspace.upgrade() {
                    this.zzed_attention
                        .remember_order(multi_workspace.read(cx), cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

/// Threads open as tabs, which the agent panel doesn't list. Their status is
/// read the way the sidebar reads the panel's threads.
fn tab_thread_statuses(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = (acp::SessionId, AgentThreadStatus)> {
    agent_ui::zzed_thread_tab::conversation_views_in_tabs(workspace, cx)
        .into_iter()
        .filter_map(|conversation_view| {
            let conversation_view = conversation_view.read(cx);
            let thread = conversation_view
                .root_thread_view()?
                .read(cx)
                .thread
                .read(cx);
            let status = if conversation_view.root_thread_is_waiting_for_input(cx) {
                AgentThreadStatus::WaitingForConfirmation
            } else if thread.had_error() {
                AgentThreadStatus::Error
            } else {
                match thread.status() {
                    acp_thread::ThreadStatus::Unconfirmed => AgentThreadStatus::Unconfirmed,
                    acp_thread::ThreadStatus::Generating => AgentThreadStatus::Running,
                    acp_thread::ThreadStatus::Idle => AgentThreadStatus::Completed,
                }
            };
            Some((thread.session_id().clone(), status))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

fn raise(
    attention: &mut HashMap<EntityId, WorktreeAttention>,
    workspace_id: EntityId,
    level: WorktreeAttention,
) {
    let entry = attention.entry(workspace_id).or_insert(level);
    *entry = (*entry).max(level);
}

/// The row shows a truncated name and branch, so hovering it shows everything in full.
fn checkout_tooltip(
    project_name: SharedString,
    checkout: &OtherCheckout,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let name = checkout.name.clone();
    let branch = checkout.branch.clone();
    let paths = checkout.paths.clone();
    let attention = checkout.attention;
    let is_busy = checkout.is_busy;
    let is_current = checkout.is_current;
    let is_open = matches!(checkout.target, CheckoutTarget::Open(_));
    Tooltip::element(move |_, cx| {
        v_flex()
            .gap_0p5()
            .child(Label::new(name.clone()))
            .child(
                Label::new(format!("Project: {project_name}"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when_some(branch.clone(), |this, branch| {
                this.child(
                    Label::new(format!("Branch: {branch}"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                Label::new(paths.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(if is_current {
                    "Current worktree."
                } else if is_open {
                    "Open in this window. Click to switch to it."
                } else {
                    "Not open. Click to open it here."
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .when(is_busy, |this| {
                this.child(
                    Label::new("An agent thread is working here")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when_some(attention, |this, attention| {
                this.child(
                    h_flex()
                        .gap_1p5()
                        .child(attention.dot(cx))
                        .child(Label::new(attention.description()).size(LabelSize::Small)),
                )
            })
            .into_any_element()
    })
}

enum CheckoutTarget {
    Open(Entity<Workspace>),
    /// A git worktree of the project that isn't open in this window. It opens
    /// the way the title bar's worktree picker opens it, from `source`.
    Closed {
        source: Entity<Workspace>,
        path: PathBuf,
    },
}

struct OtherCheckout {
    key: CheckoutKey,
    name: SharedString,
    branch: Option<SharedString>,
    paths: SharedString,
    attention: Option<WorktreeAttention>,
    is_busy: bool,
    is_current: bool,
    last_opened: Option<LastOpened>,
    target: CheckoutTarget,
}

struct OtherProject {
    key: ProjectGroupKey,
    name: SharedString,
    checkouts: Vec<OtherCheckout>,
}

fn display_paths(paths: &[PathBuf]) -> SharedString {
    paths
        .iter()
        .map(|path| path.compact().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
        .into()
}

/// Names a checkout that isn't open the way the open ones are named: "main", or
/// the worktree's short name. Worktrees are often kept as `<name>/<repository>`,
/// so the folder name alone would name them all after the repository.
fn closed_checkout_name(
    main_path: Option<&Path>,
    path: &Path,
    path_style: PathStyle,
) -> SharedString {
    if main_path == Some(path) {
        return "main".into();
    }
    main_path
        .and_then(|main_path| project::linked_worktree_short_name(main_path, path, path_style))
        .or_else(|| {
            path_style
                .file_name(path)
                .map(|name| name.to_string_lossy().into_owned().into())
        })
        .unwrap_or_else(|| path.to_string_lossy().into_owned().into())
}

/// The checkouts an open workspace shows: the repository folder holding each of
/// its folders. A workspace opened on a subfolder of a worktree is that worktree.
fn open_checkout_paths(workspace: &Entity<Workspace>, cx: &App) -> Vec<PathList> {
    let project = workspace.read(cx).project().read(cx);
    let path_style = project.path_style(cx);
    let snapshots = project
        .repositories(cx)
        .values()
        .map(|repository| repository.read(cx).snapshot())
        .collect::<Vec<_>>();
    workspace
        .read(cx)
        .root_paths(cx)
        .iter()
        .filter_map(|root_path| {
            let checkout_path = snapshots
                .iter()
                .map(|snapshot| &snapshot.work_directory_abs_path)
                .filter(|work_directory| path_style.starts_with(root_path, work_directory))
                .max_by_key(|work_directory| work_directory.as_os_str().len())?;
            Some(PathList::new(&[checkout_path.to_path_buf()]))
        })
        .collect()
}

/// Branches by checkout, with the host, since a local and a remote project in
/// one window can have checkouts at the same path.
fn branch_by_checkout(
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> HashMap<CheckoutKey, SharedString> {
    let mut branch_by_checkout = HashMap::default();
    for workspace in workspaces {
        let project = workspace.read(cx).project().read(cx);
        let host = project.remote_connection_options(cx);
        let key = |path: &Path| CheckoutKey::new(host, PathList::new(&[path.to_path_buf()]));
        for repository in project.repositories(cx).values() {
            let snapshot = repository.read(cx).snapshot();
            if let Some(branch) = &snapshot.branch {
                branch_by_checkout.insert(
                    key(&snapshot.work_directory_abs_path),
                    SharedString::from(branch.name().to_string()),
                );
            }
            for linked_worktree in snapshot.linked_worktrees() {
                if let Some(branch) = linked_worktree.branch_name() {
                    branch_by_checkout.insert(
                        key(&linked_worktree.path),
                        SharedString::from(branch.to_string()),
                    );
                }
            }
        }
    }
    branch_by_checkout
}

fn other_projects(
    multi_workspace: &MultiWorkspace,
    tracker: &AttentionTracker,
    cx: &App,
) -> Vec<OtherProject> {
    let active_workspace = multi_workspace.workspace();
    let workspaces = multi_workspace.workspaces().cloned().collect::<Vec<_>>();
    let branch_by_checkout = branch_by_checkout(&workspaces, cx);
    let path_detail_map = std::collections::HashMap::new();

    let mut projects = Vec::new();
    for group in multi_workspace.project_groups(cx) {
        let open_workspaces = group
            .workspaces
            .iter()
            .filter(|workspace| !workspace_path_list(workspace, cx).paths().is_empty())
            .cloned()
            .collect::<Vec<_>>();
        let Some(first_workspace) = open_workspaces.first() else {
            continue;
        };
        let source = if open_workspaces.contains(active_workspace) {
            active_workspace.clone()
        } else {
            first_workspace.clone()
        };

        let checkout_key = |paths: &PathList| CheckoutKey::new(group.key.host(), paths.clone());
        let last_opened = |paths: &PathList| tracker.last_opened.get(&checkout_key(paths)).copied();
        let mut seen_paths: HashSet<PathList> = HashSet::default();
        let mut checkouts = Vec::new();
        for workspace in &open_workspaces {
            let paths = workspace_path_list(workspace, cx);
            seen_paths.insert(paths.clone());
            seen_paths.extend(open_checkout_paths(workspace, cx));
            let name = workspace_menu_worktree_labels(workspace, cx)
                .iter()
                .map(|label| label.text())
                .collect::<Vec<_>>()
                .join(" • ");
            let branch = match paths.paths() {
                [_] => branch_by_checkout.get(&checkout_key(&paths)).cloned(),
                _ => None,
            };
            checkouts.push(OtherCheckout {
                name: name.into(),
                branch,
                paths: display_paths(paths.paths()),
                attention: multi_workspace.worktree_attention(workspace),
                key: checkout_key(&paths),
                is_busy: tracker.busy.contains(&workspace.entity_id()),
                is_current: workspace == active_workspace,
                last_opened: last_opened(&paths),
                target: CheckoutTarget::Open(workspace.clone()),
            });
        }

        let path_style = source.read(cx).project().read(cx).path_style(cx);
        let main_path = match group.key.path_list().paths() {
            [main_path] => Some(main_path.clone()),
            _ => None,
        };
        let mut closed_paths = Vec::new();
        closed_paths.extend(main_path.clone());
        closed_paths.extend(
            linked_worktree_path_lists_for_workspaces(&open_workspaces, cx)
                .into_iter()
                .filter_map(|paths| paths.paths().first().cloned()),
        );
        for path in closed_paths {
            let paths = PathList::new(std::slice::from_ref(&path));
            if !seen_paths.insert(paths.clone()) {
                continue;
            }
            checkouts.push(OtherCheckout {
                name: closed_checkout_name(main_path.as_deref(), &path, path_style),
                branch: branch_by_checkout.get(&checkout_key(&paths)).cloned(),
                paths: display_paths(std::slice::from_ref(&path)),
                attention: None,
                key: checkout_key(&paths),
                is_busy: false,
                is_current: false,
                last_opened: last_opened(&paths),
                target: CheckoutTarget::Closed {
                    source: source.clone(),
                    path,
                },
            });
        }

        if checkouts.is_empty() {
            continue;
        }
        // The current checkout leads even before the tracker has seen a switch to it.
        checkouts.sort_by(|a, b| {
            let recency =
                |checkout: &OtherCheckout| Reverse((checkout.is_current, checkout.last_opened));
            recency(a)
                .cmp(&recency(b))
                .then_with(|| a.name.cmp(&b.name))
        });
        if let Some(order) = tracker.checkout_order.get(&group.key) {
            checkouts.sort_by_key(|checkout| remembered_position(order, &checkout.key));
        }
        projects.push(OtherProject {
            key: group.key.clone(),
            name: group.key.display_name(&path_detail_map),
            checkouts,
        });
    }
    // Each project's first checkout is its most recent one. The sort is stable, so
    // projects that were never opened keep the sidebar's order.
    projects.sort_by_key(|project| {
        Reverse(
            project
                .checkouts
                .first()
                .map(|checkout| (checkout.is_current, checkout.last_opened)),
        )
    });
    projects.sort_by_key(|project| remembered_position(&tracker.project_order, &project.key));
    projects
}

/// Rows already listed keep their place; new ones go after them, in the order
/// they came (the sorts are stable).
fn remembered_position<T: PartialEq>(order: &[T], key: &T) -> usize {
    order
        .iter()
        .position(|remembered| remembered == key)
        .unwrap_or(order.len())
}

fn open_checkout(target: &CheckoutTarget, name: SharedString, window: &mut Window, cx: &mut App) {
    match target {
        CheckoutTarget::Open(workspace) => {
            let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() else {
                return;
            };
            let workspace = workspace.clone();
            window.defer(cx, move |window, cx| {
                multi_workspace.update(cx, |multi_workspace, cx| {
                    if multi_workspace.workspaces().any(|open| open == &workspace) {
                        multi_workspace.activate(workspace, None, window, cx);
                    }
                });
            });
        }
        CheckoutTarget::Closed { source, path } => {
            let action = SwitchWorktree {
                path: path.clone(),
                display_name: name.to_string(),
            };
            source.update(cx, |workspace, cx| {
                git_ui_core::worktree_service::handle_switch_worktree(
                    workspace, &action, window, None, cx,
                );
            });
        }
    }
}

pub(crate) fn render(
    sidebar: &Sidebar,
    _window: &mut Window,
    cx: &mut Context<Sidebar>,
) -> Option<AnyElement> {
    if zzed_worktree_filter::show_all_threads(cx) {
        return None;
    }
    let multi_workspace = sidebar.multi_workspace.upgrade()?;
    let projects = other_projects(multi_workspace.read(cx), &sidebar.zzed_attention, cx);
    if projects.is_empty() {
        return None;
    }

    let mut list = v_flex()
        .id("zzed-other-checkouts")
        .max_h(rems(16.))
        .overflow_y_scroll()
        .py_1();
    let mut index: usize = 0;
    for project in projects {
        list = list.child(ListSubHeader::new(project.name.clone()).inset(true));
        for checkout in project.checkouts {
            index += 1;
            let tooltip = checkout_tooltip(project.name.clone(), &checkout);
            let OtherCheckout {
                name,
                branch,
                attention,
                is_busy,
                is_current,
                target,
                ..
            } = checkout;
            let is_open = matches!(target, CheckoutTarget::Open(_));
            let color = if is_current {
                Color::Accent
            } else if is_open {
                Color::Default
            } else {
                Color::Muted
            };
            let click_name = name.clone();
            list = list.child(
                ListItem::new(("zzed-other-checkout", index))
                    .inset(true)
                    .spacing(ListItemSpacing::Dense)
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::GitWorktree)
                                    .size(IconSize::XSmall)
                                    .color(color),
                            )
                            .child(
                                Label::new(name)
                                    .size(LabelSize::Small)
                                    .color(color)
                                    .truncate(),
                            )
                            .when_some(branch, |this, branch| {
                                this.child(
                                    Label::new(branch)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                            }),
                    )
                    .when(is_busy || is_current || attention.is_some(), |this| {
                        this.end_slot(
                            h_flex()
                                .gap_1()
                                .when(is_busy, |this| {
                                    this.child(
                                        Icon::new(IconName::LoadCircle)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted)
                                            .with_rotate_animation(2),
                                    )
                                })
                                .when_some(attention, |this, attention| {
                                    this.child(attention.dot(cx))
                                })
                                .when(is_current, |this| {
                                    this.child(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::XSmall)
                                            .color(Color::Accent),
                                    )
                                }),
                        )
                    })
                    .tooltip(tooltip)
                    .when(!is_current, |this| {
                        this.on_click(move |_, window, cx| {
                            open_checkout(&target, click_name.clone(), window, cx);
                        })
                    }),
            );
        }
    }

    Some(
        v_flex()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(list)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::ThreadStore;
    use agent_ui::{
        terminal_thread_metadata_store::{TerminalThreadMetadataStore, TestTerminalMetadataDbName},
        thread_metadata_store::{TestMetadataDbName, ThreadMetadataStore},
    };
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use settings::SettingsStore;
    use std::sync::Arc;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(TestMetadataDbName("ZZED_CHECKOUTS_THREADS".into()));
            cx.set_global(TestTerminalMetadataDbName(
                "ZZED_CHECKOUTS_TERMINALS".into(),
            ));
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            ThreadStore::init_global(cx);
            ThreadMetadataStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });
    }

    #[test]
    fn test_this_session_ranks_above_earlier_ones() {
        let earlier = LastOpened::BeforeThisSession(Utc::now());
        assert!(LastOpened::InThisSession(1) > earlier);
        assert!(LastOpened::InThisSession(2) > LastOpened::InThisSession(1));
        assert!(Some(earlier) > None);
    }

    fn linked_worktree(name: &str) -> git::repository::Worktree {
        git::repository::Worktree {
            path: PathBuf::from(format!("/{name}")),
            ref_name: Some(format!("refs/heads/{name}").into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        }
    }

    fn listed(
        sidebar: &Entity<Sidebar>,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        sidebar.read_with(cx, |sidebar, cx| {
            other_projects(multi_workspace.read(cx), &sidebar.zzed_attention, cx)
                .into_iter()
                .map(|project| {
                    let checkouts = project
                        .checkouts
                        .into_iter()
                        .map(|checkout| {
                            let marker = if checkout.is_current { "*" } else { "" };
                            format!("{marker}{}", checkout.name)
                        })
                        .collect::<Vec<_>>();
                    format!("{}: {}", project.name, checkouts.join(", "))
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn test_order_stays_fixed_once_listed(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        fs.insert_tree("/beta", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        for name in ["wt-one", "wt-two"] {
            fs.add_linked_worktree_for_repo(Path::new("/alpha/.git"), false, linked_worktree(name))
                .await;
        }
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let mut projects = Vec::new();
        for path in ["/alpha", "/wt-two", "/beta"] {
            let project = project::Project::test(fs.clone(), [path.as_ref()], cx).await;
            project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            projects.push(project);
        }

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            MultiWorkspace::test_new(projects[0].clone(), window, cx)
        });
        let sidebar =
            cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.register_sidebar(sidebar.clone(), cx);
            multi_workspace.toggle_sidebar(window, cx);
        });
        cx.run_until_parked();
        let main_workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: *main, wt-one, wt-two"]
        );

        let open = |project: &Entity<project::Project>, cx: &mut VisualTestContext| {
            let workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.test_add_workspace(project.clone(), window, cx);
                multi_workspace.activate(workspace.clone(), None, window, cx);
                workspace
            });
            cx.run_until_parked();
            workspace
        };

        // Opening a worktree moves only the marker.
        open(&projects[1], cx);
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, wt-one, *wt-two"]
        );

        // A project opened later goes at the end.
        open(&projects[2], cx);
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, wt-one, wt-two", "beta: *main"]
        );

        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(main_workspace.clone(), None, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: *main, wt-one, wt-two", "beta: main"]
        );

        // A worktree created later goes at the end of its project, though its
        // name sorts first.
        fs.add_linked_worktree_for_repo(Path::new("/alpha/.git"), true, linked_worktree("wt-a"))
            .await;
        cx.run_until_parked();
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: *main, wt-one, wt-two, wt-a", "beta: main"]
        );
    }

    async fn open_window<'a>(
        paths: &[&str],
        fs: &Arc<FakeFs>,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<MultiWorkspace>,
        Entity<Sidebar>,
        Vec<Entity<project::Project>>,
        &'a mut VisualTestContext,
    ) {
        let mut projects = Vec::new();
        for path in paths {
            let project = project::Project::test(fs.clone(), [path.as_ref()], cx).await;
            project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            projects.push(project);
        }
        let first_project = projects[0].clone();
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(first_project, window, cx));
        let sidebar =
            cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.register_sidebar(sidebar.clone(), cx);
            multi_workspace.toggle_sidebar(window, cx);
        });
        cx.run_until_parked();
        for project in &projects[1..] {
            multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project.clone(), window, cx);
            });
            cx.run_until_parked();
        }
        (multi_workspace, sidebar, projects, cx)
    }

    #[gpui::test]
    async fn test_closed_worktrees_are_named_like_open_ones(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        for name in ["one", "two"] {
            let mut worktree = linked_worktree(name);
            worktree.path = PathBuf::from(format!("/worktrees/alpha/{name}/alpha"));
            fs.add_linked_worktree_for_repo(Path::new("/alpha/.git"), false, worktree)
                .await;
        }
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let (multi_workspace, sidebar, _projects, cx) =
            open_window(&["/worktrees/alpha/one/alpha"], &fs, cx).await;
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: *one, main, two"]
        );
    }

    #[gpui::test]
    async fn test_deleted_worktree_leaves_the_list(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        for name in ["wt-one", "wt-two"] {
            fs.add_linked_worktree_for_repo(Path::new("/alpha/.git"), false, linked_worktree(name))
                .await;
        }
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let (multi_workspace, sidebar, projects, cx) =
            open_window(&["/alpha", "/wt-two"], &fs, cx).await;
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, wt-one, *wt-two"]
        );

        // Deleted from the worktree picker of the other open worktree.
        let repository = projects[1].read_with(cx, |project, cx| {
            project.active_repository(cx).expect("a repository")
        });
        repository
            .update(cx, |repository, _| {
                repository.remove_worktree(PathBuf::from("/wt-one"), true)
            })
            .await
            .expect("the job ran")
            .expect("the worktree was removed");
        cx.run_until_parked();
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, *wt-two"]
        );
    }

    #[gpui::test]
    async fn test_worktree_deleted_from_the_main_checkout_leaves_the_list(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        for name in ["wt-one", "wt-two"] {
            fs.add_linked_worktree_for_repo(Path::new("/alpha/.git"), false, linked_worktree(name))
                .await;
        }
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let (multi_workspace, sidebar, projects, cx) =
            open_window(&["/alpha", "/wt-two"], &fs, cx).await;
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, wt-one, *wt-two"]
        );

        // Deleted from the main checkout while another worktree is open too.
        let repository = projects[0].read_with(cx, |project, cx| {
            project.active_repository(cx).expect("a repository")
        });
        repository
            .update(cx, |repository, _| {
                repository.remove_worktree(PathBuf::from("/wt-one"), true)
            })
            .await
            .expect("the job ran")
            .expect("the worktree was removed");
        cx.run_until_parked();
        assert_eq!(
            listed(&sidebar, &multi_workspace, cx),
            ["alpha: main, *wt-two"]
        );
    }

    #[gpui::test]
    async fn test_threads_in_tabs_count_as_busy_and_unread(cx: &mut TestAppContext) {
        agent_ui::test_support::init_test(cx);
        cx.update(|cx| {
            cx.set_global(TestMetadataDbName("ZZED_TAB_THREADS".into()));
            cx.set_global(TestTerminalMetadataDbName("ZZED_TAB_TERMINALS".into()));
            ThreadStore::init_global(cx);
            ThreadMetadataStore::init_global(cx);
            TerminalThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ "src": {} }))
            .await;
        fs.insert_tree("/beta", serde_json::json!({ "src": {} }))
            .await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let (multi_workspace, sidebar, projects, cx) =
            open_window(&["/alpha", "/beta"], &fs, cx).await;
        let (alpha, beta) = multi_workspace.read_with(cx, |multi_workspace, cx| {
            let workspace_of = |project: &Entity<project::Project>| {
                multi_workspace
                    .workspaces()
                    .find(|workspace| workspace.read(cx).project() == project)
                    .cloned()
                    .expect("open")
            };
            (workspace_of(&projects[0]), workspace_of(&projects[1]))
        });
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(alpha.clone(), None, window, cx);
        });
        let panel = alpha.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| agent_ui::AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        cx.run_until_parked();

        let connection = acp_thread::StubAgentConnection::new();
        agent_ui::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
        agent_ui::test_support::send_message(&panel, cx);
        let session_id = agent_ui::test_support::active_session_id(&panel, cx);
        let thread_id = agent_ui::test_support::active_thread_id(&panel, cx);
        cx.update(|window, cx| {
            agent_ui::zzed_thread_tab::open_thread_in_tab(&alpha, thread_id, window, cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(agent_ui::zzed_thread_tab::is_open_in_tab(thread_id, cx));
            assert!(
                all_thread_infos_for_workspace(&alpha, cx)
                    .all(|info| info.session_id != session_id),
                "the agent panel no longer lists the thread"
            );
        });

        let is_busy = |cx: &mut VisualTestContext| {
            sidebar.read_with(cx, |sidebar, _| {
                sidebar.zzed_attention.busy.contains(&alpha.entity_id())
            })
        };
        assert!(is_busy(cx), "a working tab thread marks its worktree busy");

        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.activate(beta.clone(), None, window, cx);
        });
        cx.run_until_parked();
        connection.end_turn(
            session_id,
            agent_client_protocol::v1::schema::StopReason::EndTurn,
        );
        cx.run_until_parked();
        assert!(!is_busy(cx));
        assert_eq!(
            multi_workspace.read_with(cx, |multi_workspace, _| {
                multi_workspace.worktree_attention(&alpha)
            }),
            Some(WorktreeAttention::Unread),
            "a tab thread finishing in another worktree asks for attention"
        );
    }
}
