use super::*;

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
