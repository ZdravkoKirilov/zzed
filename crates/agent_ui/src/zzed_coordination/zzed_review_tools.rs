//! Zzed: tools that let an agent steer the user's diff review, showing only
//! the files behind one concept, in the order that tells its story.

use git_ui::zzed_review_view::{
    ZzedReviewDiffKind, zzed_apply_review, zzed_open_review, zzed_review_snapshot,
};

use super::*;

const REVIEW_LOAD_TIMEOUT: Duration = Duration::from_secs(60);

fn parse_diff_kind(diff: Option<&str>) -> Result<Option<ZzedReviewDiffKind>> {
    match diff.map(str::trim) {
        None | Some("") => Ok(None),
        Some("uncommitted") => Ok(Some(ZzedReviewDiffKind::Uncommitted)),
        Some("branch") => Ok(Some(ZzedReviewDiffKind::Branch)),
        Some(other) => bail!("Unknown diff {other:?}: use \"uncommitted\" or \"branch\""),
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
    })?;
    wait_until(REVIEW_LOAD_TIMEOUT, cx, |cx| {
        zzed_review_snapshot(&workspace, kind, cx)
    })
    .await
    .context("The diff didn't finish loading")?;
    Ok((workspace, window))
}

/// Lists the files changed in the user's diff view (opening it if needed): each file's git status, whether it looks like a test, whether the user has marked it viewed, and whether it is shown right now, plus the shown files in the order the user sees them. `diff` is "uncommitted" (working changes against HEAD) or "branch" (everything on the branch against the default branch); by default the diff already open, else the user's configured one.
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

/// Shows the user only the given changed files in their diff view, in the given order, so you can walk them through one concept: put the files in the order that tells the story (for example the data model, then the API, then the UI). Paths are repository-relative (absolute paths inside the repository work too); paths that aren't in the diff are returned in `not_in_diff`. Omit `files` to show every changed file in the diff's own order again. `hide_tests` hides test files (it defaults to false when you pass files, and is left as it is otherwise). `diff` is "uncommitted" or "branch", as in `list_review_files`. The user can change the selection and order back in the diff's review bar.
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
