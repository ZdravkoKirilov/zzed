use std::{
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::anyhow;
use collections::{HashMap, HashSet};
use gpui::{
    AnyWindowHandle, App, ClickEvent, ClipboardItem, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, Image, ImageCacheError, ImageSource, ObjectFit, Resource, SharedString,
    WeakEntity, Window, img,
};
use lru::LruCache;
use parking_lot::Mutex;
use project::{Project, ProjectPath};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{ModalView, OpenOptions, Workspace};

/// Extensions GPUI can decode, so a path with one of these is worth previewing.
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "svg",
];

/// Agents rarely mention more than a few screenshots at once; past this the
/// strip would push the reply text off screen.
const MAX_MENTIONED_IMAGES: usize = 6;

const MENTIONED_IMAGES_CACHE_CAPACITY: NonZeroUsize = match NonZeroUsize::new(512) {
    Some(capacity) => capacity,
    None => unreachable!(),
};

pub(crate) fn has_image_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// Where an image an agent refers to by path can be read from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ImageLocation {
    /// A file on this machine, outside any worktree or not yet scanned.
    Local(PathBuf),
    /// A worktree file, which on a remote project lives on the remote host.
    Project(ProjectPath),
}

#[derive(Clone)]
enum LoadState {
    Loading,
    Loaded(Arc<Image>),
    Failed,
}

/// Loads worktree images through the project, so they work for SSH remote
/// projects where the path doesn't exist on this machine.
pub(crate) struct AgentImages {
    project: WeakEntity<Project>,
    loaded: HashMap<ProjectPath, LoadState>,
    mentioned_paths: Mutex<LruCache<u64, Arc<[String]>>>,
}

impl AgentImages {
    pub(crate) fn new(project: WeakEntity<Project>) -> Self {
        Self {
            project,
            loaded: HashMap::default(),
            mentioned_paths: Mutex::new(LruCache::new(MENTIONED_IMAGES_CACHE_CAPACITY)),
        }
    }

