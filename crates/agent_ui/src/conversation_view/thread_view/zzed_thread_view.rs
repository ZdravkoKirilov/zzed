//! Zzed additions to `ThreadView`, kept out of `thread_view.rs` so weekly
//! upstream rebases only meet one-line call sites there.

use super::*;
use crate::ReplyToSelection;
use crate::agent_images::{
    AgentImages, ImageFile, PreviewImage, open_image_preview, render_image_thumbnail,
};
use crate::agent_panel::zzed_thread_tab::zzed_explain::insert_chat_explain_chip;
use editor::zzed_explain::{ExplainCode, explain_menu};
use gpui::{
    DismissEvent, EntityId, ImageSource, MouseButton, MouseDownEvent, Pixels, anchored, deferred,
    px,
};

/// What "Reply" or "Explain" opened under a selection in an agent reply. Both
/// end in a chip in the message box; see `crate::zzed_quote`.
pub(super) struct QuoteReply {
    /// Which markdown block (one paragraph group of an agent reply) it belongs to.
    markdown_id: EntityId,
    /// Where to draw it, relative to that markdown block.
    anchor: gpui::Point<Pixels>,
    /// The selected text, as markdown.
    quote: String,
    input: QuoteInput,
    _close_subscription: Subscription,
}

enum QuoteInput {
    /// Single-line editor for the optional comment of a reply.
    Comment(Entity<Editor>),
    /// The styles to explain the selection in.
    ExplainStyle(Entity<ContextMenu>),
}

