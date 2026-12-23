use std::rc::Rc;

use gpui::{App, Context, WeakEntity, Window};
use ui::ContextMenu;

use super::Pane;
use crate::Workspace;

impl Pane {
    pub(super) fn has_tab_bar(&self, cx: &Context<Self>) -> bool {
        self.active_item().is_some() || self.shows_empty_tab_bar(cx)
    }

    /// Whether this pane has no tabs but still shows its tab bar, so that the
    /// "+" menu stays reachable. Only the workspace's center panes do: terminal
    /// and debugger panes share `Pane` but have their own empty states.
    pub(super) fn shows_empty_tab_bar(&self, cx: &Context<Self>) -> bool {
        self.active_item().is_none()
            && self
                .workspace
                .upgrade()
                .is_some_and(|workspace| workspace.read(cx).panes().contains(&cx.entity()))
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Pane, Workspace,
        dock::{DockPosition, test::TestPanel},
        item::{ItemHandle as _, test::TestItem},
    };
    use gpui::{
        Action as _, AppContext as _, Entity, Focusable as _, Modifiers, TestAppContext,
        VisualTestContext,
    };
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use theme::LoadThemes;

    async fn empty_workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<Pane>, &mut VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        cx.run_until_parked();
        (workspace, pane, cx)
    }

    #[gpui::test]
    async fn test_new_item_menu_opens_after_last_tab_closes(cx: &mut TestAppContext) {
        let (_workspace, pane, cx) = empty_workspace(cx).await;
        let item = pane.update_in(cx, |pane, window, cx| {
            let item = Box::new(cx.new(TestItem::new));
            pane.add_item(item.clone(), true, true, None, window, cx);
            item
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Plus").is_some());

        pane.update_in(cx, |pane, window, cx| {
            pane.remove_item(item.item_id(), false, false, window, cx);
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| assert_eq!(pane.items_len(), 0));

        let plus = cx.debug_bounds("ICON-Plus").expect("plus button");
        cx.simulate_click(plus.center(), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-New File").is_some());
    }

    #[gpui::test]
    async fn test_plus_stays_when_empty_pane_loses_focus(cx: &mut TestAppContext) {
        let (workspace, pane, cx) = empty_workspace(cx).await;
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
            panel
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(panel.focus_handle(cx).is_focused(window));
            assert!(!pane.focus_handle(cx).contains_focused(window, cx));
        });
        assert!(cx.debug_bounds("ICON-Plus").is_some());
    }

    #[gpui::test]
    async fn test_empty_pane_respects_hidden_tab_bar(cx: &mut TestAppContext) {
        let (_workspace, _pane, cx) = empty_workspace(cx).await;
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.tab_bar.get_or_insert_default().show = Some(false);
            });
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Plus").is_none());
    }

    #[gpui::test]
    async fn test_only_center_panes_show_an_empty_tab_bar(cx: &mut TestAppContext) {
        let (workspace, center_pane, cx) = empty_workspace(cx).await;
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            let weak_workspace = workspace.weak_handle();
            let project = workspace.project().clone();
            cx.new(|cx| {
                Pane::new(
                    weak_workspace,
                    project,
                    Default::default(),
                    None,
                    crate::NewFile.boxed_clone(),
                    false,
                    window,
                    cx,
                )
            })
        });
        center_pane.update(cx, |pane, cx| assert!(pane.shows_empty_tab_bar(cx)));
        other_pane.update(cx, |pane, cx| assert!(!pane.shows_empty_tab_bar(cx)));
    }
}

/// Extra entries for the tab bar's "+" menu, registered by crates that
/// `workspace` can't depend on (agent_ui).
pub struct ZzedNewItemMenuExtension(
    pub Rc<dyn Fn(ContextMenu, &WeakEntity<Workspace>, &mut Window, &mut App) -> ContextMenu>,
);

impl gpui::Global for ZzedNewItemMenuExtension {}
