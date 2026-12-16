//! Zzed: reviewing a diff like a GitHub pull request. Each file gets a
//! "Viewed" checkbox that folds it; the state is kept per repository, branch
//! and diff base in Zed's database, and is synced with GitHub's own when the
//! branch has an open pull request. A viewed file stops counting as viewed
//! once its diff changes. The view can also hide test files and show only
//! chosen files in a chosen order, which agents use to walk the user through
//! one part of a change.

use super::*;
use crate::zzed_github_viewed::{self, GitHubRepo, LinkedPullRequest};
use buffer_diff::BufferDiffSnapshot;
use editor::Addon;
use gpui::{AnyElement, MouseButton};
use sha2::{Digest as _, Sha256};
use std::time::{Duration, Instant};
use ui::{Checkbox, ElevationIndex, Tooltip};

/// Above the status-group prefixes `project_diff_path_key` uses, so a chosen
/// order replaces the status grouping instead of interleaving with it.
const CHOSEN_ORDER_SORT_PREFIX: u64 = 1_000;
const GITHUB_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReviewKey {
    repo: String,
    branch: String,
    base: String,
}

#[derive(Clone, Default)]
pub(crate) enum GitHubLink {
    /// Only branch diffs mirror a pull request; uncommitted changes aren't on GitHub.
    #[default]
    Off,
    Loading,
    Linked(LinkedPullRequest),
    NoPullRequest,
    Failed(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewedSource {
    Local,
    GitHub,
}

#[derive(Default)]
pub(crate) struct ZzedReview {
    key: Option<ReviewKey>,
    github_repos: Vec<GitHubRepo>,
    github_branch: Option<String>,
    /// Fingerprint of each file's diff when it was marked viewed.
    viewed: HashMap<RepoPath, String>,
    fingerprints: HashMap<RepoPath, String>,
    buffer_paths: HashMap<BufferId, RepoPath>,
    /// Viewed files already folded once, so a file the user unfolds again
    /// isn't folded on every refresh.
    folded: HashSet<RepoPath>,
    files: Vec<(RepoPath, FileStatus)>,
    hide_tests: bool,
    chosen: Option<Vec<RepoPath>>,
    chosen_order: bool,
    github: GitHubLink,
    github_fetched_at: Option<Instant>,
    github_error: Option<SharedString>,
    github_task: Option<Task<()>>,
}

impl ZzedReview {
    pub(crate) fn shows(&self, path: &RepoPath) -> bool {
        if self.hide_tests && is_test_path(path) {
            return false;
        }
        self.chosen
            .as_ref()
            .is_none_or(|chosen| chosen.contains(path))
    }

    pub(crate) fn ordered_path_key(&self, path_key: PathKey, path: &RepoPath) -> PathKey {
        if !self.chosen_order {
            return path_key;
        }
        let Some(index) = self
            .chosen
            .as_ref()
            .and_then(|chosen| chosen.iter().position(|chosen| chosen == path))
        else {
            return path_key;
        };
        PathKey::with_sort_prefix(CHOSEN_ORDER_SORT_PREFIX + index as u64, path_key.path)
    }

    pub(crate) fn is_viewed(&self, path: &RepoPath) -> bool {
        let Some(fingerprint) = self.fingerprints.get(path) else {
            return false;
        };
        let local = self.viewed.get(path);
        if let GitHubLink::Linked(pull_request) = &self.github
            && let Some(viewed_on_github) = pull_request.viewed.get(path.as_unix_str())
        {
            // GitHub is the source of truth for files in the pull request, but
            // a file viewed here that changed locally since is shown unviewed.
            return *viewed_on_github && local.is_none_or(|local| local == fingerprint);
        }
        local == Some(fingerprint)
    }

    pub(crate) fn viewed_source(&self, path: &RepoPath) -> ViewedSource {
        match &self.github {
            GitHubLink::Linked(pull_request)
                if pull_request.viewed.contains_key(path.as_unix_str()) =>
            {
                ViewedSource::GitHub
            }
            _ => ViewedSource::Local,
        }
    }

    /// Every changed file in the diff, shown or not, in the diff's own order.
    pub(crate) fn files(&self) -> &[(RepoPath, FileStatus)] {
        &self.files
    }

    /// The files the view shows, in the order it shows them.
    pub(crate) fn shown_files(&self) -> Vec<RepoPath> {
        match (&self.chosen, self.chosen_order) {
            (Some(chosen), true) => chosen
                .iter()
                .filter(|path| self.shows(path) && self.contains(path))
                .cloned()
                .collect(),
            _ => self
                .files
                .iter()
                .map(|(path, _)| path)
                .filter(|path| self.shows(path))
                .cloned()
                .collect(),
        }
    }

    fn contains(&self, path: &RepoPath) -> bool {
        self.files.iter().any(|(file, _)| file == path)
    }

    pub(crate) fn hide_tests(&self) -> bool {
        self.hide_tests
    }

    pub(crate) fn has_chosen_files(&self) -> bool {
        self.chosen.is_some()
    }

    pub(crate) fn has_chosen_order(&self) -> bool {
        self.chosen_order
    }

    pub(crate) fn github(&self) -> &GitHubLink {
        &self.github
    }

    pub(crate) fn github_error(&self) -> Option<&SharedString> {
        self.github_error.as_ref()
    }

    pub(crate) fn viewed_count(&self) -> usize {
        self.files
            .iter()
            .filter(|(path, _)| self.is_viewed(path))
            .count()
    }
}

impl DiffMultibuffer {
    pub(crate) fn zzed_review(&self) -> &ZzedReview {
        &self.zzed_review
    }

    /// Whether the file list has loaded, so agents don't act on an empty one.
    pub(crate) fn zzed_is_loaded(&self, cx: &App) -> bool {
        self._task.is_ready() && !self.branch_diff.read(cx).is_tree_base_loading()
    }

    pub(super) fn zzed_review_sync(
        &mut self,
        repo: Option<&Entity<Repository>>,
        buffers: &[diff_buffer_list::DiffBuffer],
        cx: &mut Context<Self>,
    ) {
        self.zzed_review.files = buffers
            .iter()
            .map(|buffer| (buffer.repo_path.clone(), buffer.file_status))
            .collect();
        let Some(repo) = repo else {
            return;
        };
        let key = self.review_key(repo, cx);
        if self.zzed_review.key != key {
            self.zzed_review.viewed = key
                .as_ref()
                .map(|key| {
                    ZzedReviewDb::global(cx)
                        .viewed_files(key.repo.clone(), key.branch.clone(), key.base.clone())
                        .log_err()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|(path, fingerprint)| {
                            Some((RepoPath::new(&path).log_err()?, fingerprint))
                        })
                        .collect()
                })
                .unwrap_or_default();
            self.zzed_review.folded.clear();
            self.zzed_review.github = GitHubLink::Off;
            self.zzed_review.github_fetched_at = None;
            self.zzed_review.github_error = None;
            self.zzed_review.github_task = None;
            self.zzed_review.key = key;
        }

        let repo = repo.read(cx);
        self.zzed_review.github_repos = [&repo.remote_origin_url, &repo.remote_upstream_url]
            .into_iter()
            .flatten()
            .filter_map(|url| zzed_github_viewed::github_repo_from_url(url))
            .fold(Vec::new(), |mut repos, repo| {
                if !repos.contains(&repo) {
                    repos.push(repo);
                }
                repos
            });
        self.zzed_review.github_branch = repo.branch.as_ref().map(|branch| {
            branch
                .upstream
                .as_ref()
                .and_then(|upstream| upstream.ref_name.strip_prefix("refs/remotes/"))
                .and_then(|remote_branch| remote_branch.split_once('/'))
                .map(|(_, name)| name.to_string())
                .unwrap_or_else(|| branch.name().to_string())
        });

        let is_stale = self
            .zzed_review
            .github_fetched_at
            .is_none_or(|fetched_at| fetched_at.elapsed() >= GITHUB_REFRESH_INTERVAL);
        if is_stale && self.zzed_review.github_task.is_none() {
            self.zzed_refresh_github(cx);
        }
    }

    fn review_key(&self, repo: &Entity<Repository>, cx: &App) -> Option<ReviewKey> {
        let host = self
            .workspace
            .upgrade()
            .and_then(|workspace| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx)
                    .map(|options| format!("{}:{}", options.connection_type(), options.host()))
            })
            .unwrap_or_else(|| "local".to_string());
        let repo = repo.read(cx);
        let branch = repo
            .branch
            .as_ref()
            .map(|branch| branch.name().to_string())
            .or_else(|| {
                repo.head_commit
                    .as_ref()
                    .map(|commit| commit.sha.to_string())
            })?;
        let base = match self.diff_base(cx) {
            DiffBase::Head => "head".to_string(),
            DiffBase::Index => "index".to_string(),
            DiffBase::Staged => "staged".to_string(),
            DiffBase::Merge { base_ref } => format!("merge:{base_ref}"),
        };
        Some(ReviewKey {
            repo: format!("{host}:{}", repo.work_directory_abs_path.display()),
            branch,
            base,
        })
    }

    /// Records the file's diff fingerprint, and whether this buffer should be
    /// folded because it's viewed and hasn't been folded yet.
    pub(super) fn zzed_review_track_buffer(
        &mut self,
        repo_path: &RepoPath,
        display_buffer: &Entity<Buffer>,
        diff: &Entity<BufferDiff>,
        cx: &App,
    ) -> bool {
        let snapshot = display_buffer.read(cx).snapshot();
        let diff_snapshot = diff.read(cx).snapshot(cx);
        let review = &mut self.zzed_review;
        review.buffer_paths.retain(|_, path| path != repo_path);
        review
            .buffer_paths
            .insert(snapshot.remote_id(), repo_path.clone());
        review
            .fingerprints
            .insert(repo_path.clone(), fingerprint(&snapshot, &diff_snapshot));
        review.is_viewed(repo_path) && review.folded.insert(repo_path.clone())
    }

    fn buffer_for_path(&self, path: &RepoPath) -> Option<BufferId> {
        self.zzed_review
            .buffer_paths
            .iter()
            .find_map(|(buffer_id, buffer_path)| (buffer_path == path).then_some(*buffer_id))
    }

    pub(crate) fn zzed_set_viewed(&mut self, path: RepoPath, viewed: bool, cx: &mut Context<Self>) {
        let Some(key) = self.zzed_review.key.clone() else {
            return;
        };
        let Some(fingerprint) = self.zzed_review.fingerprints.get(&path).cloned() else {
            return;
        };
        let db = ZzedReviewDb::global(cx);
        let path_string = path.as_unix_str().to_string();
        if viewed {
            self.zzed_review
                .viewed
                .insert(path.clone(), fingerprint.clone());
            self.zzed_review.folded.insert(path.clone());
            let path_string = path_string.clone();
            cx.background_spawn(async move {
                db.mark_viewed(key.repo, key.branch, key.base, path_string, fingerprint)
                    .await
            })
            .detach_and_log_err(cx);
        } else {
            self.zzed_review.viewed.remove(&path);
            let path_string = path_string.clone();
            cx.background_spawn(async move {
                db.unmark_viewed(key.repo, key.branch, key.base, path_string)
                    .await
            })
            .detach_and_log_err(cx);
        }

        if let GitHubLink::Linked(pull_request) = &mut self.zzed_review.github
            && let Some(viewed_on_github) = pull_request.viewed.get_mut(&path_string)
        {
            let previous = std::mem::replace(viewed_on_github, viewed);
            let pull_request_id = pull_request.id.clone();
            self.zzed_review.github_error = None;
            cx.spawn(async move |this, cx| {
                let result = zzed_github_viewed::set_file_viewed(
                    pull_request_id,
                    path_string.clone(),
                    viewed,
                )
                .await;
                this.update(cx, |this, cx| {
                    if let Err(error) = result {
                        if let GitHubLink::Linked(pull_request) = &mut this.zzed_review.github {
                            pull_request.viewed.insert(path_string, previous);
                        }
                        this.zzed_review.github_error =
                            Some(format!("Couldn't update the PR: {error}").into());
                        this.notify_headers(cx);
                    }
                })
                .log_err();
            })
            .detach();
        }

        if let Some(buffer_id) = self.buffer_for_path(&path) {
            self.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    if viewed {
                        editor.fold_buffer(buffer_id, cx);
                    } else {
                        editor.unfold_buffer(buffer_id, cx);
                    }
                });
            });
        }
        self.notify_headers(cx);
    }

    fn notify_headers(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |_, cx| cx.notify());
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn zzed_refresh_github(&mut self, cx: &mut Context<Self>) {
        let is_branch_diff = self.diff_base(cx).is_merge_base();
        let (Some(branch), false) = (
            self.zzed_review.github_branch.clone(),
            self.zzed_review.github_repos.is_empty(),
        ) else {
            self.zzed_review.github = GitHubLink::Off;
            return;
        };
        if !is_branch_diff {
            self.zzed_review.github = GitHubLink::Off;
            return;
        }
        let repos = self.zzed_review.github_repos.clone();
        if !matches!(self.zzed_review.github, GitHubLink::Linked(_)) {
            self.zzed_review.github = GitHubLink::Loading;
        }
        self.zzed_review.github_fetched_at = Some(Instant::now());
        self.zzed_review.github_task = Some(cx.spawn(async move |this, cx| {
            let result = zzed_github_viewed::find_pull_request(repos, branch).await;
            this.update(cx, |this, cx| {
                this.zzed_review.github_task = None;
                this.zzed_review.github = match result {
                    Ok(Some(pull_request)) => GitHubLink::Linked(pull_request),
                    Ok(None) => GitHubLink::NoPullRequest,
                    Err(error) => {
                        log::warn!("Zzed review: couldn't read the pull request: {error:#}");
                        GitHubLink::Failed(error.to_string().into())
                    }
                };
                this.fold_newly_viewed(cx);
                this.notify_headers(cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    fn fold_newly_viewed(&mut self, cx: &mut Context<Self>) {
        let review = &mut self.zzed_review;
        let to_fold = review
            .buffer_paths
            .iter()
            .filter(|(_, path)| review.is_viewed(path) && !review.folded.contains(*path))
            .map(|(buffer_id, path)| (*buffer_id, path.clone()))
            .collect::<Vec<_>>();
        if to_fold.is_empty() {
            return;
        }
        let buffer_ids = to_fold
            .into_iter()
            .map(|(buffer_id, path)| {
                review.folded.insert(path);
                buffer_id
            })
            .collect::<Vec<_>>();
        self.editor.update(cx, |editor, cx| {
            editor
                .rhs_editor()
                .update(cx, |editor, cx| editor.fold_buffers(buffer_ids, cx));
        });
    }

    fn zzed_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._task = window.spawn(cx, {
            let this = cx.weak_entity();
            async |cx| Self::refresh(this, cx).await
        });
        cx.notify();
    }

    /// Sets the test filter for the next refresh.
    pub(crate) fn zzed_review_set_hide_tests_quietly(&mut self, hide_tests: bool) {
        self.zzed_review.hide_tests = hide_tests;
    }

    pub(crate) fn zzed_set_hide_tests(
        &mut self,
        hide_tests: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zzed_review.hide_tests = hide_tests;
        self.zzed_refresh(window, cx);
    }

    /// Shows only `files`, in their order when `in_order` is set; `None` shows
    /// every file in the diff's own order.
    pub(crate) fn zzed_set_files(
        &mut self,
        files: Option<Vec<RepoPath>>,
        in_order: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zzed_review.chosen_order = in_order && files.is_some();
        self.zzed_review.chosen = files;
        self.zzed_refresh(window, cx);
    }

    pub(crate) fn zzed_toggle_file(
        &mut self,
        path: RepoPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let review = &mut self.zzed_review;
        let mut chosen = review
            .chosen
            .clone()
            .unwrap_or_else(|| review.files.iter().map(|(path, _)| path.clone()).collect());
        if let Some(index) = chosen.iter().position(|chosen| chosen == &path) {
            chosen.remove(index);
        } else {
            chosen.push(path);
        }
        let in_order = review.chosen_order;
        let everything = !in_order && review.files.iter().all(|(path, _)| chosen.contains(path));
        self.zzed_set_files((!everything).then_some(chosen), in_order, window, cx);
    }

    pub(crate) fn zzed_reset_order(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.zzed_review.chosen.clone();
        self.zzed_set_files(files, false, window, cx);
    }
}

fn fingerprint(buffer: &language::BufferSnapshot, diff: &BufferDiffSnapshot) -> String {
    let mut hasher = Sha256::new();
    for hunk in
        diff.hunks_intersecting_range(Anchor::min_max_range_for_buffer(buffer.remote_id()), buffer)
    {
        for chunk in diff
            .base_text()
            .text_for_range(hunk.diff_base_byte_range.clone())
        {
            hasher.update(chunk.as_bytes());
        }
        hasher.update([0]);
        for chunk in buffer.text_for_range(hunk.buffer_range) {
            hasher.update(chunk.as_bytes());
        }
        hasher.update([1]);
    }
    format!("{:x}", hasher.finalize())
}

/// Guesses test files from common layouts and naming conventions; tests that
/// live inside source files (such as Rust's `#[cfg(test)]` modules) stay.
pub(crate) fn is_test_path(path: &RelPath) -> bool {
    const TEST_DIRECTORIES: &[&str] = &[
        "test",
        "tests",
        "__tests__",
        "__test__",
        "spec",
        "specs",
        "__mocks__",
        "__snapshots__",
        "__fixtures__",
        "fixtures",
        "testdata",
        "test-utils",
        "test_utils",
        "e2e",
        "cypress",
        "playwright",
    ];
    let components = path.components().collect::<Vec<_>>();
    let Some((file_name, directories)) = components.split_last() else {
        return false;
    };
    if directories
        .iter()
        .any(|directory| TEST_DIRECTORIES.contains(&directory.to_ascii_lowercase().as_str()))
    {
        return true;
    }
    if matches!(
        *file_name,
        "conftest.py" | "tests.rs" | "test.rs" | "test_helper.rb"
    ) {
        return true;
    }
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let has_test_part = file_name
        .split('.')
        .skip(1)
        .any(|part| matches!(part, "test" | "tests" | "spec" | "e2e" | "snap"));
    has_test_part
        || stem.starts_with("test_")
        || [
            "_test", "_tests", "_spec", "-test", "-tests", "-spec", "_bench",
        ]
        .iter()
        .any(|suffix| stem.ends_with(suffix))
        || ["Test", "Tests", "Spec", "IT"].iter().any(|suffix| {
            stem.strip_suffix(suffix)
                .and_then(|rest| rest.chars().last())
                .is_some_and(|last| last.is_ascii_lowercase() || last.is_ascii_digit())
        })
}

pub(crate) struct ZzedReviewAddon {
    pub(crate) diff: WeakEntity<DiffMultibuffer>,
}

impl Addon for ZzedReviewAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn zzed_render_buffer_header_end_controls(
        &self,
        buffer: &language::BufferSnapshot,
        _window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let diff = self.diff.upgrade()?;
        let review = diff.read(cx).zzed_review();
        let path = review.buffer_paths.get(&buffer.remote_id())?.clone();
        let viewed = review.is_viewed(&path);
        let tooltip = match (review.viewed_source(&path), review.github()) {
            (ViewedSource::GitHub, GitHubLink::Linked(pull_request)) => {
                format!("Synced with PR #{}", pull_request.number)
            }
            _ => "Saved in Zzed until the file's diff changes".to_string(),
        };
        let weak_diff = self.diff.clone();
        Some(
            h_flex()
                .id(("zzed-viewed", buffer.remote_id().to_proto()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    Checkbox::new(
                        ("zzed-viewed-checkbox", buffer.remote_id().to_proto()),
                        viewed.into(),
                    )
                    .label("Viewed")
                    .label_size(LabelSize::Small)
                    .elevation(ElevationIndex::Surface)
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(move |state, _window, cx| {
                        let viewed = state.selected();
                        weak_diff
                            .update(cx, |diff, cx| {
                                diff.zzed_set_viewed(path.clone(), viewed, cx)
                            })
                            .log_err();
                        cx.stop_propagation();
                    }),
                )
                .into_any_element(),
        )
    }
}

use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};

pub(crate) struct ZzedReviewDb(ThreadSafeConnection);

impl Domain for ZzedReviewDb {
    const NAME: &str = stringify!(ZzedReviewDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE zzed_viewed_files (
            repo TEXT NOT NULL,
            branch TEXT NOT NULL,
            base TEXT NOT NULL,
            path TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            PRIMARY KEY(repo, branch, base, path)
        ) STRICT;
    )];
}

db::static_connection!(ZzedReviewDb, []);

impl ZzedReviewDb {
    query! {
        fn viewed_files(repo: String, branch: String, base: String) -> Result<Vec<(String, String)>> {
            SELECT path, fingerprint FROM zzed_viewed_files
            WHERE repo = ? AND branch = ? AND base = ?
        }
    }

    query! {
        async fn mark_viewed(repo: String, branch: String, base: String, path: String, fingerprint: String) -> Result<()> {
            INSERT OR REPLACE INTO zzed_viewed_files(repo, branch, base, path, fingerprint)
            VALUES (?, ?, ?, ?, ?)
        }
    }

    query! {
        async fn unmark_viewed(repo: String, branch: String, base: String, path: String) -> Result<()> {
            DELETE FROM zzed_viewed_files WHERE repo = ? AND branch = ? AND base = ? AND path = ?
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_test_path;
    use util::rel_path::rel_path;

    #[test]
    fn recognizes_test_files() {
        for path in [
            "crates/git_ui/tests/integration.rs",
            "src/__tests__/button.tsx",
            "src/button.test.tsx",
            "src/button.spec.ts",
            "app/models/user_spec.rb",
            "pkg/server_test.go",
            "tests/test_api.py",
            "python/conftest.py",
            "src/main/java/FooTest.java",
            "src/FooTests.cs",
            "crates/project/src/project_tests.rs",
            "crates/editor/src/editor_tests.rs",
            "web/e2e/login.ts",
            "src/__snapshots__/button.test.tsx.snap",
        ] {
            assert!(is_test_path(rel_path(path)), "{path}");
        }
        for path in [
            "src/main.rs",
            "src/latest.rs",
            "src/contest/entry.rs",
            "src/Attest.java",
            "src/Button.stories.tsx",
            "README.md",
            "src/testimonials.tsx",
        ] {
            assert!(!is_test_path(rel_path(path)), "{path}");
        }
    }
}
