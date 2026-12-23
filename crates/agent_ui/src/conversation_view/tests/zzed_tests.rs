use super::*;

#[gpui::test]
async fn test_collapsed_tool_call_shows_image_thumbnail(cx: &mut TestAppContext) {
    init_test(cx);
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
        acp_v1::ToolCall::new("screenshot", "browser_take_screenshot")
            .status(acp_v1::ToolCallStatus::Completed)
            .content(vec![acp_v1::ToolCallContent::Content(
                acp_v1::Content::new(png_image()),
            )]),
    )]);
    let (conversation_view, cx) =
        setup_full_size_conversation_and_send(connection, "Take a screenshot", cx).await;

    assert!(
        cx.debug_bounds("agent-output-image").is_none(),
        "the tool call output should start collapsed"
    );
    let thumbnail = cx
        .debug_bounds("agent-image-thumbnail")
        .expect("a collapsed tool call should still show its screenshot");
    assert!(thumbnail.size.width > px(0.) && thumbnail.size.height > px(0.));

    cx.simulate_click(thumbnail.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    let workspace = conversation_view.read_with(cx, |view, _| view.workspace.clone());
    workspace
        .update(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<crate::agent_images::ImagePreviewModal>(cx)
                    .is_some(),
                "clicking a thumbnail should open the full-size preview"
            );
        })
        .expect("workspace should be alive");
}

#[gpui::test]
async fn test_screenshot_path_mentioned_by_agent_shows_thumbnail(cx: &mut TestAppContext) {
    use base64::Engine as _;

    init_test(cx);
    let acp_v1::ContentBlock::Image(image) = png_image() else {
        unreachable!();
    };
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(image.data)
        .expect("fixture is valid base64");
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(util::path!("/project"), serde_json::json!({ "shots": {} }))
        .await;
    fs.insert_file(util::path!("/project/shots/page.png"), png_bytes)
        .await;
    let project = Project::test(fs, [Path::new(util::path!("/project"))], cx).await;

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Saved the screenshot to `shots/page.png`.".into()),
    )]);
    let (conversation_view, cx) =
        setup_conversation_view_for_project(StubAgentServer::new(connection), project, None, cx)
            .await;
    add_to_workspace_with_size(conversation_view.clone(), true, cx);
    let thread = active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
    thread
        .update(cx, |thread, cx| thread.send_raw("Take a screenshot", cx))
        .await
        .expect("prompt should succeed");
    cx.run_until_parked();
    // The first frame starts loading the file through the project.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();

    let thumbnail = cx
        .debug_bounds("agent-image-thumbnail")
        .expect("a screenshot path in the reply should get a thumbnail");
    assert!(thumbnail.size.width > px(0.) && thumbnail.size.height > px(0.));
}

/// The toggle row spans the card, with its button at the start.
fn toggle_button(row: gpui::Bounds<Pixels>) -> gpui::Point<Pixels> {
    row.origin + gpui::point(px(30.), row.size.height / 2.)
}

fn numbered_lines(count: usize) -> String {
    (1..=count)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn render_text_output_tool_call(
    line_count: usize,
    status: acp_v1::ToolCallStatus,
    cx: &mut TestAppContext,
) -> &mut VisualTestContext {
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
        acp_v1::ToolCall::new("read", "Read file")
            .kind(acp_v1::ToolKind::Read)
            .status(status)
            .content(vec![acp_v1::ToolCallContent::Content(
                acp_v1::Content::new(acp_v1::ContentBlock::Text(acp_v1::TextContent::new(
                    format!("```\n{}\n```", numbered_lines(line_count)),
                ))),
            )]),
    )]);
    let (conversation_view, cx) =
        setup_full_size_conversation_and_send(connection, "Read it", cx).await;
    conversation_view.update(cx, |view, cx| view.expand_tool_call("read".into(), cx));
    cx.run_until_parked();
    cx
}

