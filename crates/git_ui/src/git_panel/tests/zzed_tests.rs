use super::*;
use crate::image_diff_view::ImageDiffView;

#[gpui::test]
async fn test_open_diff_for_image_opens_image_diff(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".git": {},
            "logo.gif": "GIF89a new",
        }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/project/.git").as_ref(),
        &[("logo.gif", "GIF89a old".into())],
    );

    let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
    let window_handle =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window_handle
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
    let panel = workspace.update_in(cx, GitPanel::new);
    cx.update(|_window, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.git_panel.get_or_insert_default().group_by = Some(GitPanelGroupBy::None);
            })
        });
    });
    cx.update_window_entity(&panel, |panel, _, _| {
        std::mem::replace(&mut panel.update_visible_entries_task, Task::ready(()))
    })
    .await;

    panel.update_in(cx, |panel, window, cx| {
        panel.selected_entry = panel
            .entries
            .iter()
            .position(|entry| entry.status_entry().is_some());
        panel.open_diff(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();

    workspace.update_in(cx, |workspace, _window, cx| {
        assert!(workspace.item_of_type::<ProjectDiff>(cx).is_none());
        let image_diff = workspace
            .item_of_type::<ImageDiffView>(cx)
            .expect("image diff should open");
        assert_eq!(image_diff.read(cx).sides_loaded(), (true, true));
    });
}

#[gpui::test]
async fn test_section_diff_stats_split_staged_and_unstaged_lines(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        path!("/project"),
        json!({
            ".git": {},
            "partial.rs": "worktree one",
            "unstaged.rs": "one\ntwo\nthree",
        }),
    )
    .await;
    let modified = |index_status, worktree_status| {
        TrackedStatus {
            index_status,
            worktree_status,
        }
        .into()
    };
    fs.set_status_for_repo(
        path!("/project/.git").as_ref(),
        &[
            (
                "partial.rs",
                modified(StatusCode::Modified, StatusCode::Modified),
            ),
            (
                "unstaged.rs",
                modified(StatusCode::Unmodified, StatusCode::Modified),
            ),
        ],
    );
    fs.with_git_state(path!("/project/.git").as_ref(), true, |state| {
        state.head_contents.insert(
            repo_path("partial.rs"),
            "head one\nhead two\nhead three\nhead four".into(),
        );
        state
            .index_contents
            .insert(repo_path("partial.rs"), "index one\nindex two".into());
        for contents in [&mut state.head_contents, &mut state.index_contents] {
            contents.insert(repo_path("unstaged.rs"), "old".into());
        }
    })
    .expect("fake repository should exist");

    let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
    let window_handle =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window_handle
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(window_handle.into(), cx);
    let set_git_panel_settings = |cx: &mut VisualTestContext, group_by, diff_stats| {
        cx.update(|_window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let git_panel = settings.git_panel.get_or_insert_default();
                    git_panel.group_by = Some(group_by);
                    git_panel.diff_stats = Some(diff_stats);
                })
            });
        });
    };
    set_git_panel_settings(cx, GitPanelGroupBy::Staging, true);
    cx.run_until_parked();

    let panel = workspace.update_in(cx, GitPanel::new);
    await_git_panel_entries(&panel, cx).await;
    panel.read_with(cx, |panel, cx| {
        assert_eq!(
            panel.section_diff_stats.get(&Section::Staged),
            Some(&DiffStat {
                added: 2,
                deleted: 4,
            })
        );
        assert_eq!(
            panel.section_diff_stats.get(&Section::Unstaged),
            Some(&DiffStat {
                added: 4,
                deleted: 3,
            })
        );
        assert!(
            panel
                .render_section_diff_stat(Section::Staged, cx)
                .is_some()
        );
        assert!(
            panel
                .render_section_diff_stat(Section::Unstaged, cx)
                .is_some()
        );
    });

    // partial.rs is +1 -4 and unstaged.rs +3 -1 from HEAD to the working tree.
    let full_total = DiffStat {
        added: 4,
        deleted: 5,
    };
    panel.read_with(cx, |panel, _| assert_eq!(panel.diff_stat_total, full_total));

    set_git_panel_settings(cx, GitPanelGroupBy::Staging, false);
    await_git_panel_entries(&panel, cx).await;
    panel.read_with(cx, |panel, cx| {
        assert!(
            panel
                .render_section_diff_stat(Section::Staged, cx)
                .is_none()
        );
    });

    set_git_panel_settings(cx, GitPanelGroupBy::Status, true);
    await_git_panel_entries(&panel, cx).await;
    panel.read_with(cx, |panel, _| {
        assert!(panel.section_diff_stats.is_empty());
        assert_eq!(panel.diff_stat_total, full_total);
    });
}

fn add_review_toolbar(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
    workspace.update_in(cx, |workspace, window, cx| {
        let toolbar = workspace.active_pane().read(cx).toolbar().clone();
        let review_toolbar = cx.new(crate::zzed_review_view::ZzedReviewToolbar::new);
        toolbar.update(cx, |toolbar, cx| {
            toolbar.add_item(review_toolbar, window, cx)
        });
    });
}

fn open_first_file(panel: &Entity<GitPanel>, cx: &mut VisualTestContext) {
    panel.update_in(cx, |panel, window, cx| {
        panel.selected_entry = panel
            .entries
            .iter()
            .position(|entry| entry.status_entry().is_some());
        panel.open_diff(&menu::Confirm, window, cx);
    });
}

// Opening a diff used to crash when the review bar read the workspace while
// the workspace was adding the diff.
#[gpui::test]
async fn test_open_file_with_review_toolbar(cx: &mut TestAppContext) {
    let (test, mut cx) = setup_branch_mode_test(cx, Some("refs/remotes/origin/main")).await;
    let cx = &mut cx;
    add_review_toolbar(&test.workspace, cx);

    open_first_file(&test.panel, cx);
    settle_branch_mode(cx);
    test.workspace.read_with(cx, |workspace, cx| {
        assert!(workspace.active_item_as::<ProjectDiff>(cx).is_some());
    });

    test.panel.update_in(cx, |panel, window, cx| {
        panel.enter_branch_mode(window, cx);
    });
    settle_branch_mode(cx);
    open_first_file(&test.panel, cx);
    settle_branch_mode(cx);
    assert_eq!(branch_diff_bases(&test.workspace, cx), ["origin/main"]);
}
