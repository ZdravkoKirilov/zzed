//! Zzed: coordination tools for every agent. An MCP server inside Zed lets any
//! ACP agent (Claude Code, Droid, Codex, ...) list and read the other threads,
//! message them, and start new chats, in this worktree or a fresh git
//! worktree, with the agent, model and reasoning effort of its choice.
//!
//! Zed Agent gets the tools directly; the others get them over MCP. Zed
//! listens on a Unix socket; each session gets a stdio server that
//! relays to it (`zed --zzed-mcp-bridge` here, `zzed-mcp-bridge` of the remote
//! server over SSH or WSL, through a socket that leads back to this machine). The
//! relay names its session first, so a call knows which thread made it.
//!
//! Agents can also steer the user's diff review: list the changed files and
//! show only some of them, in an order that explains a change. And they write
//! notes in the user's pattern journal (`zzed_pattern_journal`).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use acp_thread::{
    AcpThread, AgentThreadEntry, AssistantMessageChunk, MentionUri, ThreadStatus, zzed_live_thread,
};
use agent_client_protocol::v2::schema as acp;
use agent_servers::{ZzedSessionMcpServer, ZzedSessionMcpServerGlobal};
use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use context_server::ContextServerCommand;
use context_server::listener::{McpServer, McpServerTool, ToolResponse, ZzedToolServerGlobal};
use context_server::types::{
    Implementation, InitializeParams, InitializeResponse, ProtocolVersion, ServerCapabilities,
    ToolAnnotations, ToolResponseContent, ToolsCapabilities, requests::Initialize,
};
use gpui::{
    App, AppContext as _, AsyncApp, Entity, EntityId, SharedString, Task, TaskExt as _,
    WindowHandle,
};
use project::Project;
use project::context_server_store::ContextServerConfiguration;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::SettingsStore;
use util::ResultExt as _;
use util::process::Child;
use workspace::{MultiWorkspace, Workspace};

use super::{ZzedThreadTabRegistry, add_tab, installed_agents};
use crate::agent_panel::AgentPanel;
use crate::conversation_view::ThreadView;
use crate::thread_metadata_store::ThreadMetadataStore;
use crate::zzed_pattern_journal::pattern_journal_enabled;
use crate::zzed_thread_reference::{thread_reference_link, thread_transcript};
use crate::{Agent, AgentInitialContent, ConversationView};

#[path = "zzed_coordination/zzed_journal_tools.rs"]
mod zzed_journal_tools;
#[path = "zzed_coordination/zzed_review_tools.rs"]
mod zzed_review_tools;

const SERVER_NAME: &str = "zzed";
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const CHAT_START_TIMEOUT: Duration = Duration::from_secs(180);
const TURN_START_GRACE: Duration = Duration::from_secs(30);
const DEFAULT_WAIT: Duration = Duration::from_secs(300);
const MAX_WAIT: Duration = Duration::from_secs(1800);
const DEFAULT_READ_CHARACTERS: usize = 20_000;

