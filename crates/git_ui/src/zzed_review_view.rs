//! Zzed: the review bar above the uncommitted, staged, unstaged and branch
//! diffs, a commit and an agent's edits (viewed progress, "No tests", a file picker, the chosen order, the
//! linked pull request, chapters), and the entry points agents use to show the
//! user chosen files in a chosen order.

use std::sync::Arc;

use anyhow::{Result, bail};
use fuzzy::{StringMatch, StringMatchCandidate};
use git::{repository::RepoPath, status::FileStatus};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, Subscription, Task, WeakEntity, Window, rems,
};
use picker::{Picker, PickerDelegate};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::GitDiffBaseSetting;
use ui::{
    Checkbox, ContextMenu, Divider, HighlightedLabel, IconPosition, ListItem, ListItemSpacing,
    PopoverMenu, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{ItemHandle, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace};

use crate::branch_diff::BranchDiff;
use crate::diff_multibuffer::{DiffMultibuffer, GitHubLink, ReviewChapter, is_test_path};
use crate::project_diff::ProjectDiff;
use crate::staged_diff::StagedDiff;
use crate::unstaged_diff::UnstagedDiff;
use crate::zzed_file_filter::{FileChapter, ZzedFileFilter, ZzedFileFilterKind, filter_for_editor};
use editor::SplittableEditor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZzedReviewDiffKind {
    /// Uncommitted changes, against HEAD.
    Uncommitted,
    /// Every change on the branch, against its merge base with the default branch.
    Branch,
    /// Staged changes, against HEAD.
    Staged,
    /// Changes not staged yet, against the index.
    Unstaged,
    /// The commit open in a commit view.
    Commit,
    /// The edits an agent made in one chat, open in its edits view.
    AgentEdits,
}

/// Puts `prompt` in the composer of the agent thread used last, without
/// sending it, so the user can add to it first. Handled by the agent UI.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, gpui::Action)]
#[action(namespace = git)]
#[serde(deny_unknown_fields)]
pub struct ZzedAskAgent {
    pub prompt: String,
    /// [`ZzedAgentThread::key`] of the thread to use; the current one if
    /// unset or no longer open.
    #[serde(default)]
    pub thread: Option<String>,
}

/// An open agent thread the review bar can send prompts to.
#[derive(Clone, Debug, PartialEq)]
pub struct ZzedAgentThread {
    pub key: SharedString,
    pub title: SharedString,
    /// The thread prompts go to unless the user picks another.
    pub is_current: bool,
}

/// Lists the workspace's open agent threads. Set by `agent_ui`, which this
/// crate can't depend on.
pub struct ZzedAgentThreads(
    pub std::rc::Rc<dyn Fn(&Entity<Workspace>, &App) -> Vec<ZzedAgentThread>>,
);

impl gpui::Global for ZzedAgentThreads {}

/// Keeps a long title from widening the review bar.
const MAX_THREAD_TITLE_CHARS: usize = 25;

impl ZzedReviewDiffKind {
    fn name(self) -> &'static str {
        match self {
            Self::Uncommitted => "uncommitted",
            Self::Branch => "branch",
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::Commit => "commit",
            Self::AgentEdits => "agent_edits",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Uncommitted => "uncommitted changes",
            Self::Branch => "branch's changes",
            Self::Staged => "staged changes",
            Self::Unstaged => "unstaged changes",
            Self::Commit => "commit's changes",
            Self::AgentEdits => "agent's edits",
        }
    }
}

#[derive(Serialize)]
pub struct ZzedReviewFile {
    pub path: String,
    pub status: &'static str,
    pub is_test: bool,
    pub viewed: bool,
    pub shown: bool,
}

#[derive(Serialize)]
pub struct ZzedReviewSnapshot {
    pub diff: &'static str,
    pub hide_tests: bool,
    pub chosen_files: bool,
    pub chosen_order: bool,
    /// Shown files, in the order the user sees them.
    pub shown: Vec<String>,
    pub files: Vec<ZzedReviewFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<ZzedReviewChapter>,
    /// One-based, like the chapter numbers the user sees.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_chapter: Option<usize>,
    /// Files added, removed or changed since the chapters were set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed_since_chapters: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointing_at: Option<ZzedReviewCodeFocus>,
}

#[derive(Clone, Serialize)]
pub struct ZzedReviewChapter {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub files: Vec<String>,
}

#[derive(Serialize)]
pub struct ZzedReviewCodeFocus {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// How an agent names a chapter: its one-based number or its title.
pub enum ZzedChapterRef {
    Number(usize),
    Title(String),
}

fn status_name(status: FileStatus) -> &'static str {
    if status.is_conflicted() {
        "conflicted"
    } else if status.is_deleted() {
        "deleted"
    } else if status.is_untracked() {
        "untracked"
    } else if status.is_created() {
        "added"
    } else {
        "modified"
    }
}

/// What a review bar works on: a git diff view's `DiffMultibuffer`, or the
/// file filter of a view that builds its own excerpts.
#[derive(Clone, PartialEq)]
enum ReviewSource {
    Diff(Entity<DiffMultibuffer>),
    Files(Entity<ZzedFileFilter>),
}

/// A chapter as the review bar shows it.
#[derive(Clone)]
struct ChapterLine {
    title: String,
    note: Option<String>,
}

impl ReviewSource {
    fn chapters(&self, cx: &App) -> Vec<ChapterLine> {
        match self {
            Self::Diff(diff) => diff
                .read(cx)
                .zzed_review()
                .chapters()
                .iter()
                .map(|chapter| ChapterLine {
                    title: chapter.title.clone(),
                    note: chapter.note.clone(),
                })
                .collect(),
            Self::Files(filter) => filter
                .read(cx)
                .chapters()
                .iter()
                .map(|chapter| ChapterLine {
                    title: chapter.title.clone(),
                    note: chapter.note.clone(),
                })
                .collect(),
        }
    }

    fn active_chapter(&self, cx: &App) -> Option<usize> {
        match self {
            Self::Diff(diff) => diff.read(cx).zzed_review().active_chapter(),
            Self::Files(filter) => filter.read(cx).active_chapter(),
        }
    }

    fn changed_since_chapters(&self, cx: &App) -> Vec<String> {
        match self {
            Self::Diff(diff) => diff
                .read(cx)
                .zzed_changed_since_chapters(cx)
                .iter()
                .map(|path| path.as_unix_str().to_string())
                .collect(),
            Self::Files(filter) => filter
                .read(cx)
                .changed_since_chapters()
                .iter()
                .map(|path| path.as_unix_str().to_string())
                .collect(),
        }
    }

    fn show_chapter(&self, index: usize, window: &mut Window, cx: &mut App) {
        match self {
            Self::Diff(diff) => {
                diff.update(cx, |diff, cx| diff.zzed_show_chapter(index, window, cx))
            }
            Self::Files(filter) => filter.update(cx, |filter, cx| filter.show_chapter(index, cx)),
        }
    }

    fn observe(&self, cx: &mut Context<ZzedReviewToolbar>) -> Subscription {
        match self {
            Self::Diff(diff) => cx.observe(diff, |_, _, cx| cx.notify()),
            Self::Files(filter) => cx.observe(filter, |_, _, cx| cx.notify()),
        }
    }
}

fn source_of_item(item: &dyn ItemHandle, cx: &App) -> Option<(ZzedReviewDiffKind, ReviewSource)> {
    if let Some((kind, diff)) = diff_of_item(item, cx) {
        return Some((kind, ReviewSource::Diff(diff)));
    }
    let editor = item.act_as::<SplittableEditor>(cx)?;
    let filter = filter_for_editor(&editor, cx)?;
    let kind = match filter.read(cx).kind() {
        ZzedFileFilterKind::Commit { .. } => ZzedReviewDiffKind::Commit,
        ZzedFileFilterKind::AgentEdits => ZzedReviewDiffKind::AgentEdits,
    };
    Some((kind, ReviewSource::Files(filter)))
}

