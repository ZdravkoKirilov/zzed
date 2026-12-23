use super::*;

impl McpServer {
    /// The tools, for Zed's own agent, which calls them without a connection.
    pub fn zzed_tools(&self) -> Vec<Tool> {
        self.tools
            .borrow()
            .values()
            .filter(|registered| !registered.zzed_hidden)
            .map(|registered| registered.tool.clone())
            .collect()
    }

    /// Hides tools from chats that start from now on, or shows them again.
    /// Chats that already know them can still call them.
    pub fn zzed_set_hidden(&self, names: &[&'static str], hidden: bool) {
        let mut tools = self.tools.borrow_mut();
        for name in names {
            if let Some(registered) = tools.get_mut(name) {
                registered.zzed_hidden = hidden;
            }
        }
    }

    /// Calls a tool on behalf of the thread `caller`.
    pub fn zzed_call_tool(
        &self,
        name: &str,
        mut arguments: serde_json::Value,
        caller: &str,
        cx: &mut AsyncApp,
    ) -> Task<Result<ToolResponse<serde_json::Value>>> {
        if arguments.is_null() {
            arguments = json!({});
        }
        if let Some(arguments) = arguments.as_object_mut() {
            arguments.insert(ZZED_CALLER_ARGUMENT.into(), json!(caller));
        }
        match self.tools.borrow().get(name) {
            Some(registered) => (registered.handler)(Some(arguments), cx),
            None => Task::ready(Err(anyhow::anyhow!("Tool not found: {name}"))),
        }
    }
}

/// The server whose tools Zed's own agent gets.
pub struct ZzedToolServerGlobal(pub Rc<McpServer>);

impl gpui::Global for ZzedToolServerGlobal {}

/// The notification a bridge sends first to name the session it serves
/// (see `askpass::zzed_mcp_bridge`).
pub(super) const ZZED_CALLER_METHOD: &str = "zzed/caller";

/// The tool argument that carries the caller into a tool's input. Tools that
/// want it declare a field by this name; it isn't part of any schema.
pub const ZZED_CALLER_ARGUMENT: &str = "zzed_caller";

#[derive(Deserialize)]
pub(super) struct ZzedCallerParams {
    pub(super) caller: String,
}

pub(super) fn with_zzed_caller(
    params: Option<Box<RawValue>>,
    caller: &str,
) -> Option<Box<RawValue>> {
    let Some(mut value) = params
        .as_ref()
        .and_then(|params| serde_json::from_str::<serde_json::Value>(params.get()).ok())
    else {
        return params;
    };
    if let Some(arguments) = value
        .get_mut("arguments")
        .and_then(|arguments| arguments.as_object_mut())
    {
        arguments.insert(ZZED_CALLER_ARGUMENT.into(), json!(caller));
    } else if let Some(params) = value.as_object_mut() {
        params.insert("arguments".into(), json!({ ZZED_CALLER_ARGUMENT: caller }));
    }
    serde_json::value::to_raw_value(&value).ok().or(params)
}
