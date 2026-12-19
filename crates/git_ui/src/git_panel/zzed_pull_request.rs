//! Zzed: the current branch's GitHub pull request in the git panel's footer,
//! with its CI checks and merge actions. Like the diff review's "Viewed" sync,
//! it talks to GitHub through the `gh` CLI, on this machine or else on the
//! SSH or WSL host of the project (see `GitHubCli`).

use super::*;
use crate::zzed_github_viewed::{self, GitHubCli, GitHubRepo};
use anyhow::{Result, anyhow};
use gpui::Stateful;
use serde_json::Value;
use ui::CommonAnimationExt;

const POLL_WHILE_PENDING: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(super) struct ZzedPullRequest {
    key: Option<LookupKey>,
    status: LookupStatus,
    merge_method: Option<MergeMethod>,
    pending_action: Option<SharedString>,
    fetch_task: Option<Task<()>>,
    poll_task: Option<Task<()>>,
    action_task: Option<Task<()>>,
    menu_handle: PopoverMenuHandle<ContextMenu>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LookupKey {
    repos: Vec<GitHubRepo>,
    branch: String,
    head_sha: Option<String>,
    /// Part of the key so a push (ahead drops to zero) looks the pull request up again.
    ahead: Option<u32>,
}

#[derive(Default)]
enum LookupStatus {
    #[default]
    Off,
    Loading,
    Found(PullRequest),
    NoPullRequest {
        default_branch: Option<String>,
    },
    Failed(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    const ALL: [MergeMethod; 3] = [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase];

    fn from_api(name: &str) -> Option<Self> {
        match name {
            "MERGE" => Some(Self::Merge),
            "SQUASH" => Some(Self::Squash),
            "REBASE" => Some(Self::Rebase),
            _ => None,
        }
    }

    fn api_name(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Squash => "SQUASH",
            Self::Rebase => "REBASE",
        }
    }

    fn button_label(self) -> &'static str {
        match self {
            Self::Merge => "Merge",
            Self::Squash => "Squash and Merge",
            Self::Rebase => "Rebase and Merge",
        }
    }

    fn menu_label(self) -> &'static str {
        match self {
            Self::Merge => "Create a Merge Commit",
            Self::Squash => "Squash and Merge",
            Self::Rebase => "Rebase and Merge",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckState {
    Passed,
    Failed,
    Pending,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Check {
    name: String,
    state: CheckState,
    url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PullRequestState {
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Debug)]
struct PullRequest {
    id: String,
    number: u64,
    title: String,
    url: String,
    state: PullRequestState,
    is_draft: bool,
    base_branch: String,
    head_oid: String,
    /// GitHub's `mergeStateStatus`: CLEAN, UNSTABLE, HAS_HOOKS, BLOCKED, BEHIND, DIRTY, DRAFT or UNKNOWN.
    merge_state: String,
    review_decision: Option<String>,
    auto_merge: Option<MergeMethod>,
    can_enable_auto_merge: bool,
    can_disable_auto_merge: bool,
    /// Write access to the repository; without it GitHub refuses every action here.
    viewer_can_write: bool,
    /// The repository's "Allow auto-merge" setting, off by default on GitHub.
    auto_merge_allowed: bool,
    allowed_methods: Vec<MergeMethod>,
    default_method: MergeMethod,
    checks: Vec<Check>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PullRequestAction {
    Merge(MergeMethod),
    EnableAutoMerge(MergeMethod),
    DisableAutoMerge,
    MarkReadyForReview,
    UpdateBranch,
}

impl PullRequest {
    fn can_merge_now(&self) -> bool {
        self.state == PullRequestState::Open
            && !self.is_draft
            && matches!(
                self.merge_state.as_str(),
                "CLEAN" | "UNSTABLE" | "HAS_HOOKS"
            )
    }

    fn checks_pending(&self) -> bool {
        self.checks
            .iter()
            .any(|check| check.state == CheckState::Pending)
    }

    /// The action the main button runs, or why there is none.
    fn primary_action(
        &self,
        method: MergeMethod,
    ) -> std::result::Result<PullRequestAction, SharedString> {
        if self.auto_merge.is_some() && self.can_disable_auto_merge {
            return Ok(PullRequestAction::DisableAutoMerge);
        }
        if self.is_draft {
            return Ok(PullRequestAction::MarkReadyForReview);
        }
        if self.can_merge_now() {
            return Ok(PullRequestAction::Merge(method));
        }
        match self.merge_state.as_str() {
            "DIRTY" => Err(format!("Resolve the conflicts with {} first", self.base_branch).into()),
            "BEHIND" => Ok(PullRequestAction::UpdateBranch),
            _ if self.can_enable_auto_merge => Ok(PullRequestAction::EnableAutoMerge(method)),
            _ if !self.auto_merge_allowed => Err(format!(
                "{}. Auto-merge is turned off for this repository.",
                self.blocked_reason()
            )
            .into()),
            _ => Err(self.blocked_reason()),
        }
    }

    /// `https://github.com/owner/repo/settings`, from the pull request's URL.
    fn repository_settings_url(&self) -> Option<String> {
        let (repository_url, _) = self.url.rsplit_once("/pull/")?;
        Some(format!("{repository_url}/settings#merge-button-settings"))
    }

    fn blocked_reason(&self) -> SharedString {
        match self.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => return "Changes were requested".into(),
            Some("REVIEW_REQUIRED") => return "A review is required".into(),
            _ => {}
        }
        if self
            .checks
            .iter()
            .any(|check| check.state == CheckState::Failed)
        {
            "Required checks are failing".into()
        } else if self.checks_pending() {
            "Waiting for required checks".into()
        } else if self.merge_state == "UNKNOWN" {
            "GitHub is still working out whether this can merge".into()
        } else {
            "Blocked by the branch's protection rules".into()
        }
    }
}

impl PullRequestAction {
    fn label(self) -> SharedString {
        match self {
            Self::Merge(method) => method.button_label().into(),
            Self::EnableAutoMerge(_) => "Enable Auto-merge".into(),
            Self::DisableAutoMerge => "Cancel Auto-merge".into(),
            Self::MarkReadyForReview => "Ready for Review".into(),
            Self::UpdateBranch => "Update Branch".into(),
        }
    }

    fn pending_label(self) -> SharedString {
        match self {
            Self::Merge(_) => "Merging…".into(),
            Self::EnableAutoMerge(_) => "Enabling auto-merge…".into(),
            Self::DisableAutoMerge => "Cancelling auto-merge…".into(),
            Self::MarkReadyForReview => "Marking ready…".into(),
            Self::UpdateBranch => "Updating branch…".into(),
        }
    }
}

impl GitPanel {
    /// Looks the pull request up again when the branch, its head or its
    /// push state changed. Cheap enough to run on every panel update.
    pub(super) fn zzed_sync_pull_request(&mut self, cx: &mut Context<Self>) {
        let key = self
            .project
            .read(cx)
            .active_repository(cx)
            .and_then(|repository| {
                let repository = repository.read(cx);
                let (repos, branch) = zzed_github_viewed::github_target(repository);
                let branch = branch?;
                if repos.is_empty() {
                    return None;
                }
                let local_branch = repository.branch.as_ref();
                Some(LookupKey {
                    repos,
                    branch,
                    head_sha: local_branch
                        .and_then(|branch| branch.most_recent_commit.as_ref())
                        .map(|commit| commit.sha.to_string()),
                    ahead: local_branch
                        .and_then(|branch| branch.upstream.as_ref())
                        .and_then(|upstream| match &upstream.tracking {
                            UpstreamTracking::Tracked(status) => Some(status.ahead),
                            UpstreamTracking::Gone => None,
                        }),
                })
            });
        let state = &mut self.zzed_pull_request;
        if state.key == key {
            return;
        }
        let branch_changed = state.key.as_ref().map(|key| (&key.repos, &key.branch))
            != key.as_ref().map(|key| (&key.repos, &key.branch));
        state.key = key;
        if branch_changed {
            state.merge_method = None;
            state.pending_action = None;
            state.action_task = None;
            state.status = LookupStatus::Off;
        }
        self.zzed_fetch_pull_request(cx);
    }

    pub(super) fn zzed_fetch_pull_request(&mut self, cx: &mut Context<Self>) {
        let github = GitHubCli::for_project(self.project.read(cx), cx);
        let state = &mut self.zzed_pull_request;
        state.poll_task = None;
        let Some(key) = state.key.clone() else {
            state.status = LookupStatus::Off;
            state.fetch_task = None;
            cx.notify();
            return;
        };
        if matches!(state.status, LookupStatus::Off) {
            state.status = LookupStatus::Loading;
        }
        state.fetch_task = Some(cx.spawn(async move |this, cx| {
            let result = find_pull_request(&github, &key).await;
            this.update(cx, |this, cx| {
                let state = &mut this.zzed_pull_request;
                if state.key.as_ref() != Some(&key) {
                    return;
                }
                state.fetch_task = None;
                state.status = match result {
                    Ok(status) => status,
                    Err(error) => {
                        log::warn!("Zzed: couldn't look up the pull request: {error:#}");
                        LookupStatus::Failed(error.to_string().into())
                    }
                };
                this.zzed_schedule_pull_request_poll(cx);
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn zzed_schedule_pull_request_poll(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.zzed_pull_request;
        let interval = match &state.status {
            LookupStatus::Found(pull_request) if pull_request.state != PullRequestState::Open => {
                return;
            }
            LookupStatus::Found(pull_request)
                if pull_request.checks_pending() || pull_request.merge_state == "UNKNOWN" =>
            {
                POLL_WHILE_PENDING
            }
            LookupStatus::Off => return,
            _ => POLL_INTERVAL,
        };
        state.poll_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(interval).await;
            this.update(cx, |this, cx| this.zzed_fetch_pull_request(cx))
                .log_err();
        }));
    }

    fn zzed_run_pull_request_action(
        &mut self,
        action: PullRequestAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let LookupStatus::Found(pull_request) = &self.zzed_pull_request.status else {
            return;
        };
        if self.zzed_pull_request.pending_action.is_some() {
            return;
        }
        let pull_request = pull_request.clone();
        let confirmation = match action {
            PullRequestAction::Merge(method) => Some((
                format!(
                    "{} #{} into {}?",
                    method.button_label(),
                    pull_request.number,
                    pull_request.base_branch
                ),
                "Merge",
            )),
            PullRequestAction::EnableAutoMerge(method) => Some((
                format!(
                    "Enable auto-merge for #{}? GitHub will {} it into {} once it's ready.",
                    pull_request.number,
                    method.button_label().to_lowercase(),
                    pull_request.base_branch
                ),
                "Enable Auto-merge",
            )),
            _ => None,
        };
        let unpushed_note = self
            .zzed_pull_request
            .key
            .as_ref()
            .filter(|key| key.head_sha.as_deref() != Some(pull_request.head_oid.as_str()))
            .map(|key| match key.ahead {
                Some(ahead) if ahead > 0 => format!(
                    "{ahead} local commit{} on this branch {} not pushed and won't be included.",
                    if ahead == 1 { "" } else { "s" },
                    if ahead == 1 { "is" } else { "are" },
                ),
                _ => "Your local branch differs from the pull request's head.".to_string(),
            });
        let detail = [Some(pull_request.title.clone()), unpushed_note]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
        let prompt = confirmation.map(|(message, confirm_label)| {
            window.prompt(
                PromptLevel::Info,
                &message,
                Some(&detail),
                &[confirm_label, "Cancel"],
                cx,
            )
        });

        let github = GitHubCli::for_project(self.project.read(cx), cx);
        self.zzed_pull_request.action_task = Some(cx.spawn(async move |this, cx| {
            if let Some(prompt) = prompt
                && prompt.await.ok() != Some(0)
            {
                return;
            }
            let Ok(()) = this.update(cx, |this, cx| {
                this.zzed_pull_request.pending_action = Some(action.pending_label());
                cx.notify();
            }) else {
                return;
            };
            let result = run_action(&github, &pull_request, action).await;
            this.update(cx, |this, cx| {
                this.zzed_pull_request.pending_action = None;
                this.zzed_pull_request.action_task = None;
                if let Err(error) = result {
                    this.show_error_toast(action.label(), error, cx);
                }
                this.zzed_fetch_pull_request(cx);
            })
            .log_err();
        }));
    }

    pub(super) fn zzed_render_pull_request(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.zzed_pull_request;
        let row = h_flex()
            .id("zzed-pull-request")
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .justify_between()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant);
        match &state.status {
            LookupStatus::Off | LookupStatus::Loading => None,
            LookupStatus::NoPullRequest { default_branch } => {
                let branch = state.key.as_ref().map(|key| key.branch.as_str());
                let on_default_branch =
                    default_branch.is_some() && default_branch.as_deref() == branch;
                if on_default_branch || self.create_pull_request_url(cx).is_err() {
                    return None;
                }
                Some(
                    row.child(
                        h_flex()
                            .gap_1()
                            .child(
                                Icon::new(IconName::PullRequest)
                                    .size(IconSize::Small)
                                    .color(Color::Disabled),
                            )
                            .child(
                                Label::new("No pull request")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Button::new("zzed-create-pull-request", "Create")
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text("Create a Pull Request on GitHub"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(zed_actions::git::CreatePullRequest),
                                    cx,
                                );
                            }),
                    )
                    .into_any_element(),
                )
            }
            LookupStatus::Failed(error) => {
                let error = error.clone();
                let (icon, color, label) = match setup_hint(&error) {
                    Some(hint) => (IconName::PullRequest, Color::Disabled, hint),
                    None => (
                        IconName::Warning,
                        Color::Warning,
                        "Couldn't check GitHub for a pull request",
                    ),
                };
                Some(
                    row.child(
                        h_flex()
                            .id("zzed-pull-request-error")
                            .min_w_0()
                            .gap_1()
                            .child(Icon::new(icon).size(IconSize::Small).color(color))
                            .child(
                                Label::new(label)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                            .tooltip(Tooltip::text(error)),
                    )
                    .child(
                        IconButton::new("zzed-pull-request-retry", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Try Again"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.zzed_fetch_pull_request(cx);
                            })),
                    )
                    .into_any_element(),
                )
            }
            LookupStatus::Found(pull_request) => {
                Some(self.render_found_pull_request(row, pull_request, cx))
            }
        }
    }

    fn render_found_pull_request(
        &self,
        row: Stateful<Div>,
        pull_request: &PullRequest,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (state_color, state_label) = match pull_request.state {
            PullRequestState::Merged => (Color::Accent, Some("Merged")),
            PullRequestState::Closed => (Color::Error, Some("Closed")),
            PullRequestState::Open if pull_request.is_draft => (Color::Muted, Some("Draft")),
            PullRequestState::Open => (Color::Success, None),
        };
        let url = pull_request.url.clone();
        let tooltip_title: SharedString = format!("Open #{} on GitHub", pull_request.number).into();
        let tooltip_meta: SharedString = match pull_request.auto_merge {
            Some(method) => format!(
                "Auto-merge on: GitHub will {} into {} once it's ready",
                method.button_label().to_lowercase(),
                pull_request.base_branch
            ),
            None => format!("Into {}", pull_request.base_branch),
        }
        .into();
        let link = ButtonLike::new("zzed-pull-request-link")
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1()
                    .child(
                        Icon::new(IconName::PullRequest)
                            .size(IconSize::Small)
                            .color(state_color),
                    )
                    .child(
                        Label::new(format!("#{}", pull_request.number))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(pull_request.title.clone())
                            .size(LabelSize::Small)
                            .truncate(),
                    ),
            )
            .tooltip(move |_, cx| {
                Tooltip::with_meta(tooltip_title.clone(), None, tooltip_meta.clone(), cx)
            })
            .on_click(move |_, _, cx| cx.open_url(&url));

        let actions = h_flex()
            .flex_shrink_0()
            .gap_1()
            .children(self.render_checks(pull_request))
            .when(pull_request.auto_merge.is_some(), |this| {
                this.child(
                    Label::new("Auto-merge")
                        .size(LabelSize::Small)
                        .color(Color::Accent),
                )
            })
            .when_some(state_label, |this, label| {
                this.child(Label::new(label).size(LabelSize::Small).color(state_color))
            })
            .when(
                pull_request.state == PullRequestState::Open && pull_request.viewer_can_write,
                |this| this.child(self.render_merge_button(pull_request, cx)),
            );

        row.child(div().flex_1().min_w_0().child(link))
            .child(actions)
            .into_any_element()
    }

    fn render_checks(&self, pull_request: &PullRequest) -> Option<AnyElement> {
        if pull_request.checks.is_empty() {
            return None;
        }
        let count = |state| {
            pull_request
                .checks
                .iter()
                .filter(|check| check.state == state)
                .count()
        };
        let failed = count(CheckState::Failed);
        let pending = count(CheckState::Pending);
        let passed = count(CheckState::Passed);
        let (icon, color, label) = if failed > 0 {
            (IconName::XCircle, Color::Error, format!("{failed} failing"))
        } else if pending > 0 {
            (
                IconName::LoadCircle,
                Color::Warning,
                format!("{pending} pending"),
            )
        } else {
            (IconName::Check, Color::Success, format!("{passed} passed"))
        };
        let icon = Icon::new(icon).size(IconSize::Small).color(color);
        let icon = if failed == 0 && pending > 0 {
            icon.with_rotate_animation(2).into_any_element()
        } else {
            icon.into_any_element()
        };
        let checks = pull_request.checks.clone();
        Some(
            PopoverMenu::new("zzed-pull-request-checks")
                .trigger_with_tooltip(
                    ButtonLike::new("zzed-pull-request-checks-button").child(
                        h_flex()
                            .gap_0p5()
                            .child(icon)
                            .child(Label::new(label).size(LabelSize::Small).color(color)),
                    ),
                    Tooltip::text("Show CI Checks"),
                )
                .anchor(Anchor::BottomRight)
                .menu(move |window, cx| {
                    let checks = checks.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        add_checks(menu, checks)
                    }))
                })
                .into_any_element(),
        )
    }

    fn zzed_merge_method(&self, pull_request: &PullRequest) -> MergeMethod {
        self.zzed_pull_request
            .merge_method
            .filter(|method| pull_request.allowed_methods.contains(method))
            .unwrap_or(pull_request.default_method)
    }

    fn render_merge_button(
        &self,
        pull_request: &PullRequest,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.zzed_pull_request;
        if let Some(pending) = &state.pending_action {
            return h_flex()
                .gap_1()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .child(
                    Label::new(pending.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }
        let method = self.zzed_merge_method(pull_request);
        let primary = pull_request.primary_action(method);
        let (label, disabled_reason) = match &primary {
            Ok(action) => (action.label(), None),
            Err(reason) => (
                MergeMethod::button_label(method).into(),
                Some(reason.clone()),
            ),
        };
        let left = ButtonLike::new_rounded_left("zzed-pull-request-merge")
            .layer(ElevationIndex::ModalSurface)
            .size(ButtonSize::Compact)
            .disabled(primary.is_err())
            .child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .color(if primary.is_err() {
                        Color::Disabled
                    } else {
                        Color::Default
                    })
                    .mr_0p5(),
            )
            .when_some(disabled_reason, |this, reason| {
                this.tooltip(Tooltip::text(reason))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Ok(action) = primary {
                    this.zzed_run_pull_request_action(action, window, cx);
                }
            }));

        let panel = cx.weak_entity();
        let pull_request = pull_request.clone();
        let menu = PopoverMenu::new("zzed-pull-request-menu")
            .trigger(crate::render_split_button_chevron_trigger(
                "zzed-pull-request-menu-trigger",
                state.menu_handle.is_deployed(),
            ))
            .with_handle(state.menu_handle.clone())
            .anchor(Anchor::BottomRight)
            .menu(move |window, cx| {
                let panel = panel.clone();
                let pull_request = pull_request.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    add_actions(menu, &panel, &pull_request, method)
                }))
            })
            .into_any_element();

        SplitButton::new(left, menu).into_any_element()
    }
}