/// The review view open in `workspace`: of `kind` if given, the active one
/// first.
fn review_source(
    workspace: &Workspace,
    kind: Option<ZzedReviewDiffKind>,
    cx: &App,
) -> Option<(ZzedReviewDiffKind, ReviewSource)> {
    workspace
        .active_item(cx)
        .into_iter()
        .chain(workspace.items(cx).map(|item| item.boxed_clone()))
        .filter_map(|item| source_of_item(item.as_ref(), cx))
        .find(|(found, _)| kind.is_none_or(|kind| kind == *found))
}

fn diff_of_item(
    item: &dyn ItemHandle,
    cx: &App,
) -> Option<(ZzedReviewDiffKind, Entity<DiffMultibuffer>)> {
    if let Some(project_diff) = item.act_as::<ProjectDiff>(cx) {
        return Some((
            ZzedReviewDiffKind::Uncommitted,
            project_diff.read(cx).zzed_diff().clone(),
        ));
    }
    if let Some(staged_diff) = item.act_as::<StagedDiff>(cx) {
        return Some((
            ZzedReviewDiffKind::Staged,
            staged_diff.read(cx).zzed_diff().clone(),
        ));
    }
    if let Some(unstaged_diff) = item.act_as::<UnstagedDiff>(cx) {
        return Some((
            ZzedReviewDiffKind::Unstaged,
            unstaged_diff.read(cx).zzed_diff().clone(),
        ));
    }
    let branch_diff = item.act_as::<BranchDiff>(cx)?;
    Some((
        ZzedReviewDiffKind::Branch,
        branch_diff.read(cx).zzed_diff().clone(),
    ))
}

/// The review diff open in `workspace`: of `kind` if given, the active one
/// first.
fn review_diff(
    workspace: &Workspace,
    kind: Option<ZzedReviewDiffKind>,
    cx: &App,
) -> Option<(ZzedReviewDiffKind, Entity<DiffMultibuffer>)> {
    workspace
        .active_item(cx)
        .into_iter()
        .chain(workspace.items(cx).map(|item| item.boxed_clone()))
        .filter_map(|item| diff_of_item(item.as_ref(), cx))
        .find(|(found, _)| kind.is_none_or(|kind| kind == *found))
}

/// Opens (or focuses) the review diff of `kind`; without one, an open review
/// diff, else the diff the `git.diff_base` setting picks.
pub fn zzed_open_review(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    workspace.update(cx, |workspace, cx| {
        if let Some((_, source @ ReviewSource::Files(_))) = review_source(workspace, kind, cx) {
            let item = workspace
                .items(cx)
                .find(|item| {
                    source_of_item(item.as_ref(), cx)
                        .is_some_and(|(_, candidate)| candidate == source)
                })
                .map(|item| item.boxed_clone());
            if let Some(item) = item {
                workspace.activate_item(item.as_ref(), true, false, window, cx);
            }
            return Ok(());
        }
        if let Some(kind @ (ZzedReviewDiffKind::Commit | ZzedReviewDiffKind::AgentEdits)) = kind {
            bail!(
                "No {} view is open: the user has to open it first",
                match kind {
                    ZzedReviewDiffKind::Commit => "commit",
                    _ => "agent edits",
                }
            );
        }
        let kind = kind
            .or_else(|| review_diff(workspace, None, cx).map(|(kind, _)| kind))
            .unwrap_or_else(|| {
                match workspace
                    .project()
                    .read(cx)
                    .git_store()
                    .read(cx)
                    .diff_base()
                {
                    GitDiffBaseSetting::DefaultBranch => ZzedReviewDiffKind::Branch,
                    GitDiffBaseSetting::Head => ZzedReviewDiffKind::Uncommitted,
                }
            });
        if let Some((_, diff)) = review_diff(workspace, Some(kind), cx) {
            let item = workspace
                .items(cx)
                .find(|item| {
                    diff_of_item(item.as_ref(), cx).is_some_and(|(_, candidate)| candidate == diff)
                })
                .map(|item| item.boxed_clone());
            if let Some(item) = item {
                workspace.activate_item(item.as_ref(), true, false, window, cx);
                return Ok(());
            }
        }
        match kind {
            ZzedReviewDiffKind::Uncommitted => ProjectDiff::deploy_at(workspace, None, window, cx),
            ZzedReviewDiffKind::Branch => BranchDiff::deploy_branch_diff(workspace, window, cx),
            ZzedReviewDiffKind::Staged => StagedDiff::deploy_at(workspace, None, window, cx),
            ZzedReviewDiffKind::Unstaged => UnstagedDiff::deploy_at(workspace, None, window, cx),
            ZzedReviewDiffKind::Commit | ZzedReviewDiffKind::AgentEdits => {}
        }
        Ok(())
    })
}

/// The review state, once the diff of `kind` (or any) has loaded its files.
pub fn zzed_review_snapshot(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    cx: &App,
) -> Option<ZzedReviewSnapshot> {
    let (kind, source) = review_source(workspace.read(cx), kind, cx)?;
    let diff = match source {
        ReviewSource::Diff(diff) => diff,
        ReviewSource::Files(filter) => return Some(files_snapshot(kind, filter.read(cx))),
    };
    let diff = diff.read(cx);
    if !diff.zzed_is_loaded(cx) {
        return None;
    }
    let review = diff.zzed_review();
    let shown = review.shown_files();
    let changed_since_chapters = diff
        .zzed_changed_since_chapters(cx)
        .iter()
        .map(|path| path.as_unix_str().to_string())
        .collect();
    Some(ZzedReviewSnapshot {
        changed_since_chapters,
        diff: kind.name(),
        hide_tests: review.hide_tests(),
        chosen_files: review.has_chosen_files(),
        chosen_order: review.has_chosen_order(),
        shown: shown
            .iter()
            .map(|path| path.as_unix_str().to_string())
            .collect(),
        files: review
            .files()
            .iter()
            .map(|(path, status)| ZzedReviewFile {
                path: path.as_unix_str().to_string(),
                status: status_name(*status),
                is_test: is_test_path(path),
                viewed: review.is_viewed(path),
                shown: shown.contains(path),
            })
            .collect(),
        pull_request: match review.github() {
            GitHubLink::Linked(pull_request) => Some(pull_request.url.clone()),
            _ => None,
        },
        chapters: review
            .chapters()
            .iter()
            .map(|chapter| ZzedReviewChapter {
                title: chapter.title.clone(),
                note: chapter.note.clone(),
                files: chapter
                    .files
                    .iter()
                    .map(|path| path.as_unix_str().to_string())
                    .collect(),
            })
            .collect(),
        active_chapter: review.active_chapter().map(|index| index + 1),
        pointing_at: review.focus().map(|focus| ZzedReviewCodeFocus {
            path: focus.path.as_unix_str().to_string(),
            start_line: focus.rows.start() + 1,
            end_line: focus.rows.end() + 1,
            note: focus.note.clone(),
        }),
    })
}

fn files_snapshot(kind: ZzedReviewDiffKind, filter: &ZzedFileFilter) -> ZzedReviewSnapshot {
    let shown = filter.shown_files();
    ZzedReviewSnapshot {
        diff: kind.name(),
        hide_tests: filter.hide_tests(),
        chosen_files: filter.has_chosen_files(),
        chosen_order: filter.has_chosen_order(),
        shown: shown
            .iter()
            .map(|path| path.as_unix_str().to_string())
            .collect(),
        files: filter
            .files()
            .map(|path| ZzedReviewFile {
                path: path.as_unix_str().to_string(),
                status: "changed",
                is_test: is_test_path(path),
                viewed: false,
                shown: shown.contains(path),
            })
            .collect(),
        pull_request: None,
        chapters: filter
            .chapters()
            .iter()
            .map(|chapter| ZzedReviewChapter {
                title: chapter.title.clone(),
                note: chapter.note.clone(),
                files: chapter
                    .files
                    .iter()
                    .map(|path| path.as_unix_str().to_string())
                    .collect(),
            })
            .collect(),
        active_chapter: filter.active_chapter().map(|index| index + 1),
        changed_since_chapters: filter
            .changed_since_chapters()
            .iter()
            .map(|path| path.as_unix_str().to_string())
            .collect(),
        pointing_at: None,
    }
}

