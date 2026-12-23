//! Zzed: tools that let an agent steer the user's diff review, showing only
//! the files behind one concept, in the order that tells its story.

use git_ui::zzed_review_view::{
    ZzedChapterRef, ZzedReviewChapter, ZzedReviewDiffKind, zzed_apply_review,
    zzed_clear_review_code, zzed_focus_review_code, zzed_open_review, zzed_point_at_code,
    zzed_review_snapshot, zzed_set_review_chapters, zzed_show_review_chapter,
};

use super::*;

const REVIEW_LOAD_TIMEOUT: Duration = Duration::from_secs(60);

fn parse_diff_kind(diff: Option<&str>) -> Result<Option<ZzedReviewDiffKind>> {
    match diff.map(str::trim) {
        None | Some("") => Ok(None),
        Some("uncommitted") => Ok(Some(ZzedReviewDiffKind::Uncommitted)),
        Some("branch") => Ok(Some(ZzedReviewDiffKind::Branch)),
        Some("staged") => Ok(Some(ZzedReviewDiffKind::Staged)),
        Some("unstaged") => Ok(Some(ZzedReviewDiffKind::Unstaged)),
        Some("commit") => Ok(Some(ZzedReviewDiffKind::Commit)),
        Some("agent_edits") => Ok(Some(ZzedReviewDiffKind::AgentEdits)),
        Some(other) => bail!(
            "Unknown diff {other:?}: use \"uncommitted\", \"branch\", \"staged\", \"unstaged\", \"commit\" or \"agent_edits\""
        ),
    }
}

/// Opens the review diff in the caller's workspace and waits for its files.
async fn open_review(
    caller: Option<acp::SessionId>,
    kind: Option<ZzedReviewDiffKind>,
    cx: &mut AsyncApp,
) -> Result<(Entity<Workspace>, WindowHandle<MultiWorkspace>)> {
    let (workspace, window) = cx.update(|cx| -> Result<_> {
        let workspace = caller_workspace(caller.as_ref(), cx)?;
        let window =
            window_for_workspace(&workspace, cx).context("The workspace's window is gone")?;
        Ok((workspace, window))
    })?;
    window.update(cx, |_, window, cx| {
        zzed_open_review(&workspace, kind, window, cx)
    })??;
    wait_until(REVIEW_LOAD_TIMEOUT, cx, |cx| {
        zzed_review_snapshot(&workspace, kind, cx)
    })
    .await
    .context("The diff didn't finish loading")?;
    Ok((workspace, window))
}

/// Lists the files changed in the user's diff view (opening it if needed): each file's git status, whether it looks like a test, whether the user has marked it viewed, and whether it is shown right now, plus the shown files in the order the user sees them. `diff` is "uncommitted" (working changes against HEAD), "branch" (everything on the branch against the default branch), "staged" (staged changes against HEAD), "unstaged" (changes not staged yet), "commit" (the commit open in a commit view) or "agent_edits" (the edits view of an agent's chat); by default the diff already open, else the user's configured one. The user opens commit and agent edits views themselves; in those, files have no git status or viewed mark, and pointing at code isn't available.
#[derive(Deserialize, JsonSchema)]
pub(super) struct ListReviewFilesInput {
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct ListReviewFilesTool(pub(super) Rc<State>);

impl McpServerTool for ListReviewFilesTool {
    type Input = ListReviewFilesInput;
    type Output = ();
    const NAME: &'static str = "list_review_files";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let kind = parse_diff_kind(input.diff.as_deref())?;
        let (workspace, _) = open_review(caller, kind, cx).await?;
        let snapshot = cx
            .update(|cx| zzed_review_snapshot(&workspace, kind, cx))
            .context("The diff closed")?;
        json_response(&snapshot)
    }
}

/// Shows the user only the given changed files in their diff view, in the given order, so you can walk them through one concept: put the files in the order that tells the story (for example the data model, then the API, then the UI). Paths are repository-relative (absolute paths inside the repository work too); paths that aren't in the diff are returned in `not_in_diff`. Omit `files` to show every changed file in the diff's own order again. `hide_tests` hides test files (it defaults to false when you pass files, and is left as it is otherwise). `diff` is as in `list_review_files`. The user can change the selection and order back in the diff's review bar.
#[derive(Deserialize, JsonSchema)]
pub(super) struct ShowReviewFilesInput {
    #[serde(default)]
    files: Option<Vec<String>>,
    #[serde(default)]
    hide_tests: Option<bool>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct ShowReviewFilesTool(pub(super) Rc<State>);

#[derive(Serialize)]
struct ShownReview {
    #[serde(flatten)]
    review: git_ui::zzed_review_view::ZzedReviewSnapshot,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_in_diff: Vec<String>,
}

impl McpServerTool for ShowReviewFilesTool {
    type Input = ShowReviewFilesInput;
    type Output = ();
    const NAME: &'static str = "show_review_files";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            idempotent_hint: Some(true),
            ..annotations(false)
        }
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let kind = parse_diff_kind(input.diff.as_deref())?;
        let (workspace, window) = open_review(caller, kind, cx).await?;
        let not_in_diff = window.update(cx, |_, window, cx| {
            zzed_apply_review(&workspace, kind, input.files, input.hide_tests, window, cx)
        })??;
        let review = wait_until(REVIEW_LOAD_TIMEOUT, cx, |cx| {
            zzed_review_snapshot(&workspace, kind, cx)
        })
        .await
        .context("The diff didn't finish reloading")?;
        json_response(&ShownReview {
            review,
            not_in_diff,
        })
    }
}