fn add_checks(mut menu: ContextMenu, checks: Vec<Check>) -> ContextMenu {
    menu = menu.header("Checks");
    for check in checks {
        let (icon, color) = match check.state {
            CheckState::Passed => (IconName::Check, Color::Success),
            CheckState::Failed => (IconName::XCircle, Color::Error),
            CheckState::Pending => (IconName::Circle, Color::Warning),
            CheckState::Skipped => (IconName::Dash, Color::Muted),
        };
        let url = check.url.clone();
        menu = menu.item(
            ContextMenuEntry::new(check.name)
                .icon(icon)
                .icon_color(color)
                .disabled(url.is_none())
                .handler(move |_, cx| {
                    if let Some(url) = &url {
                        cx.open_url(url);
                    }
                }),
        );
    }
    menu
}

/// The merge method picker and the actions that apply to the pull request now.
fn add_actions(
    mut menu: ContextMenu,
    panel: &WeakEntity<GitPanel>,
    pull_request: &PullRequest,
    method: MergeMethod,
) -> ContextMenu {
    let run = |action: PullRequestAction| {
        let panel = panel.clone();
        move |window: &mut Window, cx: &mut App| {
            panel
                .update(cx, |panel, cx| {
                    panel.zzed_run_pull_request_action(action, window, cx)
                })
                .log_err();
        }
    };
    if pull_request.allowed_methods.len() > 1 {
        menu = menu.header("Merge Method");
        for candidate in MergeMethod::ALL {
            if !pull_request.allowed_methods.contains(&candidate) {
                continue;
            }
            let panel = panel.clone();
            menu = menu.toggleable_entry(
                candidate.menu_label(),
                candidate == method,
                IconPosition::Start,
                None,
                move |_, cx| {
                    panel
                        .update(cx, |panel, cx| {
                            panel.zzed_pull_request.merge_method = Some(candidate);
                            cx.notify();
                        })
                        .log_err();
                },
            );
        }
        menu = menu.separator();
    }
    if pull_request.can_merge_now() {
        menu = menu.entry(
            format!("{} Now", method.button_label()),
            None,
            run(PullRequestAction::Merge(method)),
        );
    }
    if pull_request.auto_merge.is_some() {
        if pull_request.can_disable_auto_merge {
            menu = menu.entry(
                "Cancel Auto-merge",
                None,
                run(PullRequestAction::DisableAutoMerge),
            );
        }
    } else if pull_request.can_enable_auto_merge {
        menu = menu.entry(
            "Enable Auto-merge",
            None,
            run(PullRequestAction::EnableAutoMerge(method)),
        );
    } else if !pull_request.auto_merge_allowed {
        // GitHub only offers auto-merge once the repository allows it, so
        // point at the setting instead of leaving the option missing.
        let settings_url = pull_request.repository_settings_url();
        menu = menu.item(
            ContextMenuEntry::new("Enable Auto-merge")
                .disabled(true)
                .documentation_aside(DocumentationSide::Left, |_| {
                    Label::new("Auto-merge is turned off for this repository.").into_any_element()
                }),
        );
        if let Some(settings_url) = settings_url {
            menu = menu.entry(
                "Allow Auto-merge in Repository Settings…",
                None,
                move |_, cx| cx.open_url(&settings_url),
            );
        }
    }
    if pull_request.merge_state == "BEHIND" {
        menu = menu.entry(
            format!("Update Branch from {}", pull_request.base_branch),
            None,
            run(PullRequestAction::UpdateBranch),
        );
    }
    if pull_request.is_draft {
        menu = menu.entry(
            "Mark Ready for Review",
            None,
            run(PullRequestAction::MarkReadyForReview),
        );
    }
    add_links(menu.separator(), panel, pull_request)
}