/// Shows only `files` (repository-relative or absolute paths), in their
/// order, or every file when `files` is `None`. Returns the paths that aren't
/// in the diff.
pub fn zzed_apply_review(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    files: Option<Vec<String>>,
    hide_tests: Option<bool>,
    window: &mut Window,
    cx: &mut App,
) -> Result<Vec<String>> {
    let diff = match review_source(workspace.read(cx), kind, cx) {
        Some((_, ReviewSource::Diff(diff))) => diff,
        Some((_, ReviewSource::Files(filter))) => {
            let mut unknown = Vec::new();
            let chosen = files.map(|files| {
                let (chosen, missing) = filter.read(cx).resolve_paths(files);
                unknown = missing;
                chosen
            });
            filter.update(cx, |filter, cx| {
                if let Some(hide_tests) = hide_tests.or(chosen.as_ref().map(|_| false)) {
                    filter.set_hide_tests(hide_tests, cx);
                }
                filter.set_files(chosen, true, cx);
            });
            return Ok(unknown);
        }
        None => bail!("No diff is open"),
    };
    let mut unknown = Vec::new();
    let chosen = files.map(|files| {
        let (chosen, missing) = resolve_paths(&diff, files, cx);
        unknown = missing;
        chosen
    });
    diff.update(cx, |diff, cx| {
        if let Some(hide_tests) = hide_tests.or(chosen.as_ref().map(|_| false)) {
            diff.zzed_review_set_hide_tests_quietly(hide_tests);
        }
        diff.zzed_set_files(chosen, true, window, cx);
    });
    Ok(unknown)
}

fn open_diff(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    cx: &App,
) -> Result<Entity<DiffMultibuffer>> {
    match review_source(workspace.read(cx), kind, cx) {
        Some((_, ReviewSource::Diff(diff))) => Ok(diff),
        Some((kind, ReviewSource::Files(_))) => {
            bail!("The {} view can't do this", kind.name())
        }
        None => bail!("No diff is open"),
    }
}

