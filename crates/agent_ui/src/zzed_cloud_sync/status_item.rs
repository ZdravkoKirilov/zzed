//! The status bar item: when sessions were last synced, a spinner while they are, and a
//! warning when they can't be. Hidden while sync is off.

use ui::{ButtonLike, CommonAnimationExt as _, Tooltip};

use super::*;

/// In its own folder because upstream wants an `IconName` for every file in `icons`.
const CLOUD_ICON: &str = "icons/zzed/cloud.svg";

#[derive(Clone, Debug, PartialEq)]
pub(super) enum SyncStatus {
    Idle {
        last_synced: Option<DateTime<Utc>>,
    },
    Syncing {
        waiting: usize,
    },
    /// The last request failed, and is tried again without the user.
    Failing {
        error: SharedString,
        waiting: usize,
    },
    /// Only the user can fix it.
    Paused {
        reason: SharedString,
    },
}

impl SyncStatus {
    pub(super) fn describe(&self, now: DateTime<Utc>) -> String {
        match self {
            Self::Idle { last_synced: None } => "Cloud sync: not synced yet".to_string(),
            Self::Idle {
                last_synced: Some(last_synced),
            } => match now.signed_duration_since(*last_synced).num_minutes() {
                ..=0 => "Last synced just now".to_string(),
                minutes @ 1..=59 => format!("Last synced {minutes} min ago"),
                minutes => format!("Last synced {} h ago", minutes / 60),
            },
            Self::Syncing { waiting: 0 } => "Syncing sessions…".to_string(),
            Self::Syncing { waiting } => format!("Syncing sessions… {}", uploads(*waiting)),
            Self::Failing { error, waiting: 0 } => format!("{error}. Retrying."),
            Self::Failing { error, waiting } => {
                format!("{error}. {}, retrying.", uploads(*waiting))
            }
            Self::Paused { reason } => format!("Cloud sync paused. {reason}"),
        }
    }
}

fn uploads(waiting: usize) -> String {
    match waiting {
        1 => "1 upload waiting".to_string(),
        waiting => format!("{waiting} uploads waiting"),
    }
}

impl CloudSync {
    /// `None` while sync is off.
    pub(super) fn status(&self) -> Option<SyncStatus> {
        self.database_url.as_ref()?;
        let waiting = self.state.waiting_jobs();
        Some(if let Some(reason) = self.paused.clone() {
            SyncStatus::Paused { reason }
        } else if let Some(error) = self.last_error.clone() {
            SyncStatus::Failing { error, waiting }
        } else if self.is_working {
            SyncStatus::Syncing { waiting }
        } else {
            SyncStatus::Idle {
                last_synced: self.last_synced,
            }
        })
    }
}

pub struct CloudSyncStatusItem {
    workspace: WeakEntity<Workspace>,
    sync: Option<Entity<CloudSync>>,
    _subscription: Option<Subscription>,
}

impl CloudSyncStatusItem {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let sync = try_global(cx);
        Self {
            workspace: workspace.weak_handle(),
            _subscription: sync
                .as_ref()
                .map(|sync| cx.observe(sync, |_, _, cx| cx.notify())),
            sync,
        }
    }

    fn clicked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sync) = &self.sync else {
            return;
        };
        if sync.read(cx).paused.is_some() {
            self.workspace
                .update(cx, |workspace, cx| {
                    configure_modal::open(workspace, window, cx)
                })
                .log_err();
        } else {
            sync.update(cx, |sync, cx| sync.sync_now(cx));
        }
    }
}

impl Render for CloudSyncStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((sync, status)) = self
            .sync
            .clone()
            .and_then(|sync| Some((sync.clone(), sync.read(cx).status()?)))
        else {
            return div().into_any_element();
        };
        let cloud = Icon::from_path(CLOUD_ICON).size(IconSize::Small);
        let icon = match status {
            SyncStatus::Idle { .. } => cloud.color(Color::Muted).into_any_element(),
            SyncStatus::Syncing { .. } => Icon::new(IconName::ArrowCircle)
                .size(IconSize::Small)
                .color(Color::Muted)
                .with_rotate_animation(2)
                .into_any_element(),
            SyncStatus::Failing { .. } | SyncStatus::Paused { .. } => {
                cloud.color(Color::Warning).into_any_element()
            }
        };
        ButtonLike::new("zzed-cloud-sync-status")
            .child(icon)
            // Built when it's shown, so that the minutes are right.
            .tooltip(move |_, cx| {
                let text = sync
                    .read(cx)
                    .status()
                    .map(|status| status.describe(Utc::now()))
                    .unwrap_or_default();
                Tooltip::simple(text, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| this.clicked(window, cx)))
            .into_any_element()
    }
}

impl workspace::StatusItemView for CloudSyncStatusItem {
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
