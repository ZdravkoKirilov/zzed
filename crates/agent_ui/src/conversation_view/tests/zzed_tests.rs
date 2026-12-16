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
