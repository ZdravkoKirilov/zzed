//! Zzed: thread references. A reference is the `zed:///agent/thread/<session>`
//! mention link; pasted into any agent's message editor it becomes a chip, and
//! sending includes the referenced thread as a condensed transcript. Upstream
//! resolves these only for Zed Agent threads, through a model-written summary.

use std::rc::Rc;
use std::time::Duration;

use acp_thread::{AcpThread, MentionUri, zzed_live_thread};
use agent::ThreadStore;
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result};
use collections::HashMap;
use editor::Editor;
use fs::Fs;
use futures::FutureExt as _;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString, Task,
    TaskExt as _, WeakEntity, Window,
};
use multi_buffer::MultiBuffer;
use project::Project;
use util::ResultExt as _;
use workspace::Workspace;

use crate::Agent;
use crate::agent_connection_store::AgentConnectionStore;
use crate::mention_set::Mention;
use crate::thread_metadata_store::{ThreadMetadata, ThreadMetadataStore};

/// The agent panels' connection stores by project, so a reference to a thread
/// that isn't open can be loaded through its agent's connection.
#[derive(Default)]
struct ConnectionStores(HashMap<EntityId, WeakEntity<AgentConnectionStore>>);

impl Global for ConnectionStores {}

pub(crate) fn register_connection_store(
    project: &Entity<Project>,
    store: &Entity<AgentConnectionStore>,
    cx: &mut App,
) {
    let stores = cx.default_global::<ConnectionStores>();
    stores.0.retain(|_, store| store.upgrade().is_some());
    stores.0.insert(project.entity_id(), store.downgrade());
}

/// Asks every connected agent for its quota, see `zzed_quota`.
pub(crate) fn refresh_quota(cx: &App) {
    let Some(stores) = cx.try_global::<ConnectionStores>() else {
        return;
    };
    for store in stores.0.values().filter_map(|store| store.upgrade()) {
        for active in store.read(cx).active_acp_connections(cx) {
            active.connection.zzed_refresh_quota(cx);
        }
    }
}

/// What "Copy Thread Reference" puts on the clipboard: a `[@title](uri)`
/// mention link, which the message editor turns into a chip when pasted.
pub fn thread_reference_markdown(session_id: acp::SessionId, title: SharedString) -> String {
    MentionUri::Thread {
        id: session_id,
        name: title.to_string(),
    }
    .as_link()
    .to_string()
}

/// A pasted bare `zed:///agent/thread/...` link, as a mention link, so it
/// becomes a chip like a copied reference does.
pub(crate) fn bare_thread_uri_as_mention_link(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with("zed:///agent/thread/") || text.contains(char::is_whitespace) {
        return None;
    }
    match MentionUri::parse(text, util::paths::PathStyle::local()).ok()? {
        thread @ MentionUri::Thread { .. } => Some(thread.as_link().to_string()),
        _ => None,
    }
}

/// The thread's mention URI.
pub fn thread_reference_link(session_id: acp::SessionId, title: SharedString) -> String {
    MentionUri::Thread {
        id: session_id,
        name: title.to_string(),
    }
    .to_uri()
    .to_string()
}

/// Resolves a thread mention to the thread's condensed transcript: from the
/// open thread if there is one, else by loading the session through its
/// agent. `None` leaves it to upstream (Zed Agent summaries).
pub(crate) fn resolve_thread_mention(
    session_id: &acp::SessionId,
    project: &WeakEntity<Project>,
    cx: &mut App,
) -> Option<Task<Result<Mention>>> {
    let transcript = thread_transcript(session_id, project, cx)?;
    Some(cx.spawn(async move |_| Ok(text_mention(transcript.await))))
}

