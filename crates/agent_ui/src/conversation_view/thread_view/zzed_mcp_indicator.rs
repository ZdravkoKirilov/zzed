//! Zzed: the plug next to the context usage, with the number of MCP servers that are
//! connected, and the list it opens.

use super::*;
use crate::zzed_mcp_status::{McpAction, McpServer, McpServers, McpStatus, servers_from_zed};
use agent_servers::McpHelperKind;
use gpui::DismissEvent;
use ui::{ButtonLike, PopoverMenu, Switch, ToggleState};

/// In its own folder because upstream wants an `IconName` for every file in `icons`.
const PLUG_ICON: &str = "icons/zzed/plug.svg";

pub(super) struct ThreadMcp {
    servers: Entity<McpServers>,
    _subscriptions: [Subscription; 2],
}

impl ThreadMcp {
    pub(super) fn servers(&self) -> &Entity<McpServers> {
        &self.servers
    }
}

impl ThreadView {
    /// The servers of this chat's agent, or `None` for an agent that can't be asked.
    fn zzed_mcp_servers(&mut self, cx: &mut Context<Self>) -> Option<Entity<McpServers>> {
        if let Some(mcp) = &self.zzed_mcp {
            return Some(mcp.servers.clone());
        }
        let thread = self.thread.read(cx);
        let agent = thread.connection().agent_id();
        let project = thread.project().clone();
        let directory = thread.work_dirs()?.ordered_paths().next()?.to_path_buf();
        let kind = agent_servers::mcp_helper_kind(&agent, &project, cx)?;
        let servers = McpServers::shared(agent, kind, &project, directory, cx);
        let subscriptions = [
            cx.observe(&servers, |_, _, cx| cx.notify()),
            cx.subscribe(&self.thread, |this, thread, event, cx| {
                let Some(mcp) = &this.zzed_mcp else {
                    return;
                };
                let changed = match event {
                    AcpThreadEvent::Stopped { .. } => ran_mcp_command(thread.read(cx), cx),
                    AcpThreadEvent::EntryUpdated(entry_ix) => signed_in(thread.read(cx), *entry_ix),
                    _ => false,
                };
                if changed {
                    mcp.servers.update(cx, |servers, cx| servers.refresh(cx));
                }
            }),
        ];
        self.zzed_mcp = Some(ThreadMcp {
            servers: servers.clone(),
            _subscriptions: subscriptions,
        });
        Some(servers)
    }

    fn zzed_mcp_action(
        &mut self,
        server: SharedString,
        action: McpAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mcp) = &self.zzed_mcp else {
            return;
        };
        if mcp.servers.read(cx).kind() == McpHelperKind::Droid {
            mcp.servers
                .update(cx, |servers, cx| servers.act(server, action, cx));
            return;
        }
        let command = match action {
            McpAction::SetEnabled(true) => "enable",
            McpAction::SetEnabled(false) => "disable",
            // Reconnecting a server that needs it starts the sign-in.
            McpAction::Reconnect | McpAction::SignIn => "reconnect",
            McpAction::CancelSignIn => return,
        };
        let content = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            format!("/mcp {command} {server}"),
        ))];
        if self.thread.read(cx).status() == ThreadStatus::Generating {
            self.add_to_queue(content, Vec::new(), window, cx);
        } else {
            self.send_content(
                Task::ready(Ok(Some((content, Vec::new())))),
                false,
                window,
                cx,
            );
        }
    }

    pub(super) fn zzed_render_mcp_indicator(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let servers = self.zzed_mcp_servers(cx)?;
        let thread = self.thread.read(cx);
        let project = thread.project().clone();
        // Drafts are opened and dropped a lot, and the helper starts every server.
        if !thread.entries().is_empty() {
            servers.update(cx, |servers, cx| servers.read_once(cx));
        }
        let summary = servers
            .read(cx)
            .servers()
            .map(|own| McpSummary::new(own, &servers_from_zed(&project, cx)));
        let tooltip = summary.as_ref().map_or_else(
            || SharedString::from("MCP Servers"),
            |summary| summary.text().into(),
        );
        let needs_attention = summary.as_ref().is_some_and(|summary| summary.problems > 0);
        let view = cx.entity().downgrade();
        Some(
            PopoverMenu::new("zzed-mcp-servers")
                .trigger_with_tooltip(
                    ButtonLike::new("zzed-mcp-servers-button").child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        Icon::from_path(PLUG_ICON)
                                            .size(IconSize::Small)
                                            .color(Color::Muted),
                                    )
                                    .when(needs_attention, |this| {
                                        this.child(
                                            div()
                                                .absolute()
                                                .top_0()
                                                .right_0()
                                                .size_1()
                                                .rounded_full()
                                                .bg(Color::Warning.color(cx)),
                                        )
                                    }),
                            )
                            .children(summary.map(|summary| {
                                Label::new(summary.connected.to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                            })),
                    ),
                    Tooltip::text(tooltip),
                )
                .anchor(gpui::Anchor::BottomRight)
                .menu(move |_, cx| {
                    let view = view.clone();
                    let servers = servers.clone();
                    let project = project.clone();
                    Some(cx.new(|cx| McpPanel::new(view, servers, project, cx)))
                })
                .into_any_element(),
        )
    }
}

