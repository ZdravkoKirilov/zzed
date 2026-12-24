use super::*;
use crate::conversation_view::thread_view::zzed_mcp_indicator::ThreadMcp;
use crate::zzed_mcp_status::McpServers;
use agent_servers::McpHelperKind;

#[gpui::test]
async fn test_strip_shows_with_only_mcp_servers(cx: &mut TestAppContext) {
    init_test(cx);
    let connection = StubAgentConnection::new();
    // With nothing queued, the stub never ends the turn and the send never returns.
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("On it".into()),
    )]);
    let (conversation_view, cx) = setup_full_size_conversation_and_send(connection, "Go", cx).await;
    assert!(
        cx.debug_bounds("zzed-subagent-strip").is_none(),
        "the stub agent can't be asked for its servers"
    );

    active_thread(&conversation_view, cx).update(cx, |view, cx| {
        let thread = view.thread.read(cx);
        let agent = thread.connection().agent_id();
        let project = thread.project().clone();
        let servers = McpServers::shared(
            agent,
            McpHelperKind::Claude,
            &project,
            PathBuf::from("/project"),
            cx,
        );
        view.zzed_mcp = Some(ThreadMcp::new(servers, &view.thread.clone(), cx));
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("zzed-subagent-strip").is_some(),
        "the strip shows without subagents or skills"
    );
}
