use super::*;
use ui::CommonAnimationExt;

impl GitPanel {
    pub(super) fn render_refresh_button(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.refreshing {
            return h_flex()
                .size_5()
                .justify_center()
                .child(
                    Icon::new(IconName::RotateCw)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(1),
                )
                .into_any_element();
        }
        IconButton::new("refresh-git-status", IconName::RotateCw)
            .icon_size(IconSize::Small)
            .tooltip(|_window, cx| Tooltip::for_action("Refresh Git Status", &git::Refresh, cx))
            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx)))
            .into_any_element()
    }

    /// Runs `git::Refresh`'s rescan from the panel, spinning the button until it's done.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.zzed_fetch_pull_request(cx);
        cx.notify();
        let git_store = self.project.read(cx).git_store().clone();
        let refresh = git_store.update(cx, |git_store, cx| git_store.refresh_repositories(cx));
        // Keep the spinner up long enough to be seen when the rescan is instant.
        let min_spin = cx.background_executor().timer(Duration::from_millis(400));
        cx.spawn_in(window, async move |this, cx| {
            let result = refresh.await;
            min_spin.await;
            this.update(cx, |this, cx| {
                this.refreshing = false;
                cx.notify();
            })
            .ok();
            result
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }
}
