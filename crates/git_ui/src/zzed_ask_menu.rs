//! Zzed: the dropdown behind "Explain", "Build story" and the review bar's
//! other requests to an agent. The user picks a chat, and a style for "Explain";
//! nothing happens until they confirm, and then the request waits in that
//! chat's message box.

use std::{cell::RefCell, rc::Rc};

use editor::zzed_explain::{explain_styles, last_explain_style};
use gpui::{App, Entity, SharedString, TaskExt as _, WeakEntity, Window};
use ui::{ContextMenu, IconPosition, PopoverMenu, Tooltip, prelude::*};
use util::truncate_and_trailoff;
use workspace::Workspace;

use crate::zzed_review_view::{ZzedAgentThread, ZzedAgentThreads};

/// Keeps a long title from widening the menu.
const MAX_THREAD_TITLE_CHARS: usize = 40;

/// Not the key of any open chat, so the request goes to the agent panel.
const NO_THREAD: &str = "none";

#[derive(Clone, Debug, PartialEq)]
pub struct AskChoice {
    /// The explain style; empty when the menu doesn't offer styles.
    pub style: SharedString,
    /// The [`ZzedAgentThread::key`] of the chat.
    pub thread: SharedString,
}

/// Which styles the menu offers.
#[derive(Clone, Copy, PartialEq)]
pub enum AskStyles {
    None,
    Explain,
}

/// Starts with the last used chat and style picked, or `style` if given.
pub fn build_ask_menu(
    threads: Vec<ZzedAgentThread>,
    styles: AskStyles,
    style: Option<String>,
    on_confirm: impl Fn(AskChoice, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    let choice = Rc::new(RefCell::new(AskChoice {
        style: match styles {
            AskStyles::None => SharedString::default(),
            AskStyles::Explain => style.unwrap_or_else(|| last_explain_style(cx)).into(),
        },
        thread: threads
            .iter()
            .find(|thread| thread.is_current)
            .or(threads.first())
            .map_or(NO_THREAD.into(), |thread| thread.key.clone()),
    }));
    let on_confirm = Rc::new(on_confirm);

    ContextMenu::build_persistent(window, cx, move |mut menu, _, cx| {
        let chosen = choice.borrow().clone();
        if styles == AskStyles::Explain {
            menu = menu.header("Style");
            for style in explain_styles(cx) {
                let choice = choice.clone();
                let name = style.name;
                menu = menu.toggleable_entry(
                    name.clone(),
                    chosen.style == name,
                    IconPosition::Start,
                    None,
                    move |_, _| choice.borrow_mut().style = name.clone(),
                );
            }
            menu = menu.separator();
        }
        menu = menu.header("Chat");
        if threads.is_empty() {
            menu = menu.label("The agent panel");
        }
        for thread in &threads {
            let choice = choice.clone();
            let key = thread.key.clone();
            let title = truncate_and_trailoff(&thread.title, MAX_THREAD_TITLE_CHARS);
            menu = menu.toggleable_entry(
                if thread.is_current {
                    format!("{title} (last used)")
                } else {
                    title
                },
                chosen.thread == key,
                IconPosition::Start,
                None,
                move |_, _| choice.borrow_mut().thread = key.clone(),
            );
        }
        let choice = choice.clone();
        let on_confirm = on_confirm.clone();
        menu.separator().custom_entry(
            |_, cx| {
                let accent = cx.theme().colors().text_accent;
                h_flex()
                    .debug_selector(|| "zzed-ask-confirm".to_string())
                    .w_full()
                    .py_0p5()
                    .justify_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(accent.opacity(0.7))
                    .bg(accent.opacity(0.15))
                    .child(Label::new("Add to chat"))
                    .into_any_element()
            },
            move |window, cx| {
                window.dispatch_action(Box::new(menu::Cancel), cx);
                let choice = choice.borrow().clone();
                let on_confirm = on_confirm.clone();
                // A task, so it runs once the menu has closed and given the
                // focus back; the chat's message box takes it after that.
                window
                    .spawn(cx, async move |cx| {
                        cx.update(|window, cx| on_confirm(choice, window, cx))
                    })
                    .detach_and_log_err(cx);
            },
        )
    })
}

/// A review bar button that opens the menu, with the chats of `workspace`.
pub(crate) fn render_ask_button(
    id: &'static str,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    styles: AskStyles,
    workspace: Option<WeakEntity<Workspace>>,
    on_confirm: impl Fn(AskChoice, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_confirm = Rc::new(on_confirm);
    let label = label.into();
    let tooltip = tooltip.into();
    let menu = PopoverMenu::new(id)
        // Not a tooltip on the button itself, which would cover the open menu.
        .trigger_with_tooltip(
            Button::new(SharedString::from(format!("{id}-trigger")), label)
                .label_size(LabelSize::Small)
                .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            Tooltip::text(tooltip),
        )
        .menu(move |window, cx| {
            let threads = workspace
                .as_ref()
                .and_then(|workspace| workspace.upgrade())
                .zip(cx.try_global::<ZzedAgentThreads>())
                .map(|(workspace, threads)| (threads.0)(&workspace, cx))
                .unwrap_or_default();
            let on_confirm = on_confirm.clone();
            Some(build_ask_menu(
                threads,
                styles,
                None,
                move |choice, window, cx| on_confirm(choice, window, cx),
                window,
                cx,
            ))
        });
    div()
        .debug_selector(|| id.to_string())
        .child(menu)
        .into_any_element()
}
