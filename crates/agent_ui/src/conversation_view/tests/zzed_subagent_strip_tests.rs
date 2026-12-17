use super::*;
use crate::conversation_view::subagent_card::SubagentStatus;

#[gpui::test]
async fn test_subagent_strip_lists_spawned_subagents(cx: &mut TestAppContext) {
    init_test(cx);
    let connection = StubAgentConnection::new();
    // With nothing queued, the stub never ends the turn and the send never returns.
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("On it".into()),
    )]);
    let (conversation_view, cx) = setup_full_size_conversation_and_send(connection, "Go", cx).await;
    let thread_view = active_thread(&conversation_view, cx);
    let thread = thread_view.read_with(cx, |view, _| view.thread.clone());

    assert!(
        cx.debug_bounds("zzed-subagent-strip").is_none(),
        "a thread without subagents shows no strip"
    );

    let spawn = |id: &str, title: &str, status, cx: &mut VisualTestContext| {
        thread
            .update(cx, |thread, cx| {
                thread.upsert_wire_tool_call(
                    acp_v2::ToolCallUpdate::new(id)
                        .title(title)
                        .status(status)
                        .meta(acp_thread::meta_with_tool_name("spawn_agent")),
                    cx,
                )
            })
            .expect("spawn tool call should apply");
    };
    spawn("explore", "Explore", acp_v2::ToolCallStatus::Completed, cx);
    spawn("review", "Review", acp_v2::ToolCallStatus::Failed, cx);
    thread
        .update(cx, |thread, cx| {
            thread.upsert_wire_tool_call(
                acp_v2::ToolCallUpdate::new("read")
                    .title("Read file")
                    .status(acp_v2::ToolCallStatus::Completed),
                cx,
            )
        })
        .expect("plain tool call should apply");
    cx.run_until_parked();

    assert!(
        cx.debug_bounds("zzed-subagent-strip").is_some(),
        "the strip shows once the thread has subagents"
    );

    spawn(
        "test",
        "Run the tests",
        acp_v2::ToolCallStatus::InProgress,
        cx,
    );
    let listings = thread_view.read_with(cx, |view, cx| view.zzed_subagent_listings(cx));
    let entries = thread.read_with(cx, |thread, _| thread.entries().len());
    assert_eq!(
        listings
            .iter()
            .map(|listing| (listing.title.as_ref(), listing.status))
            .collect::<Vec<_>>(),
        [
            ("Explore", SubagentStatus::Completed),
            ("Review", SubagentStatus::Failed),
            ("Run the tests", SubagentStatus::Running),
        ],
        "only subagent tool calls are listed, in thread order"
    );
    assert!(listings.iter().all(|listing| listing.entry_ix < entries));
}
