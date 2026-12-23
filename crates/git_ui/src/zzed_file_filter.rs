//! Zzed: "No tests", chosen files and chapters for diff views that build
//! their excerpts themselves (a commit, an agent's edits) instead of through
//! a `DiffMultibuffer`. The view passes each file through [`admit`] before
//! adding it; the filter remembers the file so it can hide, show and reorder
//! it later without the view.

use std::{ops::Range, path::Path, sync::Arc};

use buffer_diff::BufferDiff;
use collections::HashMap;
use editor::{SplittableEditor, multibuffer_context_lines};
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, WeakEntity};
use language::{Buffer, BufferId, Point};
use multi_buffer::PathKey;
use util::rel_path::RelPath;

use crate::diff_multibuffer::is_test_path;

/// Above any worktree or namespace prefix the views use, so a chosen order
/// replaces theirs.
const CHOSEN_ORDER_SORT_PREFIX: u64 = 1 << 40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZzedFileFilterKind {
    /// A commit's changes; `sha` is the full commit id.
    Commit { sha: String },
    /// The edits an agent made in one chat.
    AgentEdits,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChapter {
    pub title: String,
    pub note: Option<String>,
    pub files: Vec<Arc<RelPath>>,
}

struct FilterFile {
    path: Arc<RelPath>,
    view_key: PathKey,
    buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
    ranges: Vec<Range<Point>>,
    /// The key it's shown under now, if shown.
    shown_key: Option<PathKey>,
}

pub struct ZzedFileFilter {
    kind: ZzedFileFilterKind,
    /// Where absolute paths an agent passes are resolved from.
    root: Option<Arc<Path>>,
    editor: WeakEntity<SplittableEditor>,
    files: Vec<FilterFile>,
    hide_tests: bool,
    chosen: Option<Vec<Arc<RelPath>>>,
    chosen_order: bool,
    chapters: Vec<FileChapter>,
    /// Each file's changed ranges when the chapters were set.
    chapter_baseline: HashMap<Arc<RelPath>, Vec<Range<Point>>>,
    active_chapter: Option<usize>,
}

/// The filter of each view's editor, by the editor's entity id.
#[derive(Default)]
struct ZzedFileFilters(HashMap<EntityId, Entity<ZzedFileFilter>>);

impl Global for ZzedFileFilters {}

/// The filter of `editor`, if its view has added files through [`admit`].
pub fn filter_for_editor(
    editor: &Entity<SplittableEditor>,
    cx: &App,
) -> Option<Entity<ZzedFileFilter>> {
    cx.try_global::<ZzedFileFilters>()?
        .0
        .get(&editor.entity_id())
        .cloned()
}

/// Records a file a view is about to add under `view_key`, and returns the key
/// to add it under, or `None` when the filter hides it (it's then removed
/// if it was shown).
pub fn admit(
    editor: &Entity<SplittableEditor>,
    kind: ZzedFileFilterKind,
    root: Option<Arc<Path>>,
    view_key: PathKey,
    buffer: &Entity<Buffer>,
    diff: &Entity<BufferDiff>,
    ranges: &[Range<Point>],
    cx: &mut App,
) -> Option<PathKey> {
    let filter = match filter_for_editor(editor, cx) {
        Some(filter) => filter,
        None => {
            let filter = cx.new(|_| ZzedFileFilter {
                kind,
                root,
                editor: editor.downgrade(),
                files: Vec::new(),
                hide_tests: false,
                chosen: None,
                chosen_order: false,
                chapters: Vec::new(),
                chapter_baseline: HashMap::default(),
                active_chapter: None,
            });
            let editor_id = editor.entity_id();
            cx.default_global::<ZzedFileFilters>()
                .0
                .insert(editor_id, filter.clone());
            cx.observe_release(editor, move |_, cx| {
                cx.default_global::<ZzedFileFilters>().0.remove(&editor_id);
            })
            .detach();
            filter
        }
    };
    let path = view_key.path.clone();
    let (key, stale_key) = filter.update(cx, |filter, cx| {
        let file = match filter.files.iter().position(|file| file.path == path) {
            Some(index) => &mut filter.files[index],
            None => {
                filter.files.push(FilterFile {
                    path: path.clone(),
                    view_key: view_key.clone(),
                    buffer: buffer.clone(),
                    diff: diff.clone(),
                    ranges: Vec::new(),
                    shown_key: None,
                });
                let last = filter.files.len() - 1;
                &mut filter.files[last]
            }
        };
        file.view_key = view_key;
        file.buffer = buffer.clone();
        file.diff = diff.clone();
        file.ranges = ranges.to_vec();
        let index = filter
            .files
            .iter()
            .position(|file| file.path == path)
            .unwrap_or_default();
        let key = filter.display_key(index);
        let file = &mut filter.files[index];
        let stale_key = file
            .shown_key
            .clone()
            .filter(|shown| Some(shown) != key.as_ref());
        file.shown_key = key.clone();
        cx.notify();
        (key, stale_key)
    });
    if let Some(stale_key) = stale_key {
        editor.update(cx, |editor, cx| {
            editor.remove_excerpts_for_path(stale_key, cx)
        });
    }
    key
}

/// [`admit`] for a file of the commit view.
pub(crate) fn admit_commit_file(
    editor: &Entity<SplittableEditor>,
    repository: &Entity<project::git_store::Repository>,
    commit_sha: &str,
    view_key: PathKey,
    buffer: &Entity<Buffer>,
    diff: &Entity<BufferDiff>,
    ranges: &[Range<Point>],
    cx: &mut App,
) -> Option<PathKey> {
    let root = repository.read(cx).work_directory_abs_path.clone();
    admit(
        editor,
        ZzedFileFilterKind::Commit {
            sha: commit_sha.to_string(),
        },
        Some(root),
        view_key,
        buffer,
        diff,
        ranges,
        cx,
    )
}

/// Forgets files whose buffers the view removed.
pub fn forget_buffers(editor: &Entity<SplittableEditor>, removed: &[BufferId], cx: &mut App) {
    let Some(filter) = filter_for_editor(editor, cx) else {
        return;
    };
    filter.update(cx, |filter, cx| {
        filter
            .files
            .retain(|file| !removed.contains(&file.buffer.read(cx).remote_id()));
        cx.notify();
    });
}

impl ZzedFileFilter {
    pub fn kind(&self) -> &ZzedFileFilterKind {
        &self.kind
    }

    pub fn workspace(&self, cx: &App) -> Option<Entity<workspace::Workspace>> {
        self.editor
            .upgrade()?
            .read(cx)
            .rhs_editor()
            .read(cx)
            .workspace()
    }

    pub fn root(&self) -> Option<&Arc<Path>> {
        self.root.as_ref()
    }

    pub fn files(&self) -> impl Iterator<Item = &Arc<RelPath>> {
        self.files.iter().map(|file| &file.path)
    }

    pub fn hide_tests(&self) -> bool {
        self.hide_tests
    }

    pub fn has_chosen_files(&self) -> bool {
        self.chosen.is_some()
    }

    pub fn has_chosen_order(&self) -> bool {
        self.chosen_order
    }

    pub fn chapters(&self) -> &[FileChapter] {
        &self.chapters
    }

    pub fn active_chapter(&self) -> Option<usize> {
        self.active_chapter
    }

    pub fn shows(&self, path: &RelPath) -> bool {
        if self.hide_tests && is_test_path(path) {
            return false;
        }
        self.chosen
            .as_ref()
            .is_none_or(|chosen| chosen.iter().any(|candidate| candidate.as_ref() == path))
    }

    /// Shown files, in the order the user sees them.
    pub fn shown_files(&self) -> Vec<Arc<RelPath>> {
        match (&self.chosen, self.chosen_order) {
            (Some(chosen), true) => chosen
                .iter()
                .filter(|path| {
                    self.shows(path) && self.files.iter().any(|file| &file.path == *path)
                })
                .cloned()
                .collect(),
            _ => {
                let mut shown = self
                    .files
                    .iter()
                    .filter(|file| self.shows(&file.path))
                    .map(|file| (file.view_key.clone(), file.path.clone()))
                    .collect::<Vec<_>>();
                shown.sort();
                shown.into_iter().map(|(_, path)| path).collect()
            }
        }
    }

    fn display_key(&self, index: usize) -> Option<PathKey> {
        let file = self.files.get(index)?;
        if !self.shows(&file.path) {
            return None;
        }
        if !self.chosen_order {
            return Some(file.view_key.clone());
        }
        let position = self
            .chosen
            .as_ref()?
            .iter()
            .position(|path| path == &file.path)?;
        Some(PathKey::with_sort_prefix(
            CHOSEN_ORDER_SORT_PREFIX + position as u64,
            file.path.clone(),
        ))
    }

    /// Files added, removed or changed since the chapters were set.
    pub fn changed_since_chapters(&self) -> Vec<Arc<RelPath>> {
        if self.chapters.is_empty() {
            return Vec::new();
        }
        let mut changed = self
            .files
            .iter()
            .filter(|file| self.chapter_baseline.get(&file.path) != Some(&file.ranges))
            .map(|file| file.path.clone())
            .chain(
                self.chapter_baseline
                    .keys()
                    .filter(|path| !self.files.iter().any(|file| &file.path == *path))
                    .cloned(),
            )
            .collect::<Vec<_>>();
        changed.sort();
        changed
    }

    /// Resolves paths relative to the view (or absolute under its root) to
    /// its files, in order and without duplicates, with unknown ones apart.
    pub fn resolve_paths(&self, paths: Vec<String>) -> (Vec<Arc<RelPath>>, Vec<String>) {
        let mut found: Vec<Arc<RelPath>> = Vec::new();
        let mut unknown = Vec::new();
        for path in paths {
            let relative = self
                .root
                .as_ref()
                .and_then(|root| {
                    Path::new(&path)
                        .strip_prefix(root.as_ref())
                        .ok()
                        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                })
                .unwrap_or_else(|| path.trim_start_matches("./").to_string());
            match self
                .files
                .iter()
                .find(|file| file.path.as_unix_str() == relative)
            {
                Some(file) if !found.contains(&file.path) => found.push(file.path.clone()),
                Some(_) => {}
                None => unknown.push(path),
            }
        }
        (found, unknown)
    }

    pub fn set_hide_tests(&mut self, hide_tests: bool, cx: &mut Context<Self>) {
        self.hide_tests = hide_tests;
        self.apply(cx);
    }

    pub fn set_files(
        &mut self,
        files: Option<Vec<Arc<RelPath>>>,
        in_order: bool,
        cx: &mut Context<Self>,
    ) {
        self.active_chapter = None;
        self.set_chosen_files(files, in_order, cx);
    }

    fn set_chosen_files(
        &mut self,
        files: Option<Vec<Arc<RelPath>>>,
        in_order: bool,
        cx: &mut Context<Self>,
    ) {
        self.chosen_order = in_order && files.is_some();
        self.chosen = files;
        self.apply(cx);
    }

    pub fn set_chapters(
        &mut self,
        chapters: Vec<FileChapter>,
        show: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.chapters = chapters;
        self.chapter_baseline = self
            .files
            .iter()
            .map(|file| (file.path.clone(), file.ranges.clone()))
            .collect();
        self.active_chapter = None;
        self.hide_tests = false;
        match show.filter(|index| *index < self.chapters.len()) {
            Some(index) => self.show_chapter(index, cx),
            None => self.apply(cx),
        }
    }

    pub fn show_chapter(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(chapter) = self.chapters.get(index) else {
            return;
        };
        let files = chapter.files.clone();
        self.active_chapter = Some(index);
        self.set_chosen_files(Some(files), true, cx);
    }

    /// Puts the shown files in the editor under their keys, in order.
    fn apply(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let keys = (0..self.files.len())
            .map(|index| self.display_key(index))
            .collect::<Vec<_>>();
        let context_lines = multibuffer_context_lines(cx);
        editor.update(cx, |editor, cx| {
            for (file, key) in self.files.iter_mut().zip(&keys) {
                if let Some(shown_key) = file.shown_key.take()
                    && Some(&shown_key) != key.as_ref()
                {
                    editor.remove_excerpts_for_path(shown_key, cx);
                }
            }
            for (file, key) in self.files.iter_mut().zip(keys) {
                if let Some(key) = key {
                    editor.update_excerpts_for_path(
                        key.clone(),
                        file.buffer.clone(),
                        file.ranges.clone(),
                        context_lines,
                        file.diff.clone(),
                        cx,
                    );
                    file.shown_key = Some(key);
                }
            }
        });
        cx.notify();
    }
}
