use super::*;
use project::Fs as _;

#[gpui::test]
async fn test_zzed_fork_points_after_an_earlier_turn(cx: &mut TestAppContext) {
    init_test(cx);
    let thread = new_test_thread(cx).await;
    let fork = || acp_v2::CursorCapabilities::new().fork(acp_v2::CursorForkCapabilities::new());
    let after = |message_id| {
        acp_v2::CursorAnchor::AgentMessage(acp_v2::CursorMessageAnchor::new(
            message_id,
            acp_v2::CursorAnchorPosition::After,
        ))
    };
    thread.update(cx, |thread, cx| {
        thread
            .upsert_assistant_message(
                acp_v2::AgentMessage::new("first-reply").content(vec!["One".into()]),
                cx,
            )
            .expect("first reply");
        thread.apply_cursor_update(
            acp_v2::CursorUpdate::new("after-first")
                .capabilities(fork())
                .anchor(after("first-reply")),
            cx,
        );
        let first_turn_end = thread.entries().len() - 1;

        thread.push_user_content_block(None, "Next".into(), cx);
        thread
            .upsert_assistant_message(
                acp_v2::AgentMessage::new("second-reply").content(vec!["Two".into()]),
                cx,
            )
            .expect("second reply");
        thread.apply_cursor_update(
            acp_v2::CursorUpdate::new("after-second")
                .capabilities(fork())
                .anchor(after("second-reply")),
            cx,
        );
        let second_turn_end = thread.entries().len() - 1;

        assert_eq!(
            thread.zzed_fork_cursor_after(first_turn_end),
            Some("after-first".into())
        );
        assert_eq!(
            thread.zzed_fork_cursor_after(second_turn_end),
            Some("after-second".into())
        );
        assert_eq!(
            thread.zzed_turn_agent_message_id(first_turn_end).as_deref(),
            Some("first-reply")
        );
        assert_eq!(
            thread
                .zzed_turn_agent_message_id(second_turn_end)
                .as_deref(),
            Some("second-reply")
        );
        let transcript = thread.zzed_condensed_transcript_through(first_turn_end, usize::MAX, cx);
        assert!(transcript.contains("One"));
        assert!(!transcript.contains("Two"));
        assert!(
            thread
                .zzed_condensed_transcript_through(second_turn_end, usize::MAX, cx)
                .contains("Two")
        );
        // The user message alone has no agent message in its turn.
        assert_eq!(thread.zzed_turn_agent_message_id(first_turn_end + 1), None);
        assert_eq!(thread.zzed_fork_cursor_after(second_turn_end + 1), None);
    });
}

#[gpui::test]
async fn test_zzed_fork_handover_keeps_tool_output_images_and_todos(cx: &mut TestAppContext) {
    init_test(cx);
    let thread = new_test_thread(cx).await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    thread.update(cx, |thread, cx| {
        for turn in 0..3 {
            thread.push_user_content_block(None, format!("Prompt {turn}").into(), cx);
            thread.push_user_content_block(None, message_test_image(), cx);
            thread
                .upsert_tool_call(
                    acp_v1::ToolCall::new(format!("tool-{turn}"), format!("Run step {turn}"))
                        .status(acp_v1::ToolCallStatus::Completed)
                        .content(vec![
                            acp_v1::ToolCallContent::from(format!(
                                "start {turn} {} end {turn}",
                                "x".repeat(10_000)
                            )),
                            acp_v1::ToolCallContent::from(acp_v1::ContentBlock::Image(
                                acp_v1::ImageContent::new(png, "image/png"),
                            )),
                        ]),
                    cx,
                )
                .expect("tool call");
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new(format!("reply-{turn}"))
                        .content(vec![format!("Reply {turn}").into()]),
                    cx,
                )
                .expect("reply");
        }
        thread
            .update_plan(
                acp_v1::Plan::new(vec![
                    acp_v1::PlanEntry::new(
                        "Write the tests",
                        acp_v1::PlanEntryPriority::High,
                        acp_v1::PlanEntryStatus::Completed,
                    ),
                    acp_v1::PlanEntry::new(
                        "Ship it",
                        acp_v1::PlanEntryPriority::Medium,
                        acp_v1::PlanEntryStatus::Pending,
                    ),
                ]),
                cx,
            )
            .expect("plan");

        let last = thread.entries().len() - 1;
        let handover = thread.zzed_fork_handover(last, cx);
        for turn in 0..3 {
            assert!(handover.transcript.contains(&format!("start {turn}")));
            assert!(handover.transcript.contains(&format!("end {turn}")));
        }
        assert!(handover.transcript.contains("(output trimmed)"));
        assert!(!handover.transcript.contains(&"x".repeat(5_000)));
        assert!(handover.transcript.contains("- [x] Write the tests"));
        assert!(handover.transcript.contains("- [ ] Ship it"));
        // Six images in all; only the latest four are attached.
        assert_eq!(handover.images.len(), 4);
        assert!(
            handover
                .images
                .iter()
                .all(|image| matches!(image, acp_v2::ContentBlock::Image(_)))
        );

        // An earlier fork point leaves out later turns and the current todo list.
        let first_reply = thread
            .entries()
            .iter()
            .position(|entry| matches!(entry, AgentThreadEntry::AssistantMessage(_)))
            .expect("first reply");
        let earlier = thread.zzed_fork_handover(first_reply, cx);
        assert!(earlier.transcript.contains("Reply 0"));
        assert!(!earlier.transcript.contains("Reply 1"));
        assert!(!earlier.transcript.contains("Todo list"));
        assert_eq!(earlier.images.len(), 2);
    });
}