fn add_links(
    menu: ContextMenu,
    panel: &WeakEntity<GitPanel>,
    pull_request: &PullRequest,
) -> ContextMenu {
    let url = pull_request.url.clone();
    let panel = panel.clone();
    menu.entry("Open on GitHub", None, move |_, cx| cx.open_url(&url))
        .entry("Refresh", None, move |_, cx| {
            panel
                .update(cx, |panel, cx| panel.zzed_fetch_pull_request(cx))
                .log_err();
        })
}

/// Zzed: a compact status bar chip for the branch's pull request (number,
/// state and CI result) whose menu lists the checks and the merge actions.
/// It reads the git panel's lookup, so both always agree.
pub struct ZzedPullRequestStatusItem {
    workspace: WeakEntity<Workspace>,
    git_panel: Option<WeakEntity<GitPanel>>,
    _observe_panel: Option<Subscription>,
}

impl ZzedPullRequestStatusItem {
    pub fn new(workspace: &Workspace) -> Self {
        Self {
            workspace: workspace.weak_handle(),
            git_panel: None,
            _observe_panel: None,
        }
    }

    /// The git panel loads after the status bar, so pick it up on first render that finds it.
    fn git_panel(&mut self, cx: &mut Context<Self>) -> Option<Entity<GitPanel>> {
        if let Some(panel) = self.git_panel.as_ref().and_then(WeakEntity::upgrade) {
            return Some(panel);
        }
        let panel = self.workspace.upgrade()?.read(cx).panel::<GitPanel>(cx)?;
        self._observe_panel = Some(cx.observe(&panel, |_, _, cx| cx.notify()));
        self.git_panel = Some(panel.downgrade());
        Some(panel)
    }
}

