use anyhow::Result;
use git::repository::RepoPath;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, Image, ImageSource, IntoElement,
    ObjectFit, Render, StyledImage as _, Subscription, Task, WeakEntity, Window, img,
};
use project::{
    Project, ProjectPath,
    git_store::{GitFileVersion, Repository, RepositoryEvent, diff_buffer_list::DiffBase},
    image_store::{create_gpui_image, is_image_file},
};
use std::sync::Arc;
use ui::prelude::*;
use util::{ResultExt as _, paths::PathStyle};
use workspace::{Item, Workspace, item::ItemEvent, notifications::NotifyTaskExt as _};

/// Shows both sides of an image file's change, since the text diff views
/// can't load binary files.
pub struct ImageDiffView {
    repository: Entity<Repository>,
    repo_path: RepoPath,
    diff_base: DiffBase,
    old: Side,
    new: Side,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    load_task: Task<()>,
    _repository_subscription: Subscription,
}

#[derive(Default)]
enum Side {
    #[default]
    Loading,
    Missing,
    Loaded {
        image: Arc<Image>,
        byte_len: usize,
    },
    Failed(SharedString),
}

impl ImageDiffView {
    /// Whether the change at `repo_path` should open as an image diff rather
    /// than a text diff: the same files the project panel opens in the image viewer.
    pub fn is_image_entry(
        project: &Entity<Project>,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        cx: &App,
    ) -> bool {
        repository
            .read(cx)
            .repo_path_to_project_path(repo_path, cx)
            .is_some_and(|project_path| is_image_file(project, &project_path, cx))
    }

    pub fn open_or_focus(
        repository: Entity<Repository>,
        repo_path: RepoPath,
        diff_base: DiffBase,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let existing = workspace.items_of_type::<Self>(cx).find(|view| {
            let view = view.read(cx);
            view.repository == repository
                && view.repo_path == repo_path
                && view.diff_base == diff_base
        });
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            return existing;
        }

        let workspace_handle = cx.weak_entity();
        let view = cx.new(|cx| Self::new(repository, repo_path, diff_base, workspace_handle, cx));
        workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
        view
    }

    fn new(
        repository: Entity<Repository>,
        repo_path: RepoPath,
        diff_base: DiffBase,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository_subscription =
            cx.subscribe(&repository, |this, _, event: &RepositoryEvent, cx| {
                if matches!(
                    event,
                    RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged
                ) {
                    this.reload(cx);
                }
            });
        let mut this = Self {
            repository,
            repo_path,
            diff_base,
            old: Side::Loading,
            new: Side::Loading,
            workspace,
            focus_handle: cx.focus_handle(),
            load_task: Task::ready(()),
            _repository_subscription: repository_subscription,
        };
        this.reload(cx);
        this
    }

    /// Which versions of the file are compared, old first. A branch diff
    /// compares against a merge base this view can't load, so it falls back to
    /// HEAD.
    fn versions(&self) -> (GitFileVersion, GitFileVersion) {
        match self.diff_base {
            DiffBase::Head | DiffBase::Merge { .. } => {
                (GitFileVersion::Head, GitFileVersion::WorkingTree)
            }
            DiffBase::Index => (GitFileVersion::Index, GitFileVersion::WorkingTree),
            DiffBase::Staged => (GitFileVersion::Head, GitFileVersion::Index),
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let (old_version, new_version) = self.versions();
        let (old_load, new_load) = self.repository.update(cx, |repository, cx| {
            (
                repository.load_file_bytes(self.repo_path.clone(), old_version, cx),
                repository.load_file_bytes(self.repo_path.clone(), new_version, cx),
            )
        });
        self.load_task = cx.spawn(async move |this, cx| {
            let (old, new) = futures::join!(
                cx.background_spawn(async move { Side::from_load(old_load.await) }),
                cx.background_spawn(async move { Side::from_load(new_load.await) }),
            );
            this.update(cx, |this, cx| {
                this.old = old;
                this.new = new;
                cx.notify();
            })
            .log_err();
        });
    }

    #[cfg(test)]
    pub(crate) fn sides_loaded(&self) -> (bool, bool) {
        (
            matches!(self.old, Side::Loaded { .. }),
            matches!(self.new, Side::Loaded { .. }),
        )
    }

    fn project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.repository
            .read(cx)
            .repo_path_to_project_path(&self.repo_path, cx)
    }

    fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project_path) = self.project_path(cx) else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_path(project_path, None, true, window, cx)
                    .detach_and_notify_err(workspace.weak_handle(), window, cx);
            })
            .log_err();
    }

    fn side_label(version: GitFileVersion) -> &'static str {
        match version {
            GitFileVersion::Head => "HEAD",
            GitFileVersion::Index => "Staged",
            GitFileVersion::WorkingTree => "Working Tree",
        }
    }

    fn render_side(
        &self,
        id: &'static str,
        version: GitFileVersion,
        side: &Side,
        missing_label: &'static str,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let detail: Option<SharedString> = match side {
            Side::Loaded { byte_len, .. } => Some(format_byte_len(*byte_len).into()),
            _ => None,
        };
        let body = match side {
            Side::Loading => Label::new("Loading…")
                .color(Color::Muted)
                .into_any_element(),
            Side::Missing => Label::new(missing_label)
                .color(Color::Muted)
                .into_any_element(),
            Side::Failed(error) => Label::new(error.clone())
                .color(Color::Error)
                .into_any_element(),
            Side::Loaded { image, .. } => img(ImageSource::Image(image.clone()))
                .id(id)
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(Label::new(Self::side_label(version)).size(LabelSize::Small))
                    .when_some(detail, |this, detail| {
                        this.child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_2()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(colors.border_variant)
                    .rounded_sm()
                    .bg(colors.editor_background)
                    .child(body),
            )
    }
}