/// Resolves repository-relative or absolute paths to the diff's files, in
/// order and without duplicates, with the ones not in the diff apart.
fn resolve_paths(
    diff: &Entity<DiffMultibuffer>,
    files: Vec<String>,
    cx: &App,
) -> (Vec<RepoPath>, Vec<String>) {
    let diff = diff.read(cx);
    let work_directory = diff
        .repo(cx)
        .map(|repo| repo.read(cx).work_directory_abs_path.clone());
    let review = diff.zzed_review();
    let mut found = Vec::new();
    let mut unknown = Vec::new();
    for file in files {
        let relative = work_directory
            .as_ref()
            .and_then(|directory| {
                std::path::Path::new(&file)
                    .strip_prefix(directory.as_ref())
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| file.trim_start_matches("./").to_string());
        match RepoPath::new(&relative).ok().filter(|path| {
            review
                .files()
                .iter()
                .any(|(candidate, _)| candidate == path)
        }) {
            Some(path) if !found.contains(&path) => found.push(path),
            Some(_) => {}
            None => unknown.push(file),
        }
    }
    (found, unknown)
}

/// Replaces the review's chapters and shows chapter `show` (one-based).
/// Returns the paths that aren't in the diff.
pub fn zzed_set_review_chapters(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    chapters: Vec<ZzedReviewChapter>,
    show: Option<usize>,
    window: &mut Window,
    cx: &mut App,
) -> Result<Vec<String>> {
    if let Some((_, ReviewSource::Files(filter))) = review_source(workspace.read(cx), kind, cx) {
        let mut unknown = Vec::new();
        let chapters = chapters
            .into_iter()
            .map(|chapter| {
                let (files, missing) = filter.read(cx).resolve_paths(chapter.files);
                unknown.extend(missing);
                FileChapter {
                    title: chapter.title,
                    note: chapter.note.filter(|note| !note.trim().is_empty()),
                    files,
                }
            })
            .collect::<Vec<_>>();
        if chapters.iter().all(|chapter| chapter.files.is_empty()) {
            bail!("None of the chapters' files are in the view: {unknown:?}");
        }
        let show = show.unwrap_or(1).checked_sub(1);
        filter.update(cx, |filter, cx| filter.set_chapters(chapters, show, cx));
        return Ok(unknown);
    }
    let diff = open_diff(workspace, kind, cx)?;
    let mut unknown = Vec::new();
    let chapters = chapters
        .into_iter()
        .map(|chapter| {
            let (files, missing) = resolve_paths(&diff, chapter.files, cx);
            unknown.extend(missing);
            ReviewChapter {
                title: chapter.title,
                note: chapter.note.filter(|note| !note.trim().is_empty()),
                files,
            }
        })
        .collect::<Vec<_>>();
    if chapters.iter().all(|chapter| chapter.files.is_empty()) {
        bail!("None of the chapters' files are in the diff: {unknown:?}");
    }
    let show = show.unwrap_or(1).checked_sub(1);
    diff.update(cx, |diff, cx| {
        diff.zzed_review_set_hide_tests_quietly(false);
        diff.zzed_set_chapters(chapters, show, window, cx);
    });
    Ok(unknown)
}

pub fn zzed_show_review_chapter(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    chapter: ZzedChapterRef,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let Some((_, source)) = review_source(workspace.read(cx), kind, cx) else {
        bail!("No diff is open");
    };
    let chapters = source.chapters(cx);
    if chapters.is_empty() {
        bail!("The review has no chapters yet: set them with set_review_chapters");
    }
    let index = match &chapter {
        ZzedChapterRef::Number(number) => number
            .checked_sub(1)
            .filter(|index| *index < chapters.len()),
        ZzedChapterRef::Title(title) => chapters
            .iter()
            .position(|chapter| chapter.title.eq_ignore_ascii_case(title.trim())),
    };
    let Some(index) = index else {
        let titles = chapters
            .iter()
            .enumerate()
            .map(|(index, chapter)| format!("{}. {}", index + 1, chapter.title))
            .collect::<Vec<_>>();
        bail!("No such chapter. The chapters are: {}", titles.join(", "));
    };
    source.show_chapter(index, window, cx);
    Ok(())
}

/// Starts pointing at lines `start_line..=end_line` (one-based, in the file as
/// it is now) of `path`; call [`zzed_focus_review_code`] once the diff has
/// reloaded.
pub fn zzed_point_at_code(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    path: String,
    start_line: u32,
    end_line: Option<u32>,
    note: Option<String>,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let diff = open_diff(workspace, kind, cx)?;
    let (found, _) = resolve_paths(&diff, vec![path.clone()], cx);
    let Some(path) = found.into_iter().next() else {
        bail!("{path} isn't one of the diff's changed files");
    };
    let start_line = start_line.max(1);
    let end_line = end_line.unwrap_or(start_line).max(start_line);
    diff.update(cx, |diff, cx| {
        diff.zzed_reveal_code(
            path,
            start_line - 1..=end_line - 1,
            note.filter(|note| !note.trim().is_empty()),
            window,
            cx,
        )
    });
    Ok(())
}

pub fn zzed_focus_review_code(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let diff = open_diff(workspace, kind, cx)?;
    diff.update(cx, |diff, cx| diff.zzed_focus_code(window, cx))
}

pub fn zzed_clear_review_code(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let diff = open_diff(workspace, kind, cx)?;
    diff.update(cx, |diff, cx| diff.zzed_clear_focus(window, cx));
    Ok(())
}

pub struct ZzedReviewToolbar {
    source: Option<ReviewSource>,
    kind: ZzedReviewDiffKind,
    /// The thread the user picked for this bar's prompts, by its key.
    pinned_thread: Option<SharedString>,
    _observation: Option<Subscription>,
    /// Saved files can outdate the chapters without changing the diff's file list.
    _project_subscription: Option<Subscription>,
}

impl ZzedReviewToolbar {
    fn diff(&self) -> Option<&Entity<DiffMultibuffer>> {
        match &self.source {
            Some(ReviewSource::Diff(diff)) => Some(diff),
            _ => None,
        }
    }

    /// The open chats, the one the bar's prompts go to, and its key when the
    /// user picked it.
    fn thread_target(
        &self,
        workspace: Option<Entity<Workspace>>,
        cx: &App,
    ) -> (
        Vec<ZzedAgentThread>,
        Option<ZzedAgentThread>,
        Option<String>,
    ) {
        let threads = workspace
            .zip(cx.try_global::<ZzedAgentThreads>())
            .map(|(workspace, threads)| (threads.0)(&workspace, cx))
            .unwrap_or_default();
        let target = self
            .pinned_thread
            .as_ref()
            .and_then(|pinned| threads.iter().find(|thread| &thread.key == pinned))
            .or_else(|| threads.iter().find(|thread| thread.is_current))
            .cloned();
        let thread = self
            .pinned_thread
            .clone()
            .filter(|_| target.as_ref().is_some_and(|target| !target.is_current))
            .map(|key| key.to_string());
        (threads, target, thread)
    }

    pub fn new(_: &mut Context<Self>) -> Self {
        Self {
            source: None,
            kind: ZzedReviewDiffKind::Uncommitted,
            pinned_thread: None,
            _observation: None,
            _project_subscription: None,
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for ZzedReviewToolbar {}

impl ToolbarItemView for ZzedReviewToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        let source = active_pane_item.and_then(|item| source_of_item(item, cx));
        if let Some((kind, _)) = &source {
            self.kind = *kind;
        }
        self.source = source.map(|(_, source)| source);
        self._project_subscription = self
            .diff()
            .and_then(|diff| diff.read(cx).zzed_project(cx))
            .map(|project| {
                cx.subscribe(&project, |this, _, event, cx| {
                    let has_chapters = this
                        .diff()
                        .is_some_and(|diff| !diff.read(cx).zzed_review().chapters().is_empty());
                    if has_chapters && matches!(event, project::Event::WorktreeUpdatedEntries(..)) {
                        cx.notify();
                    }
                })
            });
        self._observation = self.source.clone().map(|source| source.observe(cx));
        cx.notify();
        if self.source.is_some() {
            ToolbarItemLocation::Secondary
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for ZzedReviewToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let diff = match self.source.clone() {
            Some(ReviewSource::Diff(diff)) => diff,
            Some(ReviewSource::Files(filter)) => return self.render_files_bar(filter, cx),
            None => return div().into_any_element(),
        };
        let review = diff.read(cx).zzed_review();
        let total = review.files().len();
        let viewed = review.viewed_count();
        let shown = review.shown_files().len();
        let hide_tests = review.hide_tests();
        let has_chosen_files = review.has_chosen_files();
        let has_chosen_order = review.has_chosen_order();
        let github = review.github().clone();
        let github_error = review.github_error().cloned();
        let has_chapters = !review.chapters().is_empty();
        let kind = self.kind;
        let (threads, target, thread) = self.thread_target(diff.read(cx).zzed_workspace(), cx);

        let files_label = if shown == total {
            format!("All {total} files")
        } else {
            format!("{shown} of {total} files")
        };

        let top_row = h_flex()
            .w_full()
            .gap_2()
            .flex_wrap()
            .child(
                Label::new(format!("{viewed}/{total} viewed"))
                    .size(LabelSize::Small)
                    .color(if total > 0 && viewed == total {
                        Color::Success
                    } else {
                        Color::Muted
                    }),
            )
            .child(Divider::vertical())
            .child(
                Checkbox::new("zzed-review-hide-tests", hide_tests.into())
                    .label("No tests")
                    .label_size(LabelSize::Small)
                    .on_click({
                        let diff = diff.downgrade();
                        move |state, window, cx| {
                            let hide_tests = state.selected();
                            diff.update(cx, |diff, cx| {
                                diff.zzed_set_hide_tests(hide_tests, window, cx)
                            })
                            .log_err();
                        }
                    }),
            )
            .child({
                let diff = diff.downgrade();
                PopoverMenu::new("zzed-review-files")
                    .trigger(
                        Button::new("zzed-review-files-trigger", files_label)
                            .label_size(LabelSize::Small)
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    )
                    .menu(move |window, cx| {
                        let delegate = ReviewFilesDelegate::new(diff.clone(), cx)?;
                        Some(cx.new(|cx| {
                            Picker::uniform_list(delegate, window, cx)
                                .initial_width(rems(34.))
                                .max_height(rems(24.))
                        }))
                    })
            })
            .when(has_chosen_files, |this| {
                this.child(
                    Button::new("zzed-review-show-all", "Show all")
                        .label_size(LabelSize::Small)
                        .on_click({
                            let diff = diff.downgrade();
                            move |_, window, cx| {
                                diff.update(cx, |diff, cx| {
                                    diff.zzed_set_files(None, false, window, cx)
                                })
                                .log_err();
                            }
                        }),
                )
            })
            .when(has_chosen_order, |this| {
                this.child(
                    Button::new("zzed-review-reset-order", "Custom order")
                        .label_size(LabelSize::Small)
                        .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                        .tooltip(Tooltip::text("Go back to the diff's own order"))
                        .on_click({
                            let diff = diff.downgrade();
                            move |_, window, cx| {
                                diff.update(cx, |diff, cx| diff.zzed_reset_order(window, cx))
                                    .log_err();
                            }
                        }),
                )
            })
            .when(!has_chapters && total > 0, |this| {
                this.child(
                    Button::new("zzed-review-build-chapters", "Build chapters")
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(
                            "Ask the agent to split this diff into chapters. \
                             The prompt waits in its message box for you to send.",
                        ))
                        .on_click({
                            let thread = thread.clone();
                            move |_, window, cx| {
                                ask_agent(build_chapters_prompt(kind), thread.clone(), window, cx)
                            }
                        }),
                )
            })
            .when(shown > 0, |this| {
                let shown_files = review
                    .shown_files()
                    .iter()
                    .map(|path| path.as_unix_str().to_string())
                    .collect::<Vec<_>>();
                let scope = explain_scope(
                    kind,
                    &shown_files,
                    explain_command(kind, &shown_files, diff.read(cx).zzed_merge_base_ref(cx)),
                );
                this.child(render_explain_button(
                    shown,
                    scope,
                    thread.clone(),
                    target.as_ref().map(|target| target.title.clone()),
                    cx,
                ))
            })
            .child(render_thread_target(
                target,
                threads,
                cx.entity().downgrade(),
            ))
            .child(div().flex_1())
            .when_some(github_error, |this, error| {
                this.child(
                    Label::new(error)
                        .size(LabelSize::Small)
                        .color(Color::Error)
                        .truncate(),
                )
            })
            .child(render_github_link(github, diff.downgrade()));
        v_flex()
            .w_full()
            .gap_1()
            .child(top_row)
            .children(render_story_row(
                &ReviewSource::Diff(diff),
                kind,
                thread,
                cx,
            ))
            .into_any_element()
    }
}

impl ZzedReviewToolbar {
    /// The bar of a view with a file filter: no viewed marks, GitHub or file
    /// picker, since those need a git diff behind them.
    fn render_files_bar(
        &self,
        filter: Entity<ZzedFileFilter>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let kind = self.kind;
        let (total, shown_files, hide_tests, has_chosen_files, has_chosen_order, has_chapters) = {
            let filter = filter.read(cx);
            (
                filter.files().count(),
                filter
                    .shown_files()
                    .iter()
                    .map(|path| path.as_unix_str().to_string())
                    .collect::<Vec<_>>(),
                filter.hide_tests(),
                filter.has_chosen_files(),
                filter.has_chosen_order(),
                !filter.chapters().is_empty(),
            )
        };
        let shown = shown_files.len();
        let (threads, target, thread) = self.thread_target(filter.read(cx).workspace(cx), cx);
        let files_label = if shown == total {
            format!("All {total} files")
        } else {
            format!("{shown} of {total} files")
        };
        let base_ref = match filter.read(cx).kind() {
            ZzedFileFilterKind::Commit { sha } => Some(sha.clone()),
            ZzedFileFilterKind::AgentEdits => None,
        };
        let weak_filter = filter.downgrade();
        let top_row = h_flex()
            .w_full()
            .gap_2()
            .flex_wrap()
            .child(
                Label::new(files_label)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(Divider::vertical())
            .child(
                Checkbox::new("zzed-review-hide-tests", hide_tests.into())
                    .label("No tests")
                    .label_size(LabelSize::Small)
                    .on_click({
                        let weak_filter = weak_filter.clone();
                        move |state, _, cx| {
                            let hide_tests = state.selected();
                            weak_filter
                                .update(cx, |filter, cx| filter.set_hide_tests(hide_tests, cx))
                                .log_err();
                        }
                    }),
            )
            .when(has_chosen_files || has_chosen_order, |this| {
                this.child(
                    Button::new("zzed-review-show-all", "Show all")
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text("Show every file, in the view's own order"))
                        .on_click({
                            let weak_filter = weak_filter.clone();
                            move |_, _, cx| {
                                weak_filter
                                    .update(cx, |filter, cx| filter.set_files(None, false, cx))
                                    .log_err();
                            }
                        }),
                )
            })
            .when(!has_chapters && total > 0, |this| {
                this.child(
                    Button::new("zzed-review-build-chapters", "Build chapters")
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(
                            "Ask the agent to split these changes into chapters. \
                             The prompt waits in its message box for you to send.",
                        ))
                        .on_click({
                            let thread = thread.clone();
                            move |_, window, cx| {
                                ask_agent(build_chapters_prompt(kind), thread.clone(), window, cx)
                            }
                        }),
                )
            })
            .when(shown > 0, |this| {
                let command = explain_command(kind, &shown_files, base_ref);
                let scope = explain_scope(kind, &shown_files, command);
                this.child(render_explain_button(
                    shown,
                    scope,
                    thread.clone(),
                    target.as_ref().map(|target| target.title.clone()),
                    cx,
                ))
            })
            .child(render_thread_target(
                target,
                threads,
                cx.entity().downgrade(),
            ));
        v_flex()
            .w_full()
            .gap_1()
            .child(top_row)
            .children(render_story_row(
                &ReviewSource::Files(filter),
                kind,
                thread,
                cx,
            ))
            .into_any_element()
    }
}

/// The agent's chapters and the code it's pointing at, when there are any.
fn render_story_row(
    source: &ReviewSource,
    kind: ZzedReviewDiffKind,
    thread: Option<String>,
    cx: &App,
) -> Option<AnyElement> {
    let changed_since_chapters = source.changed_since_chapters(cx);
    let chapters = source.chapters(cx);
    let active = source.active_chapter(cx);
    let (focus, weak_diff) = match source {
        ReviewSource::Diff(diff) => (
            diff.read(cx).zzed_review().focus().cloned(),
            Some(diff.downgrade()),
        ),
        ReviewSource::Files(_) => (None, None),
    };
    if chapters.is_empty() && focus.is_none() {
        return None;
    }
    let mut row = h_flex().w_full().gap_2();

    if !chapters.is_empty() {
        let count = chapters.len();
        let active_chapter = active.and_then(|index| chapters.get(index));
        let label = match (active, active_chapter) {
            (Some(index), Some(chapter)) => format!("{}/{count}: {}", index + 1, chapter.title),
            _ => format!("{count} chapters"),
        };
        let previous = active.and_then(|index| index.checked_sub(1));
        let next = match active {
            Some(index) => Some(index + 1).filter(|next| *next < count),
            None => Some(0),
        };
        let show_chapter = |index: Option<usize>| {
            let source = source.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                if let Some(index) = index {
                    source.show_chapter(index, window, cx);
                }
            }
        };
        row = row
            .child(
                IconButton::new("zzed-review-previous-chapter", IconName::ChevronLeft)
                    .icon_size(IconSize::Small)
                    .disabled(previous.is_none())
                    .tooltip(Tooltip::text("Previous chapter"))
                    .on_click(show_chapter(previous)),
            )
            .child({
                let source = source.clone();
                let chapters = chapters.clone();
                PopoverMenu::new("zzed-review-chapters")
                    .trigger(
                        Button::new("zzed-review-chapters-trigger", label)
                            .label_size(LabelSize::Small)
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                    )
                    .menu(move |window, cx| {
                        let source = source.clone();
                        let chapters = chapters.clone();
                        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                            for (index, chapter) in chapters.iter().enumerate() {
                                let source = source.clone();
                                menu = menu.toggleable_entry(
                                    format!("{}. {}", index + 1, chapter.title),
                                    active == Some(index),
                                    IconPosition::Start,
                                    None,
                                    move |window, cx| source.show_chapter(index, window, cx),
                                );
                            }
                            menu
                        }))
                    })
            })
            .child(
                IconButton::new("zzed-review-next-chapter", IconName::ChevronRight)
                    .icon_size(IconSize::Small)
                    .disabled(next.is_none())
                    .tooltip(Tooltip::text("Next chapter"))
                    .on_click(show_chapter(next)),
            )
            .when_some(
                next.zip(next.and_then(|index| chapters.get(index))),
                |row, (index, chapter)| {
                    let prompt = next_chapter_prompt(kind, index, &chapter.title);
                    row.child(
                        Button::new("zzed-review-ask-next-chapter", "Next chapter")
                            .label_size(LabelSize::Small)
                            .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
                            .tooltip(Tooltip::text(format!(
                                "Ask the agent to walk you through chapter {}. \
                             The prompt waits in its message box for you to send.",
                                index + 1
                            )))
                            .on_click({
                                let thread = thread.clone();
                                move |_, window, cx| {
                                    ask_agent(prompt.clone(), thread.clone(), window, cx)
                                }
                            }),
                    )
                },
            )
            .when(!changed_since_chapters.is_empty(), |row| {
                let count = changed_since_chapters.len();
                let prompt = redo_chapters_prompt(kind, &changed_since_chapters);
                row.child(
                    div()
                        .id("zzed-review-chapters-outdated")
                        .tooltip(Tooltip::text(format!(
                            "{count} {} changed since the chapters were made. \
                             They still work, but may be missing changes.",
                            if count == 1 { "file" } else { "files" }
                        )))
                        .child(
                            Label::new("Outdated")
                                .size(LabelSize::Small)
                                .color(Color::Warning),
                        ),
                )
                .child(
                    Button::new("zzed-review-redo-chapters", "Redo chapters")
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(
                            "Ask the agent to update the chapters for what changed. \
                             The prompt waits in its message box for you to send.",
                        ))
                        .on_click(move |_, window, cx| {
                            ask_agent(prompt.clone(), thread.clone(), window, cx)
                        }),
                )
            })
            .when_some(
                active_chapter.and_then(|chapter| chapter.note.clone()),
                |row, note| row.child(render_note("zzed-review-chapter-note", note)),
            );
    }

    if let Some((focus, weak_diff)) = focus.zip(weak_diff) {
        let lines = if focus.rows.start() == focus.rows.end() {
            format!("{}:{}", focus.path.as_unix_str(), focus.rows.start() + 1)
        } else {
            format!(
                "{}:{}–{}",
                focus.path.as_unix_str(),
                focus.rows.start() + 1,
                focus.rows.end() + 1
            )
        };
        row = row
            .when(!chapters.is_empty(), |row| row.child(Divider::vertical()))
            .child(
                Button::new("zzed-review-focus", lines)
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::ArrowRight).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Scroll back to these lines"))
                    .on_click({
                        let weak_diff = weak_diff.clone();
                        move |_, window, cx| {
                            weak_diff
                                .update(cx, |diff, cx| diff.zzed_focus_code(window, cx).log_err())
                                .log_err();
                        }
                    }),
            )
            .when_some(focus.note, |row, note| {
                row.child(render_note("zzed-review-focus-note", note))
            })
            .child(
                IconButton::new("zzed-review-clear-focus", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .tooltip(Tooltip::text("Stop pointing at these lines"))
                    .on_click(move |_, window, cx| {
                        weak_diff
                            .update(cx, |diff, cx| diff.zzed_clear_focus(window, cx))
                            .log_err();
                    }),
            );
    }
    Some(row.into_any_element())
}

