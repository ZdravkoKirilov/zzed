//! Zzed: on Linux and FreeBSD the file watcher is non-recursive, so the watch on
//! a repository's git directory misses `git worktree add` and `git worktree
//! remove`, which only change entries inside its `worktrees` directory. Every
//! open checkout of the repository then keeps listing a deleted worktree (and
//! misses a new one) until something else rescans it. Remote projects on Linux
//! hosts hit this; macOS watches recursively and sees the change already.

use std::path::Path;

use anyhow::Context as _;
use fs::{Fs, PathEventKind, Watcher};
use util::ResultExt as _;

const WORKTREES_DIR: &str = "worktrees";

pub(crate) async fn watch_linked_worktrees_dir(
    git_dir_abs_path: &Path,
    fs: &dyn Fs,
    watcher: &dyn Watcher,
) {
    let worktrees_dir_abs_path = git_dir_abs_path.join(WORKTREES_DIR);
    if fs.is_dir(&worktrees_dir_abs_path).await {
        watcher
            .add(&worktrees_dir_abs_path)
            .context("failed to add linked worktrees directory to watcher")
            .log_err();
    }
}

/// The `worktrees` directory appears when the repository's first linked worktree
/// is added, after the git directory was first watched.
pub(crate) async fn watch_if_linked_worktrees_dir_created(
    kind: Option<PathEventKind>,
    path_in_git_dir: &Path,
    dot_git_abs_path: &Path,
    fs: &dyn Fs,
    watcher: &dyn Watcher,
) {
    if matches!(kind, Some(PathEventKind::Created)) && path_in_git_dir == Path::new(WORKTREES_DIR) {
        watch_linked_worktrees_dir(dot_git_abs_path, fs, watcher).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use std::path::PathBuf;

    #[derive(Default)]
    struct RecordingWatcher {
        added_paths: parking_lot::Mutex<Vec<PathBuf>>,
    }

    impl Watcher for RecordingWatcher {
        fn add(&self, path: &Path) -> anyhow::Result<()> {
            self.added_paths.lock().push(path.to_path_buf());
            Ok(())
        }

        fn remove(&self, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[gpui::test]
    async fn test_watches_the_linked_worktrees_dir(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            serde_json::json!({
                "with": { ".git": { "worktrees": { "feature": {} } } },
                "without": { ".git": {} },
            }),
        )
        .await;

        let watcher = RecordingWatcher::default();
        watch_linked_worktrees_dir(Path::new("/root/with/.git"), fs.as_ref(), &watcher).await;
        watch_linked_worktrees_dir(Path::new("/root/without/.git"), fs.as_ref(), &watcher).await;
        assert_eq!(
            *watcher.added_paths.lock(),
            [PathBuf::from("/root/with/.git/worktrees")]
        );

        fs.create_dir(Path::new("/root/without/.git/worktrees"))
            .await
            .expect("created");
        for (kind, path_in_git_dir) in [
            (PathEventKind::Changed, "worktrees"),
            (PathEventKind::Created, "worktrees/feature"),
            (PathEventKind::Created, "worktrees"),
        ] {
            watch_if_linked_worktrees_dir_created(
                Some(kind),
                Path::new(path_in_git_dir),
                Path::new("/root/without/.git"),
                fs.as_ref(),
                &watcher,
            )
            .await;
        }
        assert_eq!(
            *watcher.added_paths.lock(),
            [
                PathBuf::from("/root/with/.git/worktrees"),
                PathBuf::from("/root/without/.git/worktrees"),
            ]
        );
    }
}
