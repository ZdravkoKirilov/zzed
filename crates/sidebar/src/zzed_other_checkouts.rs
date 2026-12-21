//! Zzed: notices agent threads that finish or wait on the user in a workspace
//! other than the active one, and lists this window's projects and worktrees
//! below the current checkout's threads, last opened first and with the current
//! one marked, so the user can switch to another with a click.

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
};

use util::{ResultExt as _, paths::PathExt};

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
    MultiWorkspace, PathList, SerializedWorkspaceLocation, Workspace, WorkspaceDb,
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
            for info in all_thread_infos_for_workspace(workspace, cx) {
                let key = (workspace_id, info.session_id.clone());
                let is_settled = matches!(
                    info.status,
                    AgentThreadStatus::Completed | AgentThreadStatus::Error
                );
                let just_finished = is_settled
                    && self.previous_statuses.get(&key) == Some(&AgentThreadStatus::Running);
                if workspace_id != active_workspace_id {
                    if is_settled && (just_finished || self.unread.contains(&key)) {
                        unread.insert(key.clone());
                        raise(&mut attention, workspace_id, WorktreeAttention::Unread);
                    }
                    if info.status == AgentThreadStatus::WaitingForConfirmation {
                        raise(
                            &mut attention,
                            workspace_id,
                            WorktreeAttention::WaitingOnYou,
                        );
                    }
                }
                if info.status == AgentThreadStatus::Running {
                    busy.insert(workspace_id);
                }
                statuses.insert(key, info.status);
            }
        }
        self.previous_statuses = statuses;
        self.unread = unread;
        self.busy = busy;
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
            let Some(recent_workspaces) = db
                .recent_project_workspaces_ungrouped(fs.as_ref())
                .await
                .log_err()
            else {
                return;
            };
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
                cx.notify();
            })
            .ok();
        }));
    }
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

fn path_name(path: &Path) -> SharedString {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
        .into()
}

fn branch_by_path(workspaces: &[Entity<Workspace>], cx: &App) -> HashMap<PathBuf, SharedString> {
    let mut branch_by_path = HashMap::default();
    for workspace in workspaces {
        let project = workspace.read(cx).project().read(cx);
        for repository in project.repositories(cx).values() {
            let snapshot = repository.read(cx).snapshot();
            if let Some(branch) = &snapshot.branch {
                branch_by_path.insert(
                    snapshot.work_directory_abs_path.to_path_buf(),
                    SharedString::from(branch.name().to_string()),
                );
            }
            for linked_worktree in snapshot.linked_worktrees() {
                if let Some(branch) = linked_worktree.branch_name() {
                    branch_by_path.insert(
                        linked_worktree.path.clone(),
                        SharedString::from(branch.to_string()),
                    );
                }
            }
        }
    }
    branch_by_path
}

fn other_projects(
    multi_workspace: &MultiWorkspace,
    tracker: &AttentionTracker,
    cx: &App,
) -> Vec<OtherProject> {
    let active_workspace = multi_workspace.workspace();
    let workspaces = multi_workspace.workspaces().cloned().collect::<Vec<_>>();
    let branch_by_path = branch_by_path(&workspaces, cx);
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

        let last_opened = |paths: &PathList| {
            let key = CheckoutKey::new(group.key.host(), paths.clone());
            tracker.last_opened.get(&key).copied()
        };
        let mut seen_paths: HashSet<PathList> = HashSet::default();
        let mut checkouts = Vec::new();
        for workspace in &open_workspaces {
            let paths = workspace_path_list(workspace, cx);
            seen_paths.insert(paths.clone());
            let name = workspace_menu_worktree_labels(workspace, cx)
                .iter()
                .map(|label| label.text())
                .collect::<Vec<_>>()
                .join(" • ");
            let branch = match paths.paths() {
                [path] => branch_by_path.get(path).cloned(),
                _ => None,
            };
            checkouts.push(OtherCheckout {
                name: name.into(),
                branch,
                paths: display_paths(paths.paths()),
                attention: multi_workspace.worktree_attention(workspace),
                is_busy: tracker.busy.contains(&workspace.entity_id()),
                is_current: workspace == active_workspace,
                last_opened: last_opened(&paths),
                target: CheckoutTarget::Open(workspace.clone()),
            });
        }

        let mut closed_paths = Vec::new();
        if let [main_path] = group.key.path_list().paths() {
            closed_paths.push(main_path.clone());
        }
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
                name: path_name(&path),
                branch: branch_by_path.get(&path).cloned(),
                paths: display_paths(std::slice::from_ref(&path)),
                attention: None,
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
        projects.push(OtherProject {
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
    projects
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

    #[gpui::test]
    async fn test_checkouts_are_listed_by_last_opened(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/alpha", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        fs.insert_tree("/beta", serde_json::json!({ ".git": {}, "src": {} }))
            .await;
        for name in ["never-opened", "wt-one", "wt-two"] {
            fs.add_linked_worktree_for_repo(
                Path::new("/alpha/.git"),
                false,
                git::repository::Worktree {
                    path: PathBuf::from(format!("/{name}")),
                    ref_name: Some(format!("refs/heads/{name}").into()),
                    sha: "aaa".into(),
                    is_main: false,
                    is_bare: false,
                },
            )
            .await;
        }
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let mut projects = Vec::new();
        for path in ["/alpha", "/wt-one", "/wt-two", "/beta"] {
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
        let mut workspaces = vec![
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone()),
        ];
        for project in &projects[1..] {
            workspaces.push(
                multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                    multi_workspace.test_add_workspace(project.clone(), window, cx)
                }),
            );
            cx.run_until_parked();
        }

        let open = |index: usize, cx: &mut VisualTestContext| {
            multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(workspaces[index].clone(), None, window, cx);
            });
            cx.run_until_parked();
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
                    .collect::<Vec<_>>()
            })
        };

        open(0, cx);
        open(3, cx);
        assert_eq!(
            open(1, cx),
            ["alpha: *wt-one, main, wt-two, never-opened", "beta: main"],
        );
        assert_eq!(
            open(2, cx),
            ["alpha: *wt-two, wt-one, main, never-opened", "beta: main"],
        );
        assert_eq!(
            open(3, cx),
            ["beta: *main", "alpha: wt-two, wt-one, main, never-opened"],
        );
    }
}