pub(super) fn init(cx: &mut App) {
    cx.spawn(async move |cx| {
        let mut server = McpServer::new(cx).await?;
        let state = Rc::new(State::default());
        server.handle_request::<InitializeWithInstructions>(|_: InitializeParams, cx| {
            let instructions = zzed_journal_tools::instructions(cx);
            let response = InitializeResponse {
                protocol_version: ProtocolVersion("2025-06-18".into()),
                capabilities: ServerCapabilities {
                    experimental: None,
                    logging: None,
                    completions: None,
                    prompts: None,
                    resources: None,
                    tools: Some(ToolsCapabilities {
                        list_changed: Some(false),
                    }),
                },
                server_info: Implementation {
                    name: SERVER_NAME.into(),
                    title: Some("Zzed coordination".into()),
                    version: env!("CARGO_PKG_VERSION").into(),
                    description: None,
                },
                meta: None,
            };
            Task::ready(Ok(ResponseWithInstructions {
                response,
                instructions,
            }))
        });
        server.add_tool(ListAgentsTool(state.clone()));
        server.add_tool(ListThreadsTool(state.clone()));
        server.add_tool(ReadThreadTool(state.clone()));
        server.add_tool(SendMessageTool(state.clone()));
        server.add_tool(WaitForThreadTool);
        server.add_tool(OpenChatTool(state.clone()));
        server.add_tool(ConfigureChatTool);
        server.add_tool(zzed_review_tools::ListReviewFilesTool(state.clone()));
        server.add_tool(zzed_review_tools::ShowReviewFilesTool(state.clone()));
        server.add_tool(zzed_review_tools::SetReviewChaptersTool(state.clone()));
        server.add_tool(zzed_review_tools::ShowReviewChapterTool(state.clone()));
        server.add_tool(zzed_review_tools::ShowReviewCodeTool(state.clone()));
        server.add_tool(zzed_journal_tools::JournalTopicsTool(state.clone()));
        server.add_tool(zzed_journal_tools::JournalNoteTool(state.clone()));
        server.add_tool(zzed_journal_tools::JournalEntriesTool(state.clone()));
        server.add_tool(zzed_journal_tools::JournalEditTool(state.clone()));
        server.add_tool(zzed_journal_tools::JournalRemoveTool(state.clone()));
        let server = Rc::new(server);
        let socket_path = server.socket_path().to_path_buf();
        let host = SessionServer { socket_path, state };
        cx.update(|cx| {
            cx.set_global(ZzedSessionMcpServerGlobal(Rc::new(host)));
            zzed_journal_tools::follow_setting(server.clone(), cx);
            cx.set_global(ZzedToolServerGlobal(server));
        });
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// `initialize`, answered with the `instructions` upstream's type leaves out.
struct InitializeWithInstructions;

impl context_server::types::Request for InitializeWithInstructions {
    type Params = InitializeParams;
    type Response = ResponseWithInstructions;
    const METHOD: &'static str = Initialize::METHOD;
}

#[derive(Serialize, Deserialize)]
struct ResponseWithInstructions {
    #[serde(flatten)]
    response: InitializeResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
}

#[derive(Default)]
struct State {
    /// Sessions created before their id was known, by the caller they got.
    callers: RefCell<HashMap<String, String>>,
    /// Chats started with `open_chat`, by session, with the session that
    /// started them.
    parents: RefCell<HashMap<String, String>>,
    /// Forwards of the socket to remote hosts, by remote client.
    remote_forwards: RefCell<HashMap<EntityId, RemoteForward>>,
}

impl State {
    fn caller_session(&self, caller: Option<&str>) -> Option<acp::SessionId> {
        let caller = caller?;
        let session = self
            .callers
            .borrow()
            .get(caller)
            .cloned()
            .unwrap_or_else(|| caller.to_string());
        Some(acp::SessionId::new(session))
    }
}

struct RemoteForward {
    remote_socket: String,
    binary: String,
    process: Child,
    _stdio_forward: Option<Task<()>>,
}

impl Drop for RemoteForward {
    fn drop(&mut self) {
        self.process.kill().log_err();
    }
}

struct SessionServer {
    socket_path: PathBuf,
    state: Rc<State>,
}

impl ZzedSessionMcpServer for SessionServer {
    fn configuration(
        &self,
        project: &Entity<Project>,
        caller: &str,
        cx: &App,
    ) -> Option<(String, Arc<ContextServerConfiguration>)> {
        let project_state = project.read(cx);
        if project_state.is_via_collab() {
            return None;
        }
        let (path, args, remote) = match project_state.remote_client() {
            None => {
                let executable = std::env::current_exe().log_err()?;
                let args = vec![
                    "--zzed-mcp-bridge".to_string(),
                    self.socket_path.display().to_string(),
                    "--zzed-mcp-caller".to_string(),
                    caller.to_string(),
                ];
                (executable, args, false)
            }
            Some(remote_client) => {
                let (binary, remote_socket) = self
                    .remote_forward(remote_client.entity_id(), &remote_client.read(cx), cx)
                    .log_err()?;
                let args = vec![
                    "zzed-mcp-bridge".to_string(),
                    remote_socket,
                    caller.to_string(),
                ];
                (PathBuf::from(binary), args, true)
            }
        };
        let configuration = ContextServerConfiguration::Custom {
            command: ContextServerCommand {
                path,
                args,
                env: (!pattern_journal_enabled(cx)).then(|| {
                    HashMap::from_iter([(askpass::PATTERN_JOURNAL_OFF_ENV.into(), "1".into())])
                }),
                timeout: None,
            },
            remote,
            launcher: None,
        };
        Some((SERVER_NAME.to_string(), Arc::new(configuration)))
    }

    fn bind_caller(&self, caller: &str, session_id: &str, _cx: &App) {
        self.state
            .callers
            .borrow_mut()
            .insert(caller.to_string(), session_id.to_string());
    }
}

impl SessionServer {
    /// The remote server binary and the remote end of this machine's socket,
    /// starting the forward when there's none running.
    fn remote_forward(
        &self,
        remote_client_id: EntityId,
        remote_client: &remote::RemoteClient,
        cx: &App,
    ) -> Result<(String, String)> {
        let mut forwards = self.state.remote_forwards.borrow_mut();
        if let Some(forward) = forwards.get_mut(&remote_client_id)
            && forward.process.try_status().ok().flatten().is_none()
        {
            return Ok((forward.binary.clone(), forward.remote_socket.clone()));
        }
        // A restarted forward keeps the socket path, so sessions started
        // before it went down reach Zed again.
        let remote_socket = forwards
            .get(&remote_client_id)
            .map(|forward| forward.remote_socket.clone())
            .unwrap_or_else(|| format!("/tmp/zzed-mcp-{}.sock", uuid::Uuid::new_v4().simple()));
        let remote::ZzedMcpForward {
            command: template,
            over_stdio,
            binary,
        } = remote_client.zzed_mcp_forward(&self.socket_path, &remote_socket)?;
        let mut command = util::command::new_std_command(&template.program);
        command.args(&template.args).envs(&template.env);
        let stdio = || {
            if over_stdio {
                Stdio::piped()
            } else {
                Stdio::null()
            }
        };
        let mut process = Child::spawn(command, stdio(), stdio(), Stdio::null())
            .context("starting the forward for Zed's coordination tools")?;
        let stdio_forward =
            process
                .stdout
                .take()
                .zip(process.stdin.take())
                .map(|(relay_output, relay_input)| {
                    let socket_path = self.socket_path.clone();
                    cx.background_spawn(async move {
                        context_server::zzed_stdio_forward::forward(
                            relay_output,
                            relay_input,
                            &socket_path,
                        )
                        .await
                        .log_err();
                    })
                });
        forwards.insert(
            remote_client_id,
            RemoteForward {
                remote_socket: remote_socket.clone(),
                binary: binary.clone(),
                process,
                _stdio_forward: stdio_forward,
            },
        );
        Ok((binary, remote_socket))
    }
}

/// An open thread: in a workspace's agent panel or one of its tabs.
#[derive(Clone)]
struct OpenThread {
    workspace: Entity<Workspace>,
    conversation_view: Entity<ConversationView>,
    thread_view: Entity<ThreadView>,
    thread: Entity<AcpThread>,
    in_tab: bool,
}

impl OpenThread {
    fn session_id(&self, cx: &App) -> acp::SessionId {
        self.thread.read(cx).session_id().clone()
    }

    fn title(&self, cx: &App) -> SharedString {
        let conversation_view = self.conversation_view.read(cx);
        ThreadMetadataStore::try_global(cx)
            .and_then(|store| {
                store
                    .read(cx)
                    .entry(conversation_view.thread_id)?
                    .title_override
                    .clone()
            })
            .unwrap_or_else(|| conversation_view.title(cx))
    }

    fn status(&self, cx: &App) -> &'static str {
        if self
            .conversation_view
            .read(cx)
            .root_thread_is_waiting_for_input(cx)
        {
            return "waiting_for_user";
        }
        match self.thread.read(cx).status() {
            ThreadStatus::Generating => "working",
            ThreadStatus::Idle => "idle",
            ThreadStatus::Unconfirmed => "unknown",
        }
    }

    fn worktree(&self, cx: &App) -> Option<String> {
        self.workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path().display().to_string())
    }
}

fn open_threads(cx: &App) -> Vec<OpenThread> {
    let mut threads: Vec<OpenThread> = Vec::new();
    let tabs = cx
        .try_global::<ZzedThreadTabRegistry>()
        .map(|registry| {
            registry
                .tabs
                .values()
                .filter_map(|registered| {
                    let tab = registered.tab.upgrade()?;
                    Some(tab.read(cx).conversation_view.entity_id())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for workspace in crate::thread_worktree_archive::all_open_workspaces(cx) {
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            continue;
        };
        let mut conversation_views = panel.read(cx).conversation_views();
        if let Some(registry) = cx.try_global::<ZzedThreadTabRegistry>() {
            let weak_workspace = workspace.downgrade();
            for registered in registry.tabs.values() {
                if registered.workspace == weak_workspace
                    && let Some(tab) = registered.tab.upgrade()
                {
                    conversation_views.push(tab.read(cx).conversation_view.clone());
                }
            }
        }
        for conversation_view in conversation_views {
            if threads
                .iter()
                .any(|thread| thread.conversation_view == conversation_view)
            {
                continue;
            }
            let Some(thread_view) = conversation_view.read(cx).root_thread_view() else {
                continue;
            };
            let thread = thread_view.read(cx).thread.clone();
            threads.push(OpenThread {
                in_tab: tabs.contains(&conversation_view.entity_id()),
                workspace: workspace.clone(),
                conversation_view,
                thread_view,
                thread,
            });
        }
    }
    threads
}

fn find_open_thread(session_id: &acp::SessionId, cx: &App) -> Option<OpenThread> {
    open_threads(cx)
        .into_iter()
        .find(|thread| thread.session_id(cx) == *session_id)
}

fn require_open_thread(thread_id: &str, cx: &App) -> Result<OpenThread> {
    find_open_thread(&acp::SessionId::new(thread_id.to_string()), cx).with_context(|| {
        format!(
            "No open thread has id {thread_id:?}. Call `list_threads` for the ids of open threads."
        )
    })
}

fn window_for_workspace(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> Option<WindowHandle<MultiWorkspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .find(|window| {
            window.read(cx).is_ok_and(|multi_workspace| {
                multi_workspace
                    .workspaces()
                    .any(|candidate| candidate == workspace)
            })
        })
}

/// The workspace new chats go to: the caller's, else the first one open.
fn caller_workspace(caller: Option<&acp::SessionId>, cx: &App) -> Result<Entity<Workspace>> {
    if let Some(thread) = caller.and_then(|caller| find_open_thread(caller, cx)) {
        return Ok(thread.workspace);
    }
    crate::thread_worktree_archive::all_open_workspaces(cx)
        .into_iter()
        .find(|workspace| workspace.read(cx).panel::<AgentPanel>(cx).is_some())
        .context("No Zed workspace with an agent panel is open")
}

fn workspace_at(path: &str, cx: &App) -> Result<Entity<Workspace>> {
    let path = Path::new(path.trim_end_matches('/'));
    crate::thread_worktree_archive::all_open_workspaces(cx)
        .into_iter()
        .find(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .any(|worktree| worktree.read(cx).abs_path().as_ref() == path)
        })
        .with_context(|| format!("No open workspace has the worktree {path:?}"))
}

fn text_response(text: String) -> ToolResponse<()> {
    ToolResponse {
        content: vec![ToolResponseContent::Text { text }],
        structured_content: (),
    }
}

fn json_response(value: &impl Serialize) -> Result<ToolResponse<()>> {
    Ok(text_response(serde_json::to_string_pretty(value)?))
}

fn annotations(read_only: bool) -> ToolAnnotations {
    ToolAnnotations {
        title: None,
        read_only_hint: Some(read_only),
        destructive_hint: Some(false),
        idempotent_hint: Some(read_only),
        open_world_hint: Some(false),
    }
}

fn resolve_agent(name: &str, project: &Entity<Project>, cx: &App) -> Result<Agent> {
    let agents = installed_agents(project, cx);
    let wanted = name.trim().to_lowercase();
    let exact = agents.iter().find(|(agent, display_name, _)| {
        agent.id().0.to_lowercase() == wanted || display_name.to_lowercase() == wanted
    });
    if let Some((agent, _, _)) = exact {
        return Ok(agent.clone());
    }
    let partial = agents
        .iter()
        .filter(|(agent, display_name, _)| {
            agent.id().0.to_lowercase().contains(&wanted)
                || display_name.to_lowercase().contains(&wanted)
        })
        .collect::<Vec<_>>();
    match partial.as_slice() {
        [(agent, _, _)] => Ok(agent.clone()),
        _ => bail!(
            "No single installed agent matches {name:?}. Installed agents: {}",
            agents
                .iter()
                .map(|(agent, display_name, _)| format!("{} ({display_name})", agent.id().0))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum OptionKind {
    Model,
    Effort,
}

impl OptionKind {
    fn label(self) -> &'static str {
        match self {
            OptionKind::Model => "model",
            OptionKind::Effort => "reasoning effort",
        }
    }

    fn matches(self, option: &acp::SessionConfigOption) -> bool {
        let id = option.config_id.to_string().to_lowercase();
        let name = option.name.to_lowercase();
        match self {
            OptionKind::Model => {
                matches!(
                    option.category,
                    Some(acp::SessionConfigOptionCategory::Model)
                ) || id == "model"
            }
            OptionKind::Effort => {
                matches!(
                    option.category,
                    Some(acp::SessionConfigOptionCategory::ThoughtLevel)
                ) || ["effort", "reasoning", "thinking", "thought"]
                    .iter()
                    .any(|word| id.contains(word) || name.contains(word))
            }
        }
    }
}

#[derive(Serialize)]
struct ChoiceList {
    current: String,
    choices: Vec<String>,
}

fn select_choices(option: &acp::SessionConfigOption) -> Option<(String, Vec<(String, String)>)> {
    let acp::SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let choices = match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(options) => options
            .iter()
            .map(|choice| (choice.value.to_string(), choice.name.clone()))
            .collect(),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .map(|choice| (choice.value.to_string(), choice.name.clone()))
            .collect(),
        _ => Vec::new(),
    };
    Some((select.current_value.to_string(), choices))
}

fn describe_choices(choices: &[(String, String)]) -> Vec<String> {
    choices
        .iter()
        .map(|(value, name)| {
            if value == name {
                value.clone()
            } else {
                format!("{value} ({name})")
            }
        })
        .collect()
}

fn pick_choice<'a>(wanted: &str, choices: &'a [(String, String)]) -> Option<&'a str> {
    let wanted = wanted.trim().to_lowercase();
    if let Some((value, _)) = choices
        .iter()
        .find(|(value, name)| value.to_lowercase() == wanted || name.to_lowercase() == wanted)
    {
        return Some(value);
    }
    let partial = choices
        .iter()
        .filter(|(value, name)| {
            value.to_lowercase().contains(&wanted) || name.to_lowercase().contains(&wanted)
        })
        .collect::<Vec<_>>();
    match partial.as_slice() {
        [(value, _)] => Some(value),
        _ => None,
    }
}

/// The thread's model and effort choices, where its agent reports them.
fn thread_choices(thread: &Entity<AcpThread>, cx: &App) -> HashMap<&'static str, ChoiceList> {
    let mut lists = HashMap::default();
    let thread_state = thread.read(cx);
    let Some(config_options) = thread_state
        .connection()
        .session_config_options(thread_state.session_id(), cx)
    else {
        return lists;
    };
    let options = config_options.config_options();
    for kind in [OptionKind::Model, OptionKind::Effort] {
        if let Some((current, choices)) = options
            .iter()
            .find(|option| kind.matches(option))
            .and_then(select_choices)
        {
            lists.insert(
                kind.label(),
                ChoiceList {
                    current,
                    choices: describe_choices(&choices),
                },
            );
        }
    }
    lists
}

/// Sets the thread's model or effort. Agents without a config option for the
/// model may still offer a model selector (Zed Agent does).
async fn apply_choice(
    thread: &Entity<AcpThread>,
    kind: OptionKind,
    wanted: &str,
    cx: &mut AsyncApp,
) -> Result<String> {
    let (connection, session_id) = cx.update(|cx| {
        let thread = thread.read(cx);
        (thread.connection().clone(), thread.session_id().clone())
    });
    let config_options = cx.update(|cx| connection.session_config_options(&session_id, cx));
    let option = config_options.as_ref().and_then(|config_options| {
        config_options
            .config_options()
            .into_iter()
            .find(|option| kind.matches(option))
    });
    if let (Some(config_options), Some(option)) = (config_options.as_ref(), option.as_ref())
        && let Some((_, choices)) = select_choices(option)
    {
        let Some(value) = pick_choice(wanted, &choices) else {
            bail!(
                "{wanted:?} isn't a {} this agent offers. Choices: {}",
                kind.label(),
                describe_choices(&choices).join(", ")
            );
        };
        let value = value.to_string();
        cx.update(|cx| {
            config_options.set_config_option(
                option.config_id.clone(),
                acp::SessionConfigOptionValue::Id {
                    value: acp::SessionConfigValueId::new(value.clone()),
                },
                cx,
            )
        })
        .await?;
        return Ok(value);
    }
    if kind == OptionKind::Model
        && let Some(selector) = connection.model_selector(&session_id)
    {
        let models = cx.update(|cx| selector.list_models(cx)).await?;
        let models = match models {
            acp_thread::AgentModelList::Flat(models) => models,
            acp_thread::AgentModelList::Grouped(groups) => groups.into_values().flatten().collect(),
        };
        let choices = models
            .iter()
            .map(|model| (model.id.to_string(), model.name.to_string()))
            .collect::<Vec<_>>();
        let Some(value) = pick_choice(wanted, &choices) else {
            bail!(
                "{wanted:?} isn't a model this agent offers. Choices: {}",
                describe_choices(&choices).join(", ")
            );
        };
        let value = value.to_string();
        cx.update(|cx| selector.select_model(acp_thread::AgentModelId::new(value.clone()), cx))
            .await?;
        return Ok(value);
    }
    bail!("This agent doesn't let Zed choose its {}", kind.label())
}

async fn apply_choices(
    thread: &Entity<AcpThread>,
    model: Option<&str>,
    effort: Option<&str>,
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    let mut applied = Vec::new();
    if let Some(model) = model {
        let value = apply_choice(thread, OptionKind::Model, model, cx).await?;
        applied.push(format!("model: {value}"));
    }
    if let Some(effort) = effort {
        let value = apply_choice(thread, OptionKind::Effort, effort, cx).await?;
        applied.push(format!("reasoning effort: {value}"));
    }
    Ok(applied)
}

/// The agent's reply to the latest user message.
fn last_reply(thread: &AcpThread, cx: &App) -> String {
    let mut parts = Vec::new();
    for entry in thread.entries().iter().rev() {
        match entry {
            AgentThreadEntry::UserMessage(_) => break,
            AgentThreadEntry::AssistantMessage(message) if !message.is_subagent_output => {
                let text = message
                    .chunks
                    .iter()
                    .filter_map(|chunk| match chunk {
                        AssistantMessageChunk::Message { block, .. } => Some(block.to_markdown(cx)),
                        AssistantMessageChunk::Thought { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                parts.push(text);
            }
            _ => {}
        }
    }
    parts.reverse();
    parts.join("\n\n").trim().to_string()
}

fn truncate_start(text: String, max_characters: usize) -> String {
    let count = text.chars().count();
    if count <= max_characters {
        return text;
    }
    let skipped = count - max_characters;
    let kept: String = text.chars().skip(skipped).collect();
    format!("[… {skipped} earlier characters omitted]\n\n{kept}")
}

async fn wait_until<T>(
    timeout: Duration,
    cx: &mut AsyncApp,
    mut check: impl FnMut(&mut App) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = cx.update(|cx| check(cx)) {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Lists the agents installed in Zed (Zed Agent and every ACP agent, such as Claude Code, Droid or Codex) that `open_chat` can start, with the models and reasoning efforts each offers where Zed has seen them in an open chat.
#[derive(Deserialize, JsonSchema)]
struct ListAgentsInput {
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct ListAgentsTool(Rc<State>);

#[derive(Serialize)]
struct AgentEntry {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    choices: HashMap<&'static str, ChoiceList>,
}

impl McpServerTool for ListAgentsTool {
    type Input = ListAgentsInput;
    type Output = ();
    const NAME: &'static str = "list_agents";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let agents = cx.update(|cx| -> Result<Vec<AgentEntry>> {
            let workspace = caller_workspace(caller.as_ref(), cx)?;
            let project = workspace.read(cx).project().clone();
            let threads = open_threads(cx);
            Ok(installed_agents(&project, cx)
                .into_iter()
                .map(|(agent, name, _)| {
                    let choices = threads
                        .iter()
                        .filter(|thread| thread.conversation_view.read(cx).agent_key() == &agent)
                        .map(|thread| thread_choices(&thread.thread, cx))
                        .find(|choices| !choices.is_empty())
                        .unwrap_or_default();
                    AgentEntry {
                        id: agent.id().0.to_string(),
                        name: name.to_string(),
                        choices,
                    }
                })
                .collect())
        })?;
        let mut text = serde_json::to_string_pretty(&agents)?;
        text.push_str(
            "\n\nAgents without `choices` haven't been seen in an open chat yet. Pass a model \
             or effort to `open_chat` anyway: a value it doesn't offer is refused with the \
             agent's actual choices, and the chat waits for `configure_chat`.",
        );
        Ok(text_response(text))
    }
}

/// Lists the agent threads open in Zed, in every workspace and git worktree: their ids, titles, agents, worktrees and whether each is working, idle or waiting for the user. Your own thread has `is_you: true`.
#[derive(Deserialize, JsonSchema)]
struct ListThreadsInput {
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct ListThreadsTool(Rc<State>);

#[derive(Serialize)]
struct ThreadEntry {
    thread_id: String,
    title: String,
    agent: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<String>,
    shown_in: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_you: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_by: Option<String>,
}

impl McpServerTool for ListThreadsTool {
    type Input = ListThreadsInput;
    type Output = ();
    const NAME: &'static str = "list_threads";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let parents = self.0.parents.borrow().clone();
        let entries = cx.update(|cx| {
            open_threads(cx)
                .into_iter()
                .filter(|thread| !thread.thread.read(cx).is_draft_thread())
                .map(|thread| {
                    let session_id = thread.session_id(cx);
                    ThreadEntry {
                        thread_id: session_id.to_string(),
                        title: thread.title(cx).to_string(),
                        agent: thread
                            .conversation_view
                            .read(cx)
                            .agent_key()
                            .id()
                            .0
                            .to_string(),
                        status: thread.status(cx),
                        worktree: thread.worktree(cx),
                        shown_in: if thread.in_tab { "tab" } else { "agent panel" },
                        is_you: caller.as_ref() == Some(&session_id),
                        started_by: parents.get(&session_id.to_string()).cloned(),
                    }
                })
                .collect::<Vec<_>>()
        });
        json_response(&entries)
    }
}

/// Reads another agent thread: its status and its conversation (user messages and agent replies, without tool output), newest last. Works for open threads and for threads in this project's history.
#[derive(Deserialize, JsonSchema)]
struct ReadThreadInput {
    /// The thread's id, from `list_threads`.
    thread_id: String,
    /// At most this many characters of the conversation, keeping the end. Defaults to 20000.
    #[serde(default)]
    max_characters: Option<usize>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct ReadThreadTool(Rc<State>);

impl McpServerTool for ReadThreadTool {
    type Input = ReadThreadInput;
    type Output = ();
    const NAME: &'static str = "read_thread";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let session_id = acp::SessionId::new(input.thread_id.clone());
        let (status, transcript) = cx.update(|cx| -> Result<_> {
            let open = find_open_thread(&session_id, cx);
            let status = open
                .as_ref()
                .map(|thread| thread.status(cx))
                .unwrap_or("not open");
            let project = match &open {
                Some(thread) => thread.workspace.read(cx).project().downgrade(),
                None => caller_workspace(caller.as_ref(), cx)?
                    .read(cx)
                    .project()
                    .downgrade(),
            };
            let transcript = thread_transcript(&session_id, &project, cx)
                .with_context(|| format!("No thread has id {:?}", input.thread_id))?;
            Ok((status, transcript))
        })?;
        let transcript = truncate_start(
            transcript.await,
            input.max_characters.unwrap_or(DEFAULT_READ_CHARACTERS),
        );
        Ok(text_response(format!("Status: {status}\n\n{transcript}")))
    }
}

/// Sends a message to another agent thread, as if typed into it. If that thread is working, the message is queued and goes out when it finishes. The message says which thread sent it, so the other agent can answer with `send_message` too. Use `wait_for_thread` to wait for its reply.
#[derive(Deserialize, JsonSchema)]
struct SendMessageInput {
    /// The thread's id, from `list_threads`.
    thread_id: String,
    /// The message, in Markdown.
    message: String,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct SendMessageTool(Rc<State>);

impl McpServerTool for SendMessageTool {
    type Input = SendMessageInput;
    type Output = ();
    const NAME: &'static str = "send_message";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let queued = cx.update(|cx| -> Result<bool> {
            let target = require_open_thread(&input.thread_id, cx)?;
            if caller.as_ref() == Some(&target.session_id(cx)) {
                bail!("That's your own thread");
            }
            let sender = caller
                .as_ref()
                .and_then(|caller| find_open_thread(caller, cx))
                .map(|sender| {
                    format!(
                        "Message from thread \"{}\" (thread_id {}). Reply with the zzed \
                         `send_message` tool if it needs an answer.\n\n",
                        sender.title(cx),
                        sender.session_id(cx)
                    )
                })
                .unwrap_or_else(|| "Message from another agent thread.\n\n".to_string());
            let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(format!(
                "{sender}{}",
                input.message
            )))];
            let window = window_for_workspace(&target.workspace, cx)
                .context("The thread's window is closed")?;
            window.update(cx, |_, window, cx| {
                target.thread_view.update(cx, |thread_view, cx| {
                    let is_idle = thread_view.thread.read(cx).status() == ThreadStatus::Idle;
                    if is_idle && thread_view.message_queue.is_empty() {
                        thread_view.send_content(
                            Task::ready(Ok(Some((blocks, Vec::new())))),
                            false,
                            window,
                            cx,
                        );
                        false
                    } else {
                        thread_view.add_to_queue(blocks, Vec::new(), window, cx);
                        true
                    }
                })
            })
        })?;
        Ok(text_response(if queued {
            "Queued: the thread is busy and gets the message when it finishes.".to_string()
        } else {
            "Sent.".to_string()
        }))
    }
}