#[gpui::test]
async fn test_long_tool_output_shows_a_preview_until_expanded(cx: &mut TestAppContext) {
    init_test(cx);
    let cx = render_text_output_tool_call(40, acp_v1::ToolCallStatus::Completed, cx).await;

    let preview = cx
        .debug_bounds("zzed-tool-output-body")
        .expect("long output should be trimmed to a preview");
    let toggle = cx
        .debug_bounds("zzed-tool-output-toggle")
        .expect("a trimmed preview should offer to show it all");

    cx.simulate_click(toggle_button(toggle), gpui::Modifiers::default());
    cx.run_until_parked();
    let whole = cx
        .debug_bounds("zzed-tool-output-body")
        .expect("the output should stay rendered once expanded");
    assert!(
        whole.size.height > preview.size.height * 2.,
        "expanding should show the whole output: {:?} -> {:?}",
        preview.size.height,
        whole.size.height
    );

    let toggle = cx
        .debug_bounds("zzed-tool-output-toggle")
        .expect("expanded output should offer to collapse again");
    cx.simulate_click(toggle_button(toggle), gpui::Modifiers::default());
    cx.run_until_parked();
    let collapsed = cx
        .debug_bounds("zzed-tool-output-body")
        .expect("output should be rendered");
    assert_eq!(collapsed.size.height, preview.size.height);
}

#[gpui::test]
async fn test_short_tool_output_is_not_trimmed(cx: &mut TestAppContext) {
    init_test(cx);
    let cx = render_text_output_tool_call(5, acp_v1::ToolCallStatus::Completed, cx).await;
    assert!(cx.debug_bounds("zzed-tool-output-toggle").is_none());
}

#[gpui::test]
async fn test_failed_tool_output_is_not_trimmed(cx: &mut TestAppContext) {
    init_test(cx);
    let cx = render_text_output_tool_call(40, acp_v1::ToolCallStatus::Failed, cx).await;
    assert!(cx.debug_bounds("zzed-tool-output-toggle").is_none());
}

#[gpui::test]
async fn test_long_terminal_output_is_trimmed_only_when_the_command_succeeded(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    for (exit_code, expect_preview) in [(0, true), (1, false)] {
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let terminal_id = acp_v1::TerminalId::new("provider-terminal");
        let tool_id = acp_v2::ToolCallId::new("provider-tool");
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                Default::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        });
        thread.update(cx, |thread, cx| {
            thread.on_terminal_provider_event(
                acp_thread::TerminalProviderEvent::Created {
                    terminal_id: terminal_id.clone(),
                    label: "cat file".into(),
                    cwd: None,
                    output_byte_limit: None,
                    terminal,
                },
                cx,
            );
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::ToolCall(
                        acp_v1::ToolCall::new(
                            acp_v1::ToolCallId::new(tool_id.0.clone()),
                            "cat file",
                        )
                        .kind(acp_v1::ToolKind::Execute)
                        .status(acp_v1::ToolCallStatus::InProgress)
                        .content(vec![acp_v1::ToolCallContent::Terminal(
                            acp_v1::Terminal::new(terminal_id.clone()),
                        )]),
                    ),
                    cx,
                )
                .expect("terminal tool call");
            thread.on_terminal_provider_event(
                acp_thread::TerminalProviderEvent::Output {
                    terminal_id: terminal_id.clone(),
                    data: numbered_lines(40).replace('\n', "\r\n").into_bytes(),
                },
                cx,
            );
        });
        let entry_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
        entry_state.update(cx, |state, cx| {
            state.expand_tool_call(tool_id.clone());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("zzed-tool-output-toggle").is_none(),
            "a running command should show all of its output"
        );

        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                        acp_v1::ToolCallId::new(tool_id.0.clone()),
                        acp_v1::ToolCallUpdateFields::new()
                            .status(acp_v1::ToolCallStatus::Completed),
                    )),
                    cx,
                )
                .expect("tool completion");
            thread.on_terminal_provider_event(
                acp_thread::TerminalProviderEvent::Exit {
                    terminal_id: terminal_id.clone(),
                    status: acp_v1::TerminalExitStatus::new().exit_code(exit_code),
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("zzed-tool-output-toggle").is_some(),
            expect_preview,
            "exit code {exit_code}"
        );
    }
}

