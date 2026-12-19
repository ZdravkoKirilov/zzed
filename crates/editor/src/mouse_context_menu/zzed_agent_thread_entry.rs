//! Zzed: the "Add to Agent Thread" entry. Choosing it sends the selection to
//! the current thread, as upstream does; the button at its end opens the picker
//! that sends it to another open thread.

use super::AddSelectionToThread;
use gpui::FocusHandle;
use ui::{ContextMenu, IconName};
use zed_actions::agent::AddSelectionToThreadPicker;

const LABEL: &str = "Add to Agent Thread";

pub(super) fn add(menu: ContextMenu, editor_focus: Option<&FocusHandle>) -> ContextMenu {
    let Some(editor_focus) = editor_focus.cloned() else {
        return menu.action(LABEL, Box::new(AddSelectionToThread));
    };
    menu.end_slot_action(Box::new(AddSelectionToThreadPicker))
        .entry_with_end_slot(
            LABEL,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DisplayPoint, display_map::DisplayRow, editor_tests::init_test,
        mouse_context_menu::deploy_context_menu, test::editor_test_context::EditorTestContext,
    };
    use gpui::{Modifiers, TestAppContext, point, px};
    use std::{cell::RefCell, rc::Rc};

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
}