/// A project whose committed `a.txt`, `b.txt` and `user.txt` hold "one\ntwo\n".
async fn shell_edit_project(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let text = "one\ntwo\n";
    fs.insert_tree(
        path!("/repo"),
        serde_json::json!({ ".git": {}, "a.txt": text, "b.txt": text, "user.txt": text }),
    )
    .await;
    fs.set_head_and_index_for_repo(
        path!("/repo/.git").as_ref(),
        &[
            ("a.txt", text.into()),
            ("b.txt", text.into()),
            ("user.txt", text.into()),
        ],
    );
    let project = Project::test(fs.clone(), [path!("/repo").as_ref()], cx).await;
    cx.run_until_parked();
    (fs, project)
}

async fn shell_edit_thread(
    project: &Entity<Project>,
    reports_activity: bool,
    cx: &mut TestAppContext,
) -> Entity<AcpThread> {
    let connection = Rc::new(StubAgentConnection::new().with_receipt_submissions(reports_activity));
    cx.update(|cx| {
        connection.new_session(
            project.clone(),
            PathList::new(&[Path::new(path!("/repo"))]),
            cx,
        )
    })
    .await
    .expect("session")
}

/// Writes as an agent's command would: straight to disk, now.
async fn write_now(fs: &FakeFs, path: &str, text: &str) {
    fs.set_next_mtime(std::time::SystemTime::now());
    fs.save(Path::new(path), &text.into(), language::LineEnding::Unix)
        .await
        .expect("write");
}

/// The files up for review, with the text each is compared to.
fn files_to_review(thread: &Entity<AcpThread>, cx: &mut TestAppContext) -> Vec<(String, String)> {
    cx.run_until_parked();
    thread.read_with(cx, |thread, cx| {
        let mut files = thread
            .action_log()
            .read(cx)
            .changed_buffers(cx)
            .map(|(buffer, diff)| {
                let path = buffer.read(cx).file().expect("file").path().clone();
                let base = diff.read(cx).base_text_string(cx).unwrap_or_default();
                (path.as_unix_str().to_owned(), base)
            })
            .collect::<Vec<_>>();
        files.sort();
        files
    })
}

fn report_tool_call(
    thread: &Entity<AcpThread>,
    update: acp_v2::ToolCallUpdate,
    cx: &mut TestAppContext,
) {
    thread
        .update(cx, |thread, cx| thread.upsert_wire_tool_call(update, cx))
        .expect("tool call");
    cx.run_until_parked();
}

fn start_reported_turn(thread: &Entity<AcpThread>, cx: &mut TestAppContext) {
    thread
        .update(cx, |thread, cx| {
            thread.update_session_state(
                acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                cx,
            )
        })
        .expect("running");
    cx.run_until_parked();
}

fn end_reported_turn(thread: &Entity<AcpThread>, cx: &mut TestAppContext) {
    thread
        .update(cx, |thread, cx| {
            thread.update_session_state(
                acp_v2::StateUpdate::Idle(
                    acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::EndTurn),
                ),
                cx,
            )
        })
        .expect("idle");
    cx.run_until_parked();
}

fn shell_call(id: &str, status: acp_v2::ToolCallStatus) -> acp_v2::ToolCallUpdate {
    acp_v2::ToolCallUpdate::new(id.to_string())
        .title("sed -i")
        .kind(acp_v2::ToolKind::Execute)
        .status(status)
}

