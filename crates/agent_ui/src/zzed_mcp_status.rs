//! Zzed: the MCP servers and skills an agent has by itself, read from a helper process
//! of the agent (see `McpHelper`), and the actions on the servers.
//!
//! Claude's actions go through the chat as `/mcp` commands, since only the running
//! session can reconnect its servers. Droid's go through the helper: a running Droid
//! follows changes to its configuration and picks up new sign-ins.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use agent_servers::{McpHelper, McpHelperKind};
use anyhow::{Context as _, Result, bail};
use collections::HashMap;
use futures::{FutureExt as _, StreamExt as _, channel::mpsc};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Context, Entity, EntityId, Global,
    SharedString, Task, WeakEntity,
};
use project::{AgentId, Project, context_server_store::ContextServerStatus};
use remote::CommandTemplate;
use serde_json::{Value, json};
use util::ResultExt as _;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Servers that are still connecting after this are shown as such.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const FAST_POLL: Duration = Duration::from_millis(500);
const SLOW_POLL: Duration = Duration::from_secs(3);
/// A running Droid misses a server that is off for a shorter time.
const DROID_RECONNECT_PAUSE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpStatus {
    NeedsSignIn,
    Failed,
    Connecting,
    Connected,
    Disabled,
}

impl McpStatus {
    pub(crate) fn needs_attention(self) -> bool {
        matches!(self, Self::NeedsSignIn | Self::Failed)
    }

