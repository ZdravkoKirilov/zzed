//! Zzed: "Fork into" at the end of each turn: a new chat, for any agent, holding the
//! thread up to that turn; files are left as they are.
//!
//! Forking into the thread's own agent forks its real session: agents that announce fork
//! cursors (Claude Code) fork at the cursor after the turn, and Droid, which has none,
//! forks through the turn that holds one of its messages.

use acp_thread::{AcpThread, ExistingSession};
use agent_client_protocol::v2::schema as acp;
use anyhow::Result;
use feature_flags::{AcpBetaFeatureFlag, FeatureFlagAppExt as _};
use gpui::{
    AnyElement, App, Entity, IntoElement as _, SharedString, Task, TaskExt as _, WeakEntity, Window,
};
use ui::{ContextMenu, IconButton, IconName, IconSize, PopoverMenu, Tooltip, prelude::*};
use workspace::{PathList, Workspace};

use super::AgentPanel;
use super::zzed_thread_tab::zzed_continue_thread::{
    ContinueSource, agent_menu_entry, agents_for_menu, fork_into_agent,
};
use crate::{Agent, ConversationView};

enum ForkPoint {
    Cursor(acp::CursorId),
    AgentMessage(String),
}

fn fork_point(thread: &AcpThread, entry_index: usize) -> Option<ForkPoint> {
    let connection = thread.connection();
    if !connection.supports_fork_session() {
        return None;
    }
    if let Some(cursor_id) = thread.zzed_fork_cursor_after(entry_index) {
        return Some(ForkPoint::Cursor(cursor_id));
    }
    if connection.zzed_supports_fork_through_message() {
        return thread
            .zzed_turn_agent_message_id(entry_index)
            .map(ForkPoint::AgentMessage);
    }
    None
}

/// The "Fork into" menu for the turn that ends at `entry_index`. The thread's own agent
/// forks its real session when it can (no history is resent); any other agent, or one
/// that can't fork there, gets a new chat with the history up to this turn attached to
/// its first message, which is only sent when the user sends it.
pub(crate) fn render_fork_button(
    thread: &Entity<AcpThread>,
    entry_index: usize,
    conversation_view: &WeakEntity<ConversationView>,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Option<AnyElement> {
    let conversation = conversation_view.upgrade()?;
    let own_agent = conversation.read(cx).agent_key().clone();
    let thread = thread.clone();
    let conversation_view = conversation_view.clone();
    let workspace = workspace.clone();
    let trigger = IconButton::new(("zzed-fork-from-here", entry_index), IconName::GitBranch)
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted);
    Some(
        PopoverMenu::new(("zzed-fork-into", entry_index))
            .trigger_with_tooltip(trigger, Tooltip::text("Fork Chat From Here Into…"))
            .anchor(gpui::Anchor::BottomRight)
            .menu(move |window, cx| {
                let thread = thread.clone();
                let conversation_view = conversation_view.clone();
                let workspace = workspace.clone();
                let own_agent = own_agent.clone();
                Some(ContextMenu::build(
                    window,
                    cx,
                    move |mut menu, _window, cx| {
                        let project = thread.read(cx).project().clone();
                        let can_fork_session = cx.has_flag::<AcpBetaFeatureFlag>()
                            && fork_point(thread.read(cx), entry_index).is_some();
                        menu = menu.header("Fork Into");
                        for (agent, label, icon_path) in agents_for_menu(&project, cx) {
                            let forks_session = can_fork_session && agent == own_agent;
                            let label = if forks_session {
                                SharedString::from(format!("{label} (same session)"))
                            } else {
                                label
                            };
                            let thread = thread.clone();
                            let conversation_view = conversation_view.clone();
                            let workspace = workspace.clone();
                            menu = menu.item(agent_menu_entry(label, icon_path).handler(
                                move |window, cx| {
                                    if forks_session {
                                        fork_thread_at(
                                            &thread,
                                            entry_index,
                                            agent.clone(),
                                            workspace.clone(),
                                            window,
                                            cx,
                                        );
                                        return;
                                    }
                                    let Some(conversation_view) = conversation_view.upgrade()
                                    else {
                                        return;
                                    };
                                    let Some(source) =
                                        ContinueSource::from_open_thread(&conversation_view, cx)
                                    else {
                                        return;
                                    };
                                    fork_into_agent(
                                        workspace.clone(),
                                        source,
                                        &thread,
                                        entry_index,
                                        agent.clone(),
                                        window,
                                        cx,
                                    );
                                },
                            ));
                        }
                        menu
                    },
                ))
            })
            .into_any_element(),
    )
}

/// Starts forking `source`'s session through the turn that ends at
/// `entry_index`, if its agent can fork there.
pub(crate) fn start_fork(
    source: &Entity<AcpThread>,
    entry_index: usize,
    cx: &mut App,
) -> Option<(Task<Result<ExistingSession>>, PathList)> {
    let thread = source.read(cx);
    let fork_point = fork_point(thread, entry_index)?;
    let connection = thread.connection().clone();
    let work_dirs = thread
        .work_dirs()
        .cloned()
        .unwrap_or_else(|| thread.project().read(cx).default_path_list(cx));
    let fork = match fork_point {
        ForkPoint::Cursor(cursor_id) => {
            connection.fork_session(source, Some(cursor_id), work_dirs.clone(), cx)
        }
        ForkPoint::AgentMessage(message_id) => {
            connection.zzed_fork_session_through_message(source, message_id, work_dirs.clone(), cx)
        }
    };
    Some((fork, work_dirs))
}

pub(super) fn fork_thread_at(
    source: &Entity<AcpThread>,
    entry_index: usize,
    agent: Agent,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = source
        .read(cx)
        .title()
        .map(|title| SharedString::from(format!("{title} (fork)")));
    let Some((fork, work_dirs)) = start_fork(source, entry_index, cx) else {
        return;
    };
    window
        .spawn(cx, async move |cx| {
            let session = match fork.await {
                Ok(session) => session,
                Err(error) => {
                    return workspace.update(cx, |workspace, cx| workspace.show_error(error, cx));
                }
            };
            // Opening the fork reads the workspace, so it happens outside its update.
            let panel = workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_panel::<AgentPanel>(window, cx);
                workspace.panel::<AgentPanel>(cx)
            })?;
            let Some(panel) = panel else {
                return Ok(());
            };
            panel.update_in(cx, |panel, window, cx| {
                panel.open_existing_session(agent, session, Some(work_dirs), title, window, cx);
            })
        })
        .detach_and_log_err(cx);
}