#[gpui::test]
async fn test_code_span_links_resolve_in_the_thread_work_dir(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        util::path!("/project"),
        json!({ "tonks": { "lib": { "app-integrated": { "app-integrated.tsx": "" } } } }),
    )
    .await;
    fs.insert_tree(
        util::path!("/worktrees/feature"),
        json!({ "tonks": { "lib": { "app-integrated": { "app-integrated.tsx": "" } } } }),
    )
    .await;
    let project = Project::test(fs, [Path::new(util::path!("/project"))], cx).await;
    let resolver = cx.update(|cx| AgentCodeSpanResolver::new(&project.downgrade(), cx));
    let resolve = |resolver: &AgentCodeSpanResolver, cx: &mut TestAppContext| {
        cx.update(|cx| resolver.try_resolve("app-integrated/app-integrated.tsx:81", cx))
            .map(|uri| MentionUri::parse(&uri, PathStyle::local()).unwrap())
    };
    let expected = |abs_path: &str| MentionUri::Selection {
        abs_path: Some(PathBuf::from(abs_path)),
        line_range: 80..=80,
        column: None,
    };

    assert_eq!(
        resolve(&resolver, cx),
        None,
        "the suffix search runs in the background"
    );
    cx.run_until_parked();
    assert_eq!(
        resolve(&resolver, cx),
        Some(expected(util::path!(
            "/project/tonks/lib/app-integrated/app-integrated.tsx"
        )))
    );

    resolver.zzed_set_work_dirs(Some(&PathList::new(&[Path::new(util::path!(
        "/worktrees/feature"
    ))])));
    resolve(&resolver, cx);
    cx.run_until_parked();
    assert_eq!(
        resolve(&resolver, cx),
        Some(expected(util::path!(
            "/worktrees/feature/tonks/lib/app-integrated/app-integrated.tsx"
        ))),
        "a thread in another git worktree links to its own copy"
    );
    assert_eq!(
        cx.update(|cx| resolver.try_resolve("tonks/lib/app-integrated/app-integrated.tsx", cx)),
        None,
        "an exact path outside the project is checked on disk first"
    );
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| resolver.try_resolve("tonks/lib/app-integrated/app-integrated.tsx", cx))
            .map(|uri| MentionUri::parse(&uri, PathStyle::local()).unwrap()),
        Some(MentionUri::File {
            abs_path: PathBuf::from(util::path!(
                "/worktrees/feature/tonks/lib/app-integrated/app-integrated.tsx"
            ))
        })
    );
}

#[gpui::test]
async fn test_cloud_sync_queues_completed_turns_and_claims_ownership(cx: &mut TestAppContext) {
    init_test(cx);
    let state = cx.update(crate::zzed_cloud_sync::init_for_test);
    let connection = StubAgentConnection::new();
    let reply = |text: &str| {
        vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(text.into()),
        )]
    };
    connection.set_next_prompt_updates(reply("first reply"));
    let (conversation_view, cx) =
        setup_full_size_conversation_and_send(connection.clone(), "first", cx).await;
    let thread = active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
    let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    assert_eq!(state.next_seq(&session_id.0), 1);
    // The turn and the session's row.
    assert_eq!(state.waiting_jobs(), 2);
    let tracked = state.tracked(&session_id.0).expect("the session is synced");
    assert_eq!(tracked.uploaded_metadata.host_device, "this-device");

    state.merge(
        vec![zzed_sync::RemoteSession {
            session_id: session_id.0.to_string(),
            agent_id: "stub".to_string(),
            metadata: tracked.uploaded_metadata,
            created_at_ms: 0,
            updated_at_ms: 0,
            owner_device: "other-device".to_string(),
            next_seq: 5,
            deleted: false,
        }],
        1,
    );
    let continued_elsewhere = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| crate::zzed_cloud_sync::continued_elsewhere(&session_id, cx))
    };
    assert!(continued_elsewhere(cx));

    connection.set_next_prompt_updates(reply("second reply"));
    thread
        .update(cx, |thread, cx| thread.send_raw("second", cx))
        .await
        .expect("prompt should succeed");
    cx.run_until_parked();
    assert!(!continued_elsewhere(cx));
    // After the other device's turns, not over them.
    assert_eq!(state.next_seq(&session_id.0), 6);
    assert_eq!(state.waiting_jobs(), 3);
}