/// Agents on ACP v2 report their activity instead of running a turn in the thread.
#[gpui::test]
async fn test_zzed_edit_tool_is_tracked_when_the_agent_reports_activity(cx: &mut TestAppContext) {
    let (fs, project) = shell_edit_project(cx).await;
    let thread = shell_edit_thread(&project, true, cx).await;
    let edit = |status| {
        acp_v2::ToolCallUpdate::new("edit")
            .title("Edit a.txt")
            .kind(acp_v2::ToolKind::Edit)
            .locations(vec![acp_v2::ToolCallLocation::new(PathBuf::from(path!(
                "/repo/a.txt"
            )))])
            .status(status)
    };
    start_reported_turn(&thread, cx);
    report_tool_call(&thread, edit(acp_v2::ToolCallStatus::InProgress), cx);
    write_now(&fs, path!("/repo/a.txt"), "one\nchanged\n").await;
    report_tool_call(&thread, edit(acp_v2::ToolCallStatus::Completed), cx);
    assert_eq!(
        files_to_review(&thread, cx),
        vec![("a.txt".to_string(), "one\ntwo\n".to_string())]
    );
}

#[gpui::test]
async fn test_zzed_shell_edits_are_up_for_review(cx: &mut TestAppContext) {
    let (fs, project) = shell_edit_project(cx).await;
    let thread = shell_edit_thread(&project, true, cx).await;
    start_reported_turn(&thread, cx);

    // The command is over before we hear it started.
    write_now(&fs, path!("/repo/a.txt"), "one\nchanged\n").await;
    write_now(&fs, path!("/repo/new.txt"), "new\n").await;
    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::InProgress),
        cx,
    );
    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::Completed),
        cx,
    );
    assert_eq!(
        files_to_review(&thread, cx),
        vec![
            ("a.txt".to_string(), "one\ntwo\n".to_string()),
            ("new.txt".to_string(), String::new()),
        ]
    );

    // A second change to a file still compares to the text before the first.
    report_tool_call(
        &thread,
        shell_call("2", acp_v2::ToolCallStatus::InProgress),
        cx,
    );
    write_now(&fs, path!("/repo/a.txt"), "ONE\nchanged\n").await;
    cx.run_until_parked();
    report_tool_call(
        &thread,
        shell_call("2", acp_v2::ToolCallStatus::Completed),
        cx,
    );
    end_reported_turn(&thread, cx);
    assert_eq!(
        files_to_review(&thread, cx)[0],
        ("a.txt".to_string(), "one\ntwo\n".to_string())
    );

    // Rejecting puts the old text back, and deletes the file the command created.
    thread
        .update(cx, |thread, cx| {
            thread
                .action_log()
                .update(cx, |log, cx| log.reject_all_edits(None, cx))
        })
        .await;
    cx.run_until_parked();
    assert_eq!(
        fs.load(path!("/repo/a.txt").as_ref()).await.expect("load"),
        "one\ntwo\n"
    );
    assert!(!fs.is_file(path!("/repo/new.txt").as_ref()).await);
}

#[gpui::test]
async fn test_zzed_shell_edits_leave_out_the_users_changes(cx: &mut TestAppContext) {
    let (fs, project) = shell_edit_project(cx).await;
    let thread = shell_edit_thread(&project, true, cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(path!("/repo/user.txt"), cx)
        })
        .await
        .expect("open");
    start_reported_turn(&thread, cx);

    // Changed well before the command, by someone else.
    fs.set_next_mtime(std::time::SystemTime::now() - std::time::Duration::from_secs(60));
    fs.save(
        path!("/repo/b.txt").as_ref(),
        &"other\n".into(),
        language::LineEnding::Unix,
    )
    .await
    .expect("write");

    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::InProgress),
        cx,
    );
    write_now(&fs, path!("/repo/a.txt"), "one\nchanged\n").await;
    // Saved by the user while the command runs.
    fs.set_next_mtime(std::time::SystemTime::now());
    buffer.update(cx, |buffer, cx| buffer.set_text("mine\n", cx));
    project
        .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
        .await
        .expect("save");
    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::Completed),
        cx,
    );
    assert_eq!(
        files_to_review(&thread, cx),
        vec![("a.txt".to_string(), "one\ntwo\n".to_string())]
    );
}

/// Reopening a thread replays its tool calls while the agent is idle.
#[gpui::test]
async fn test_zzed_replayed_shell_calls_are_not_tracked(cx: &mut TestAppContext) {
    let (fs, project) = shell_edit_project(cx).await;
    let thread = shell_edit_thread(&project, true, cx).await;
    write_now(&fs, path!("/repo/a.txt"), "one\nchanged\n").await;
    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::InProgress),
        cx,
    );
    report_tool_call(
        &thread,
        shell_call("1", acp_v2::ToolCallStatus::Completed),
        cx,
    );
    assert!(files_to_review(&thread, cx).is_empty());
}