    /// Resolves `text`, an absolute path or one relative to a worktree, to an
    /// image the agent panel can load. Returns `None` for non-image paths and
    /// for paths that don't exist.
    pub(crate) fn locate(&self, text: &str, cx: &App) -> Option<ImageLocation> {
        let text = text.trim().strip_prefix("file://").unwrap_or(text.trim());
        if text.is_empty() || text.contains("://") || !has_image_extension(text) {
            return None;
        }
        let project = self.project.upgrade()?;
        let project = project.read(cx);
        let path = Path::new(text);
        let path_style = project.path_style(cx);

        if project.is_local() {
            if path.is_absolute() {
                if let Some(project_path) = project.project_path_for_absolute_path(path, cx)
                    && project
                        .entry_for_path(&project_path, cx)
                        .is_some_and(|entry| entry.is_file())
                {
                    return Some(ImageLocation::Project(project_path));
                }
                return path
                    .is_file()
                    .then(|| ImageLocation::Local(path.to_path_buf()));
            }
            for worktree in project.visible_worktrees(cx) {
                let worktree = worktree.read(cx);
                if let Ok(relative_path) = RelPath::new(path, path_style)
                    && worktree
                        .entry_for_path(&relative_path)
                        .is_some_and(|entry| entry.is_file())
                {
                    return Some(ImageLocation::Project(ProjectPath {
                        worktree_id: worktree.id(),
                        path: relative_path.into_owned().into(),
                    }));
                }
                // Ignored directories such as `.playwright-mcp` aren't scanned,
                // so the file can exist without a worktree entry.
                let absolute_path = worktree.abs_path().join(path);
                if absolute_path.is_file() {
                    return Some(ImageLocation::Local(absolute_path));
                }
            }
            return None;
        }

        let mut fallback = None;
        for worktree in project.visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            let relative_path = if path_style.is_absolute(path) {
                path_style
                    .strip_prefix(path, &worktree.abs_path())
                    .ok()
                    .and_then(|relative| RelPath::new(relative, path_style).ok())
            } else {
                RelPath::new(path, path_style).ok()
            };
            let Some(relative_path) = relative_path else {
                continue;
            };
            let project_path = ProjectPath {
                worktree_id: worktree.id(),
                path: relative_path.into_owned().into(),
            };
            match worktree.entry_for_path(&project_path.path) {
                Some(entry) if entry.is_file() => {
                    return Some(ImageLocation::Project(project_path));
                }
                Some(_) => {}
                // Not scanned yet (an ignored directory, or a file written a
                // moment ago); loading it will tell whether it exists.
                None => {
                    fallback.get_or_insert(project_path);
                }
            }
        }
        fallback
            .filter(|project_path| !self.has_failed(project_path))
            .map(ImageLocation::Project)
    }

    fn has_failed(&self, project_path: &ProjectPath) -> bool {
        matches!(self.loaded.get(project_path), Some(LoadState::Failed))
    }

    pub(crate) fn has_failed_to_load(&self, location: &ImageLocation) -> bool {
        match location {
            ImageLocation::Local(_) => false,
            ImageLocation::Project(project_path) => self.has_failed(project_path),
        }
    }

    /// The decoded image, once a worktree image has finished loading, so it
    /// can be copied to the clipboard.
    pub(crate) fn loaded_image(&self, location: &ImageLocation) -> Option<Arc<Image>> {
        match location {
            ImageLocation::Local(_) => None,
            ImageLocation::Project(project_path) => match self.loaded.get(project_path)? {
                LoadState::Loaded(image) => Some(image.clone()),
                LoadState::Loading | LoadState::Failed => None,
            },
        }
    }

    pub(crate) fn image_source(this: &Entity<Self>, location: &ImageLocation) -> ImageSource {
        let project_path = match location {
            ImageLocation::Local(path) => {
                return ImageSource::Resource(Resource::Path(Arc::from(path.as_path())));
            }
            ImageLocation::Project(project_path) => project_path.clone(),
        };
        let this = this.downgrade();
        ImageSource::Custom(Arc::new(move |window, cx| {
            let Some(images) = this.upgrade() else {
                return Some(Err(ImageCacheError::Other(Arc::new(anyhow!(
                    "agent panel closed"
                )))));
            };
            match images.read(cx).loaded.get(&project_path).cloned() {
                Some(LoadState::Loaded(image)) => image.use_render_image(window, cx).map(Ok),
                Some(LoadState::Failed) => Some(Err(ImageCacheError::Other(Arc::new(anyhow!(
                    "failed to load image"
                ))))),
                Some(LoadState::Loading) => None,
                None => {
                    let window_handle = window.window_handle();
                    images.update(cx, |images, cx| {
                        images.load(project_path.clone(), window_handle, cx)
                    });
                    None
                }
            }
        }))
    }

    fn load(
        &mut self,
        project_path: ProjectPath,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        // Every frame asks for the image until it arrives; marking it first
        // keeps those frames from starting more loads of the same file.
        self.loaded.insert(project_path.clone(), LoadState::Loading);
        let Some(project) = self.project.upgrade() else {
            self.loaded.insert(project_path, LoadState::Failed);
            return;
        };
        let open_image = project.update(cx, |project, cx| {
            project.open_image(project_path.clone(), cx)
        });
        cx.spawn(async move |this, cx| {
            let state = match open_image.await {
                Ok(image_item) => {
                    LoadState::Loaded(cx.update(|cx| image_item.read(cx).image.clone()))
                }
                Err(error) => {
                    log::debug!("failed to load agent image {project_path:?}: {error:#}");
                    LoadState::Failed
                }
            };
            this.update(cx, |this, _| {
                this.loaded.insert(project_path, state);
            })
            .log_err();
            cx.update_window(window_handle, |_, window, _| window.refresh())
                .log_err();
        })
        .detach();
    }

    /// Image paths an agent mentioned in its reply (as a link, inline code,
    /// or a bare path), other than ones it already embedded as images.
    pub(crate) fn mentioned_image_paths(&self, markdown_source: &str) -> Arc<[String]> {
        let mut hasher = DefaultHasher::new();
        markdown_source.hash(&mut hasher);
        let key = hasher.finish();
        if let Some(paths) = self.mentioned_paths.lock().get(&key) {
            return paths.clone();
        }
        let paths: Arc<[String]> = mentioned_image_paths(markdown_source).into();
        self.mentioned_paths.lock().push(key, paths.clone());
        paths
    }
}