#[gpui::test]
async fn test_cloud_sync_does_nothing_until_configured(cx: &mut TestAppContext) {
    init_test(cx);
    let state = cx.update(crate::zzed_cloud_sync::init_for_test);
    cx.update(crate::zzed_cloud_sync::init);
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("reply".into()),
    )]);
    setup_full_size_conversation_and_send(connection, "hello", cx).await;
    assert_eq!(state.waiting_jobs(), 0);
}

#[gpui::test]
async fn test_due_pattern_note_asks_for_the_name(cx: &mut TestAppContext) {
    use crate::zzed_pattern_journal::{
        EventKind, JournalEvent, NoteOutcome, PatternJournal, Standing,
    };

    init_test(cx);
    cx.update(crate::zzed_pattern_journal::init);
    let journal = cx
        .update(|cx| PatternJournal::try_global(cx))
        .expect("the journal was set up");
    let situation = "a write and a publish that must both happen";
    let log = |kind, cx: &mut TestAppContext| {
        let mut event = JournalEvent::new("Transactional outbox", kind, "shop");
        event.situation = situation.into();
        journal.update(cx, |journal, cx| journal.log_note(event, cx))
    };
    // A reviewer's miss makes it due, so the agent's note becomes a question.
    let missed = log(EventKind::ReviewerMissed, cx).await;
    assert_eq!(missed.expect("logged"), NoteOutcome::Shown);
    let asked = log(EventKind::Seen, cx).await;
    assert_eq!(asked.expect("logged"), NoteOutcome::Asked);

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
        acp_v1::ToolCall::new("note", "zzed: Journal note")
            .status(acp_v1::ToolCallStatus::Completed)
            .raw_input(serde_json::json!({
                "pattern": "Transactional outbox",
                "situation": situation,
                "why_here": "it can be lost",
                "file": "orders.py",
                "line": 8,
            })),
    )]);
    let (_conversation_view, cx) =
        setup_full_size_conversation_and_send(connection, "Write a plan", cx).await;
    assert!(cx.debug_bounds("zzed-pattern-note").is_some());
    assert!(cx.debug_bounds("zzed-note-Knew it").is_none());

    let reveal = cx
        .debug_bounds("zzed-note-reveal")
        .expect("a due note hides its name");
    cx.simulate_click(reveal.center(), gpui::Modifiers::default());
    cx.run_until_parked();
    let knew_it = cx
        .debug_bounds("zzed-note-Knew it")
        .expect("a revealed note asks how it went");
    cx.simulate_click(knew_it.center(), gpui::Modifiers::default());
    cx.run_until_parked();

    assert!(cx.debug_bounds("zzed-note-Knew it").is_none());
    let patterns = journal.read_with(cx, |journal, _| journal.patterns());
    assert_eq!(patterns.len(), 1);
    assert_eq!((patterns[0].recalled, patterns[0].missed), (1, 1));
    assert_eq!(patterns[0].standing, Standing::Learning);
    let mut again = JournalEvent::new("transactional outbox (relay)", EventKind::Seen, "shop");
    again.situation = "something else".into();
    let outcome = journal
        .update(cx, |journal, cx| journal.log_note(again, cx))
        .await;
    assert_eq!(outcome.expect("nothing to log"), NoteOutcome::Resting);
}