impl Side {
    fn from_load(load: Result<Option<Vec<u8>>>) -> Self {
        match load {
            Ok(None) => Side::Missing,
            Ok(Some(bytes)) => {
                let byte_len = bytes.len();
                match create_gpui_image(bytes) {
                    Ok(image) => Side::Loaded { image, byte_len },
                    Err(error) => Side::Failed(format!("Can't display image: {error}").into()),
                }
            }
            Err(error) => Side::Failed(format!("Can't load image: {error}").into()),
        }
    }

    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Side::Loaded { image, .. } => Some(image.bytes()),
            _ => None,
        }
    }
}

fn format_byte_len(byte_len: usize) -> String {
    const KIB: f64 = 1024.0;
    let len = byte_len as f64;
    if len < KIB {
        format!("{byte_len} B")
    } else if len < KIB * KIB {
        format!("{:.1} KB", len / KIB)
    } else {
        format!("{:.1} MB", len / (KIB * KIB))
    }
}

impl EventEmitter<ItemEvent> for ImageDiffView {}

impl Focusable for ImageDiffView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ImageDiffView {
    type Event = ItemEvent;

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        let file_name = self
            .repo_path
            .file_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| self.repo_path.display(PathStyle::local()).into_owned());
        match self.diff_base {
            DiffBase::Index => format!("{file_name} (Unstaged)").into(),
            DiffBase::Staged => format!("{file_name} (Staged)").into(),
            DiffBase::Head | DiffBase::Merge { .. } => file_name.into(),
        }
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(
            self.repo_path
                .display(PathStyle::local())
                .into_owned()
                .into(),
        )
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.project_path(cx)
    }
}

impl Render for ImageDiffView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (old_version, new_version) = self.versions();
        let is_unchanged = matches!(
            (self.old.bytes(), self.new.bytes()),
            (Some(old), Some(new)) if old == new
        );
        let can_open_file = !matches!(new_version, GitFileVersion::Index)
            && matches!(self.new, Side::Loaded { .. });

        v_flex()
            .key_context("ImageDiffView")
            .track_focus(&self.focus_handle)
            .size_full()
            .p_4()
            .gap_3()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        Label::new(self.repo_path.display(PathStyle::local()).into_owned())
                            .color(Color::Muted),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .when(is_unchanged, |this| {
                                this.child(
                                    Label::new("Contents unchanged")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                            })
                            .when(can_open_file, |this| {
                                this.child(
                                    Button::new("open-image-file", "Open File")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_file(window, cx)
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .items_start()
                    .child(self.render_side(
                        "image-diff-old",
                        old_version,
                        &self.old,
                        "Not in this version (added)",
                        cx,
                    ))
                    .child(self.render_side(
                        "image-diff-new",
                        new_version,
                        &self.new,
                        "Not in this version (deleted)",
                        cx,
                    )),
            )
    }
}
