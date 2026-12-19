use super::*;
use context_server::listener::{McpServer, McpServerTool, ToolResponse, ZzedToolServerGlobal};
use context_server::types::ToolResponseContent;
use pretty_assertions::assert_eq;

/// Says who called it.
#[derive(Deserialize, JsonSchema)]
struct WhoCalledInput {
    greeting: String,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct WhoCalledTool;

impl McpServerTool for WhoCalledTool {
    type Input = WhoCalledInput;
    type Output = ();
    const NAME: &'static str = "who_called";

    async fn run(&self, input: Self::Input, _cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        Ok(ToolResponse {
            content: vec![ToolResponseContent::Text {
                text: format!(
                    "{} {}",
                    input.greeting,
                    input.zzed_caller.unwrap_or_default()
                ),
            }],
            structured_content: (),
        })
    }
}

#[gpui::test]
async fn test_zed_agent_gets_the_coordination_tools(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let ThreadTest {
        model,
        fake,
        thread,
        fs,
        ..
    } = setup(cx, TestModel::Fake).await;
    fs.insert_file(
        paths::settings_file(),
        json!({
            "agent": {
                "tool_permissions": { "default": "allow" },
                "profiles": {
                    "test": { "name": "Test", "enable_all_context_servers": true },
                    "without": { "name": "Without", "enable_all_context_servers": false },
                }
            }
        })
        .to_string()
        .into_bytes(),
    )
    .await;
    cx.run_until_parked();
    let mut server = McpServer::new(&cx.to_async()).await.expect("MCP server");
    server.add_tool(WhoCalledTool);
    cx.update(|cx| cx.set_global(ZzedToolServerGlobal(Rc::new(server))));

    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("test".into()), cx)
    });
    let _events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Hey"], cx)
            .expect("send")
    });
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().expect("completion");
    assert_eq!(tool_names_for_completion(&completion), vec!["who_called"]);
    let input = json!({ "greeting": "hello" });
    fake.send_last_event(
        &model,
        LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
            id: "tool_1".into(),
            name: "who_called".into(),
            raw_input: input.to_string(),
            input: language_model::LanguageModelToolUseInput::Json(input),
            is_input_complete: true,
            thought_signature: None,
        }),
    );
    fake.end_last(&model);
    cx.run_until_parked();

    let completion = fake.pending_completions().pop().expect("second completion");
    let caller = thread.read_with(cx, |thread, _| thread.id().to_string());
    let request = format!("{:?}", completion.messages);
    assert!(request.contains(&format!("hello {caller}")), "{request}");
    fake.end_last(&model);
    cx.run_until_parked();

    thread.update(cx, |thread, cx| {
        thread.set_profile(AgentProfileId("without".into()), cx)
    });
    let _events = thread.update(cx, |thread, cx| {
        thread
            .send(ClientUserMessageId::new(), ["Again"], cx)
            .expect("send")
    });
    cx.run_until_parked();
    let completion = fake.pending_completions().pop().expect("third completion");
    assert!(tool_names_for_completion(&completion).is_empty());
}