/// The condensed transcript of any agent's thread. Failing to load it gives a
/// placeholder text rather than an error. `None` when the thread is unknown.
pub(crate) fn thread_transcript(
    session_id: &acp::SessionId,
    project: &WeakEntity<Project>,
    cx: &mut App,
) -> Option<Task<String>> {
    let project = project.upgrade()?;
    let metadata = ThreadMetadataStore::try_global(cx)
        .and_then(|store| store.read(cx).entry_by_session(session_id).cloned());
    if metadata.is_none()
        && let Some(transcript) = crate::zzed_cloud_sync::handoff_transcript(session_id, cx)
    {
        return Some(transcript);
    }
    if let Some(metadata) = &metadata
        && !thread_belongs_to_project(metadata, &project, cx)
    {
        return Some(Task::ready(format!(
            "[Thread \"{}\" belongs to another project and was not included]",
            metadata.display_title()
        )));
    }

    if let Some(thread) = zzed_live_thread(session_id, cx) {
        let content = thread.read(cx).zzed_condensed_transcript(cx);
        return Some(Task::ready(content));
    }

    let metadata = metadata?;
    let store = cx
        .try_global::<ConnectionStores>()?
        .0
        .get(&project.entity_id())?
        .upgrade()?;
    let title = metadata.display_title();
    let load = load_saved_thread(&metadata, session_id.clone(), project, store, cx);
    Some(cx.spawn(async move |cx| match load.await {
        Ok(thread) => thread.read_with(cx, |thread, cx| thread.zzed_condensed_transcript(cx)),
        Err(error) => {
            log::warn!("could not load referenced thread {title}: {error:#}");
            format!("[Thread \"{title}\" could not be loaded: {error}]")
        }
    }))
}

/// Loads a saved thread that no view shows, after `delay`. `None` when no window has its
/// project open, or its agent isn't installed there.
pub(crate) fn load_thread_in_background(
    metadata: ThreadMetadata,
    delay: Duration,
    cx: &App,
) -> Option<Task<Result<Entity<AcpThread>>>> {
    let session_id = metadata.session_id.clone()?;
    let agent = Agent::from(metadata.agent_id.clone());
    let store = cx
        .try_global::<ConnectionStores>()?
        .0
        .values()
        .filter_map(|store| store.upgrade())
        .find(|store| {
            let store = store.read(cx);
            thread_belongs_to_project(&metadata, store.project(), cx)
                && (store.entry(&agent).is_some()
                    || crate::zzed_thread_tab::is_agent_installed(&agent, store.project(), cx))
        })?
        .downgrade();
    Some(cx.spawn(async move |cx| {
        cx.background_executor().timer(delay).await;
        let store = store.upgrade().context("its project was closed")?;
        let load = cx.update(|cx| {
            let project = store.read(cx).project().clone();
            load_saved_thread(&metadata, session_id, project, store, cx)
        });
        load.await
    }))
}

fn load_saved_thread(
    metadata: &ThreadMetadata,
    session_id: acp::SessionId,
    project: Entity<Project>,
    store: Entity<AgentConnectionStore>,
    cx: &mut App,
) -> Task<Result<Entity<AcpThread>>> {
    let title = metadata.display_title();
    let agent = Agent::from(metadata.agent_id.clone());
    let fs = <dyn Fs>::global(cx);
    let connection = store.update(cx, |store, cx| {
        store
            .request_connection(agent.clone(), agent.server(fs, ThreadStore::global(cx)), cx)
            .read(cx)
            .wait_for_connection()
    });
    let work_dirs = metadata.folder_paths().clone();
    let timeout = cx.background_executor().timer(LOAD_TIMEOUT);
    cx.spawn(async move |cx| {
        let load = load_session(connection, session_id, project, work_dirs, title, cx).fuse();
        futures::pin_mut!(load);
        futures::select_biased! {
            loaded = load => loaded,
            _ = timeout.fuse() => Err(anyhow::anyhow!(
                "the agent didn't load it within {} seconds",
                LOAD_TIMEOUT.as_secs()
            )),
        }
    })
}

