//! Zzed: gives Zed's own agent the coordination tools that ACP agents get over MCP, so it
//! can message the other threads too. The profile treats them as an MCP server named `zzed`.

use std::rc::Rc;
use std::sync::Arc;

use agent_client_protocol::v2::schema as acp;
use anyhow::{Result, anyhow};
use collections::BTreeMap;
use context_server::ContextServerId;
use context_server::listener::{McpServer, ZzedToolServerGlobal};
use futures::FutureExt as _;
use gpui::{App, SharedString, Task};
use language_model::LanguageModelToolResultContent;

use super::context_server_registry::mcp_tool_id;
use crate::{AgentToolOutput, AnyAgentTool, ToolCallEventStream, ToolInput};

const SERVER_NAME: &str = "zzed";

struct CoordinationTool {
    session_id: acp::SessionId,
    tool: context_server::types::Tool,
}

pub(crate) fn zzed_coordination_tools(
    session_id: &acp::SessionId,
    cx: &App,
) -> (
    ContextServerId,
    BTreeMap<SharedString, Arc<dyn AnyAgentTool>>,
) {
    let tools = tool_server(cx)
        .map(|server| server.zzed_tools())
        .unwrap_or_default()
        .into_iter()
        .map(|tool| {
            let name = SharedString::from(tool.name.clone());
            let tool: Arc<dyn AnyAgentTool> = Arc::new(CoordinationTool {
                session_id: session_id.clone(),
                tool,
            });
            (name, tool)
        })
        .collect();
    (ContextServerId(SERVER_NAME.into()), tools)
}

fn tool_server(cx: &App) -> Option<Rc<McpServer>> {
    Some(cx.try_global::<ZzedToolServerGlobal>()?.0.clone())
}

impl AnyAgentTool for CoordinationTool {
    fn name(&self) -> SharedString {
        self.tool.name.clone().into()
    }

    fn description(&self) -> SharedString {
        self.tool.description.clone().unwrap_or_default().into()
    }

    fn kind(&self) -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(&self, _input: serde_json::Value, _cx: &mut App) -> SharedString {
        format!("Run Zzed tool `{}`", self.tool.name).into()
    }

    fn input_schema(&self) -> serde_json::Value {
        let mut schema = self.tool.input_schema.clone();
        language_model::tool_schema::normalize_tool_schema(&mut schema);
        schema
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<serde_json::Value>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<AgentToolOutput, AgentToolOutput>> {
        let Some(server) = tool_server(cx) else {
            return Task::ready(Err(anyhow!("Zzed's tools aren't running").into()));
        };
        let authorize = event_stream.authorize_third_party_tool(
            self.initial_title(serde_json::Value::Null, cx),
            mcp_tool_id(SERVER_NAME, &self.tool.name),
            self.tool.name.clone(),
            cx,
        );
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            authorize
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            let call =
                server.zzed_call_tool(&self.tool.name, input, &self.session_id.to_string(), cx);
            let response = futures::select! {
                response = call.fuse() => response?,
                _ = event_stream.cancelled_by_user().fuse() => {
                    return Err(anyhow!("Tool cancelled by user").into());
                }
            };
            let text = response
                .content
                .iter()
                .filter_map(|content| content.text())
                .collect::<Vec<_>>()
                .join("\n");
            event_stream.update_fields(|update| {
                update.content(vec![acp::ToolCallContent::from(acp::ContentBlock::Text(
                    acp::TextContent::new(text.clone()),
                ))])
            });
            Ok(AgentToolOutput {
                raw_output: serde_json::Value::String(text.clone()),
                llm_output: vec![LanguageModelToolResultContent::Text(text.into())],
            })
        })
    }

    fn replay(
        &self,
        _input: serde_json::Value,
        _output: serde_json::Value,
        _event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        Ok(())
    }
}