/// Whether the last turn was Claude's `/mcp` command, sent by the list or typed.
fn ran_mcp_command(thread: &AcpThread, cx: &App) -> bool {
    let message = thread.entries().iter().rev().find_map(|entry| match entry {
        AgentThreadEntry::UserMessage(message) => Some(message),
        _ => None,
    });
    message.is_some_and(|message| {
        let text = message.content.to_markdown(cx);
        text.split_whitespace().next() == Some("/mcp")
    })
}

/// Whether the entry is a web page the agent asked for, now finished: Claude signs in
/// to MCP servers that way.
fn signed_in(thread: &AcpThread, entry_ix: usize) -> bool {
    let Some(AgentThreadEntry::Elicitation(id)) = thread.entries().get(entry_ix) else {
        return false;
    };
    thread.elicitation(id).is_some_and(|(_, elicitation)| {
        matches!(elicitation.status, ElicitationStatus::Completed)
            && matches!(elicitation.request.mode, acp_v2::ElicitationMode::Url(_))
    })
}

#[derive(Debug, PartialEq)]
struct McpSummary {
    connected: usize,
    problems: usize,
}

impl McpSummary {
    fn new(own: &[McpServer], from_zed: &[McpServer]) -> Self {
        let count = |matches: fn(McpStatus) -> bool| {
            own.iter()
                .chain(from_zed)
                .filter(|server| matches(server.status))
                .count()
        };
        Self {
            connected: count(|status| status == McpStatus::Connected),
            problems: count(McpStatus::needs_attention),
        }
    }

    fn text(&self) -> String {
        let connected = format!(
            "{} MCP {} connected",
            self.connected,
            pluralize("server", self.connected)
        );
        match self.problems {
            0 => connected,
            1 => format!("{connected}, 1 needs attention"),
            problems => format!("{connected}, {problems} need attention"),
        }
    }
}

struct McpPanel {
    view: WeakEntity<ThreadView>,
    servers: Entity<McpServers>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<DismissEvent> for McpPanel {}

impl Focusable for McpPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl McpPanel {
    fn new(
        view: WeakEntity<ThreadView>,
        servers: Entity<McpServers>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        servers.update(cx, |servers, cx| servers.add_viewer(cx));
        let subscriptions = [
            cx.observe(&servers, |_, _, cx| cx.notify()),
            cx.on_release(|this, cx| {
                this.servers
                    .update(cx, |servers, _| servers.remove_viewer());
            }),
        ];
        Self {
            view,
            servers,
            project,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn act(
        &self,
        server: &SharedString,
        action: McpAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let server = server.clone();
        self.view
            .update(cx, |view, cx| {
                view.zzed_mcp_action(server, action, window, cx)
            })
            .log_err();
        // Claude's sign-in and answers appear in the chat.
        if self.servers.read(cx).kind() == McpHelperKind::Claude {
            cx.emit(DismissEvent);
        }
    }

    fn render_server(
        &self,
        server: &McpServer,
        can_act: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = &server.name;
        let state = self.servers.read(cx);
        let busy = state.busy(name).cloned();
        let action_error = state.action_error(name).cloned();
        let (status, color) = match server.status {
            McpStatus::NeedsSignIn => ("Needs sign-in", Color::Warning),
            McpStatus::Failed => ("Failed", Color::Error),
            McpStatus::Connecting => ("Connecting…", Color::Info),
            McpStatus::Connected => ("Connected", Color::Success),
            McpStatus::Disabled => ("Off", Color::Disabled),
        };
        let detail = match (&busy, server.tools) {
            (Some(McpAction::SignIn), _) => "Waiting for sign-in in the browser…".to_string(),
            (Some(McpAction::Reconnect), _) => "Reconnecting…".to_string(),
            (_, Some(tools)) => format!("{tools} {}", pluralize("tool", tools)),
            _ => status.to_string(),
        };
        let error = action_error.or_else(|| server.error.clone());
        let is_busy = busy.is_some();
        let button = |id: &str, label: &'static str, action: McpAction, cx: &mut Context<Self>| {
            let name = name.clone();
            Button::new(SharedString::from(format!("zzed-mcp-{id}-{name}")), label)
                .label_size(LabelSize::Small)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.act(&name, action.clone(), window, cx)
                }))
        };
        let can_act = can_act && (!is_busy || busy == Some(McpAction::SignIn));
        h_flex()
            .w_full()
            .gap_2()
            .justify_between()
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .mt_1p5()
                            .flex_none()
                            .size_1p5()
                            .rounded_full()
                            .bg(color.color(cx)),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(Label::new(name.clone()).size(LabelSize::Small).truncate())
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .children(error.map(|error| {
                                Label::new(error)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Error)
                                    .line_clamp(2)
                            })),
                    ),
            )
            .when(can_act, |this| {
                this.child(
                    h_flex()
                        .flex_none()
                        .gap_1()
                        .map(|this| match server.status {
                            _ if busy == Some(McpAction::SignIn) => {
                                this.child(button("cancel", "Cancel", McpAction::CancelSignIn, cx))
                            }
                            McpStatus::NeedsSignIn if server.can_sign_in => {
                                this.child(button("sign-in", "Sign In", McpAction::SignIn, cx))
                            }
                            McpStatus::Failed | McpStatus::Connected if server.can_toggle => this
                                .child(button("reconnect", "Reconnect", McpAction::Reconnect, cx)),
                            _ => this,
                        })
                        .when(server.can_toggle && !is_busy, |this| {
                            let enabled = server.status != McpStatus::Disabled;
                            let server = name.clone();
                            this.child(
                                Switch::new(
                                    SharedString::from(format!("zzed-mcp-switch-{name}")),
                                    ToggleState::from(enabled),
                                )
                                .aria_label(format!("Use {name}"))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.act(
                                            &server,
                                            McpAction::SetEnabled(!enabled),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                            )
                        }),
                )
            })
            .into_any_element()
    }
}

