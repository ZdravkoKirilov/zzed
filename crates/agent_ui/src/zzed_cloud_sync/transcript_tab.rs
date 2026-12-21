//! A read-only tab with the transcript of a session whose agent can't load it here.

use editor::Editor;
use gpui::{EventEmitter, FocusHandle, Focusable};
use multi_buffer::MultiBuffer;
use workspace::Item;
use workspace::item::ItemEvent;
use workspace::searchable::SearchableItemHandle;

use super::*;

enum Contents {
    Downloading,
    Ready(Entity<Editor>),
    Failed(SharedString),
}

pub(super) struct CloudTranscript {
    metadata: ThreadMetadata,
    workspace: WeakEntity<Workspace>,
    contents: Contents,
    focus_handle: FocusHandle,
    download: Task<()>,
}

pub(super) fn open(metadata: &ThreadMetadata, workspace: Entity<Workspace>, cx: &mut App) {
    let metadata = metadata.clone();
    update_in_window_of(workspace, cx, move |workspace, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let existing = workspace
                .items_of_type::<CloudTranscript>(cx)
                .find(|tab| tab.read(cx).metadata.session_id == metadata.session_id);
            if let Some(existing) = existing {
                workspace.activate_item(&existing, true, true, window, cx);
                return;
            }
            let workspace_handle = workspace.weak_handle();
            let tab = cx.new(|cx| CloudTranscript::new(metadata, workspace_handle, window, cx));
            workspace.add_item_to_active_pane(Box::new(tab), None, true, window, cx);
        });
    });
}

impl CloudTranscript {
    fn new(
        metadata: ThreadMetadata,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            metadata,
            workspace,
            contents: Contents::Downloading,
            focus_handle: cx.focus_handle(),
            download: Task::ready(()),
        };
        this.start_download(window, cx);
        this
    }

    fn start_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(session_id), Some(sync)) = (self.metadata.session_id.clone(), try_global(cx))
        else {
            return;
        };
        self.contents = Contents::Downloading;
        let turns = sync.read(cx).transcript(session_id.0.to_string(), cx);
        self.download = cx.spawn_in(window, async move |this, cx| {
            let turns = turns.await;
            this.update_in(cx, |this, window, cx| {
                this.contents = match turns {
                    Ok(turns) if turns.is_empty() => {
                        Contents::Failed("No turn of this session was uploaded yet.".into())
                    }
                    Ok(turns) => Contents::Ready(this.editor(turns.concat(), window, cx)),
                    Err(error) => {
                        Contents::Failed(format!("Could not download it: {error:#}").into())
                    }
                };
                cx.emit(ItemEvent::UpdateTab);
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn editor(
        &self,
        transcript: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Editor> {
        let buffer = cx.new(|cx| {
            let mut buffer = language::Buffer::local(transcript, cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        let markdown = self.workspace.upgrade().map(|workspace| {
            let languages = workspace.read(cx).app_state().languages.clone();
            languages.language_for_name("Markdown")
        });
        if let Some(markdown) = markdown {
            let buffer = buffer.downgrade();
            cx.spawn(async move |_, cx| {
                if let Some(markdown) = markdown.await.log_err() {
                    buffer
                        .update(cx, |buffer, cx| buffer.set_language(Some(markdown), cx))
                        .log_err();
                }
            })
            .detach();
        }
        let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
        cx.new(|cx| Editor::for_multibuffer(buffer, None, window, cx))
    }
}

impl EventEmitter<ItemEvent> for CloudTranscript {}

impl Focusable for CloudTranscript {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.contents {
            Contents::Ready(editor) => editor.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl Item for CloudTranscript {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.metadata.display_title()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::CloudDownload))
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event);
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        match &self.contents {
            Contents::Ready(editor) => Some(Box::new(editor.clone())),
            _ => None,
        }
    }
}

impl Render for CloudTranscript {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let message = |text: SharedString| {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Label::new(text).color(Color::Muted))
        };
        let contents = match &self.contents {
            Contents::Downloading => message("Downloading transcript…".into()).into_any_element(),
            Contents::Ready(editor) => editor.clone().into_any_element(),
            Contents::Failed(error) => message(error.clone())
                .child(
                    Button::new("retry-cloud-transcript", "Try Again")
                        .style(ButtonStyle::Outlined)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_download(window, cx);
                        })),
                )
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        Label::new("This session is on another device. You can read it here.")
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        Button::new("continue-cloud-session", "Continue in New Chat")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                continue_in_new_chat(
                                    &this.metadata,
                                    this.workspace.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().child(contents))
    }
}
