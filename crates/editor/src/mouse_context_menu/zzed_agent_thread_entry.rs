//! Zzed: the "Add to Agent Thread" entry, labeled with the current thread's
//! title. Choosing it sends the selection to that thread, as upstream does; the
//! button at its end opens the picker that sends it to another open thread.
//! "Explain Selection" follows it.

use std::rc::Rc;

use super::AddSelectionToThread;
use crate::Editor;
use crate::zzed_explain::ExplainCode;
use gpui::{App, Entity, FocusHandle, Global, SharedString};
use ui::{ContextMenu, IconName};
use util::truncate_and_trailoff;
use workspace::Workspace;
use zed_actions::agent::AddSelectionToThreadPicker;

/// Keeps a long title from widening the whole menu.
const MAX_TITLE_CHARS: usize = 25;

/// Returns the title of the thread `AddSelectionToThread` would use, or `None`
/// when there's no such thread or it has no title yet. Set by `agent_ui`, which
/// this crate can't depend on.
pub struct ZzedCurrentThreadTitle(pub Rc<dyn Fn(&Entity<Workspace>, &App) -> Option<SharedString>>);

impl Global for ZzedCurrentThreadTitle {}

pub(super) fn label(editor: &Editor, cx: &App) -> SharedString {
    let title = cx
        .try_global::<ZzedCurrentThreadTitle>()
        .zip(editor.workspace())
        .and_then(|(current_title, workspace)| (current_title.0)(&workspace, cx));
    match title {
        Some(title) => format!(
            "Add to “{}”",
            truncate_and_trailoff(&title, MAX_TITLE_CHARS)
        )
        .into(),
        None => "Add to Agent Thread".into(),
    }
}

pub(super) fn add(
    menu: ContextMenu,
    label: SharedString,
    editor_focus: Option<&FocusHandle>,
) -> ContextMenu {
    let Some(editor_focus) = editor_focus.cloned() else {
        return menu
            .action(label, Box::new(AddSelectionToThread))
            .action("Explain Selection", Box::new(ExplainCode::default()));
    };
    menu.end_slot_action(Box::new(AddSelectionToThreadPicker))
        .entry_with_end_slot(
            label,
            Some(Box::new(AddSelectionToThread)),
            {
                let editor_focus = editor_focus.clone();
                move |window, cx| {
                    window.focus(&editor_focus, cx);
                    window.dispatch_action(Box::new(AddSelectionToThread), cx);
                }
            },
            IconName::Ellipsis,
            "Choose Thread…".into(),
            move |window, cx| {
                // An end slot leaves its menu open, so close it here. The picker
                // action then has to start from the editor: the menu handles that
                // action itself, as its end slot action.
                window.dispatch_action(Box::new(menu::Cancel), cx);
                window.focus(&editor_focus, cx);
                window.dispatch_action(Box::new(AddSelectionToThreadPicker), cx);
            },
        )
        .action("Explain Selection", Box::new(ExplainCode::default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DisplayPoint,
        display_map::DisplayRow,
        editor_tests::init_test,
        mouse_context_menu::deploy_context_menu,
        test::{
            editor_lsp_test_context::EditorLspTestContext, editor_test_context::EditorTestContext,
        },
    };
    use gpui::{Modifiers, TestAppContext, point, px};
    use std::cell::RefCell;

    async fn open_menu(
        cx: &mut TestAppContext,
    ) -> (EditorTestContext, Rc<RefCell<Vec<&'static str>>>) {
        init_test(cx, |_| {});
        let dispatched = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            cx.on_action({
                let dispatched = dispatched.clone();
                move |_: &AddSelectionToThread, _| dispatched.borrow_mut().push("current")
            });
            cx.on_action({
                let dispatched = dispatched.clone();
                move |_: &AddSelectionToThreadPicker, _| dispatched.borrow_mut().push("picker")
            });
        });

        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("«selected textˇ»\n");
        cx.update_editor(|editor, window, cx| {
            deploy_context_menu(
                editor,
                Some(point(px(20.), px(20.))),
                DisplayPoint::new(DisplayRow(0), 2),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        (cx, dispatched)
    }

    #[gpui::test]
    async fn test_entry_adds_to_current_thread(cx: &mut TestAppContext) {
        let (mut cx, dispatched) = open_menu(cx).await;
        let entry = cx
            .debug_bounds("MENU_ITEM-Add to Agent Thread")
            .expect("the menu should have the entry");

        cx.simulate_click(entry.center(), Modifiers::default());
        cx.run_until_parked();

        assert_eq!(*dispatched.borrow(), ["current"]);
        cx.editor(|editor, _, _| assert!(editor.mouse_context_menu.is_none()));
    }

    #[gpui::test]
    async fn test_end_slot_opens_picker_and_closes_menu(cx: &mut TestAppContext) {
        let (mut cx, dispatched) = open_menu(cx).await;
        let entry = cx
            .debug_bounds("MENU_ITEM-Add to Agent Thread")
            .expect("the menu should have the entry");
        let end_slot = point(entry.right() + px(14.), entry.center().y);

        cx.simulate_mouse_move(end_slot, None, Modifiers::default());
        cx.run_until_parked();
        cx.simulate_click(end_slot, Modifiers::default());
        cx.run_until_parked();

        assert_eq!(*dispatched.borrow(), ["picker"]);
        cx.update_editor(|editor, window, _| {
            assert!(editor.mouse_context_menu.is_none());
            assert!(editor.focus_handle.is_focused(window));
        });
    }

    #[gpui::test]
    async fn test_label_names_the_current_thread(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        // This context's editor belongs to a workspace.
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;

        for (title, expected) in [
            (None, "Add to Agent Thread"),
            (Some("Fix login bug"), "Add to “Fix login bug”"),
            (
                Some("Investigate the flaky checkout tests on CI"),
                "Add to “Investigate the flaky che…”",
            ),
        ] {
            cx.update(|_, cx| {
                cx.set_global(ZzedCurrentThreadTitle(Rc::new(move |_, _| {
                    title.map(SharedString::from)
                })))
            });
            cx.update_editor(|editor, _, cx| assert_eq!(label(editor, cx), expected));
        }
    }
}