// Loading a thread that isn't open starts its agent and replays the session,
// which can stall indefinitely (agent not installed, SSH host unreachable), and
// the message can't be sent until every mention resolves.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether a thread was started in `project` (or one of its linked git
/// worktrees) on the same machine. Threads of other projects are neither
/// listed nor loaded, since their agent and files live elsewhere.
pub(crate) fn thread_belongs_to_project(
    metadata: &ThreadMetadata,
    project: &Entity<Project>,
    cx: &App,
) -> bool {
    let key = project.read(cx).project_group_key(cx);
    metadata.matches_remote_connection(key.host())
        && (metadata.main_worktree_paths() == key.path_list()
            || metadata.folder_paths() == key.path_list())
}

/// Whether a thread was started in the same worktree folders as `project`.
/// The @ menu lists only these, so threads from sibling git worktrees of the
/// same repository stay out of it.
pub(crate) fn thread_in_same_worktree(
    metadata: &ThreadMetadata,
    project: &Entity<Project>,
    cx: &App,
) -> bool {
    let project = project.read(cx);
    metadata.matches_remote_connection(project.remote_connection_options(cx))
        && metadata.folder_paths() == project.worktree_paths(cx).folder_path_list()
}

async fn load_session(
    connection: futures::future::Shared<
        Task<Result<crate::agent_connection_store::AgentConnectedState, acp_thread::LoadError>>,
    >,
    session_id: acp::SessionId,
    project: Entity<Project>,
    work_dirs: workspace::PathList,
    title: SharedString,
    cx: &mut AsyncApp,
) -> Result<Entity<AcpThread>> {
    let state = connection
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let connection: Rc<dyn acp_thread::AgentConnection> = state.connection;
    anyhow::ensure!(
        connection.supports_load_session(),
        "this agent can't load past sessions"
    );
    cx.update(|cx| {
        connection
            .clone()
            .load_session(session_id, project, work_dirs, Some(title), cx)
    })
    .await
    .context("loading the session")
}

/// Opens a read-only tab with the transcript a reference to this thread
/// sends, built the same way as when sending.
pub(crate) fn open_transcript_preview(
    workspace: &mut Workspace,
    session_id: acp::SessionId,
    name: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let transcript = thread_transcript(&session_id, &project.downgrade(), cx)
        .unwrap_or_else(|| Task::ready(format!("[Thread \"{name}\" could not be found]")));
    let markdown_language = workspace
        .app_state()
        .languages
        .language_for_name("Markdown");
    let title = format!("Transcript: {name}");
    cx.spawn_in(window, async move |workspace, cx| {
        let transcript = transcript.await;
        let markdown_language = markdown_language.await.log_err();
        let buffer = project
            .update(cx, |project, cx| {
                project.create_buffer(markdown_language, false, cx)
            })
            .await?;
        buffer.update(cx, |buffer, cx| {
            buffer.set_text(transcript, cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));
            let editor = cx.new(|cx| {
                let mut editor = Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                editor.set_breadcrumb_header(title);
                editor
            });
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        })
    })
    .detach_and_log_err(cx);
}

fn text_mention(content: String) -> Mention {
    Mention::Text {
        content,
        tracked_buffers: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_thread_uri_becomes_mention_link() {
        let uri = thread_reference_link(acp::SessionId::new("abc-123"), "Tell me a joke".into());
        let link = bare_thread_uri_as_mention_link(&format!("  {uri}\n"))
            .expect("a thread URI should convert");
        assert_eq!(
            link,
            thread_reference_markdown(acp::SessionId::new("abc-123"), "Tell me a joke".into())
        );
        assert!(link.starts_with("[@Tell me a joke]("));
        assert!(bare_thread_uri_as_mention_link(&format!("see {uri}")).is_none());
        assert!(bare_thread_uri_as_mention_link("zed:///agent/pasted-image").is_none());
    }
}
