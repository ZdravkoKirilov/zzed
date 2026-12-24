//! Zzed: a strip above the message editor listing the subagents this thread started.
//! Running ones show as chips, the rest sit in a menu; both scroll to the subagent's card.
//! The thread's skills (see `zzed_skills`) and its agent's MCP servers (see
//! `zzed_mcp_indicator`) follow them.

use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SubagentListing {
    pub(crate) entry_ix: usize,
    pub(crate) title: SharedString,
    pub(crate) status: SubagentStatus,
}

impl SubagentListing {
    /// Whether it gets a chip. An ACP subagent that has reported no state yet counts as
    /// running only while its parent is still working, so a subagent that never reports
    /// state does not keep a chip forever.
    fn is_active(&self, parent_is_generating: bool) -> bool {
        match self.status {
            SubagentStatus::Running => true,
            SubagentStatus::Unknown => parent_is_generating,
            SubagentStatus::Completed
            | SubagentStatus::Failed
            | SubagentStatus::Canceled
            | SubagentStatus::Idle => false,
        }
    }
}

const MAX_CHIP_TITLE_CHARS: usize = 32;

impl ThreadView {
    /// Every subagent card in this thread, in thread order, with the status its card shows.
    /// Agents that send subagents only as ordinary tool calls have none.
    pub(crate) fn zzed_subagent_listings(&self, cx: &App) -> Vec<SubagentListing> {
        let thread = self.thread.read(cx);
        let server_view = self.server_view.upgrade();
        let subagent_view = |session_id: &acp_v2::SessionId| {
            server_view
                .as_ref()?
                .read(cx)
                .as_connected()?
                .threads
                .get(session_id)
                .cloned()
        };

        thread
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(entry_ix, entry)| match entry {
                AgentThreadEntry::ToolCall(tool_call) if tool_call.is_subagent() => {
                    let subagent = tool_call
                        .subagent_session_info
                        .as_ref()
                        .and_then(|info| subagent_view(&info.session_id))
                        .map(|view| view.read(cx).thread.clone());
                    let state = SubagentCardState::for_subagent_tool_call(
                        tool_call,
                        subagent.as_ref().map(|subagent| subagent.read(cx)),
                        cx,
                    );
                    let thread_title = subagent
                        .and_then(|subagent| subagent.read(cx).title())
                        .filter(|title| !title.is_empty());
                    Some(SubagentListing {
                        entry_ix,
                        title: state.title(thread_title),
                        status: state.status,
                    })
                }
                AgentThreadEntry::SessionMessage(message) => {
                    let card = acp_subagent_card(thread, entry_ix, message, cx)?;
                    let subagent = card.subagent.read(cx);
                    let state = SubagentCardState::from_acp_subagent(subagent, card.entries);
                    let thread_title = subagent.title().filter(|title| !title.is_empty());
                    Some(SubagentListing {
                        entry_ix,
                        title: state.title(thread_title),
                        status: state.status,
                    })
                }
                _ => None,
            })
            .collect()
    }

    pub(super) fn zzed_render_subagent_strip(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_subagent() {
            return None;
        }
        let listings = self.zzed_subagent_listings(cx);
        let mcp_servers = self.zzed_render_mcp_indicator(cx);
        let skills = self.zzed_render_skills(cx);
        if listings.is_empty() && skills.is_none() && mcp_servers.is_none() {
            return None;
        }
        let parent_is_generating =
            matches!(self.thread.read(cx).status(), ThreadStatus::Generating);
        let (active, finished): (Vec<_>, Vec<_>) = listings
            .into_iter()
            .partition(|listing| listing.is_active(parent_is_generating));

        let chips = active.into_iter().map(|listing| {
            let entry_ix = listing.entry_ix;
            ButtonLike::new(("zzed-subagent-chip", entry_ix))
                .style(ButtonStyle::Outlined)
                .size(ButtonSize::Compact)
                .child(
                    h_flex()
                        .gap_1()
                        .px_0p5()
                        .child(SpinnerLabel::new().size(LabelSize::XSmall))
                        .child(
                            Label::new(truncate_title(&listing.title))
                                .size(LabelSize::XSmall)
                                .single_line(),
                        ),
                )
                .tooltip(Tooltip::text(format!("{} (running)", listing.title)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scroll_to_entry(entry_ix, cx);
                }))
                .into_any_element()
        });

        let finished_menu = (!finished.is_empty()).then(|| {
            let this = cx.weak_entity();
            let count = finished.len();
            let trigger = Button::new(
                "zzed-finished-subagents",
                format!(
                    "{count} finished subagent{}",
                    if count == 1 { "" } else { "s" }
                ),
            )
            .label_size(LabelSize::XSmall)
            .color(Color::Muted)
            .end_icon(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            );
            PopoverMenu::new("zzed-finished-subagents-menu")
                .trigger_with_tooltip(trigger, Tooltip::text("Scroll to a Finished Subagent"))
                .anchor(gpui::Anchor::BottomLeft)
                .menu(move |window, cx| {
                    let finished = finished.clone();
                    let this = this.clone();
                    Some(ContextMenu::build(
                        window,
                        cx,
                        move |mut menu, _window, _cx| {
                            for listing in finished.iter().rev() {
                                let (icon, color) = finished_status_icon(listing.status);
                                let entry_ix = listing.entry_ix;
                                let this = this.clone();
                                menu = menu.item(
                                    ContextMenuEntry::new(listing.title.clone())
                                        .icon(icon)
                                        .icon_color(color)
                                        .handler(move |_window, cx| {
                                            this.update(cx, |this, cx| {
                                                this.scroll_to_entry(entry_ix, cx)
                                            })
                                            .log_err();
                                        }),
                                );
                            }
                            menu
                        },
                    ))
                })
                .into_any_element()
        });

        Some(
            h_flex()
                .id("zzed-subagent-strip")
                .debug_selector(|| "zzed-subagent-strip".into())
                .w_full()
                .min_w_0()
                .gap_1()
                .flex_wrap()
                .children(chips)
                .children(finished_menu)
                .children(skills)
                .children(mcp_servers)
                .into_any_element(),
        )
    }
}

