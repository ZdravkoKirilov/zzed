//! Zzed: thread references. A reference is the `zed:///agent/thread/<session>`
//! mention link; pasted into any agent's message editor it becomes a chip, and
//! sending includes the referenced thread as a condensed transcript. Upstream
//! resolves these only for Zed Agent threads, through a model-written summary.

use std::rc::Rc;

use acp_thread::{AcpThread, MentionUri, zzed_live_thread};
use agent::ThreadStore;
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result};
use collections::HashMap;
use fs::Fs;
use gpui::{App, AsyncApp, Entity, EntityId, Global, SharedString, Task, WeakEntity};
use project::Project;

use crate::Agent;
use crate::agent_connection_store::AgentConnectionStore;
use crate::mention_set::Mention;
use crate::thread_metadata_store::ThreadMetadataStore;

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

/// The link "Copy Thread Reference" puts on the clipboard.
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
    if let Some(thread) = zzed_live_thread(session_id, cx) {
        let content = thread.read(cx).zzed_condensed_transcript(cx);
        return Some(Task::ready(content));
    }

    let metadata = ThreadMetadataStore::try_global(cx)?
        .read(cx)
        .entry_by_session(session_id)?
        .clone();
    let project = project.upgrade()?;
    let store = cx
        .try_global::<ConnectionStores>()?
        .0
        .get(&project.entity_id())?
        .upgrade()?;
    let title = metadata.display_title();
    let agent = Agent::from(metadata.agent_id.clone());
    let fs = <dyn Fs>::global(cx);
    let connection = store.update(cx, |store, cx| {
        store
            .request_connection(agent.clone(), agent.server(fs, ThreadStore::global(cx)), cx)
            .read(cx)
            .wait_for_connection()
    });
    let session_id = session_id.clone();
    let work_dirs = metadata.folder_paths().clone();
    Some(cx.spawn(async move |cx| {
        let loaded = load_transcript(
            connection,
            session_id,
            project,
            work_dirs,
            title.clone(),
            cx,
        )
        .await;
        match loaded {
            Ok(content) => content,
            Err(error) => {
                log::warn!("could not load referenced thread {title}: {error:#}");
                format!("[Thread \"{title}\" could not be loaded: {error}]")
            }
        }
    }))
}

async fn load_transcript(
    connection: futures::future::Shared<
        Task<Result<crate::agent_connection_store::AgentConnectedState, acp_thread::LoadError>>,
    >,
    session_id: acp::SessionId,
    project: Entity<Project>,
    work_dirs: workspace::PathList,
    title: SharedString,
    cx: &mut AsyncApp,
) -> Result<String> {
    let state = connection
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let connection: Rc<dyn acp_thread::AgentConnection> = state.connection;
    anyhow::ensure!(
        connection.supports_load_session(),
        "this agent can't load past sessions"
    );
    let thread: Entity<AcpThread> = cx
        .update(|cx| {
            connection
                .clone()
                .load_session(session_id, project, work_dirs, Some(title), cx)
        })
        .await
        .context("loading the session")?;
    Ok(thread.read_with(cx, |thread, cx| thread.zzed_condensed_transcript(cx)))
}

fn text_mention(content: String) -> Mention {
    Mention::Text {
        content,
        tracked_buffers: Vec::new(),
    }
}
