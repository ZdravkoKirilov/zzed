use super::*;
use crate::zzed_file_filter::{FileChapter, filter_for_editor};
use crate::zzed_review_view::{ZzedReviewDiffKind, zzed_apply_review, zzed_review_snapshot};

fn shown_text(commit_view: &Entity<CommitView>, cx: &mut VisualTestContext) -> String {
    commit_view.read_with(cx, |commit_view, cx| {
        commit_view.multibuffer.read(cx).snapshot(cx).text()
    })
}

#[gpui::test]
async fn test_zzed_commit_view_filters_and_orders_files(cx: &mut TestAppContext) {
    init_test(cx);
    let (commit_view, cx) = open_test_commit_view(None, cx).await;
    let text = shown_text(&commit_view, cx);
    assert!(text.find("a.txt new") < text.find("b.txt new"));

    let workspace = commit_view.read_with(cx, |commit_view, _| commit_view.workspace.clone());
    let workspace = workspace.upgrade().expect("workspace is open");
    let snapshot = cx
        .update(|_, cx| zzed_review_snapshot(&workspace, None, cx))
        .expect("the commit view has a review");
    assert_eq!(snapshot.diff, "commit");
    assert_eq!(snapshot.shown, vec!["a.txt", "b.txt"]);

    let unknown = cx
        .update(|window, cx| {
            zzed_apply_review(
                &workspace,
                None,
                Some(vec!["b.txt".into(), "missing.txt".into()]),
                None,
                window,
                cx,
            )
        })
        .expect("the review applies");
    assert_eq!(unknown, vec!["missing.txt"]);
    cx.run_until_parked();
    let text = shown_text(&commit_view, cx);
    assert!(text.contains("b.txt new"));
    assert!(!text.contains("a.txt new"));

    let filter = commit_view.read_with(cx, |commit_view, cx| {
        filter_for_editor(&commit_view.editor, cx).expect("the commit view has a filter")
    });
    let path = |path: &str| util::rel_path::rel_path(path).into_arc();
    cx.update(|_, cx| {
        filter.update(cx, |filter, cx| {
            filter.set_chapters(
                vec![
                    FileChapter {
                        title: "Second".into(),
                        note: None,
                        files: vec![path("b.txt"), path("a.txt")],
                    },
                    FileChapter {
                        title: "First".into(),
                        note: None,
                        files: vec![path("a.txt")],
                    },
                ],
                Some(0),
                cx,
            )
        })
    });
    cx.run_until_parked();
    let text = shown_text(&commit_view, cx);
    assert!(text.find("b.txt new") < text.find("a.txt new"));
    let snapshot = cx
        .update(|_, cx| zzed_review_snapshot(&workspace, Some(ZzedReviewDiffKind::Commit), cx))
        .expect("the commit view has a review");
    assert_eq!(snapshot.active_chapter, Some(1));
    assert!(snapshot.changed_since_chapters.is_empty());

    cx.update(|_, cx| filter.update(cx, |filter, cx| filter.set_files(None, false, cx)));
    cx.run_until_parked();
    let text = shown_text(&commit_view, cx);
    assert!(text.find("a.txt new") < text.find("b.txt new"));
}