fn truncate_title(title: &SharedString) -> SharedString {
    if title.chars().count() <= MAX_CHIP_TITLE_CHARS {
        return title.clone();
    }
    let truncated: String = title.chars().take(MAX_CHIP_TITLE_CHARS - 1).collect();
    format!("{}…", truncated.trim_end()).into()
}

fn finished_status_icon(status: SubagentStatus) -> (IconName, Color) {
    match status {
        SubagentStatus::Completed => (IconName::Check, Color::Success),
        SubagentStatus::Failed => (IconName::Close, Color::Error),
        SubagentStatus::Canceled => (IconName::Circle, Color::Disabled),
        SubagentStatus::Idle | SubagentStatus::Running => (IconName::Circle, Color::Muted),
        SubagentStatus::Unknown => (IconName::CircleHelp, Color::Muted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(status: SubagentStatus) -> SubagentListing {
        SubagentListing {
            entry_ix: 0,
            title: "Explore".into(),
            status,
        }
    }

    #[test]
    fn only_running_subagents_get_chips_once_the_parent_stops() {
        assert!(listing(SubagentStatus::Running).is_active(false));
        assert!(listing(SubagentStatus::Unknown).is_active(true));
        assert!(!listing(SubagentStatus::Unknown).is_active(false));
        for status in [
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Canceled,
            SubagentStatus::Idle,
        ] {
            assert!(!listing(status).is_active(true));
        }
    }

    #[test]
    fn long_titles_are_shortened_for_chips() {
        let long: SharedString = "a".repeat(40).into();
        let truncated = truncate_title(&long);
        assert_eq!(truncated.chars().count(), MAX_CHIP_TITLE_CHARS);
        assert!(truncated.ends_with('…'));
        let short: SharedString = "Explore code".into();
        assert_eq!(truncate_title(&short), short);
    }
}
