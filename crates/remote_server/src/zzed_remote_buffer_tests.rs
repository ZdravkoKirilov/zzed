use crate::remote_editing_tests::init_test;
use fs::{FakeFs, Fs as _};
use gpui::TestAppContext;
use language::{DiskState, LineEnding};
use serde_json::json;
use std::path::Path;
use util::{path, rel_path::rel_path};

/// The remote's watcher can drop the event for a file an agent creates. Reopening a buffer
/// that was opened before the file existed must still pick the file up.
#[gpui::test]
async fn test_reopening_buffer_finds_file_the_watcher_missed(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({ "project1": { ".git": {}, "src": { "lib.rs": "fn one() {}" } } }),
    )
    .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("worktree");
    let worktree_id = cx.update(|cx| worktree.read(cx).id());

    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/new.rs")), cx)
        })
        .await
        .expect("open");
    cx.run_until_parked();

    fs.pause_events();
    fs.save(
        Path::new(path!("/code/project1/src/new.rs")),
        &"fn new() {}\n".into(),
        LineEnding::Unix,
    )
    .await
    .expect("save");
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(
        worktree.read_with(cx, |tree, _| tree
            .entry_for_path(rel_path("src/new.rs"))
            .is_none()),
        "the dropped event should leave the worktree stale"
    );

    let reopened = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/new.rs")), cx)
        })
        .await
        .expect("reopen");
    assert_eq!(reopened, buffer);
    cx.run_until_parked();
    server_cx.run_until_parked();
    cx.run_until_parked();

    assert!(worktree.read_with(cx, |tree, _| {
        tree.entry_for_path(rel_path("src/new.rs")).is_some()
    }));
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "fn new() {}\n");
        assert!(matches!(
            buffer.file().map(|file| file.disk_state()),
            Some(DiskState::Present { .. })
        ));
    });
}

/// The Git panel's refresh also rescans the project tree, so files the watcher missed show up.
#[gpui::test]
async fn test_git_refresh_rescans_worktrees(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree(
        path!("/code"),
        json!({ "project1": { ".git": {}, "src": { "lib.rs": "fn one() {}" } } }),
    )
    .await;
    let (project, _headless) = init_test(&fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(path!("/code/project1"), true, cx)
        })
        .await
        .expect("worktree");
    cx.run_until_parked();

    fs.pause_events();
    fs.create_dir(Path::new(path!("/code/project1/src/deep")))
        .await
        .expect("mkdir");
    fs.save(
        Path::new(path!("/code/project1/src/deep/new.rs")),
        &"fn new() {}\n".into(),
        LineEnding::Unix,
    )
    .await
    .expect("save");
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    cx.run_until_parked();
    server_cx.run_until_parked();
    assert!(worktree.read_with(cx, |tree, _| {
        tree.entry_for_path(rel_path("src/deep/new.rs")).is_none()
    }));

    let refresh = project.update(cx, |project, cx| {
        project
            .git_store()
            .update(cx, |store, cx| store.refresh_repositories(cx))
    });
    cx.run_until_parked();
    server_cx.run_until_parked();
    refresh.await.expect("refresh");
    cx.run_until_parked();

    assert!(worktree.read_with(cx, |tree, _| {
        tree.entry_for_path(rel_path("src/deep/new.rs")).is_some()
    }));
}