/// Waits until another agent thread stops working (or needs the user, for example to approve a tool), then returns its status and its latest reply. Use it after `send_message` or `open_chat` to coordinate with that thread.
#[derive(Deserialize, JsonSchema)]
struct WaitForThreadInput {
    /// The thread's id, from `list_threads` or `open_chat`.
    thread_id: String,
    /// How long to wait at most, in seconds. Defaults to 300, at most 1800.
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Clone)]
struct WaitForThreadTool;

impl McpServerTool for WaitForThreadTool {
    type Input = WaitForThreadInput;
    type Output = ();
    const NAME: &'static str = "wait_for_thread";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let timeout = input
            .timeout_seconds
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_WAIT)
            .min(MAX_WAIT);
        let target = cx.update(|cx| require_open_thread(&input.thread_id, cx))?;
        let started = Instant::now();
        let settled = wait_until(timeout, cx, |cx| {
            let has_queue = !target.thread_view.read(cx).message_queue.is_empty();
            // A message sent just before this call may not have started its
            // turn yet; one that never does (the agent failed) stops counting
            // after a while.
            let awaits_turn = matches!(
                target.thread.read(cx).entries().last(),
                None | Some(AgentThreadEntry::UserMessage(_))
            ) && started.elapsed() < TURN_START_GRACE;
            match target.status(cx) {
                "working" => None,
                "idle" if has_queue || awaits_turn => None,
                status => Some(status),
            }
        })
        .await;
        let (status, reply) = cx.update(|cx| {
            (
                settled.unwrap_or("still working (timed out)"),
                last_reply(target.thread.read(cx), cx),
            )
        });
        Ok(text_response(format!(
            "Status: {status}\n\nLatest reply:\n\n{}",
            if reply.is_empty() {
                "(none yet)"
            } else {
                &reply
            }
        )))
    }
}

