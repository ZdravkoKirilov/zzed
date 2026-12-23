use super::*;
use crate::image_diff_view::ImageDiffView;

impl GitPanel {
    /// Opens an image file's change as before and after images instead of a
    /// text diff. Returns whether `repo_path` was an image.
    pub(super) fn zzed_open_image_diff(
        &self,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        target: DiffTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !ImageDiffView::is_image_entry(&self.project, repository, repo_path, cx) {
            return false;
        }
        let diff_base = match target {
            DiffTarget::Uncommitted => DiffBase::Head,
            DiffTarget::Staged => DiffBase::Staged,
            DiffTarget::Unstaged => DiffBase::Index,
        };
        let repository = repository.clone();
        let repo_path = repo_path.clone();
        self.workspace
            .update(cx, |workspace, cx| {
                ImageDiffView::open_or_focus(
                    repository, repo_path, diff_base, workspace, window, cx,
                );
            })
            .log_err();
        true
    }
}