fn explain_command(
    kind: ZzedReviewDiffKind,
    paths: &[String],
    base_ref: Option<String>,
) -> Option<String> {
    let quoted = paths
        .iter()
        .map(|path| format!("'{path}'"))
        .collect::<Vec<_>>()
        .join(" ");
    match kind {
        ZzedReviewDiffKind::Uncommitted => Some(format!("git diff HEAD -- {quoted}")),
        ZzedReviewDiffKind::Staged => Some(format!("git diff --cached -- {quoted}")),
        ZzedReviewDiffKind::Unstaged => Some(format!("git diff -- {quoted}")),
        ZzedReviewDiffKind::Branch => Some(format!(
            "git diff $(git merge-base {} HEAD) -- {quoted}",
            base_ref.as_deref().unwrap_or("origin/HEAD")
        )),
        ZzedReviewDiffKind::Commit => base_ref.map(|sha| format!("git show {sha} -- {quoted}")),
        ZzedReviewDiffKind::AgentEdits => None,
    }
}

/// What "Explain" covers in a diff view: the files it shows, so filters and
/// the open chapter narrow it.
fn explain_scope(kind: ZzedReviewDiffKind, paths: &[String], command: Option<String>) -> String {
    let how = match (kind, command) {
        (_, Some(command)) => format!("\n\nSee them with `{command}`."),
        (ZzedReviewDiffKind::AgentEdits, None) => {
            "\n\nThese are the edits you made in this chat.".to_string()
        }
        _ => String::new(),
    };
    let untracked = match kind {
        ZzedReviewDiffKind::Uncommitted | ZzedReviewDiffKind::Unstaged => {
            " New files that git doesn't track yet don't show in it: read those directly."
        }
        _ => "",
    };
    format!(
        "Explain the {} in {}:\n{}{how}{untracked}",
        kind.description(),
        if paths.len() == 1 {
            "this file"
        } else {
            "these files"
        },
        paths
            .iter()
            .map(|path| format!("- {path}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// "Explain N files", with a menu for the style and where the answer goes.
fn render_explain_button(
    shown: usize,
    scope: String,
    thread: Option<String>,
    chat_title: Option<SharedString>,
    cx: &App,
) -> AnyElement {
    use editor::zzed_explain::{
        ExplainAnswerIn, ExplainChoices, ExplainCode, explain_choices, explain_styles,
        remember_explain_choices,
    };
    let choices = explain_choices(cx);
    let chat_label = match &chat_title {
        Some(title) => format!(
            "“{}”",
            util::truncate_and_trailoff(title, MAX_THREAD_TITLE_CHARS)
        ),
        None => "The agent panel's chat".to_string(),
    };
    let destination = match choices.answer_in {
        ExplainAnswerIn::SideTab => "a side tab".to_string(),
        ExplainAnswerIn::Chat => chat_label.clone(),
    };
    let explain = {
        move |style: Option<String>, window: &mut Window, cx: &mut App| {
            window.dispatch_action(
                Box::new(ExplainCode {
                    style,
                    answer_in: None,
                    scope: Some(scope.clone()),
                    thread: thread.clone(),
                }),
                cx,
            );
        }
    };
    h_flex()
        .child(
            Button::new(
                "zzed-review-explain",
                if shown == 1 {
                    "Explain 1 file".to_string()
                } else {
                    format!("Explain {shown} files")
                },
            )
            .label_size(LabelSize::Small)
            .start_icon(Icon::new(IconName::ZedAssistant).size(IconSize::XSmall))
            .tooltip(Tooltip::text(format!(
                "Ask the agent to explain the files shown, {} style, answered in {destination}",
                choices.style
            )))
            .on_click({
                let explain = explain.clone();
                move |_, window, cx| explain(None, window, cx)
            }),
        )
        .child(
            PopoverMenu::new("zzed-review-explain-options")
                .trigger(
                    IconButton::new("zzed-review-explain-options-trigger", IconName::ChevronDown)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text("Explain style and where the answer goes")),
                )
                .menu(move |window, cx| {
                    let choices = explain_choices(cx);
                    let styles = explain_styles(cx);
                    let explain = explain.clone();
                    let chat_label = chat_label.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        menu = menu.header("Explain");
                        for style in &styles {
                            let explain = explain.clone();
                            let name = style.name.clone();
                            menu = menu.toggleable_entry(
                                name.clone(),
                                choices.style == name.as_ref(),
                                IconPosition::Start,
                                None,
                                move |window, cx| explain(Some(name.to_string()), window, cx),
                            );
                        }
                        menu = menu.separator().header("Answer in");
                        for (label, answer_in) in [
                            ("Side tab".to_string(), ExplainAnswerIn::SideTab),
                            (chat_label.clone(), ExplainAnswerIn::Chat),
                        ] {
                            let style = choices.style.clone();
                            menu = menu.toggleable_entry(
                                label,
                                choices.answer_in == answer_in,
                                IconPosition::Start,
                                None,
                                move |_, cx| {
                                    remember_explain_choices(
                                        ExplainChoices {
                                            style: style.clone(),
                                            answer_in,
                                        },
                                        cx,
                                    );
                                    cx.refresh_windows();
                                },
                            );
                        }
                        menu
                    }))
                }),
        )
        .into_any_element()
}