/// Starts a new agent chat with a brief and opens it as a tab, then returns its thread_id so you can keep coordinating with `send_message`, `wait_for_thread` and `read_thread`. To hand off a task to a fresh git worktree, set `new_worktree`; the chat then works in that worktree. The new chat is told which thread started it.
#[derive(Deserialize, JsonSchema)]
struct OpenChatInput {
    /// The instructions for the new chat, in Markdown. It sees nothing else of this conversation, so include everything it needs.
    brief: String,
    /// The agent: an id or name from `list_agents`, such as "claude", "droid" or "codex". Defaults to the agent the user last picked.
    #[serde(default)]
    agent: Option<String>,
    /// The model, by id or name, from the agent's choices. Defaults to the agent's default.
    #[serde(default)]
    model: Option<String>,
    /// The reasoning effort, such as "low", "medium" or "high", from the agent's choices. Defaults to the agent's default.
    #[serde(default)]
    effort: Option<String>,
    /// Files to attach (absolute paths, or paths relative to the chat's worktree) and thread ids whose conversation to attach.
    #[serde(default)]
    attachments: Vec<String>,
    /// Creates a new git worktree (detached, from the current HEAD or `base_ref`) and starts the chat there.
    #[serde(default)]
    new_worktree: bool,
    /// The new worktree's name. Zed picks one when omitted.
    #[serde(default)]
    worktree_name: Option<String>,
    /// A branch to base the new worktree on, instead of the current HEAD.
    #[serde(default)]
    base_ref: Option<String>,
    /// Starts the chat in another open workspace: its worktree path, as `list_threads` shows it. Defaults to your own workspace.
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
struct OpenChatTool(Rc<State>);

#[derive(Serialize)]
struct OpenedChat {
    thread_id: String,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    applied: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

impl McpServerTool for OpenChatTool {
    type Input = OpenChatInput;
    type Output = ();
    const NAME: &'static str = "open_chat";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let source_workspace = cx.update(|cx| match &input.workspace {
            Some(path) => workspace_at(path, cx),
            None => caller_workspace(caller.as_ref(), cx),
        })?;
        let window = cx
            .update(|cx| window_for_workspace(&source_workspace, cx))
            .context("The workspace's window is closed")?;
        let mut warnings = Vec::new();