async fn reviewed(
    workspace: &Entity<Workspace>,
    kind: Option<ZzedReviewDiffKind>,
    not_in_diff: Vec<String>,
    cx: &mut AsyncApp,
) -> Result<ToolResponse<()>> {
    let review = wait_until(REVIEW_LOAD_TIMEOUT, cx, |cx| {
        zzed_review_snapshot(workspace, kind, cx)
    })
    .await
    .context("The diff didn't finish reloading")?;
    json_response(&ShownReview {
        review,
        not_in_diff,
    })
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct ChapterInput {
    /// A short title, such as "Data model".
    title: String,
    /// One or two sentences on what this chapter shows and why it matters.
    #[serde(default)]
    note: Option<String>,
    /// The chapter's files, in the order to read them.
    files: Vec<String>,
}

/// Splits the user's diff review into chapters that tell the story of a change, such as "1. Data model", "2. API", "3. UI", each with its files in reading order and a short note. The user steps through them from the diff's review bar, and you can move them along with `show_review_chapter` as the conversation goes. Replaces any earlier chapters, and the review bar marks them outdated once files of the diff change (the review state lists those files in `changed_since_chapters`). Shows chapter `show` (one-based, default 1). Paths are repository-relative (absolute paths inside the repository work too); paths that aren't in the diff are returned in `not_in_diff`. `diff` is as in `list_review_files`.
#[derive(Deserialize, JsonSchema)]
pub(super) struct SetReviewChaptersInput {
    chapters: Vec<ChapterInput>,
    #[serde(default)]
    show: Option<usize>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct SetReviewChaptersTool(pub(super) Rc<State>);

impl McpServerTool for SetReviewChaptersTool {
    type Input = SetReviewChaptersInput;
    type Output = ();
    const NAME: &'static str = "set_review_chapters";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            idempotent_hint: Some(true),
            ..annotations(false)
        }
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let kind = parse_diff_kind(input.diff.as_deref())?;
        if input.chapters.is_empty() {
            bail!("Pass at least one chapter");
        }
        let chapters = input
            .chapters
            .into_iter()
            .map(|chapter| ZzedReviewChapter {
                title: chapter.title,
                note: chapter.note,
                files: chapter.files,
            })
            .collect();
        let (workspace, window) = open_review(caller, kind, cx).await?;
        let not_in_diff = window.update(cx, |_, window, cx| {
            zzed_set_review_chapters(&workspace, kind, chapters, input.show, window, cx)
        })??;
        reviewed(&workspace, kind, not_in_diff, cx).await
    }
}

/// Moves the user's diff review to one of the chapters set with `set_review_chapters`, by its one-based `number` or its `title`.
#[derive(Deserialize, JsonSchema)]
pub(super) struct ShowReviewChapterInput {
    #[serde(default)]
    number: Option<usize>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct ShowReviewChapterTool(pub(super) Rc<State>);

impl McpServerTool for ShowReviewChapterTool {
    type Input = ShowReviewChapterInput;
    type Output = ();
    const NAME: &'static str = "show_review_chapter";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            idempotent_hint: Some(true),
            ..annotations(false)
        }
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let kind = parse_diff_kind(input.diff.as_deref())?;
        let chapter = match (input.number, input.title) {
            (Some(number), _) => ZzedChapterRef::Number(number),
            (None, Some(title)) => ZzedChapterRef::Title(title),
            (None, None) => bail!("Pass the chapter's number or title"),
        };
        let (workspace, window) = open_review(caller, kind, cx).await?;
        window.update(cx, |_, window, cx| {
            zzed_show_review_chapter(&workspace, kind, chapter, window, cx)
        })??;
        reviewed(&workspace, kind, Vec::new(), cx).await
    }
}

/// Points the user at specific lines in their diff view: scrolls there and highlights them, with an optional short note shown in the review bar. Use it for "this check here" moments. `start_line` and `end_line` are one-based lines of the file as it is now (end defaults to start), and may be outside the changed lines: they're added to the diff. The file is shown even if the current filters hide it. Omit `path` to stop pointing. Choosing files or chapters also stops pointing. `diff` is as in `list_review_files`.
#[derive(Deserialize, JsonSchema)]
pub(super) struct ShowReviewCodeInput {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    start_line: Option<u32>,
    #[serde(default)]
    end_line: Option<u32>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    diff: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct ShowReviewCodeTool(pub(super) Rc<State>);

impl McpServerTool for ShowReviewCodeTool {
    type Input = ShowReviewCodeInput;
    type Output = ();
    const NAME: &'static str = "show_review_code";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            idempotent_hint: Some(true),
            ..annotations(false)
        }
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let kind = parse_diff_kind(input.diff.as_deref())?;
        let (workspace, window) = open_review(caller, kind, cx).await?;
        let Some(path) = input.path else {
            window.update(cx, |_, window, cx| {
                zzed_clear_review_code(&workspace, kind, window, cx)
            })??;
            return reviewed(&workspace, kind, Vec::new(), cx).await;
        };
        let start_line = input.start_line.context("Pass start_line with path")?;
        window.update(cx, |_, window, cx| {
            zzed_point_at_code(
                &workspace,
                kind,
                path,
                start_line,
                input.end_line,
                input.note,
                window,
                cx,
            )
        })??;
        wait_until(REVIEW_LOAD_TIMEOUT, cx, |cx| {
            zzed_review_snapshot(&workspace, kind, cx)
        })
        .await
        .context("The diff didn't finish reloading")?;
        window.update(cx, |_, window, cx| {
            zzed_focus_review_code(&workspace, kind, window, cx)
        })??;
        reviewed(&workspace, kind, Vec::new(), cx).await
    }
}