fn ask_agent(prompt: String, thread: Option<String>, window: &mut Window, cx: &mut App) {
    window.dispatch_action(Box::new(ZzedAskAgent { prompt, thread }), cx);
}

/// Names the chat the bar's prompts go to, and lets the user pick another.
fn render_thread_target(
    target: Option<ZzedAgentThread>,
    threads: Vec<ZzedAgentThread>,
    toolbar: WeakEntity<ZzedReviewToolbar>,
) -> AnyElement {
    let label = match &target {
        Some(target) => format!(
            "To “{}”",
            util::truncate_and_trailoff(&target.title, MAX_THREAD_TITLE_CHARS)
        ),
        None => "To the agent panel".to_string(),
    };
    let target_key = target.map(|target| target.key);
    PopoverMenu::new("zzed-review-thread-target")
        .trigger(
            Button::new("zzed-review-thread-target-trigger", label)
                .label_size(LabelSize::Small)
                .color(Color::Muted)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                .tooltip(Tooltip::text("The agent chat the review prompts go to")),
        )
        .menu(move |window, cx| {
            let threads = threads.clone();
            let target_key = target_key.clone();
            let toolbar = toolbar.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                if threads.is_empty() {
                    return menu.label("No agent chat is open");
                }
                for thread in threads {
                    let toolbar = toolbar.clone();
                    let label = if thread.is_current {
                        format!("{} (last used)", thread.title)
                    } else {
                        thread.title.to_string()
                    };
                    let key = (!thread.is_current).then(|| thread.key.clone());
                    menu = menu.toggleable_entry(
                        label,
                        target_key.as_ref() == Some(&thread.key),
                        IconPosition::Start,
                        None,
                        move |_, cx| {
                            toolbar
                                .update(cx, |toolbar, cx| {
                                    toolbar.pinned_thread = key.clone();
                                    cx.notify();
                                })
                                .log_err();
                        },
                    );
                }
                menu
            }))
        })
        .into_any_element()
}

fn build_chapters_prompt(kind: ZzedReviewDiffKind) -> String {
    format!(
        "Split the {} into review chapters with the `set_review_chapters` tool \
         (diff: \"{}\"). Each chapter is one part of the story of this change, \
         such as the data model, the API or the UI, with its files in reading \
         order and a one-line note on what to look for. Order the chapters so \
         each builds on the ones before it.",
        kind.description(),
        kind.name()
    )
}