impl Render for ZzedPullRequestStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(panel) = self.git_panel(cx) else {
            return div().into_any_element();
        };
        let panel_state = panel.read(cx);
        let LookupStatus::Found(pull_request) = &panel_state.zzed_pull_request.status else {
            return div().into_any_element();
        };
        let pull_request = pull_request.clone();
        let method = panel_state.zzed_merge_method(&pull_request);
        let can_act = pull_request.state == PullRequestState::Open
            && pull_request.viewer_can_write
            && panel_state.zzed_pull_request.pending_action.is_none();

        let state_color = match pull_request.state {
            PullRequestState::Merged => Color::Accent,
            PullRequestState::Closed => Color::Error,
            PullRequestState::Open if pull_request.is_draft => Color::Muted,
            PullRequestState::Open => Color::Success,
        };
        let count = |state| {
            pull_request
                .checks
                .iter()
                .filter(|check| check.state == state)
                .count()
        };
        let (failed, pending, passed) = (
            count(CheckState::Failed),
            count(CheckState::Pending),
            count(CheckState::Passed),
        );
        let checks: Option<(IconName, Color, String)> = if pull_request.checks.is_empty() {
            None
        } else if failed > 0 {
            Some((IconName::XCircle, Color::Error, format!("{failed} failing")))
        } else if pending > 0 {
            Some((
                IconName::LoadCircle,
                Color::Warning,
                format!("{pending} pending"),
            ))
        } else {
            Some((IconName::Check, Color::Success, format!("{passed} passed")))
        };
        let state_text = match pull_request.state {
            PullRequestState::Merged => "merged",
            PullRequestState::Closed => "closed",
            PullRequestState::Open if pull_request.is_draft => "draft",
            PullRequestState::Open if pull_request.auto_merge.is_some() => "auto-merge on",
            PullRequestState::Open => "open",
        };
        let tooltip_title: SharedString =
            format!("#{} {}", pull_request.number, pull_request.title).into();
        let tooltip_meta: SharedString = match &checks {
            Some((_, _, label)) => format!("{state_text}, checks: {label}"),
            None => state_text.to_string(),
        }
        .into();
        let checks_icon = checks.map(|(icon, color, _)| {
            let icon = Icon::new(icon).size(IconSize::XSmall).color(color);
            if failed == 0 && pending > 0 {
                icon.with_rotate_animation(2).into_any_element()
            } else {
                icon.into_any_element()
            }
        });

        let panel = panel.downgrade();
        PopoverMenu::new("zzed-pull-request-status")
            .trigger_with_tooltip(
                ButtonLike::new("zzed-pull-request-status-button").child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::PullRequest)
                                .size(IconSize::Small)
                                .color(state_color),
                        )
                        .child(
                            Label::new(format!("#{}", pull_request.number))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .children(checks_icon),
                ),
                move |_, cx| {
                    Tooltip::with_meta(tooltip_title.clone(), None, tooltip_meta.clone(), cx)
                },
            )
            .anchor(Anchor::BottomLeft)
            .menu(move |window, cx| {
                let panel = panel.clone();
                let pull_request = pull_request.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    if !pull_request.checks.is_empty() {
                        menu = add_checks(menu, pull_request.checks.clone()).separator();
                    }
                    if can_act {
                        add_actions(menu, &panel, &pull_request, method)
                    } else {
                        add_links(menu, &panel, &pull_request)
                    }
                }))
            })
            .into_any_element()
    }
}

