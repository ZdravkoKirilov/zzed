//! Zzed: starts a second, short-lived process of an agent that can be asked about
//! the agent's own MCP servers. ACP has no way to ask the running one.

use super::transport::OwnedChild;
use anyhow::{Context as _, Result};
use futures::{
    AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _, FutureExt as _, StreamExt as _,
    io::BufReader, stream::BoxStream,
};
use gpui::{App, BackgroundExecutor, Entity, Global, WeakEntity};
use project::{AgentId, Project, agent_server_store::AgentServerCommand};
use remote::command::RemoteCommand;
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use util::process::Child;

const EXIT_TIMEOUT: Duration = Duration::from_secs(3);
const DROID_JSON_RPC: &str = "--input-format stream-jsonrpc --output-format stream-jsonrpc";
const DROID_ACP_FORMATS: &[&str] = &["--output-format acp-daemon", "--output-format acp"];

/// Runs the Claude Code that the adapter would run: `$1` is next to a standalone
/// adapter, `$2` the `node_modules` of an npm one.
const CLAUDE_SCRIPT: &str = r#"
for claude in "$CLAUDE_CODE_EXECUTABLE" "$1" "$2"/@anthropic-ai/claude-agent-sdk-*/claude; do
    if [ -f "$claude" ] && [ -x "$claude" ]; then break; fi
    claude=claude
done
exec "$claude" -p --input-format stream-json --output-format stream-json --verbose --no-session-persistence
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpHelperKind {
    /// Speaks the control protocol of the Claude Agent SDK.
    Claude,
    /// Speaks Factory's `stream-jsonrpc`.
    Droid,
}

/// The commands that running agents were started with.
#[derive(Default)]
struct AgentCommands(Vec<(AgentId, WeakEntity<Project>, AgentServerCommand)>);

impl Global for AgentCommands {}

pub(super) fn remember_command(
    agent: &AgentId,
    project: &Entity<Project>,
    command: &AgentServerCommand,
    cx: &mut App,
) {
    let commands = &mut cx.default_global::<AgentCommands>().0;
    commands.retain(|(known_agent, known_project, _)| {
        known_project.is_upgradable() && !(known_agent == agent && known_project == project)
    });
    commands.push((agent.clone(), project.downgrade(), command.clone()));
}

fn helper_command(
    agent: &AgentId,
    project: &Entity<Project>,
    cx: &App,
) -> Option<(McpHelperKind, AgentServerCommand)> {
    let (_, _, command) = cx
        .try_global::<AgentCommands>()?
        .0
        .iter()
        .find(|(known_agent, known_project, _)| known_agent == agent && known_project == project)?;
    helper_for(command)
}

/// The kind of helper that `agent` has in `project`, if any.
pub fn mcp_helper_kind(
    agent: &AgentId,
    project: &Entity<Project>,
    cx: &App,
) -> Option<McpHelperKind> {
    let (kind, _) = helper_command(agent, project, cx)?;
    // Claude's is started through a shell script.
    (kind == McpHelperKind::Droid || !cfg!(windows) || !project.read(cx).is_local()).then_some(kind)
}

fn helper_for(command: &AgentServerCommand) -> Option<(McpHelperKind, AgentServerCommand)> {
    let program = command.path.to_string_lossy();
    let mentions = |name: &str| {
        program.contains(name) || command.args.iter().any(|argument| argument.contains(name))
    };
    if mentions("claude-agent-acp") {
        let beside = command
            .path
            .parent()
            .map(|directory| directory.join("claude"))
            .unwrap_or_default();
        let node_modules = command
            .args
            .iter()
            .find_map(|argument| {
                let (root, _) = argument.split_once("/@agentclientprotocol/claude-agent-acp")?;
                Some(root.to_string())
            })
            .unwrap_or_default();
        return Some((
            McpHelperKind::Claude,
            AgentServerCommand {
                path: PathBuf::from("sh"),
                args: vec![
                    "-c".into(),
                    CLAUDE_SCRIPT.into(),
                    "claude-mcp-status".into(),
                    beside.to_string_lossy().into_owned(),
                    node_modules,
                ],
                env: command.env.clone(),
            },
        ));
    }
    if mentions("droid") {
        // Separate arguments, or one shell command line that holds them all.
        let separate = command.args.windows(2).position(|pair| {
            pair[0] == "--output-format" && (pair[1] == "acp" || pair[1] == "acp-daemon")
        });
        let mut args = command.args.clone();
        if let Some(position) = separate {
            args.splice(
                position..position + 2,
                DROID_JSON_RPC.split(' ').map(str::to_string),
            );
        } else {
            let (argument, format) = args.iter_mut().find_map(|argument| {
                let format = DROID_ACP_FORMATS
                    .iter()
                    .find(|format| argument.contains(**format))?;
                Some((argument, *format))
            })?;
            *argument = argument.replace(format, DROID_JSON_RPC);
        }
        return Some((
            McpHelperKind::Droid,
            AgentServerCommand {
                path: command.path.clone(),
                args,
                env: command.env.clone(),
            },
        ));
    }
    None
}