fn redo_chapters_prompt(kind: ZzedReviewDiffKind, changed: &[String]) -> String {
    const LISTED: usize = 20;
    let mut files = changed
        .iter()
        .take(LISTED)
        .map(|path| format!("- {path}"))
        .collect::<Vec<_>>();
    if changed.len() > LISTED {
        files.push(format!("- and {} more", changed.len() - LISTED));
    }
    format!(
        "The {} changed since you made the review chapters. These files were \
         added, removed or edited:\n{}\n\nUpdate the chapters with \
         `set_review_chapters` (diff: \"{}\"), keeping the ones that still fit.",
        kind.description(),
        files.join("\n"),
        kind.name()
    )
}

fn next_chapter_prompt(kind: ZzedReviewDiffKind, index: usize, title: &str) -> String {
    format!(
        "Show me chapter {} of the review, \"{title}\", with `show_review_chapter` \
         (diff: \"{}\") and walk me through it.",
        index + 1,
        kind.name()
    )
}

fn render_note(id: &'static str, note: String) -> AnyElement {
    div()
        .id(id)
        .min_w_0()
        .flex_shrink_1()
        .overflow_hidden()
        .tooltip(Tooltip::text(note.clone()))
        .child(
            Label::new(note)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
        )
        .into_any_element()
}

fn render_github_link(github: GitHubLink, diff: WeakEntity<DiffMultibuffer>) -> AnyElement {
    let refresh = IconButton::new("zzed-review-github-refresh", IconName::RotateCw)
        .icon_size(IconSize::XSmall)
        .tooltip(Tooltip::text("Reload viewed files from GitHub"))
        .on_click(move |_, _, cx| {
            diff.update(cx, |diff, cx| diff.zzed_refresh_github(cx))
                .log_err();
        });
    match github {
        GitHubLink::Off => Label::new("Viewed files are saved in Zzed")
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element(),
        GitHubLink::Loading => Label::new("Looking for a pull request…")
            .size(LabelSize::Small)
            .color(Color::Muted)
            .into_any_element(),
        GitHubLink::NoPullRequest => h_flex()
            .gap_1()
            .child(
                Label::new("No open PR, viewed files are saved in Zzed")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(refresh)
            .into_any_element(),
        GitHubLink::Failed(error) => h_flex()
            .gap_1()
            .child(
                Label::new("Couldn't reach GitHub")
                    .size(LabelSize::Small)
                    .color(Color::Warning),
            )
            .id("zzed-review-github-failed")
            .tooltip(Tooltip::text(error))
            .child(refresh)
            .into_any_element(),
        GitHubLink::Linked(pull_request) => {
            let url = pull_request.url.clone();
            h_flex()
                .gap_1()
                .child(
                    Button::new(
                        "zzed-review-pull-request",
                        format!("Synced with PR #{}", pull_request.number),
                    )
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Github).size(IconSize::XSmall))
                    .tooltip(Tooltip::text("Open the pull request"))
                    .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .child(refresh)
                .into_any_element()
        }
    }
}