fn mentioned_image_paths(markdown_source: &str) -> Vec<String> {
    let mut embedded = HashSet::default();
    let mut candidates = Vec::new();
    let mut in_code_block = false;
    for event in Parser::new(markdown_source) {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                embedded.insert(dest_url.to_string());
            }
            Event::Start(Tag::Link { dest_url, .. }) => candidates.push(dest_url.to_string()),
            Event::Start(Tag::CodeBlock(kind)) => {
                // Fenced shell snippets often contain paths that are inputs,
                // not results, so leave code blocks alone.
                in_code_block = matches!(kind, CodeBlockKind::Fenced(_) | CodeBlockKind::Indented);
            }
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Code(code) if !in_code_block => candidates.push(code.to_string()),
            Event::Text(text) if !in_code_block => {
                candidates.extend(text.split_whitespace().map(|word| {
                    word.trim_matches(|character: char| {
                        matches!(
                            character,
                            '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | ':'
                        )
                    })
                    .trim_end_matches('.')
                    .to_string()
                }));
            }
            _ => {}
        }
    }

    let mut seen = HashSet::default();
    candidates
        .into_iter()
        .map(|candidate| {
            candidate
                .strip_prefix("file://")
                .unwrap_or(&candidate)
                .to_string()
        })
        .filter(|candidate| {
            has_image_extension(candidate)
                && !candidate.contains("://")
                && !embedded.contains(candidate)
                && seen.insert(candidate.clone())
        })
        .take(MAX_MENTIONED_IMAGES)
        .collect()
}

/// A clickable thumbnail; clicking it is expected to open
/// [`ImagePreviewModal`].
pub(crate) fn render_image_thumbnail(
    id: impl Into<ElementId>,
    source: ImageSource,
    tooltip: Option<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let hover_border = cx.theme().colors().border_focused;
    div()
        .id(id)
        .debug_selector(|| "agent-image-thumbnail".into())
        .flex_none()
        .cursor_pointer()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
        .overflow_hidden()
        .hover(move |style| style.border_color(hover_border))
        .when_some(tooltip, |this, tooltip| {
            this.tooltip(Tooltip::text(tooltip))
        })
        .child(
            img(source)
                .max_h_32()
                .max_w_64()
                .object_fit(ObjectFit::ScaleDown)
                .with_fallback(|| {
                    div()
                        .p_2()
                        .child(
                            Icon::new(IconName::Image)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .into_any_element()
                }),
        )
        .on_click(on_click)
        .into_any_element()
}

/// Where "Open in Image Viewer" should take the user.
#[derive(Clone, Debug)]
pub(crate) enum ImageFile {
    Location(ImageLocation),
    AbsolutePath(PathBuf),
}

pub(crate) struct PreviewImage {
    pub source: ImageSource,
    pub title: Option<SharedString>,
    /// The decoded bytes, when we have them, for "Copy".
    pub image: Option<Arc<Image>>,
    pub file: Option<ImageFile>,
}

impl PreviewImage {
    pub(crate) fn from_image(image: Arc<Image>) -> Self {
        Self {
            source: ImageSource::Image(image.clone()),
            title: None,
            image: Some(image),
            file: None,
        }
    }
}

pub(crate) fn open_image_preview(
    workspace: &WeakEntity<Workspace>,
    preview: PreviewImage,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let weak_workspace = workspace.downgrade();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |_, cx| {
            ImagePreviewModal::new(weak_workspace, preview, cx)
        });
    });
}

/// The full-size view of an image from an agent thread.
pub(crate) struct ImagePreviewModal {
    preview: PreviewImage,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
}