impl workspace::StatusItemView for ZzedPullRequestStatusItem {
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

/// What to set up when the lookup failed because `gh` isn't ready on this
/// machine, which says nothing about the branch and so isn't a warning.
fn setup_hint(error: &str) -> Option<&'static str> {
    if error.contains("Install the GitHub CLI") {
        Some("Install GitHub CLI to see pull requests")
    } else if error.contains("gh auth login") {
        Some("Sign in to GitHub CLI to see pull requests")
    } else {
        None
    }
}

async fn find_pull_request(github: &GitHubCli, key: &LookupKey) -> Result<LookupStatus> {
    const FIND: &str = "query($owner: String!, $name: String!, $branch: String!) {
        repository(owner: $owner, name: $name) {
            defaultBranchRef { name }
            mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
            viewerDefaultMergeMethod viewerPermission autoMergeAllowed
            pullRequests(headRefName: $branch, states: [OPEN, MERGED, CLOSED], first: 10,
                         orderBy: {field: UPDATED_AT, direction: DESC}) {
                nodes {
                    id number title url state isDraft baseRefName headRefOid
                    mergeStateStatus reviewDecision
                    autoMergeRequest { mergeMethod }
                    viewerCanEnableAutoMerge viewerCanDisableAutoMerge
                    commits(last: 1) { nodes { commit { statusCheckRollup {
                        contexts(first: 100) { nodes {
                            __typename
                            ... on CheckRun { name status conclusion detailsUrl }
                            ... on StatusContext { context state targetUrl }
                        } }
                    } } } }
                }
            }
        }
    }";
    let mut default_branch = None;
    for repo in &key.repos {
        let response = github
            .graphql(
                FIND,
                &[
                    ("owner", repo.owner.clone()),
                    ("name", repo.name.clone()),
                    ("branch", key.branch.clone()),
                ],
            )
            .await?;
        let repository = response
            .pointer("/data/repository")
            .filter(|repository| !repository.is_null())
            .ok_or_else(|| anyhow!("GitHub has no repository {}/{}", repo.owner, repo.name))?;
        if default_branch.is_none() {
            default_branch = repository
                .pointer("/defaultBranchRef/name")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(pull_request) = pick_pull_request(repository, key.head_sha.as_deref())? {
            return Ok(LookupStatus::Found(pull_request));
        }
    }
    Ok(LookupStatus::NoPullRequest { default_branch })
}

