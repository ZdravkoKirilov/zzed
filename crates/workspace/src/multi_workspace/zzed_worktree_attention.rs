use super::*;
use collections::HashMap;

/// Zzed: why an open workspace other than the active one wants the user's eye,
/// shown as a dot on the title bar's worktree button, its picker, and the
/// sidebar's list of other checkouts. Ordered so the stronger state wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorktreeAttention {
    /// An agent thread finished while the user was elsewhere.
    Unread,
    /// An agent thread is waiting for the user to allow a tool call.
    WaitingOnYou,
}

impl WorktreeAttention {
    pub fn color(self) -> Color {
        match self {
            WorktreeAttention::Unread => Color::Accent,
            WorktreeAttention::WaitingOnYou => Color::Warning,
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            WorktreeAttention::Unread => "An agent thread finished",
            WorktreeAttention::WaitingOnYou => "An agent thread is waiting on you",
        }
    }

    /// Waiting on the user is the larger dot, since nothing moves until they answer.
    pub fn dot(self, cx: &App) -> Div {
        let size = match self {
            WorktreeAttention::Unread => px(6.),
            WorktreeAttention::WaitingOnYou => px(8.),
        };
        div()
            .flex_none()
            .size(size)
            .rounded_full()
            .bg(self.color().color(cx))
    }

    /// The dot as an icon, for places such as a button's end icon that take only an icon.
    pub fn icon(self) -> Icon {
        let size = match self {
            WorktreeAttention::Unread => rems_from_px(8_f32),
            WorktreeAttention::WaitingOnYou => rems_from_px(11_f32),
        };
        Icon::new(IconName::Circle)
            .size(IconSize::Custom(size))
            .color(self.color())
    }
}

impl MultiWorkspace {
    /// Zzed: set by the threads sidebar, which tracks agent thread status in every workspace.
    pub fn set_worktree_attention(
        &mut self,
        worktree_attention: HashMap<EntityId, WorktreeAttention>,
        cx: &mut Context<Self>,
    ) {
        if self.worktree_attention != worktree_attention {
            self.worktree_attention = worktree_attention;
            cx.notify();
        }
    }

    pub fn worktree_attention(&self, workspace: &Entity<Workspace>) -> Option<WorktreeAttention> {
        self.worktree_attention.get(&workspace.entity_id()).copied()
    }

    /// The strongest attention among this workspace's project group, other than itself.
    pub fn project_group_attention(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Option<WorktreeAttention> {
        let group_key = workspace.read(cx).project_group_key(cx);
        self.workspaces_for_project_group(&group_key, cx)
            .filter(|group_workspace| *group_workspace != workspace)
            .filter_map(|group_workspace| self.worktree_attention(group_workspace))
            .max()
    }
}