impl ImagePreviewModal {
    fn new(
        workspace: WeakEntity<Workspace>,
        preview: PreviewImage,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            preview,
            workspace,
            focus_handle: cx.focus_handle(),
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(image) = &self.preview.image {
            cx.write_to_clipboard(ClipboardItem::new_image(image));
        }
    }

    fn open_in_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.preview.file.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let task = match file {
                ImageFile::Location(ImageLocation::Project(project_path)) => {
                    workspace.open_path(project_path, None, true, window, cx)
                }
                ImageFile::Location(ImageLocation::Local(path)) | ImageFile::AbsolutePath(path) => {
                    workspace.open_abs_path(path, OpenOptions::default(), window, cx)
                }
            };
            task.detach_and_log_err(cx);
        });
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for ImagePreviewModal {}

impl Focusable for ImagePreviewModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ImagePreviewModal {}

impl Render for ImagePreviewModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let max_width = viewport.width * 0.85;
        let max_height = viewport.height * 0.75;
        let title = self.preview.title.clone().unwrap_or_else(|| "Image".into());

        v_flex()
            .key_context("ImagePreviewModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .max_w(max_width + px(24.))
            .overflow_hidden()
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Label::new(title)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(self.preview.image.is_some(), |this| {
                                this.child(
                                    Button::new("copy-image", "Copy")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                                )
                            })
                            .when(self.preview.file.is_some(), |this| {
                                this.child(
                                    Button::new("open-image-viewer", "Open in Image Viewer")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_in_image_viewer(window, cx)
                                        })),
                                )
                            })
                            .child(
                                IconButton::new("close-image-preview", IconName::Close)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Close"))
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                            ),
                    ),
            )
            .child(
                div().p_3().flex().justify_center().child(
                    img(self.preview.source.clone())
                        .max_w(max_width)
                        .max_h(max_height)
                        .object_fit(ObjectFit::ScaleDown),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_image_paths_mentioned_in_prose() {
        let source = "Saved the screenshot to `.playwright-mcp/page.png` and \
            [the other one](shots/home.JPG). Also wrote /tmp/full.webp.\n\n\
            ![embedded](embedded.png)\n\n\
            ```sh\nopen input.png\n```\n\n\
            See https://example.com/remote.png and notes.txt.";
        assert_eq!(
            mentioned_image_paths(source),
            vec![
                ".playwright-mcp/page.png".to_string(),
                "shots/home.JPG".to_string(),
                "/tmp/full.webp".to_string(),
            ]
        );
    }

    #[test]
    fn deduplicates_and_caps_mentions() {
        let source = (0..10)
            .map(|index| format!("`shot-{index}.png` `shot-{index}.png`"))
            .collect::<Vec<_>>()
            .join(" ");
        let paths = mentioned_image_paths(&source);
        assert_eq!(paths.len(), MAX_MENTIONED_IMAGES);
        assert_eq!(paths[0], "shot-0.png");
        assert_eq!(paths[1], "shot-1.png");
    }
}

/// Makes agent markdown resolve images through `AgentImages` (project files,
/// including remote ones) before `resolve_agent_image`, and open them in the
/// preview modal when clicked.
pub(crate) fn resolve_and_preview_images(
    element: markdown::MarkdownElement,
    images: Entity<AgentImages>,
    workspace: &WeakEntity<Workspace>,
    worktree_roots: Vec<PathBuf>,
) -> markdown::MarkdownElement {
    let workspace = workspace.clone();
    element
        .image_resolver({
            let images = images.clone();
            move |dest_url, cx| {
                images
                    .read(cx)
                    .locate(dest_url, cx)
                    .map(|location| AgentImages::image_source(&images, &location))
                    .or_else(|| crate::resolve_agent_image(dest_url, &worktree_roots))
            }
        })
        .on_image_click(move |source, dest_url, window, cx| {
            let location = images.read(cx).locate(&dest_url, cx);
            let preview = PreviewImage {
                source,
                image: location
                    .as_ref()
                    .and_then(|location| images.read(cx).loaded_image(location)),
                file: location.map(ImageFile::Location),
                title: Some(dest_url),
            };
            open_image_preview(&workspace, preview, window, cx);
        })
}