/// The open pull request for the branch, or else a merged or closed one whose
/// head is the local head, so a just-merged branch still shows it.
fn pick_pull_request(repository: &Value, local_head: Option<&str>) -> Result<Option<PullRequest>> {
    let nodes = repository
        .pointer("/pullRequests/nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let node = nodes
        .iter()
        .find(|node| node["state"].as_str() == Some("OPEN"))
        .or_else(|| {
            let local_head = local_head?;
            nodes
                .iter()
                .find(|node| node["headRefOid"].as_str() == Some(local_head))
        });
    let Some(node) = node else {
        return Ok(None);
    };

    let string = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let state = match node["state"].as_str() {
        Some("OPEN") => PullRequestState::Open,
        Some("MERGED") => PullRequestState::Merged,
        Some("CLOSED") => PullRequestState::Closed,
        other => return Err(anyhow!("unknown pull request state {other:?}")),
    };
    let allowed_methods = [
        ("mergeCommitAllowed", MergeMethod::Merge),
        ("squashMergeAllowed", MergeMethod::Squash),
        ("rebaseMergeAllowed", MergeMethod::Rebase),
    ]
    .into_iter()
    .filter(|(field, _)| repository[*field].as_bool() == Some(true))
    .map(|(_, method)| method)
    .collect::<Vec<_>>();
    let default_method = repository["viewerDefaultMergeMethod"]
        .as_str()
        .and_then(MergeMethod::from_api)
        .filter(|method| allowed_methods.contains(method))
        .or_else(|| allowed_methods.first().copied())
        .unwrap_or(MergeMethod::Merge);
    let checks = node
        .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_check)
        .collect();

    Ok(Some(PullRequest {
        id: node["id"]
            .as_str()
            .ok_or_else(|| anyhow!("pull request without an id"))?
            .to_string(),
        number: node["number"].as_u64().unwrap_or_default(),
        title: string(&node["title"]),
        url: string(&node["url"]),
        state,
        is_draft: node["isDraft"].as_bool() == Some(true),
        base_branch: string(&node["baseRefName"]),
        head_oid: string(&node["headRefOid"]),
        merge_state: string(&node["mergeStateStatus"]),
        review_decision: node["reviewDecision"].as_str().map(str::to_string),
        auto_merge: node
            .pointer("/autoMergeRequest/mergeMethod")
            .and_then(Value::as_str)
            .and_then(MergeMethod::from_api),
        can_enable_auto_merge: node["viewerCanEnableAutoMerge"].as_bool() == Some(true),
        can_disable_auto_merge: node["viewerCanDisableAutoMerge"].as_bool() == Some(true),
        auto_merge_allowed: repository["autoMergeAllowed"].as_bool() == Some(true),
        viewer_can_write: matches!(
            repository["viewerPermission"].as_str(),
            Some("WRITE" | "MAINTAIN" | "ADMIN")
        ),
        allowed_methods,
        default_method,
        checks,
    }))
}