impl Render for McpPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let from_zed = servers_from_zed(&self.project, cx);
        let state = self.servers.read(cx);
        let own = state.servers().map(<[McpServer]>::to_vec);
        let error = state.error().cloned();
        let is_reading = state.is_reading();
        let (agent, chat_acts) = match state.kind() {
            McpHelperKind::Claude => ("Claude Code", true),
            McpHelperKind::Droid => ("Droid", false),
        };
        // A command as the first message would become the chat's title.
        let is_empty_chat = self
            .view
            .read_with(cx, |view, cx| view.thread.read(cx).entries().is_empty())
            .unwrap_or(true);
        let can_act = !(chat_acts && is_empty_chat);
        let note = |text: SharedString| {
            Label::new(text)
                .size(LabelSize::XSmall)
                .color(Color::Muted)
                .into_any_element()
        };
        let mut rows = Vec::new();
        match &own {
            Some(servers) if servers.is_empty() => {
                rows.push(note(format!("{agent} has no servers of its own.").into()));
            }
            Some(servers) => {
                for server in servers {
                    rows.push(self.render_server(server, can_act, cx));
                }
                if !can_act {
                    rows.push(note(
                        "Actions are available after your first message.".into(),
                    ));
                }
            }
            None if is_reading => rows.push(note(format!("Asking {agent}…").into())),
            None => {}
        }
        if !from_zed.is_empty() {
            rows.push(note("From Zzed, as Zzed sees them".into()));
            for server in &from_zed {
                rows.push(self.render_server(server, false, cx));
            }
        }
        v_flex()
            .key_context("ZzedMcpPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(24.))
            .p_3()
            .gap_2()
            .child(Headline::new("MCP Servers").size(HeadlineSize::XSmall))
            .children(
                error.map(|error| Label::new(error).size(LabelSize::Small).color(Color::Error)),
            )
            .child(
                v_flex()
                    .id("zzed-mcp-server-list")
                    .max_h(rems(28.))
                    .overflow_y_scroll()
                    .gap_2()
                    .children(rows),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_connected_servers_and_problems() {
        let server = |status| McpServer {
            name: "server".into(),
            status,
            error: None,
            tools: None,
            can_toggle: true,
            can_sign_in: true,
        };
        let own = [
            server(McpStatus::Connected),
            server(McpStatus::Failed),
            server(McpStatus::NeedsSignIn),
            server(McpStatus::Disabled),
        ];
        let summary = McpSummary::new(&own, &[server(McpStatus::Connected)]);
        assert_eq!(summary.text(), "2 MCP servers connected, 2 need attention");
        assert_eq!(
            McpSummary::new(&own[..1], &[]).text(),
            "1 MCP server connected"
        );
    }

    #[gpui::test]
    async fn servers_are_read_again_only_after_mcp_commands(cx: &mut gpui::TestAppContext) {
        use acp_thread::AgentConnection as _;
        use agent_client_protocol::v1::schema as acp_v1;

        crate::conversation_view::tests::init_test(cx);
        let project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let connection = std::rc::Rc::new(acp_thread::StubAgentConnection::new());
        let thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project, PathList::default(), cx)
            })
            .await
            .expect("session");
        for (message, expected) in [
            ("/mcp reconnect first", true),
            ("What does /mcp do?", false),
            ("/mcp", true),
            ("/mcpx", false),
        ] {
            connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
                acp_v1::ContentChunk::new("Done".into()),
            )]);
            thread
                .update(cx, |thread, cx| thread.send(vec![message.into()], cx))
                .await
                .expect("answer");
            thread.read_with(cx, |thread, cx| {
                assert_eq!(ran_mcp_command(thread, cx), expected, "{message}");
            });
        }
    }
}