impl ThreadView {
    /// Says that a synced thread went on without this device (see `zzed_cloud_sync`).
    pub(super) fn zzed_render_continued_elsewhere(&self, cx: &App) -> Option<AnyElement> {
        if !crate::zzed_cloud_sync::continued_elsewhere(self.thread.read(cx).session_id(), cx) {
            return None;
        }
        Some(
            h_flex()
                .gap_1()
                .child(
                    Icon::new(IconName::CloudDownload)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    Label::new("Continued on another device")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .into_any_element(),
        )
    }

    /// Renames the thread from outside its title editor (a thread tab), the way
    /// finishing an edit in the title editor does.
    pub fn rename(&mut self, title: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_subagent() {
            return;
        }
        if let Some(store) = ThreadMetadataStore::try_global(cx) {
            let thread_id = self.root_thread_id;
            store.update(cx, |store, cx| {
                store.set_title_override(thread_id, title.clone(), cx);
            });
        }
        self.sync_title_editor(title.clone(), window, cx);
        self.sync_renamed_title(title, window, cx);
    }

    /// Draws either the "Reply" and "Explain" buttons under a fresh selection, or the
    /// comment box or style picker that clicking one opened.
    pub(super) fn render_quote_reply_overlay(
        &self,
        markdown: &Entity<Markdown>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(reply) = self
            .quote_reply
            .as_ref()
            .filter(|reply| reply.markdown_id == markdown.entity_id())
        {
            return Some(match &reply.input {
                QuoteInput::Comment(editor) => {
                    self.render_quote_reply_box(reply.anchor, editor.clone(), cx)
                }
                QuoteInput::ExplainStyle(menu) => {
                    Self::render_explain_style_menu(reply.anchor, menu.clone())
                }
            });
        }

        let anchor = markdown.read(cx).selection_popover_anchor()?;
        let quote = markdown.read(cx).selected_markdown()?;
        let markdown_id = markdown.entity_id();

        let explain_quote = quote.clone();

        let colors = cx.theme().colors();
        let accent = colors.text_accent;
        let popover = h_flex()
            .elevation_2(cx)
            .bg(colors
                .elevated_surface_background
                .blend(accent.opacity(0.1)))
            .border_color(accent.opacity(0.7))
            .shadow_lg()
            .p_0p5()
            .gap_0p5()
            // Mouse *down*, not click: pressing the mouse clears the markdown
            // selection, which hides these buttons before a click could finish.
            .child(
                Self::selection_popover_button("reply-to-selection", IconName::Quote, "Reply", cx)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_quote_reply(markdown_id, anchor, quote.clone(), window, cx);
                        }),
                    ),
            )
            .child(div().w_px().h_4().bg(accent.opacity(0.4)))
            .child(
                Self::selection_popover_button(
                    "explain-selection",
                    IconName::ZedAssistant,
                    "Explain",
                    cx,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_explain_menu(
                            markdown_id,
                            anchor,
                            explain_quote.clone(),
                            window,
                            cx,
                        );
                    }),
                ),
            );

        Some(Self::position_quote_overlay(
            anchor,
            popover.into_any_element(),
        ))
    }

    fn selection_popover_button(
        id: &'static str,
        icon: IconName,
        label: &'static str,
        cx: &App,
    ) -> Stateful<Div> {
        let hover_background = cx.theme().colors().text_accent.opacity(0.2);
        h_flex()
            .id(id)
            .debug_selector(move || id.to_string())
            .px_2()
            .py_1()
            .gap_1p5()
            .rounded_sm()
            .cursor_pointer()
            .hover(move |style| style.bg(hover_background))
            .child(Icon::new(icon).size(IconSize::Small).color(Color::Accent))
            .child(Label::new(label))
    }

    fn open_explain_menu(
        &mut self,
        markdown_id: EntityId,
        anchor: gpui::Point<Pixels>,
        quote: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let explain_quote = quote.clone();
        let menu = ContextMenu::build(window, cx, move |menu, _, cx| {
            explain_menu(
                menu.header("Explain"),
                move |style, window, cx| {
                    this.update(cx, |this, cx| {
                        this.add_explain_chip(&explain_quote, style, window, cx);
                    })
                    .log_err();
                },
                cx,
            )
        });
        let close_subscription =
            cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
                this.quote_reply = None;
                if menu.focus_handle(cx).contains_focused(window, cx) {
                    this.message_editor.focus_handle(cx).focus(window, cx);
                }
                cx.notify();
            });
        window.focus(&menu.focus_handle(cx), cx);
        self.quote_reply = Some(QuoteReply {
            markdown_id,
            anchor,
            quote,
            input: QuoteInput::ExplainStyle(menu),
            _close_subscription: close_subscription,
        });
        cx.notify();
    }

    fn add_explain_chip(
        &mut self,
        quote: &str,
        style: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.message_editor.read(cx).editor().clone();
        insert_chat_explain_chip(&editor, quote, style, window, cx);
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Kept inside the window, and above the rest of the thread like other menus.
    fn render_explain_style_menu(
        anchor: gpui::Point<Pixels>,
        menu: Entity<ContextMenu>,
    ) -> AnyElement {
        deferred(
            div()
                .absolute()
                .left(anchor.x)
                .top(anchor.y + px(4.))
                .child(anchored().snap_to_window_with_margin(px(8.)).child(menu)),
        )
        .with_priority(1)
        .into_any_element()
    }

    fn render_quote_reply_box(
        &self,
        anchor: gpui::Point<Pixels>,
        editor: Entity<Editor>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let box_element = h_flex()
            .key_context("AgentQuoteReplyEditor")
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                this.dismiss_quote_reply(window, cx);
            }))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.confirm_quote_reply(window, cx);
            }))
            .w(px(360.))
            .elevation_2(cx)
            .p_1p5()
            .gap_1p5()
            .child(
                Icon::new(IconName::Quote)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w_0().child(editor))
            .child(
                IconButton::new("submit-quote-reply", IconName::Return)
                    .icon_size(IconSize::XSmall)
                    .shape(ui::IconButtonShape::Square)
                    .tooltip(Tooltip::text("Add quote to message"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_quote_reply(window, cx);
                    })),
            );

        Self::position_quote_overlay(anchor, box_element.into_any_element())
    }

    /// Places `element` just below `anchor`, painted above the rest of the
    /// thread but below menus, so it can't cover the selection's context menu.
    /// The spacer gives way when the element would run off the right edge.
    fn position_quote_overlay(anchor: gpui::Point<Pixels>, element: AnyElement) -> AnyElement {
        deferred(
            h_flex()
                .absolute()
                .left_0()
                .right_0()
                .top(anchor.y + px(4.))
                .child(div().w(anchor.x).min_w_0().flex_shrink_1())
                .child(div().flex_none().occlude().child(element)),
        )
        .into_any_element()
    }

    pub(super) fn reply_to_markdown_selection(
        &mut self,
        markdown: &Entity<Markdown>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(quote) = markdown.read(cx).selected_markdown() else {
            return;
        };
        let anchor = markdown
            .read(cx)
            .selection_popover_anchor()
            .unwrap_or_default();
        self.open_quote_reply(markdown.entity_id(), anchor, quote, window, cx);
    }

    pub(super) fn open_quote_reply(
        &mut self,
        markdown_id: EntityId,
        anchor: gpui::Point<Pixels>,
        quote: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Add a comment (optional), then Enter", window, cx);
            editor
        });
        let blur_subscription = cx.subscribe_in(
            &editor,
            window,
            |this, _editor, event: &EditorEvent, _window, cx| {
                if matches!(event, EditorEvent::Blurred) {
                    this.quote_reply = None;
                    cx.notify();
                }
            },
        );
        window.focus(&editor.focus_handle(cx), cx);
        self.quote_reply = Some(QuoteReply {
            markdown_id,
            anchor,
            quote,
            input: QuoteInput::Comment(editor),
            _close_subscription: blur_subscription,
        });
        cx.notify();
    }

    fn confirm_quote_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reply) = self.quote_reply.take() else {
            return;
        };
        let QuoteInput::Comment(editor) = &reply.input else {
            return;
        };
        let comment = editor.read(cx).text(cx);
        self.message_editor.update(cx, |message_editor, cx| {
            message_editor.insert_quote_chip(&reply.quote, &comment, window, cx);
        });
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn dismiss_quote_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quote_reply.take().is_some() {
            self.message_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    /// A column of ticks over the thread's right edge, one per user prompt.
    /// Clicking a tick scrolls to its prompt; the prompt that owns the top of
    /// the viewport is drawn in the accent color.
    pub(super) fn render_message_index_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !AgentSettings::get_global(cx).message_index_strip {
            return None;
        }

        let prompts: Vec<(usize, SharedString)> = self
            .thread
            .read(cx)
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(entry_ix, entry)| match entry {
                AgentThreadEntry::UserMessage(message) => {
                    let markdown = message.content.to_markdown(cx);
                    let first_line = markdown
                        .lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .unwrap_or_default();
                    Some((entry_ix, util::truncate_and_trailoff(first_line, 80).into()))
                }
                _ => None,
            })
            .collect();
        if prompts.len() < 2 {
            return None;
        }

        let top_ix = self.list_state.logical_scroll_top().item_ix;
        let current = prompts
            .iter()
            .rposition(|(entry_ix, _)| *entry_ix <= top_ix)
            .unwrap_or(0);
        let colors = cx.theme().colors();
        let (accent, muted, hovered) = (colors.text_accent, colors.border, colors.text_muted);

        let ticks = prompts
            .into_iter()
            .enumerate()
            .map(|(n, (entry_ix, preview))| {
                let color = if n == current { accent } else { muted };
                // The row is the click target; the bar inside is what you see.
                // Rows shrink toward `min_h` once the strip hits its max height.
                h_flex()
                    .id(("message-index-tick", n))
                    .h(px(9.))
                    .min_h(px(2.))
                    .flex_shrink(1.)
                    .items_center()
                    .group("message-index-tick")
                    .cursor_pointer()
                    .tooltip(Tooltip::text(preview))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.scroll_to_entry(entry_ix, cx);
                    }))
                    .child(
                        div()
                            .w(px(14.))
                            .h(px(3.))
                            .max_h_full()
                            .rounded_xs()
                            .bg(color)
                            .group_hover("message-index-tick", move |style| style.bg(hovered)),
                    )
            });

        Some(
            v_flex()
                .id("message-index-strip")
                .absolute()
                .top_2()
                .right_4()
                .max_h(relative(0.5))
                .children(ticks)
                .into_any_element(),
        )
    }

    /// Thumbnails of a tool call's images, shown while its output is collapsed
    /// so screenshots don't hide behind the disclosure.
    pub(super) fn render_tool_call_image_thumbnails(
        &self,
        tool_call: &ToolCall,
        cx: &Context<Self>,
    ) -> AnyElement {
        let file = tool_call
            .locations
            .first()
            .map(|location| ImageFile::AbsolutePath(location.path.clone()));
        h_flex()
            .mt_1()
            .ml(rems(0.4))
            .px_3p5()
            .gap_2()
            .flex_wrap()
            .border_l_1()
            .border_color(self.tool_card_border_color(cx))
            .children(
                tool_call
                    .content()
                    .iter()
                    .filter_map(|content| content.image())
                    .map(|(image, _)| {
                        let workspace = self.workspace.clone();
                        let image = image.clone();
                        let file = file.clone();
                        render_image_thumbnail(
                            ("tool-call-image-thumbnail", image.id()),
                            ImageSource::Image(image.clone()),
                            None,
                            move |_, window, cx| {
                                let mut preview = PreviewImage::from_image(image.clone());
                                preview.file = file.clone();
                                open_image_preview(&workspace, preview, window, cx);
                            },
                            cx,
                        )
                    }),
            )
            .into_any_element()
    }

    /// Thumbnails for screenshots the agent saved to disk and mentioned by
    /// path in its reply instead of returning them as image content.
    pub(super) fn render_mentioned_images(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        content: &acp_thread::MessageContent,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let images = self.code_span_resolver.images().clone();
        let mut thumbnails = Vec::new();
        for block in content.blocks() {
            let Some(markdown) = block.markdown() else {
                continue;
            };
            let source = markdown.read(cx).source();
            if !source.contains('.') {
                continue;
            }
            for path in images.read(cx).mentioned_image_paths(source).iter() {
                let Some(location) = images.read(cx).locate(path, cx) else {
                    continue;
                };
                if images.read(cx).has_failed_to_load(&location) {
                    continue;
                }
                let source = AgentImages::image_source(&images, &location);
                let workspace = self.workspace.clone();
                let images = images.clone();
                let title = SharedString::from(path.clone());
                thumbnails.push(render_image_thumbnail(
                    SharedString::from(format!(
                        "mentioned-image-{entry_ix}-{chunk_ix}-{}",
                        thumbnails.len()
                    )),
                    source.clone(),
                    Some(title.clone()),
                    move |_, window, cx| {
                        let preview = PreviewImage {
                            source: source.clone(),
                            title: Some(title.clone()),
                            image: images.read(cx).loaded_image(&location),
                            file: Some(ImageFile::Location(location.clone())),
                        };
                        open_image_preview(&workspace, preview, window, cx);
                    },
                    cx,
                ));
            }
        }
        (!thumbnails.is_empty()).then(|| {
            h_flex()
                .gap_2()
                .flex_wrap()
                .children(thumbnails)
                .into_any_element()
        })
    }

    /// The image output itself; clicking it opens a full-size preview.
    pub(super) fn render_clickable_output_image(
        &self,
        image: Arc<gpui::Image>,
        location: Option<ToolCallLocation>,
    ) -> impl IntoElement {
        let workspace = self.workspace.clone();
        let file = location.map(|location| ImageFile::AbsolutePath(location.path));
        div()
            .id(("agent-output-image", image.id()))
            .cursor_pointer()
            .child(
                img(image.clone())
                    .max_w_96()
                    .max_h_96()
                    .object_fit(ObjectFit::ScaleDown),
            )
            .on_click(move |_, window, cx| {
                let mut preview = PreviewImage::from_image(image.clone());
                preview.file = file.clone();
                open_image_preview(&workspace, preview, window, cx);
            })
    }

    /// The context menu's "Reply to Selection" entry, which quotes the selection
    /// into the message editor, and its "Explain Selection" submenu.
    pub(super) fn reply_to_selection_menu_entry(
        menu: ContextMenu,
        entity: Entity<Self>,
        markdown_entity: Entity<Markdown>,
        selected_markdown: SharedString,
    ) -> ContextMenu {
        let explain = {
            let entity = entity.clone();
            let quote = selected_markdown.clone();
            move |style: &str, window: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| {
                    this.add_explain_chip(&quote, style, window, cx);
                });
            }
        };
        menu.entry(
            "Reply to Selection",
            Some(Box::new(ReplyToSelection)),
            move |window, cx| {
                let anchor = markdown_entity
                    .read(cx)
                    .selection_popover_anchor()
                    .unwrap_or_default();
                let quote = selected_markdown.to_string();
                let markdown_id = markdown_entity.entity_id();
                entity.update(cx, |this, cx| {
                    this.open_quote_reply(markdown_id, anchor, quote, window, cx);
                });
            },
        )
        .submenu("Explain Selection", move |menu, _, cx| {
            explain_menu(menu, explain.clone(), cx)
        })
    }

    /// "Fork from here" in the turn's footer; subagents can't be forked.
    pub(super) fn render_fork_button(
        &self,
        thread: &Entity<AcpThread>,
        entry_ix: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_subagent() {
            return None;
        }
        let fork_button = crate::agent_panel::zzed_fork_thread::render_fork_button(
            thread,
            entry_ix,
            &self.server_view,
            &self.workspace,
            cx,
        );
        let explain_again = self.server_view.upgrade().and_then(|server_view| {
            let is_last_turn = entry_ix + 1 == thread.read(cx).entries().len();
            let this = cx.weak_entity();
            crate::agent_panel::zzed_thread_tab::zzed_explain::render_explain_again(
                server_view.read(cx).thread_id,
                is_last_turn,
                move |style, window, cx| {
                    let prompt =
                        crate::agent_panel::zzed_thread_tab::zzed_explain::explain_again_prompt(
                            style, cx,
                        );
                    this.update(cx, |this, cx| {
                        let message_editor = this.message_editor.clone();
                        let was_empty = message_editor.read(cx).is_empty(cx);
                        message_editor.update(cx, |message_editor, cx| {
                            message_editor.insert_text(&prompt, window, cx)
                        });
                        // A draft of the user's own stays theirs to send.
                        if was_empty {
                            this.send(window, cx);
                        }
                    })
                    .ok();
                },
                cx,
            )
        });
        match (explain_again, fork_button) {
            (None, fork_button) => fork_button,
            (Some(explain_again), fork_button) => Some(
                h_flex()
                    .gap_1()
                    .child(explain_again)
                    .children(fork_button)
                    .into_any_element(),
            ),
        }
    }

    /// Lets a block of agent markdown answer `ReplyToSelection` and
    /// `ExplainCode`, and draw the "Reply" and "Explain" buttons or the reply
    /// box over its selection.
    pub(super) fn with_reply_to_selection(
        &self,
        element: Stateful<Div>,
        markdown: Entity<Markdown>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        element
            .on_action(cx.listener({
                let markdown = markdown.clone();
                move |this, _: &ReplyToSelection, window, cx| {
                    this.reply_to_markdown_selection(&markdown, window, cx);
                }
            }))
            .on_action(cx.listener({
                let markdown = markdown.clone();
                move |this, action: &ExplainCode, window, cx| {
                    let quote = markdown.read(cx).selected_markdown();
                    match quote.filter(|_| action.scope.is_none()) {
                        Some(quote) => match &action.style {
                            Some(style) => this.add_explain_chip(&quote, style, window, cx),
                            None => {
                                let anchor = markdown
                                    .read(cx)
                                    .selection_popover_anchor()
                                    .unwrap_or_default();
                                this.open_explain_menu(
                                    markdown.entity_id(),
                                    anchor,
                                    quote,
                                    window,
                                    cx,
                                );
                            }
                        },
                        None => cx.propagate(),
                    }
                }
            }))
            .children(self.render_quote_reply_overlay(&markdown, cx))
    }

    /// An assistant message chunk, followed by thumbnails of any screenshots
    /// its text mentions by path.
    pub(super) fn render_message_chunk_with_images(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        block: &acp_thread::MessageContent,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .id(("assistant-message-chunk", chunk_ix))
            .gap_2()
            .child(self.render_message_content(entry_ix, chunk_ix, block, window, cx))
            .children(self.render_mentioned_images(entry_ix, chunk_ix, block, cx))
            .into_any_element()
    }
}
