//! Opens the journal from the status bar, with a dot when a pattern met in
//! this repository is due.

use gpui::{Entity, Subscription, WeakEntity, Window};
use project::DisableAiSettings;
use settings::Settings as _;
use ui::{ButtonLike, Indicator, Tooltip, prelude::*};

use super::*;

pub struct PatternJournalStatusItem {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    journal: Option<Entity<PatternJournal>>,
    _subscription: Option<Subscription>,
}

impl PatternJournalStatusItem {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let journal = PatternJournal::try_global(cx);
        Self {
            workspace: workspace.weak_handle(),
            project: workspace.project().clone(),
            _subscription: journal
                .as_ref()
                .map(|journal| cx.observe(journal, |_, _, cx| cx.notify())),
            journal,
        }
    }
}

impl Render for PatternJournalStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(journal) = self
            .journal
            .as_ref()
            .filter(|_| !DisableAiSettings::get_global(cx).disable_ai)
        else {
            return div().into_any_element();
        };
        let is_due =
            repo_name(&self.project, cx).is_some_and(|repo| journal.read(cx).has_due_in(&repo));
        let tooltip = if is_due {
            "Pattern Journal: Something Is Due"
        } else {
            "Pattern Journal"
        };
        ButtonLike::new("zzed-pattern-journal")
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        Icon::from_path(JOURNAL_ICON)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .when(is_due, |this| {
                        this.child(Indicator::dot().color(Color::Accent))
                    }),
            )
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(|this, _, window, cx| {
                this.workspace
                    .update(cx, |workspace, cx| {
                        open_journal(workspace, None, window, cx)
                    })
                    .log_err();
            }))
            .into_any_element()
    }
}

impl workspace::StatusItemView for PatternJournalStatusItem {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn workspace::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}
