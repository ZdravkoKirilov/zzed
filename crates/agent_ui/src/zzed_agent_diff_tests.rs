use super::*;
use git_ui::zzed_file_filter::filter_for_editor;

#[gpui::test]
async fn test_zzed_agent_diff_hides_tests_across_new_edits(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
            });
        });
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        language_model::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/test"),
        json!({
            "src": { "lib.rs": "library\n" },
            "tests": { "lib_test.rs": "check\n" },
        }),
    )
    .await;
    let project = Project::test(fs, [path!("/test").as_ref()], cx).await;
    let connection = Rc::new(acp_thread::StubAgentConnection::new());
    let thread = cx
        .update(|cx| {
            connection.clone().new_session(
                project.clone(),
                PathList::new(&[Path::new(path!("/test"))]),
                cx,
            )
        })
        .await
        .unwrap();
    let action_log = cx.read(|cx| thread.read(cx).action_log().clone());
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let agent_diff = cx.new_window_entity(|window, cx| {
        AgentDiffPane::new(thread.clone(), workspace.downgrade(), window, cx)
    });
    let editor = agent_diff.read_with(cx, |diff, cx| diff.editor.read(cx).rhs_editor().clone());

    let mut buffers = Vec::new();
    for file in ["test/src/lib.rs", "test/tests/lib_test.rs"] {
        let buffer_path = project
            .read_with(cx, |project, cx| project.find_project_path(file, cx))
            .unwrap();
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(buffer_path, cx))
            .await
            .unwrap();
        buffers.push(buffer);
    }
    let edit = |buffer: &Entity<Buffer>, text: &str, cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| buffer.edit([(0..0, text)], None, cx));
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();
    };
    edit(&buffers[0], "new ", cx);
    edit(&buffers[1], "new ", cx);
    let text = editor.read_with(cx, |editor, cx| editor.text(cx));
    assert!(text.contains("new library") && text.contains("new check"));

    let filter = agent_diff.read_with(cx, |diff, cx| {
        filter_for_editor(&diff.editor, cx).expect("the edits view has a filter")
    });
    cx.update(|_, cx| filter.update(cx, |filter, cx| filter.set_hide_tests(true, cx)));
    cx.run_until_parked();
    let text = editor.read_with(cx, |editor, cx| editor.text(cx));
    assert!(text.contains("new library") && !text.contains("check"));

    edit(&buffers[1], "more ", cx);
    let text = editor.read_with(cx, |editor, cx| editor.text(cx));
    assert!(text.contains("new library") && !text.contains("check"));

    cx.update(|_, cx| filter.update(cx, |filter, cx| filter.set_hide_tests(false, cx)));
    cx.run_until_parked();
    let text = editor.read_with(cx, |editor, cx| editor.text(cx));
    assert!(text.contains("more new check"));
}