        let workspace = if input.new_worktree {
            let action = zed_actions::CreateWorktree {
                worktree_name: input.worktree_name.clone(),
                branch_target: match &input.base_ref {
                    Some(name) => {
                        zed_actions::NewWorktreeBranchTarget::ExistingBranch { name: name.clone() }
                    }
                    None => zed_actions::NewWorktreeBranchTarget::CurrentBranch,
                },
            };
            let creation = window.update(cx, |_, window, cx| {
                source_workspace.update(cx, |workspace, cx| {
                    git_ui_core::worktree_service::create_worktree_workspace(
                        workspace, &action, window, None, cx,
                    )
                })
            })?;
            let created = creation.await.context("creating the git worktree")?;
            if created.consolidated_worktrees {
                warnings.push(
                    "The project has several worktrees of one repository; they were \
                     consolidated into one new worktree."
                        .to_string(),
                );
            }
            created.workspace
        } else {
            source_workspace
        };
        let window = cx
            .update(|cx| window_for_workspace(&workspace, cx))
            .context("The new chat's window is closed")?;

        let (agent, blocks) = cx.update(|cx| -> Result<_> {
            let project = workspace.read(cx).project().clone();
            let agent = input
                .agent
                .as_deref()
                .map(|name| resolve_agent(name, &project, cx))
                .transpose()?;
            let parent = caller
                .as_ref()
                .and_then(|caller| find_open_thread(caller, cx));
            let mut brief = input.brief.trim().to_string();
            if let Some(parent) = &parent {
                brief.push_str(&format!(
                    "\n\n---\nThis chat was started by thread \"{}\" (thread_id {}). Report \
                     back or ask it questions with the zzed `send_message` tool.",
                    parent.title(cx),
                    parent.session_id(cx)
                ));
            }
            let mut blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(brief))];
            blocks.extend(attachment_blocks(
                &input.attachments,
                &project,
                &mut warnings,
                cx,
            ));
            Ok((agent, blocks))
        })?;

        let conversation_view = window.update(cx, |_, window, cx| {
            let panel = workspace
                .read(cx)
                .panel::<AgentPanel>(cx)
                .context("The workspace has no agent panel")?;
            let conversation_view = panel
                .update(cx, |panel, cx| {
                    panel.zzed_new_conversation_view_with_content(
                        agent,
                        Some(AgentInitialContent::ContentBlock {
                            blocks,
                            auto_submit: false,
                        }),
                        window,
                        cx,
                    )
                })
                .context("The agent panel has no project open")?;
            workspace.update(cx, |workspace, cx| {
                add_tab(workspace, conversation_view.clone(), window, cx)
            });
            anyhow::Ok(conversation_view)
        })??;

        let thread_view = wait_until(CHAT_START_TIMEOUT, cx, |cx| {
            let thread_view = conversation_view.read(cx).root_thread_view()?;
            let ready = !thread_view.read(cx).message_editor.read(cx).is_empty(cx);
            ready.then_some(thread_view)
        })
        .await
        .context(
            "The new chat's agent didn't start in time; it may need the user to sign in. \
             The chat is open with the brief unsent.",
        )?;
        let (thread, session_id, agent_id, worktree) = cx.update(|cx| {
            let thread = thread_view.read(cx).thread.clone();
            let session_id = thread.read(cx).session_id().to_string();
            let agent_id = conversation_view.read(cx).agent_key().id().0.to_string();
            let worktree = workspace
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).abs_path().display().to_string());
            (thread, session_id, agent_id, worktree)
        });
        if let Some(caller) = &caller {
            self.0
                .parents
                .borrow_mut()
                .insert(session_id.clone(), caller.to_string());
        }

        let applied =
            match apply_choices(&thread, input.model.as_deref(), input.effort.as_deref(), cx).await
            {
                Ok(applied) => applied,
                Err(error) => {
                    return Err(anyhow!(
                        "Chat {session_id} is open with the brief unsent: {error:#}. Call \
                     `configure_chat` with thread_id {session_id} and `send_draft: true` to \
                     pick valid values and start it."
                    ));
                }
            };
        window.update(cx, |_, window, cx| {
            thread_view.update(cx, |thread_view, cx| thread_view.send(window, cx))
        })?;
        json_response(&OpenedChat {
            thread_id: session_id,
            agent: agent_id,
            worktree,
            applied,
            warnings,
        })
    }
}

