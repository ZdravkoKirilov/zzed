use super::*;
use crate::conversation_view::thread_view::zzed_skills::SkillUsage;
use crate::zzed_mcp_status::Skill;

#[gpui::test]
async fn test_strip_counts_activated_skills(cx: &mut TestAppContext) {
    init_test(cx);
    let connection = StubAgentConnection::new();
    // With nothing queued, the stub never ends the turn and the send never returns.
    let answer = || {
        vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("On it".into()),
        )]
    };
    connection.set_next_prompt_updates(answer());
    let (conversation_view, cx) =
        setup_full_size_conversation_and_send(connection.clone(), "/review the diff", cx).await;
    let thread_view = active_thread(&conversation_view, cx);
    let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
    for message in ["/compact", "What does /wiki do?"] {
        connection.set_next_prompt_updates(answer());
        thread
            .update(cx, |thread, cx| thread.send_raw(message, cx))
            .await
            .expect("prompt should succeed");
    }
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("zzed-subagent-strip").is_none(),
        "without a list, a command can't be told from a skill"
    );

    let load = |id: &str, tool: &str, skill: &str, status, cx: &mut VisualTestContext| {
        thread
            .update(cx, |thread, cx| {
                thread.upsert_wire_tool_call(
                    acp_v2::ToolCallUpdate::new(id)
                        .title("Load skill")
                        .status(status)
                        .raw_input(serde_json::json!({ "skill": skill }))
                        .meta(acp_thread::meta_with_tool_name(tool)),
                    cx,
                )
            })
            .expect("tool call should apply");
    };
    use acp_v2::ToolCallStatus::{Completed, Failed};
    load("1", "Skill", "gitbutler", Completed, cx);
    load("2", "Skill", "anthropic-skills:docs", Completed, cx);
    load("3", "Skill", "missing", Failed, cx);
    load("4", "Read", "wiki", Completed, cx);
    load("5", "Skill", "but", Completed, cx);
    cx.run_until_parked();
    assert!(cx.debug_bounds("zzed-subagent-strip").is_some());

    let skill = |name: &'static str, aliases: &[&'static str]| Skill {
        name: name.into(),
        aliases: aliases.iter().map(|alias| (*alias).into()).collect(),
    };
    let known = [
        skill("but", &["gitbutler"]),
        skill("docs", &[]),
        skill("review", &[]),
        skill("wiki", &[]),
    ];
    thread.read_with(cx, |thread, _| {
        let usage = SkillUsage::new(thread, Some(&known));
        let names = usage
            .activated
            .iter()
            .map(|skill| skill.name.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(names, ["review", "but", "docs"]);
        assert_eq!(usage.unused, Some(vec!["wiki".into()]));
        assert_eq!(usage.label(), "3/4 skills");
        assert_eq!(
            usage.activated[1].entry_ix,
            thread.entries().len() - 1,
            "a skill leads to where it was activated last"
        );

        // A skill missing from the list, such as a new one, still counts.
        assert_eq!(
            SkillUsage::new(thread, Some(&known[1..])).label(),
            "4/5 skills"
        );
        assert_eq!(SkillUsage::new(thread, None).label(), "3 skills");
    });
}
