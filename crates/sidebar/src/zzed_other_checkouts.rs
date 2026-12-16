//! Zzed: notices agent threads that finish or wait on the user in a workspace
//! other than the active one, and lists this window's other projects and
//! worktrees below the current checkout's threads, so the user can switch to
//! one with a click.

use std::path::{Path, PathBuf};

use util::paths::PathExt;

use agent_client_protocol::v2::schema as acp;
use collections::{HashMap, HashSet};
use git_ui_core::worktree_labels::workspace_menu_worktree_labels;
use gpui::{AnyElement, App, Context, Entity, EntityId, Window};
use ui::{AgentThreadStatus, ListItem, ListItemSpacing, ListSubHeader, Tooltip, prelude::*};
use workspace::{MultiWorkspace, PathList, Workspace, WorktreeAttention};
use zed_actions::SwitchWorktree;

use crate::{
    Sidebar, all_thread_infos_for_workspace, linked_worktree_path_lists_for_workspaces,
    workspace_path_list, zzed_worktree_filter,
};

#[derive(Default)]
pub(crate) struct AttentionTracker {
    previous_statuses: HashMap<(EntityId, acp::SessionId), AgentThreadStatus>,
    unread: HashSet<(EntityId, acp::SessionId)>,
}

impl AttentionTracker {
    /// Updates from the live threads of every workspace in the window. The
    /// active workspace never needs attention: the user is looking at it, and
    /// switching to a workspace clears what it had.
    pub(crate) fn refresh(
        &mut self,
        multi_workspace: &MultiWorkspace,
        cx: &App,
    ) -> HashMap<EntityId, WorktreeAttention> {
        let active_workspace_id = multi_workspace.workspace().entity_id();
        let mut statuses = HashMap::default();
        let mut unread = HashSet::default();
        let mut attention: HashMap<EntityId, WorktreeAttention> = HashMap::default();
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
                statuses.insert(key, info.status);
            }
        }
        self.previous_statuses = statuses;
        self.unread = unread;
        attention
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
                Label::new(if is_open {
                    "Open in this window. Click to switch to it."
                } else {
                    "Not open. Click to open it here."
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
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

fn other_projects(multi_workspace: &MultiWorkspace, cx: &App) -> Vec<OtherProject> {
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

        let mut seen_paths: HashSet<PathList> = HashSet::default();
        let mut checkouts = Vec::new();
        for workspace in &open_workspaces {
            let paths = workspace_path_list(workspace, cx);
            seen_paths.insert(paths.clone());
            if workspace == active_workspace {
                continue;
            }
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
            if !seen_paths.insert(PathList::new(std::slice::from_ref(&path))) {
                continue;
            }
            checkouts.push(OtherCheckout {
                name: path_name(&path),
                branch: branch_by_path.get(&path).cloned(),
                paths: display_paths(std::slice::from_ref(&path)),
                attention: None,
                target: CheckoutTarget::Closed {
                    source: source.clone(),
                    path,
                },
            });
        }

        if checkouts.is_empty() {
            continue;
        }
        checkouts.sort_by(|a, b| a.name.cmp(&b.name));
        projects.push(OtherProject {
            name: group.key.display_name(&path_detail_map),
            checkouts,
        });
    }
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
    let projects = other_projects(multi_workspace.read(cx), cx);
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
                target,
                ..
            } = checkout;
            let is_open = matches!(target, CheckoutTarget::Open(_));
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
                                    .color(if is_open {
                                        Color::Default
                                    } else {
                                        Color::Muted
                                    }),
                            )
                            .child(
                                Label::new(name)
                                    .size(LabelSize::Small)
                                    .color(if is_open {
                                        Color::Default
                                    } else {
                                        Color::Muted
                                    })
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
                    .when_some(attention, |this, attention| {
                        this.end_slot(attention.dot(cx))
                    })
                    .tooltip(tooltip)
                    .on_click(move |_, window, cx| {
                        open_checkout(&target, click_name.clone(), window, cx);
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