struct ReviewFilesDelegate {
    diff: WeakEntity<DiffMultibuffer>,
    /// Shown files in their order, then the hidden ones.
    paths: Vec<RepoPath>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl ReviewFilesDelegate {
    fn new(diff: WeakEntity<DiffMultibuffer>, cx: &App) -> Option<Self> {
        let review_diff = diff.upgrade()?;
        let review = review_diff.read(cx).zzed_review();
        let mut paths = review.shown_files();
        for (path, _) in review.files() {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
        Some(Self {
            diff,
            paths,
            matches: Vec::new(),
            selected_index: 0,
        })
    }
}

impl PickerDelegate for ReviewFilesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "zzed review files"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Show or hide files…".into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self
            .paths
            .iter()
            .enumerate()
            .map(|(index, path)| StringMatchCandidate::new(index, path.as_unix_str()))
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = if query.is_empty() {
                candidates
                    .into_iter()
                    .map(|candidate| StringMatch {
                        candidate_id: candidate.id,
                        string: candidate.string,
                        positions: Vec::new(),
                        score: 0.0,
                    })
                    .collect()
            } else {
                fuzzy::match_strings_sync(
                    &candidates,
                    &query,
                    true,
                    true,
                    10_000,
                    &std::sync::atomic::AtomicBool::new(false),
                )
            };
            picker
                .update(cx, |picker, _| {
                    let delegate = &mut picker.delegate;
                    delegate.matches = matches;
                    delegate.selected_index = delegate
                        .selected_index
                        .min(delegate.matches.len().saturating_sub(1));
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(path) = self
            .matches
            .get(self.selected_index)
            .and_then(|hit| self.paths.get(hit.candidate_id))
            .cloned()
        else {
            return;
        };
        self.diff
            .update(cx, |diff, cx| diff.zzed_toggle_file(path, window, cx))
            .log_err();
        cx.notify();
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let hit = self.matches.get(index)?;
        let path = self.paths.get(hit.candidate_id)?;
        let diff = self.diff.upgrade()?;
        let review = diff.read(cx).zzed_review();
        let shown = review.shows(path);
        let viewed = review.is_viewed(path);
        Some(
            ListItem::new(("zzed-review-file", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Checkbox::new(("zzed-review-file-shown", index), shown.into())
                        .visualization_only(true),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_between()
                        .child(HighlightedLabel::new(
                            hit.string.clone(),
                            hit.positions.clone(),
                        ))
                        .when(viewed, |this| {
                            this.child(
                                Label::new("viewed")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                        }),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{DiffViewStyle, SettingsStore};
    use std::path::Path;
    use util::path;
    use workspace::{CloseActiveItem, MultiWorkspace};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    fn shown(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        cx.update(|_, cx| zzed_review_snapshot(workspace, None, cx))
            .expect("the diff has loaded")
            .shown
    }

    fn excerpt_files(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        workspace.update(cx, |workspace, cx| {
            workspace
                .active_item_as::<ProjectDiff>(cx)
                .expect("a project diff is open")
                .read(cx)
                .excerpt_file_paths(cx)
        })
    }

    fn is_viewed(workspace: &Entity<Workspace>, path: &str, cx: &mut VisualTestContext) -> bool {
        cx.update(|_, cx| zzed_review_snapshot(workspace, None, cx))
            .expect("the diff has loaded")
            .files
            .into_iter()
            .find(|file| file.path == path)
            .expect("the file is in the diff")
            .viewed
    }

    #[gpui::test]
    async fn test_review_filters_order_and_viewed_state(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "docs": { "guide.md": "new guide\n" },
                "src": {
                    "api.rs": "new api\n",
                    "model.rs": "new model\n",
                    "model_test.rs": "new model test\n",
                },
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("docs/guide.md", "old guide\n".into()),
                ("src/api.rs", "old api\n".into()),
                ("src/model.rs", "old model\n".into()),
                ("src/model_test.rs", "old model test\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();

        cx.update(|window, cx| {
            zzed_open_review(
                &workspace,
                Some(ZzedReviewDiffKind::Uncommitted),
                window,
                cx,
            )
            .unwrap()
        });
        cx.run_until_parked();
        let everything = vec![
            "docs/guide.md",
            "src/api.rs",
            "src/model.rs",
            "src/model_test.rs",
        ];
        assert_eq!(shown(&workspace, cx), everything);
        assert_eq!(excerpt_files(&workspace, cx), everything);

        let unknown = cx
            .update(|window, cx| {
                zzed_apply_review(
                    &workspace,
                    None,
                    Some(vec![
                        "src/model.rs".into(),
                        path!("/project/src/api.rs").into(),
                        "src/missing.rs".into(),
                    ]),
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(unknown, vec!["src/missing.rs".to_string()]);
        assert_eq!(shown(&workspace, cx), vec!["src/model.rs", "src/api.rs"]);
        assert_eq!(
            excerpt_files(&workspace, cx),
            vec!["src/model.rs", "src/api.rs"]
        );

        cx.update(|window, cx| zzed_apply_review(&workspace, None, None, Some(true), window, cx))
            .unwrap();
        cx.run_until_parked();
        let without_tests = vec!["docs/guide.md", "src/api.rs", "src/model.rs"];
        assert_eq!(shown(&workspace, cx), without_tests);
        assert_eq!(excerpt_files(&workspace, cx), without_tests);

        let diff = workspace.update(cx, |workspace, cx| {
            review_diff(workspace, None, cx).unwrap().1
        });
        diff.update(cx, |diff, cx| {
            diff.zzed_set_viewed(RepoPath::new("src/api.rs").unwrap(), true, cx)
        });
        cx.run_until_parked();
        assert!(is_viewed(&workspace, "src/api.rs", cx));
        assert!(!is_viewed(&workspace, "src/model.rs", cx));

        // A new diff view reads the viewed files back from the database.
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.close_active_item(&CloseActiveItem::default(), window, cx)
                })
            })
            .await
            .unwrap();
        cx.update(|window, cx| {
            zzed_open_review(
                &workspace,
                Some(ZzedReviewDiffKind::Uncommitted),
                window,
                cx,
            )
            .unwrap()
        });
        cx.run_until_parked();
        assert!(is_viewed(&workspace, "src/api.rs", cx));

        // Changing the file's diff clears it, and changing it back restores it.
        fs.insert_file(path!("/project/src/api.rs"), b"newer api\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(!is_viewed(&workspace, "src/api.rs", cx));
        fs.insert_file(path!("/project/src/api.rs"), b"new api\n".to_vec())
            .await;
        cx.run_until_parked();
        assert!(is_viewed(&workspace, "src/api.rs", cx));
    }

    #[gpui::test]
    async fn test_review_chapters_and_pointing_at_code(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let old_api = (1..=40)
            .map(|line| format!("api line {line}\n"))
            .collect::<String>();
        let new_api = old_api.replace("api line 2\n", "api line 2 changed\n");
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "src": {
                    "api.rs": new_api,
                    "model.rs": "new model\n",
                    "ui.rs": "new ui\n",
                },
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                ("src/api.rs", old_api),
                ("src/model.rs", "old model\n".into()),
                ("src/ui.rs", "old ui\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        cx.run_until_parked();
        cx.update(|window, cx| {
            zzed_open_review(
                &workspace,
                Some(ZzedReviewDiffKind::Uncommitted),
                window,
                cx,
            )
            .unwrap()
        });
        cx.run_until_parked();

        let chapter = |title: &str, files: &[&str]| ZzedReviewChapter {
            title: title.into(),
            note: Some(format!("Why {title} matters")),
            files: files.iter().map(|file| file.to_string()).collect(),
        };
        let unknown = cx
            .update(|window, cx| {
                zzed_set_review_chapters(
                    &workspace,
                    None,
                    vec![
                        chapter("Model", &["src/model.rs"]),
                        chapter("Screens", &["src/ui.rs", "src/model.rs", "src/gone.rs"]),
                    ],
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(unknown, vec!["src/gone.rs".to_string()]);
        let snapshot = cx
            .update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
            .unwrap();
        assert_eq!(snapshot.active_chapter, Some(1));
        assert_eq!(snapshot.shown, vec!["src/model.rs"]);

        cx.update(|window, cx| {
            zzed_show_review_chapter(
                &workspace,
                None,
                ZzedChapterRef::Title("screens".into()),
                window,
                cx,
            )
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(shown(&workspace, cx), vec!["src/ui.rs", "src/model.rs"]);
        assert_eq!(
            excerpt_files(&workspace, cx),
            vec!["src/ui.rs", "src/model.rs"]
        );
        assert!(
            cx.update(|window, cx| {
                zzed_show_review_chapter(&workspace, None, ZzedChapterRef::Number(3), window, cx)
            })
            .is_err()
        );

        // Pointing at lines outside the changes in a file the chapter hides.
        cx.update(|window, cx| {
            zzed_point_at_code(
                &workspace,
                None,
                "src/api.rs".into(),
                30,
                Some(31),
                Some("This loop".into()),
                window,
                cx,
            )
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|window, cx| zzed_focus_review_code(&workspace, None, window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            excerpt_files(&workspace, cx),
            vec!["src/api.rs", "src/ui.rs", "src/model.rs"]
        );
        assert_eq!(
            shown(&workspace, cx),
            vec!["src/api.rs", "src/ui.rs", "src/model.rs"]
        );
        let diff = workspace.update(cx, |workspace, cx| {
            review_diff(workspace, None, cx).unwrap().1
        });
        let (text, highlighted) = diff.update(cx, |diff, cx| {
            let editor = diff.editor().read(cx).rhs_editor().read(cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let highlighted = editor
                .highlighted_rows::<crate::diff_multibuffer::ZzedCodeFocusHighlight>(cx)
                .map(|(range, _)| snapshot.text_for_range(range).collect::<String>())
                .collect::<Vec<_>>();
            (snapshot.text(), highlighted)
        });
        assert!(text.contains("api line 30\napi line 31"), "{text}");
        assert_eq!(highlighted, vec!["api line 30\napi line 31".to_string()]);
        let snapshot = cx
            .update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
            .unwrap();
        let focus = snapshot.pointing_at.unwrap();
        assert_eq!((focus.start_line, focus.end_line), (30, 31));

        // Editing a file outdates the chapters without removing them.
        let snapshot = cx
            .update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
            .unwrap();
        assert!(snapshot.changed_since_chapters.is_empty());
        fs.insert_file(path!("/project/src/ui.rs"), b"newer ui\n".to_vec())
            .await;
        cx.run_until_parked();
        let snapshot = cx
            .update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
            .unwrap();
        assert_eq!(snapshot.changed_since_chapters, vec!["src/ui.rs"]);
        assert_eq!(snapshot.chapters.len(), 2);

        // Moving to another chapter stops pointing.
        cx.update(|window, cx| {
            zzed_show_review_chapter(&workspace, None, ZzedChapterRef::Number(1), window, cx)
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(shown(&workspace, cx), vec!["src/model.rs"]);
        assert!(
            cx.update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
                .unwrap()
                .pointing_at
                .is_none()
        );
    }

    #[test]
    fn explain_scope_names_the_files_and_how_to_see_them() {
        let files = vec!["src/api.rs".to_string(), "src/ui.rs".to_string()];
        let command = explain_command(ZzedReviewDiffKind::Branch, &files, Some("main".into()));
        let scope = explain_scope(ZzedReviewDiffKind::Branch, &files, command);
        assert!(scope.starts_with(
            "Explain the branch's changes in these files:\n- src/api.rs\n- src/ui.rs"
        ));
        assert!(
            scope.contains("`git diff $(git merge-base main HEAD) -- 'src/api.rs' 'src/ui.rs'`")
        );
        let command = explain_command(ZzedReviewDiffKind::Staged, &files[..1], None);
        let scope = explain_scope(ZzedReviewDiffKind::Staged, &files[..1], command);
        assert!(scope.starts_with("Explain the staged changes in this file:"));
        assert!(!scope.contains("track"));
        let scope = explain_scope(ZzedReviewDiffKind::AgentEdits, &files[..1], None);
        assert!(scope.ends_with("These are the edits you made in this chat."));
    }

    #[gpui::test]
    async fn test_opening_a_diff_with_the_review_toolbar(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "src": { "api.rs": "new api\n" } }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("src/api.rs", "old api\n".into())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            let toolbar = workspace.active_pane().read(cx).toolbar().clone();
            let review_toolbar = cx.new(ZzedReviewToolbar::new);
            toolbar.update(cx, |toolbar, cx| {
                toolbar.add_item(review_toolbar, window, cx)
            });
        });
        cx.run_until_parked();

        // The toolbar sees the new diff while the workspace is still adding it.
        workspace.update_in(cx, |workspace, window, cx| {
            ProjectDiff::deploy_at(workspace, None, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(shown(&workspace, cx), vec!["src/api.rs"]);
    }
}