/// A running helper, which exchanges one JSON message per line.
pub struct McpHelper {
    child: OwnedChild,
    // Dropped to ask the helper to exit.
    stdin: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    lines: BoxStream<'static, io::Result<String>>,
    /// Sent before the first message; see `RemoteClient::build_stdio_command`.
    remote_input: Vec<u8>,
}

impl McpHelper {
    /// Starts the helper of `agent` in `directory` on the machine of `project`.
    pub fn start(
        agent: &AgentId,
        project: &Entity<Project>,
        directory: &Path,
        cx: &App,
    ) -> Result<Self> {
        let (_, command) = helper_command(agent, project, cx)
            .context("This agent can't be asked about its MCP servers")?;
        let remote = project
            .read(cx)
            .remote_client()
            .map(|client| {
                client.read(cx).build_stdio_command(RemoteCommand {
                    program: command.path.display().to_string(),
                    args: command.args.clone(),
                    env: command.env.clone().unwrap_or_default(),
                    working_dir: Some(directory.display().to_string()),
                })
            })
            .transpose()?;
        let (process, remote_input) = match remote {
            Some((template, input)) => {
                let mut process = util::command::new_std_command(&template.program);
                process.args(&template.args).envs(&template.env);
                (process, input)
            }
            None => {
                let mut process = util::command::new_std_command(&command.path);
                process
                    .args(&command.args)
                    .envs(command.env.unwrap_or_default())
                    .current_dir(directory);
                (process, Vec::new())
            }
        };
        let mut child = OwnedChild(Child::spawn(
            process,
            Stdio::piped(),
            Stdio::piped(),
            Stdio::null(),
        )?);
        let stdin = child.0.stdin.take().context("Failed to take stdin")?;
        let stdout = child.0.stdout.take().context("Failed to take stdout")?;
        Ok(Self {
            child,
            stdin: Some(Box::new(stdin)),
            lines: BufReader::new(stdout).lines().boxed(),
            remote_input,
        })
    }

    pub async fn send(&mut self, message: &serde_json::Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("The helper was stopped")?;
        let mut bytes = std::mem::take(&mut self.remote_input);
        bytes.extend(message.to_string().into_bytes());
        bytes.push(b'\n');
        stdin.write_all(&bytes).await?;
        stdin.flush().await?;
        Ok(())
    }

    /// The next JSON message. Anything else on stdout is skipped.
    pub async fn receive(&mut self) -> Result<serde_json::Value> {
        while let Some(line) = self.lines.next().await {
            if let Ok(message @ serde_json::Value::Object(_)) = serde_json::from_str(&line?) {
                return Ok(message);
            }
        }
        anyhow::bail!("The agent stopped before it answered")
    }

    /// Lets the helper stop its MCP servers and exit, then kills what is left.
    pub async fn stop(mut self, executor: &BackgroundExecutor) {
        self.stdin.take();
        futures::select_biased! {
            _ = self.child.0.status().fuse() => {}
            _ = executor.timer(EXIT_TIMEOUT).fuse() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use collections::HashMap;

    fn command(path: &str, args: &[&str]) -> AgentServerCommand {
        AgentServerCommand {
            path: path.into(),
            args: args.iter().map(ToString::to_string).collect(),
            env: Some(HashMap::from_iter([("KEY".into(), "value".into())])),
        }
    }

    #[test]
    fn droid_helper_replaces_only_the_output_format() {
        for (args, expected) in [
            (
                &["exec", "--output-format", "acp-daemon"][..],
                &[
                    "exec",
                    "--input-format",
                    "stream-jsonrpc",
                    "--output-format",
                    "stream-jsonrpc",
                ][..],
            ),
            (
                &["-c", "exec \"$HOME/bin/droid\" exec --output-format acp"],
                &[
                    "-c",
                    "exec \"$HOME/bin/droid\" exec --input-format stream-jsonrpc --output-format stream-jsonrpc",
                ],
            ),
        ] {
            let (kind, helper) = helper_for(&command("/bin/droid", args)).expect("helper");
            assert_eq!(kind, McpHelperKind::Droid);
            assert_eq!(helper.path, PathBuf::from("/bin/droid"));
            assert_eq!(helper.args, expected);
            assert_eq!(helper.env, command("", &[]).env);
        }
        assert!(helper_for(&command("/bin/droid", &["acp"])).is_none());
    }

    #[test]
    fn claude_helper_knows_where_both_installs_keep_claude_code() {
        let (kind, helper) =
            helper_for(&command("/agents/v 1/claude-agent-acp", &[])).expect("helper");
        assert_eq!(kind, McpHelperKind::Claude);
        assert_eq!(helper.args[3..], ["/agents/v 1/claude", ""]);

        let script = "/npx/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js";
        let (_, helper) = helper_for(&command("/bin/node", &[script])).expect("helper");
        assert_eq!(helper.args[3..], ["/bin/claude", "/npx/node_modules"]);
    }

    #[test]
    fn other_agents_have_no_helper() {
        assert!(helper_for(&command("/bin/codex-acp", &["--output-format", "acp"])).is_none());
    }
}
