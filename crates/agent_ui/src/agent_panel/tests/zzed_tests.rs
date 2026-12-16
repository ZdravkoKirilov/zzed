use super::*;

#[gpui::test]
async fn test_zzed_fork_from_an_earlier_turn_uses_its_cursor(cx: &mut TestAppContext) {
    let (panel, mut cx) = setup_panel(cx).await;
    let connection = StubAgentConnection::new()
        .with_supports_load_session(true)
        .zzed_with_supports_fork_session(true);
    open_thread_with_custom_connection(&panel, connection.clone(), &mut cx);
    let source_session_id = active_session_id(&panel, &cx);
    let reply = |message_id: &'static str, cursor_id: &'static str| {
        vec![
            acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new("done".into()).message_id(message_id),
            ),
            acp::SessionUpdate::CursorUpdate(
                acp::CursorUpdate::new(cursor_id)
                    .capabilities(
                        acp::CursorCapabilities::new().fork(acp::CursorForkCapabilities::new()),
                    )
                    .anchor(acp::CursorAnchor::AgentMessage(
                        acp::CursorMessageAnchor::new(message_id, acp::CursorAnchorPosition::After),
                    )),
            ),
        ]
    };
    connection.set_next_prompt_updates(reply("first", "after-first"));
    send_message(&panel, &mut cx);
    let thread = panel.read_with(&cx, |panel, cx| {
        panel
            .active_conversation_view()
            .and_then(|view| view.read(cx).root_thread(cx))
            .expect("thread")
    });
    let first_turn_end = thread.read_with(&cx, |thread, _| thread.entries().len() - 1);
    connection.set_next_prompt_updates(reply("second", "after-second"));
    send_message(&panel, &mut cx);

    // The fork opens through the workspace's agent panel.
    let workspace = panel.read_with(&cx, |panel, _| panel.workspace.clone());
    workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
        })
        .expect("workspace");
    panel.update_in(&mut cx, |panel, window, cx| {
        let agent = panel
            .active_conversation_view()
            .map(|view| view.read(cx).agent_key().clone())
            .expect("conversation view");
        zzed_fork_thread::fork_thread_at(
            &thread,
            first_turn_end,
            agent,
            panel.workspace.clone(),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(
        connection.fork_session_calls(),
        vec![(source_session_id.clone(), Some("after-first".into()))]
    );
    assert_eq!(
        active_session_id(&panel, &cx),
        format!("{source_session_id}-fork").into()
    );
}