    /// Servers with problems come first.
    fn order(self) -> u8 {
        match self {
            Self::NeedsSignIn => 0,
            Self::Failed => 1,
            Self::Connecting => 2,
            Self::Connected => 3,
            Self::Disabled => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct McpServer {
    pub(crate) name: SharedString,
    pub(crate) status: McpStatus,
    pub(crate) error: Option<SharedString>,
    pub(crate) tools: Option<usize>,
    pub(crate) can_toggle: bool,
    pub(crate) can_sign_in: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum McpAction {
    SetEnabled(bool),
    Reconnect,
    SignIn,
    CancelSignIn,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Skill {
    pub(crate) name: SharedString,
    pub(crate) aliases: Vec<SharedString>,
}

/// The agent's servers in one folder, shared by the chats there.
pub(crate) struct McpServers {
    agent: AgentId,
    kind: McpHelperKind,
    project: WeakEntity<Project>,
    directory: PathBuf,
    servers: Option<Vec<McpServer>>,
    skills: Option<Vec<Skill>>,
    error: Option<SharedString>,
    action_error: Option<(SharedString, SharedString)>,
    busy: HashMap<SharedString, McpAction>,
    /// Open lists, which keep Droid's helper running.
    viewers: usize,
    /// Present while a helper runs.
    helper: Option<mpsc::UnboundedSender<(SharedString, McpAction)>>,
    read_again: bool,
}

#[derive(Default)]
struct KnownServers(HashMap<(AgentId, EntityId, PathBuf), WeakEntity<McpServers>>);

impl Global for KnownServers {}

impl McpServers {
    pub(crate) fn shared(
        agent: AgentId,
        kind: McpHelperKind,
        project: &Entity<Project>,
        directory: PathBuf,
        cx: &mut App,
    ) -> Entity<Self> {
        let key = (agent.clone(), project.entity_id(), directory.clone());
        let known = &mut cx.default_global::<KnownServers>().0;
        known.retain(|_, servers| servers.upgrade().is_some());
        if let Some(servers) = known.get(&key).and_then(WeakEntity::upgrade) {
            return servers;
        }
        let project = project.downgrade();
        let servers = cx.new(|_| Self {
            agent,
            kind,
            project,
            directory,
            servers: None,
            skills: None,
            error: None,
            action_error: None,
            busy: HashMap::default(),
            viewers: 0,
            helper: None,
            read_again: false,
        });
        cx.default_global::<KnownServers>()
            .0
            .insert(key, servers.downgrade());
        servers
    }

    pub(crate) fn kind(&self) -> McpHelperKind {
        self.kind
    }

    /// Known servers, those with problems first. `None` until the first answer.
    pub(crate) fn servers(&self) -> Option<&[McpServer]> {
        self.servers.as_deref()
    }

    /// The skills the agent can use, or `None` while they aren't known.
    pub(crate) fn skills(&self) -> Option<&[Skill]> {
        self.skills.as_deref()
    }

    pub(crate) fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub(crate) fn action_error(&self, name: &SharedString) -> Option<&SharedString> {
        self.action_error
            .as_ref()
            .filter(|(server, _)| server == name)
            .map(|(_, error)| error)
    }

    pub(crate) fn busy(&self, name: &SharedString) -> Option<&McpAction> {
        self.busy.get(name)
    }

    pub(crate) fn is_reading(&self) -> bool {
        self.helper.is_some()
    }

    pub(crate) fn read_once(&mut self, cx: &mut Context<Self>) {
        if self.servers.is_none() && self.error.is_none() {
            self.refresh(cx);
        }
    }

    pub(crate) fn add_viewer(&mut self, cx: &mut Context<Self>) {
        self.viewers += 1;
        self.refresh(cx);
    }

    pub(crate) fn remove_viewer(&mut self) {
        self.viewers = self.viewers.saturating_sub(1);
    }

    /// Runs an action through Droid's helper.
    pub(crate) fn act(&mut self, name: SharedString, action: McpAction, cx: &mut Context<Self>) {
        self.action_error = None;
        if action != McpAction::CancelSignIn {
            self.busy.insert(name.clone(), action.clone());
        }
        if self.helper.is_none() {
            self.refresh(cx);
        }
        if let Some(helper) = &self.helper {
            helper.unbounded_send((name, action)).log_err();
        }
        cx.notify();
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.helper.is_some() {
            // Droid's helper follows changes. Claude's reads its settings once.
            self.read_again |= self.kind == McpHelperKind::Claude;
            return;
        }
        // Tests mustn't start the agents that are installed on this machine.
        if cfg!(test) {
            return;
        }
        let Some(project) = self.project.upgrade() else {
            return;
        };
        self.error = None;
        let (sender, actions) = mpsc::unbounded();
        self.helper = Some(sender);
        let helper = McpHelper::start(&self.agent, &project, &self.directory, cx);
        let kind = self.kind;
        cx.spawn(async move |this, cx| {
            let result = match helper {
                Ok(helper) => {
                    let mut client = Client::new(helper, kind, cx.background_executor().clone());
                    let result = follow(&this, &mut client, actions, cx).await;
                    client.helper.stop(cx.background_executor()).await;
                    result
                }
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                this.helper = None;
                this.busy.clear();
                if let Err(error) = result {
                    log::warn!("Reading the MCP servers of {}: {error:#}", this.agent.0);
                    this.error = Some(error.to_string().into());
                }
                if std::mem::take(&mut this.read_again) {
                    this.refresh(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

struct SignIn {
    server: SharedString,
    request: String,
    started: Instant,
    forward: Option<PortForward>,
}

/// Keeps the list current until nobody needs the helper. Runs detached, so a
/// reconnect that has turned a server off always turns it on again.
async fn follow(
    this: &WeakEntity<McpServers>,
    client: &mut Client,
    mut actions: mpsc::UnboundedReceiver<(SharedString, McpAction)>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let started = Instant::now();
    let mut sign_in: Option<SignIn> = None;
    let mut tools = HashMap::default();
    let mut tools_of = Vec::new();
    client.initialize().await?;
    // Before the servers, which can take long to connect.
    if let Some(skills) = client.skills().await.log_err() {
        this.update(cx, |this, cx| {
            this.skills = Some(skills);
            cx.notify();
        })
        .ok();
    }
    loop {
        let mut servers = client.servers().await?;
        let settled = !servers
            .iter()
            .any(|server| server.status == McpStatus::Connecting)
            || started.elapsed() > SETTLE_TIMEOUT;
        if client.kind == McpHelperKind::Droid && settled {
            let connected = servers
                .iter()
                .filter(|server| server.status == McpStatus::Connected)
                .map(|server| server.name.clone())
                .collect::<Vec<_>>();
            if connected != tools_of {
                tools = client.droid_tool_counts().await?;
                tools_of = connected;
            }
            for server in &mut servers {
                if server.status == McpStatus::Connected {
                    server.tools = tools.get(&server.name).copied();
                }
            }
        }
        servers.sort_by_key(|server| server.status.order());

        let finished = update_sign_in(this, client, &mut sign_in, cx).await?;
        let stop = this.update(cx, |this, cx| {
            // A first answer that is mostly "connecting" would show a wrong count.
            if settled || this.servers.is_some() {
                this.servers = Some(servers);
            }
            if let Some((server, error)) = finished {
                this.busy.remove(&server);
                this.action_error = error.map(|error| (server, error));
            }
            cx.notify();
            let watched = this.kind == McpHelperKind::Droid && this.viewers > 0;
            settled && !watched && this.busy.is_empty()
        });
        if stop.unwrap_or(true) {
            return Ok(());
        }

        let pause = if settled && sign_in.is_none() {
            SLOW_POLL
        } else {
            FAST_POLL
        };
        let action = futures::select_biased! {
            action = actions.next() => action,
            _ = client.executor.timer(pause).fuse() => None,
        };
        let Some((server, action)) = action else {
            continue;
        };
        let result = match action {
            McpAction::SetEnabled(enabled) => client.droid_set_enabled(&server, enabled).await,
            McpAction::Reconnect => client.droid_reconnect(&server).await,
            McpAction::SignIn => {
                if let Some(previous) = sign_in.take() {
                    client.droid_cancel_sign_in(&previous.server).await?;
                    this.update(cx, |this, _| this.busy.remove(&previous.server))
                        .ok();
                }
                let request = client
                    .send_droid(
                        "droid.authenticate_mcp_server",
                        json!({"serverName": server}),
                    )
                    .await?;
                sign_in = Some(SignIn {
                    server,
                    request,
                    started: Instant::now(),
                    forward: None,
                });
                continue;
            }
            McpAction::CancelSignIn => {
                sign_in = None;
                client.droid_cancel_sign_in(&server).await
            }
        };
        this.update(cx, |this, cx| {
            this.busy.remove(&server);
            if let Err(error) = result {
                this.action_error = Some((server, error.to_string().into()));
            }
            cx.notify();
        })
        .ok();
    }
}

/// Handles what Droid said about a running sign-in. Returns the server of one that
/// ended, with its error.
async fn update_sign_in(
    this: &WeakEntity<McpServers>,
    client: &mut Client,
    sign_in: &mut Option<SignIn>,
    cx: &mut AsyncApp,
) -> Result<Option<(SharedString, Option<SharedString>)>> {
    let messages = std::mem::take(&mut client.unclaimed);
    let Some(current) = sign_in.as_mut() else {
        return Ok(None);
    };
    let mut ended = None;
    for message in messages {
        match sign_in_event(&message, &current.server, &current.request) {
            Some(SignInEvent::OpenPage(url)) => {
                // Droid opens the browser of its own machine by itself.
                let open = this.update(cx, |this, cx| {
                    let project = this.project.upgrade()?;
                    let is_remote = project.read(cx).remote_client().is_some();
                    is_remote.then(|| open_forwarded(&project, url, cx))
                });
                if let Ok(Some(open)) = open {
                    match open.await {
                        Ok(forward) => current.forward = forward,
                        Err(error) => ended = Some(Some(error.to_string().into())),
                    }
                }
            }
            Some(SignInEvent::Ended(error)) => ended = Some(error),
            None => {}
        }
    }
    if ended.is_none() && current.started.elapsed() > SIGN_IN_TIMEOUT {
        ended = Some(Some("The sign-in wasn't finished in time".into()));
    }
    let Some(error) = ended else {
        return Ok(None);
    };
    let server = current.server.clone();
    if error.is_some() {
        client.droid_cancel_sign_in(&server).await.log_err();
    }
    *sign_in = None;
    Ok(Some((server, error)))
}

#[derive(Debug, PartialEq)]
enum SignInEvent {
    OpenPage(String),
    Ended(Option<SharedString>),
}

fn sign_in_event(message: &Value, server: &str, request: &str) -> Option<SignInEvent> {
    if message["id"] == request {
        let error = message["error"]["message"].as_str()?;
        return Some(SignInEvent::Ended(Some(error.to_string().into())));
    }
    let notification = &message["params"]["notification"];
    if notification["serverName"] != server {
        return None;
    }
    match notification["type"].as_str()? {
        "mcp_auth_required" => Some(SignInEvent::OpenPage(
            notification["authUrl"].as_str()?.to_string(),
        )),
        "mcp_auth_completed" => {
            let error = (notification["outcome"] != "success").then(|| {
                let reason = notification["message"].as_str();
                reason.unwrap_or("The sign-in failed").to_string().into()
            });
            Some(SignInEvent::Ended(error))
        }
        _ => None,
    }
}

struct Client {
    helper: McpHelper,
    kind: McpHelperKind,
    executor: BackgroundExecutor,
    next_id: usize,
    /// Messages that arrived while waiting for an answer.
    unclaimed: Vec<Value>,
}

impl Client {
    fn new(helper: McpHelper, kind: McpHelperKind, executor: BackgroundExecutor) -> Self {
        Self {
            helper,
            kind,
            executor,
            next_id: 0,
            unclaimed: Vec::new(),
        }
    }

    fn next_id(&mut self) -> String {
        self.next_id += 1;
        self.next_id.to_string()
    }

    async fn initialize(&mut self) -> Result<()> {
        // Droid lists servers without a session, which would show up in its history.
        if self.kind == McpHelperKind::Claude {
            self.ask_claude("initialize").await?;
        }
        Ok(())
    }

    async fn servers(&mut self) -> Result<Vec<McpServer>> {
        match self.kind {
            McpHelperKind::Claude => Ok(claude_servers(&self.ask_claude("mcp_status").await?)),
            McpHelperKind::Droid => {
                let answer = self.ask_droid("droid.list_mcp_servers", json!({})).await?;
                Ok(droid_servers(&answer))
            }
        }
    }

    async fn skills(&mut self) -> Result<Vec<Skill>> {
        let answer = match self.kind {
            McpHelperKind::Claude => self.ask_claude("reload_skills").await,
            McpHelperKind::Droid => self.ask_droid("droid.list_skills", json!({})).await,
        };
        skills(&answer.context("Reading the agent's skills")?)
    }

    async fn ask_claude(&mut self, subtype: &str) -> Result<Value> {
        let id = self.next_id();
        self.helper
            .send(&json!({
                "type": "control_request",
                "request_id": id,
                "request": {"subtype": subtype},
            }))
            .await?;
        let mut answer = self
            .answer(|message| message["response"]["request_id"] == id.as_str())
            .await?;
        if let Some(error) = answer["response"]["error"].as_str() {
            bail!("{error}");
        }
        Ok(answer["response"]["response"].take())
    }

    async fn send_droid(&mut self, method: &str, params: Value) -> Result<String> {
        let id = self.next_id();
        self.helper
            .send(&json!({
                "jsonrpc": "2.0",
                "factoryApiVersion": "1.0.0",
                "type": "request",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await?;
        Ok(id)
    }

    async fn ask_droid(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send_droid(method, params).await?;
        let mut answer = self.answer(|message| message["id"] == id.as_str()).await?;
        if let Some(error) = answer["error"]["message"].as_str() {
            bail!("{error}");
        }
        Ok(answer["result"].take())
    }

    async fn answer(&mut self, is_answer: impl Fn(&Value) -> bool) -> Result<Value> {
        let mut timeout = self.executor.timer(REQUEST_TIMEOUT).fuse();
        loop {
            let message = futures::select_biased! {
                message = self.helper.receive().fuse() => message?,
                _ = timeout => bail!("The agent didn't answer in time"),
            };
            if is_answer(&message) {
                return Ok(message);
            }
            self.unclaimed.push(message);
        }
    }

    async fn droid_tool_counts(&mut self) -> Result<HashMap<SharedString, usize>> {
        let answer = self.ask_droid("droid.list_mcp_tools", json!({})).await?;
        let mut counts = HashMap::default();
        for tool in answer["tools"].as_array().into_iter().flatten() {
            if let Some(server) = tool["serverName"].as_str() {
                *counts.entry(server.to_string().into()).or_default() += 1;
            }
        }
        Ok(counts)
    }

    async fn droid_set_enabled(&mut self, server: &str, enabled: bool) -> Result<()> {
        let answer = self
            .ask_droid(
                "droid.toggle_mcp_server",
                json!({"serverName": server, "enabled": enabled, "settingsLevel": "user"}),
            )
            .await?;
        anyhow::ensure!(
            answer["success"] != false,
            "Droid didn't change the server's setting"
        );
        Ok(())
    }

    async fn droid_reconnect(&mut self, server: &str) -> Result<()> {
        self.droid_set_enabled(server, false).await?;
        self.executor.timer(DROID_RECONNECT_PAUSE).await;
        if let Err(error) = self.droid_set_enabled(server, true).await {
            log::warn!("Turning the MCP server {server} on again: {error:#}");
            self.droid_set_enabled(server, true)
                .await
                .context("The server was turned off but couldn't be turned on again")?;
        }
        Ok(())
    }

    async fn droid_cancel_sign_in(&mut self, server: &str) -> Result<()> {
        self.ask_droid("droid.cancel_mcp_auth", json!({"serverName": server}))
            .await?;
        Ok(())
    }
}

/// Both agents answer with a `skills` list. Only Droid's has skills that are turned off.
fn skills(answer: &Value) -> Result<Vec<Skill>> {
    let skills = answer["skills"]
        .as_array()
        .context("The agent didn't list its skills")?;
    Ok(skills
        .iter()
        .filter(|skill| skill["enabled"] != false)
        .filter_map(|skill| {
            let aliases = skill["aliases"].as_array().into_iter().flatten();
            Some(Skill {
                name: skill["name"].as_str()?.to_string().into(),
                aliases: aliases
                    .filter_map(|alias| Some(alias.as_str()?.to_string().into()))
                    .collect(),
            })
        })
        .collect())
}

fn error_text(server: &Value) -> Option<SharedString> {
    let error = server["error"].as_str()?.trim();
    (!error.is_empty()).then(|| error.to_string().into())
}

/// Reads only what is shown: `config` can hold keys.
fn claude_servers(answer: &Value) -> Vec<McpServer> {
    let servers = answer["mcpServers"].as_array().into_iter().flatten();
    servers
        .filter_map(|server| {
            let status = match server["status"].as_str()? {
                "connected" => McpStatus::Connected,
                "needs-auth" => McpStatus::NeedsSignIn,
                "pending" => McpStatus::Connecting,
                "disabled" => McpStatus::Disabled,
                _ => McpStatus::Failed,
            };
            Some(McpServer {
                name: server["name"].as_str()?.to_string().into(),
                status,
                error: error_text(server).filter(|_| status == McpStatus::Failed),
                tools: server["tools"]
                    .as_array()
                    .map(Vec::len)
                    .filter(|_| status == McpStatus::Connected),
                can_toggle: true,
                can_sign_in: true,
            })
        })
        .collect()
}

fn droid_servers(answer: &Value) -> Vec<McpServer> {
    let servers = answer["servers"].as_array().into_iter().flatten();
    servers
        .filter_map(|server| {
            let error = error_text(server);
            let status = match server["status"].as_str()? {
                "connected" => McpStatus::Connected,
                "connecting" => McpStatus::Connecting,
                "disabled" => McpStatus::Disabled,
                _ if error.as_deref() == Some("Authentication required") => McpStatus::NeedsSignIn,
                _ => McpStatus::Failed,
            };
            Some(McpServer {
                name: server["name"].as_str()?.to_string().into(),
                status,
                error: error.filter(|_| status == McpStatus::Failed),
                tools: None,
                // For a server of the project, Droid would copy it to the user's own
                // configuration to turn it off there.
                can_toggle: server["source"] == "user" && server["memberCanToggle"] != false,
                can_sign_in: server["memberCanSignIn"] != false,
            })
        })
        .collect()
}

/// The servers Zed gives to every agent of `project`, with Zed's own view of them.
/// The built-in one isn't here: whether an agent reaches it isn't known.
pub(crate) fn servers_from_zed(project: &Entity<Project>, cx: &App) -> Vec<McpServer> {
    let store = project.read(cx).context_server_store().read(cx);
    let is_local = project.read(cx).is_local();
    let configured = store.configured_server_ids().into_iter().filter_map(|id| {
        let configuration = store.configuration_for_server(&id)?;
        if !is_local && configuration.command().is_some() && !configuration.remote() {
            return None;
        }
        let (status, error) = match store.status_for_server(&id)? {
            ContextServerStatus::Running => (McpStatus::Connected, None),
            ContextServerStatus::Starting | ContextServerStatus::Authenticating => {
                (McpStatus::Connecting, None)
            }
            ContextServerStatus::Stopped => (McpStatus::Disabled, None),
            ContextServerStatus::Error(error) => (McpStatus::Failed, Some(error.into())),
            ContextServerStatus::AuthRequired
            | ContextServerStatus::ClientSecretRequired { .. } => (McpStatus::NeedsSignIn, None),
        };
        Some((id.0.into(), status, error))
    });
    configured
        .map(|(name, status, error)| McpServer {
            name,
            status,
            error,
            tools: None,
            can_toggle: false,
            can_sign_in: false,
        })
        .collect()
}

/// Where the sign-in page sends the browser when it is done, if that is a port of
/// the machine the agent runs on.
fn callback(url: &str) -> Option<(String, u16)> {
    let url = url::Url::parse(url).ok()?;
    let (_, redirect) = url.query_pairs().find(|(name, _)| name == "redirect_uri")?;
    let redirect = url::Url::parse(&redirect).ok()?;
    let host = match redirect.host()? {
        url::Host::Domain("localhost") => "localhost".to_string(),
        url::Host::Ipv4(address) if address.is_loopback() => address.to_string(),
        url::Host::Ipv6(address) if address.is_loopback() => address.to_string(),
        _ => return None,
    };
    Some((host, redirect.port()?))
}

/// A port of this machine that leads to a remote host over its SSH connection.
struct PortForward {
    command: Option<CommandTemplate>,
    executor: BackgroundExecutor,
}

impl PortForward {
    async fn open(command: CommandTemplate, executor: BackgroundExecutor) -> Result<Self> {
        let output = Self::control(&command, "forward").output().await?;
        if !output.status.success() {
            bail!(
                "The sign-in can't come back from the remote host: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Self {
            command: Some(command),
            executor,
        })
    }

    /// The shared connection keeps a forward until it's told to drop it, so a
    /// process that only runs for as long as the forward is needed doesn't work.
    fn control(command: &CommandTemplate, action: &str) -> util::command::Command {
        let mut process = util::command::new_command(&command.program);
        process
            .args(["-O", action])
            .args(&command.args)
            .envs(&command.env);
        process
    }

    async fn close(mut self) {
        if let Some(command) = self.command.take() {
            Self::control(&command, "cancel").output().await.log_err();
        }
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        if let Some(command) = self.command.take() {
            self.executor
                .spawn(async move {
                    Self::control(&command, "cancel").output().await.log_err();
                })
                .detach();
        }
    }
}

/// Opens a sign-in page here for an agent on a remote host, which waits for the
/// browser on a port of its own.
fn open_forwarded(
    project: &Entity<Project>,
    url: String,
    cx: &mut App,
) -> Task<Result<Option<PortForward>>> {
    let command = callback(&url).and_then(|(host, port)| {
        let client = project.read(cx).remote_client()?;
        // Not every connection has ports to forward: WSL shares them with Windows.
        client
            .read(cx)
            .build_forward_ports_command(vec![(port, host, port)])
            .log_err()
    });
    cx.spawn(async move |cx| {
        let forward = match command {
            Some(command) => {
                Some(PortForward::open(command, cx.background_executor().clone()).await?)
            }
            None => None,
        };
        cx.update(|cx| cx.open_url(&url));
        Ok(forward)
    })
}

#[derive(Default)]
struct ChatForwards(HashMap<u16, (PortForward, Task<()>)>);

impl Global for ChatForwards {}

/// Opens a page that an agent asked for in its chat.
pub(crate) fn open_agent_url(project: &WeakEntity<Project>, url: String, cx: &mut App) {
    let remote_project = project
        .upgrade()
        .filter(|project| project.read(cx).remote_client().is_some());
    let (Some(project), Some((_, port))) = (remote_project, callback(&url)) else {
        cx.open_url(&url);
        return;
    };
    let previous = cx.default_global::<ChatForwards>().0.remove(&port);
    cx.spawn(async move |cx| {
        if let Some((forward, _)) = previous {
            forward.close().await;
        }
        let open = cx.update(|cx| open_forwarded(&project, url.clone(), cx));
        match open.await {
            Ok(Some(forward)) => cx.update(|cx| {
                // The chat doesn't say when the browser is done with the port.
                let expire = cx.spawn(async move |cx| {
                    cx.background_executor().timer(SIGN_IN_TIMEOUT).await;
                    cx.update(|cx| cx.default_global::<ChatForwards>().0.remove(&port));
                });
                cx.default_global::<ChatForwards>()
                    .0
                    .insert(port, (forward, expire));
            }),
            Ok(None) => {}
            Err(error) => {
                log::error!("{error:#}");
                cx.update(|cx| cx.open_url(&url));
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_answer_keeps_status_tools_and_errors() {
        let servers = claude_servers(&json!({"mcpServers": [
            {"name": "ok", "status": "connected", "tools": [{}, {}], "config": {"env": {"KEY": "secret"}}},
            {"name": "claude.ai Docs", "status": "needs-auth"},
            {"name": "broken", "status": "failed", "error": "Connection closed"},
            {"name": "slow", "status": "pending"},
            {"name": "off", "status": "disabled"},
        ]}));
        assert!(!format!("{servers:?}").contains("secret"));
        let summary = servers
            .iter()
            .map(|server| {
                (
                    server.name.as_ref(),
                    server.status,
                    server.tools,
                    server.error.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                ("ok", McpStatus::Connected, Some(2), None),
                ("claude.ai Docs", McpStatus::NeedsSignIn, None, None),
                ("broken", McpStatus::Failed, None, Some("Connection closed")),
                ("slow", McpStatus::Connecting, None, None),
                ("off", McpStatus::Disabled, None, None),
            ]
        );
    }

    #[test]
    fn droid_answer_tells_sign_in_from_failure_and_protects_project_servers() {
        let servers = droid_servers(&json!({"servers": [
            {"name": "linear", "source": "user", "status": "connected", "memberCanToggle": true},
            {"name": "sentry", "source": "user", "status": "failed", "error": "Authentication required"},
            {"name": "broken", "source": "project", "status": "failed", "error": "Failed to connect to MCP server", "memberCanToggle": true},
            {"name": "managed", "source": "user", "status": "disabled", "memberCanToggle": false, "memberCanSignIn": false},
        ]}));
        let summary = servers
            .iter()
            .map(|server| (server.status, server.can_toggle, server.can_sign_in))
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                (McpStatus::Connected, true, true),
                (McpStatus::NeedsSignIn, true, true),
                (McpStatus::Failed, false, true),
                (McpStatus::Disabled, false, false),
            ]
        );
    }

    #[test]
    fn skills_that_are_off_are_not_counted() {
        let answer = json!({"skills": [
            {"name": "but", "aliases": ["gitbutler"], "source": "user"},
            {"name": "wiki", "enabled": true, "content": "text"},
            {"name": "off", "enabled": false},
        ]});
        assert_eq!(
            skills(&answer).expect("a list"),
            [
                Skill {
                    name: "but".into(),
                    aliases: vec!["gitbutler".into()],
                },
                Skill {
                    name: "wiki".into(),
                    aliases: Vec::new(),
                },
            ]
        );
        assert!(skills(&json!({})).is_err(), "no list isn't an empty list");
    }

    #[test]
    fn sign_in_events_are_only_those_of_the_server() {
        let event = |notification: Value| {
            let message = json!({"params": {"notification": notification}});
            sign_in_event(&message, "linear", "7")
        };
        let page = |server: &str| json!({"type": "mcp_auth_required", "serverName": server, "authUrl": "https://a"});
        assert_eq!(
            event(page("linear")),
            Some(SignInEvent::OpenPage("https://a".into()))
        );
        assert_eq!(event(page("sentry")), None);
        let done = |outcome: &str| json!({"type": "mcp_auth_completed", "serverName": "linear", "outcome": outcome, "message": "text"});
        assert_eq!(event(done("success")), Some(SignInEvent::Ended(None)));
        assert_eq!(
            event(done("error")),
            Some(SignInEvent::Ended(Some("text".into())))
        );
        assert_eq!(
            sign_in_event(
                &json!({"id": "7", "error": {"message": "no"}}),
                "linear",
                "7"
            ),
            Some(SignInEvent::Ended(Some("no".into())))
        );
        assert_eq!(
            sign_in_event(&json!({"id": "7", "result": {}}), "linear", "7"),
            None
        );
    }

    #[test]
    fn only_callbacks_to_the_agents_own_machine_are_forwarded() {
        let url = |redirect: &str| {
            let redirect =
                url::form_urlencoded::byte_serialize(redirect.as_bytes()).collect::<String>();
            format!(
                "https://auth.example.com/authorize?client_id=1&redirect_uri={redirect}&state=2"
            )
        };
        assert_eq!(
            callback(&url("http://127.0.0.1:54621/callback")),
            Some(("127.0.0.1".into(), 54621))
        );
        assert_eq!(
            callback(&url("http://localhost:3118/cb")),
            Some(("localhost".into(), 3118))
        );
        assert_eq!(callback(&url("https://claude.ai/callback")), None);
        assert_eq!(callback("https://example.com"), None);
    }
}