fn attachment_blocks(
    attachments: &[String],
    project: &Entity<Project>,
    warnings: &mut Vec<String>,
    cx: &mut App,
) -> Vec<acp::ContentBlock> {
    let mut blocks = Vec::new();
    let path_style = project.read(cx).path_style(cx);
    let root = project
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path());
    for attachment in attachments {
        let attachment = attachment.trim();
        let session_id = acp::SessionId::new(attachment.to_string());
        if let Some(thread) = zzed_live_thread(&session_id, cx) {
            let title = thread
                .read(cx)
                .title()
                .unwrap_or_else(|| SharedString::from("Thread"));
            let transcript = thread.read(cx).zzed_condensed_transcript(cx);
            blocks.push(acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                acp::EmbeddedResourceResource::TextResourceContents(
                    acp::TextResourceContents::new(
                        transcript,
                        thread_reference_link(session_id, title),
                    ),
                ),
            )));
            continue;
        }
        let path = if path_style.is_absolute(Path::new(attachment)) {
            PathBuf::from(attachment)
        } else if let Some(root) = &root {
            root.join(attachment)
        } else {
            warnings.push(format!("Skipped attachment {attachment:?}: no worktree"));
            continue;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| attachment.to_string());
        let uri = MentionUri::File { abs_path: path }.to_uri().to_string();
        blocks.push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
            name, uri,
        )));
    }
    blocks
}