fn parse_check(node: &Value) -> Option<Check> {
    let (name, state, url) = match node["__typename"].as_str()? {
        "CheckRun" => {
            let state = if node["status"].as_str() != Some("COMPLETED") {
                CheckState::Pending
            } else {
                match node["conclusion"].as_str() {
                    Some("SUCCESS") => CheckState::Passed,
                    Some("NEUTRAL" | "SKIPPED") => CheckState::Skipped,
                    _ => CheckState::Failed,
                }
            };
            (node["name"].as_str()?, state, node["detailsUrl"].as_str())
        }
        "StatusContext" => {
            let state = match node["state"].as_str() {
                Some("SUCCESS") => CheckState::Passed,
                Some("PENDING" | "EXPECTED") => CheckState::Pending,
                _ => CheckState::Failed,
            };
            (node["context"].as_str()?, state, node["targetUrl"].as_str())
        }
        _ => return None,
    };
    Some(Check {
        name: name.to_string(),
        state,
        url: url.filter(|url| !url.is_empty()).map(str::to_string),
    })
}

async fn run_action(
    github: &GitHubCli,
    pull_request: &PullRequest,
    action: PullRequestAction,
) -> Result<()> {
    let id = ("id", pull_request.id.clone());
    let head = ("head", pull_request.head_oid.clone());
    // `expectedHeadOid` makes GitHub refuse if someone pushed after we looked,
    // so the merge is always of the commits the panel showed.
    match action {
        PullRequestAction::Merge(method) => {
            github
                .graphql(
                    "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) {
                    mergePullRequest(input: {pullRequestId: $id, mergeMethod: $method,
                                             expectedHeadOid: $head}) { clientMutationId }
                }",
                    &[id, head, ("method", method.api_name().to_string())],
                )
                .await?;
        }
        PullRequestAction::EnableAutoMerge(method) => {
            github
                .graphql(
                    "mutation($id: ID!, $method: PullRequestMergeMethod!, $head: GitObjectID!) {
                    enablePullRequestAutoMerge(input: {pullRequestId: $id, mergeMethod: $method,
                                                       expectedHeadOid: $head}) { clientMutationId }
                }",
                    &[id, head, ("method", method.api_name().to_string())],
                )
                .await?;
        }
        PullRequestAction::DisableAutoMerge => {
            github
                .graphql(
                    "mutation($id: ID!) {
                    disablePullRequestAutoMerge(input: {pullRequestId: $id}) { clientMutationId }
                }",
                    &[id],
                )
                .await?;
        }
        PullRequestAction::MarkReadyForReview => {
            github
                .graphql(
                    "mutation($id: ID!) {
                    markPullRequestReadyForReview(input: {pullRequestId: $id}) { clientMutationId }
                }",
                    &[id],
                )
                .await?;
        }
        PullRequestAction::UpdateBranch => {
            github
                .graphql(
                    "mutation($id: ID!, $head: GitObjectID!) {
                    updatePullRequestBranch(input: {pullRequestId: $id, expectedHeadOid: $head}) {
                        clientMutationId
                    }
                }",
                    &[id, head],
                )
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repository(nodes: Value) -> Value {
        json!({
            "defaultBranchRef": { "name": "main" },
            "mergeCommitAllowed": true,
            "squashMergeAllowed": true,
            "rebaseMergeAllowed": false,
            "viewerDefaultMergeMethod": "SQUASH",
            "viewerPermission": "ADMIN",
            "autoMergeAllowed": true,
            "pullRequests": { "nodes": nodes },
        })
    }

    fn pull_request_node(state: &str, head: &str) -> Value {
        json!({
            "id": "PR_1", "number": 7, "title": "Add things", "url": "https://github.com/o/r/pull/7",
            "state": state, "isDraft": false, "baseRefName": "main", "headRefOid": head,
            "mergeStateStatus": "BLOCKED", "reviewDecision": null, "autoMergeRequest": null,
            "viewerCanEnableAutoMerge": true, "viewerCanDisableAutoMerge": false,
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "nodes": [
                { "__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS",
                  "conclusion": null, "detailsUrl": "https://ci/1" },
                { "__typename": "CheckRun", "name": "lint", "status": "COMPLETED",
                  "conclusion": "FAILURE", "detailsUrl": "https://ci/2" },
                { "__typename": "StatusContext", "context": "deploy", "state": "SUCCESS",
                  "targetUrl": "" },
            ] } } } }] },
        })
    }

    #[test]
    fn picks_open_pull_request_and_parses_checks() -> Result<()> {
        let repository = repository(json!([
            pull_request_node("MERGED", "abc"),
            pull_request_node("OPEN", "def"),
        ]));
        let pull_request = pick_pull_request(&repository, Some("abc"))?
            .ok_or_else(|| anyhow!("no pull request"))?;
        assert_eq!(pull_request.state, PullRequestState::Open);
        assert_eq!(pull_request.default_method, MergeMethod::Squash);
        assert_eq!(
            pull_request.allowed_methods,
            vec![MergeMethod::Merge, MergeMethod::Squash]
        );
        assert_eq!(
            pull_request
                .checks
                .iter()
                .map(|check| (check.name.as_str(), check.state, check.url.is_some()))
                .collect::<Vec<_>>(),
            vec![
                ("test", CheckState::Pending, true),
                ("lint", CheckState::Failed, true),
                ("deploy", CheckState::Passed, false),
            ]
        );
        assert_eq!(
            pull_request.primary_action(MergeMethod::Squash),
            Ok(PullRequestAction::EnableAutoMerge(MergeMethod::Squash))
        );
        Ok(())
    }

    #[test]
    fn shows_merged_pull_request_only_for_the_local_head() -> Result<()> {
        let repository = repository(json!([pull_request_node("MERGED", "abc")]));
        assert!(pick_pull_request(&repository, Some("other"))?.is_none());
        let pull_request = pick_pull_request(&repository, Some("abc"))?
            .ok_or_else(|| anyhow!("no pull request"))?;
        assert_eq!(pull_request.state, PullRequestState::Merged);
        Ok(())
    }

    #[test]
    fn tells_missing_setup_from_failures() {
        let hint =
            setup_hint("Install the GitHub CLI (gh) and run `gh auth login` to sync with the PR");
        assert_eq!(hint, Some("Install GitHub CLI to see pull requests"));
        let hint = setup_hint("gh: To get started with GitHub CLI, please run:  gh auth login");
        assert_eq!(hint, Some("Sign in to GitHub CLI to see pull requests"));
        assert_eq!(setup_hint("gh: error connecting to api.github.com"), None);
    }

    #[test]
    fn primary_action_follows_merge_state() -> Result<()> {
        let repository = repository(json!([pull_request_node("OPEN", "abc")]));
        let mut pull_request =
            pick_pull_request(&repository, None)?.ok_or_else(|| anyhow!("no pull request"))?;
        pull_request.merge_state = "CLEAN".into();
        assert_eq!(
            pull_request.primary_action(MergeMethod::Merge),
            Ok(PullRequestAction::Merge(MergeMethod::Merge))
        );
        pull_request.merge_state = "DIRTY".into();
        assert!(pull_request.primary_action(MergeMethod::Merge).is_err());
        pull_request.merge_state = "BEHIND".into();
        assert_eq!(
            pull_request.primary_action(MergeMethod::Merge),
            Ok(PullRequestAction::UpdateBranch)
        );
        pull_request.is_draft = true;
        assert_eq!(
            pull_request.primary_action(MergeMethod::Merge),
            Ok(PullRequestAction::MarkReadyForReview)
        );
        pull_request.auto_merge = Some(MergeMethod::Squash);
        pull_request.can_disable_auto_merge = true;
        assert_eq!(
            pull_request.primary_action(MergeMethod::Merge),
            Ok(PullRequestAction::DisableAutoMerge)
        );
        Ok(())
    }
}