/// Changes an open chat's model or reasoning effort, and with `send_draft` sends the message waiting in its editor (as `open_chat` leaves it when a model or effort was refused).
#[derive(Deserialize, JsonSchema)]
struct ConfigureChatInput {
    /// The thread's id, from `list_threads` or `open_chat`.
    thread_id: String,
    /// The model, by id or name, from the agent's choices.
    #[serde(default)]
    model: Option<String>,
    /// The reasoning effort, from the agent's choices.
    #[serde(default)]
    effort: Option<String>,
    /// Sends the message waiting in the chat's editor afterwards.
    #[serde(default)]
    send_draft: bool,
}

#[derive(Clone)]
struct ConfigureChatTool;

impl McpServerTool for ConfigureChatTool {
    type Input = ConfigureChatInput;
    type Output = ();
    const NAME: &'static str = "configure_chat";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let target = cx.update(|cx| require_open_thread(&input.thread_id, cx))?;
        let mut lines = apply_choices(
            &target.thread,
            input.model.as_deref(),
            input.effort.as_deref(),
            cx,
        )
        .await?;
        if input.send_draft {
            let window = cx
                .update(|cx| window_for_workspace(&target.workspace, cx))
                .context("The thread's window is closed")?;
            let sent = window.update(cx, |_, window, cx| {
                target.thread_view.update(cx, |thread_view, cx| {
                    if thread_view.message_editor.read(cx).is_empty(cx) {
                        return false;
                    }
                    thread_view.send(window, cx);
                    true
                })
            })?;
            lines.push(if sent {
                "Sent the draft.".to_string()
            } else {
                "There was no draft to send.".to_string()
            });
        }
        let choices = cx.update(|cx| thread_choices(&target.thread, cx));
        let mut text = lines.join("\n");
        if !choices.is_empty() {
            text.push_str("\n\nCurrent settings and choices:\n");
            text.push_str(&serde_json::to_string_pretty(&choices)?);
        }
        Ok(text_response(text))
    }
}
