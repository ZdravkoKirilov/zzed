//! Zzed: optional sync of agent sessions through the user's own Turso database.
//!
//! Local threads stay the source of truth: nothing here is awaited by a chat, and with
//! sync off this module only registers its actions. See the `zzed_sync` crate for the
//! encryption, the database, what's stored locally, and what the first version leaves out.
//!
//! Everything runs by itself: each completed turn, rename and archiving is uploaded, chats
//! from before sync was set up are backfilled, and other devices' changes are pulled at
//! startup, when a window gets focus, and every few minutes.

use std::sync::Arc;
use std::time::Duration;

use acp_thread::{AcpThread, AcpThreadEvent, AgentThreadEntry, ThreadStatus};
use agent::ZED_AGENT_ID;
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result};
use chrono::{DateTime, TimeDelta, Utc};
use collections::HashMap;
use db::kvp::KeyValueStore;
use futures::FutureExt as _;
use gpui::{
    AnyElement, App, AppContext as _, AsyncApp, Context, Entity, EntityId, Global, SharedString,
    Subscription, Task, TaskExt as _, WeakEntity, Window, actions,
};
use http_client::HttpClient;
use project::{AgentId, WorktreePaths};
use remote::RemoteConnectionOptions;
use ui::{ContextMenu, ThreadItem, prelude::*, right_click_menu};
use util::ResultExt as _;
use workspace::notifications::{
    NotificationId, dismiss_app_notification, show_app_notification,
    simple_message_notification::MessageNotification,
};
use workspace::{MultiWorkspace, ProjectGroupKey, Workspace};
use zzed_sync::{
    Job, RemoteSession, SessionMetadata, SessionUpload, SyncClient, SyncConfig, SyncError,
    SyncState, TrackedSession, TurnUpload, plan_turn_upload, retry_delay,
};

use crate::thread_metadata_store::{ThreadId, ThreadMetadata, ThreadMetadataStore};
use crate::zzed_thread_tab::zzed_continue_thread::open_continue_dialog;
use crate::zzed_thread_tab::{ContinueSource, is_agent_installed, is_ephemeral};
use crate::{Agent, thread_metadata_store};

mod backfill;
mod configure_modal;
mod status_item;
mod transcript_tab;

pub use status_item::CloudSyncStatusItem;

actions!(
    zzed,
    [
        /// Sets up syncing agent sessions through your own Turso database.
        ConfigureCloudSync,
        /// Uploads waiting sessions and fetches the ones from your other devices.
        SyncSessionsNow,
        /// Stops syncing agent sessions on this device and forgets its credentials.
        DisableCloudSync,
    ]
);

const DEVICE_ID_KEY: &str = "zzed_sync_device_id";
/// The configured database. Its presence means sync is on, so that the keychain is only
/// touched when it is.
const DATABASE_KEY: &str = "zzed_sync_database";
const CREDENTIALS_URL: &str = "zzed://cloud-sync";
const CREDENTIALS_USER: &str = "zzed";

const MAX_TURN_BYTES: usize = 256 * 1024;
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
const PULL_INTERVAL: TimeDelta = TimeDelta::minutes(2);
/// Pulls while no window gets focus.
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Threads notify on every streamed token; renames and archiving can wait a little.
const METADATA_DELAY: Duration = Duration::from_secs(2);

struct GlobalCloudSync(Entity<CloudSync>);

impl Global for GlobalCloudSync {}

struct CloudSync {
    http_client: Arc<dyn HttpClient>,
    device_id: String,
    state: Arc<SyncState>,
    /// The configured database, also while its credentials are still being read.
    database_url: Option<String>,
    config: Option<SyncConfig>,
    client: Option<Arc<SyncClient>>,
    /// Why syncing stopped until the user does something about it.
    paused: Option<SharedString>,
    pull_requested: bool,
    /// "Sync now" was used, so say how it went.
    report_result: bool,
    is_working: bool,
    worker: Task<()>,
    /// The latest request's failure, until one succeeds.
    last_error: Option<SharedString>,
    /// When there was last nothing left to do. Wall clock times, since `Instant` stands
    /// still while a Mac sleeps.
    last_synced: Option<DateTime<Utc>>,
    last_pull: Option<DateTime<Utc>>,
    last_uploads: HashMap<String, (EntityId, TurnUpload)>,
    /// Pulled sessions as sidebar rows, including those that exist locally.
    rows: Vec<ThreadMetadata>,
    row_ids: HashMap<String, ThreadId>,
    metadata_check: Option<Task<()>>,
    /// Runs while sync is on.
    poll: Option<Task<()>>,
    backfill: backfill::Backfill,
    _subscription: Subscription,
}

enum Step {
    Connect {
        http_client: Arc<dyn HttpClient>,
        config: SyncConfig,
        device_id: String,
    },
    Upload(Arc<SyncClient>, Arc<SyncState>),
    Pull(Arc<SyncClient>, Arc<SyncState>),
}

enum StepResult {
    Connected(SyncClient),
    Uploaded,
    Pulled { changed: bool },
}

impl Step {
    async fn run(self) -> Result<StepResult, SyncError> {
        match self {
            Self::Connect {
                http_client,
                config,
                device_id,
            } => SyncClient::connect(http_client, &config, device_id)
                .await
                .map(StepResult::Connected),
            Self::Upload(client, state) => zzed_sync::upload_next(&client, &state)
                .await
                .map(|_| StepResult::Uploaded),
            Self::Pull(client, state) => zzed_sync::pull(&client, &state)
                .await
                .map(|changed| StepResult::Pulled { changed }),
        }
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        workspace
            .register_action(|workspace, _: &ConfigureCloudSync, window, cx| {
                configure_modal::open(workspace, window, cx);
            })
            .register_action(|workspace, _: &SyncSessionsNow, window, cx| {
                let is_on = try_global(cx).is_some_and(|sync| {
                    sync.update(cx, |sync, cx| {
                        let is_on = sync.database_url.is_some();
                        if is_on {
                            sync.sync_now(cx);
                        }
                        is_on
                    })
                });
                if !is_on {
                    configure_modal::open(workspace, window, cx);
                }
            })
            .register_action(|_, _: &DisableCloudSync, _, cx| {
                if let Some(sync) = try_global(cx) {
                    sync.update(cx, |sync, cx| sync.disable(cx))
                        .detach_and_log_err(cx);
                }
            });
        if let Some(window) = window {
            cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active()
                    && let Some(sync) = try_global(cx)
                {
                    sync.update(cx, |sync, cx| sync.pull_if_stale(cx));
                }
            })
            .detach();
        }
    })
    .detach();

    cx.observe_new(|_: &mut AcpThread, _window, cx: &mut Context<AcpThread>| {
        cx.subscribe_self(|thread: &mut AcpThread, event, cx| {
            let sent_message = match event {
                AcpThreadEvent::Stopped { .. } => false,
                AcpThreadEvent::NewEntry
                    if thread.status() == ThreadStatus::Generating
                        && matches!(
                            thread.entries().last(),
                            Some(AgentThreadEntry::UserMessage(_))
                        ) =>
                {
                    true
                }
                _ => return,
            };
            let Some(sync) = try_global(cx) else {
                return;
            };
            let thread = cx.weak_entity();
            // The thread is being updated here, and its metadata may not be saved yet.
            cx.defer(move |cx| {
                let Some(thread) = thread.upgrade() else {
                    return;
                };
                sync.update(cx, |sync, cx| {
                    if sent_message {
                        sync.message_sent(&thread, cx);
                    } else {
                        sync.turn_completed(&thread, cx);
                    }
                });
            });
        })
        .detach();
    })
    .detach();

    let Some(state) = SyncState::load(KeyValueStore::global(cx))
        .context("cloud sync is unavailable")
        .log_err()
    else {
        return;
    };
    let sync = cx.new(|cx| CloudSync::new(state, cx));
    cx.set_global(GlobalCloudSync(sync));
}

fn try_global(cx: &App) -> Option<Entity<CloudSync>> {
    cx.try_global::<GlobalCloudSync>()
        .map(|sync| sync.0.clone())
}

impl CloudSync {
    fn new(state: SyncState, cx: &mut Context<Self>) -> Self {
        let store = KeyValueStore::global(cx);
        let read = |key| store.read_kvp(key).log_err().flatten();
        let mut this = Self {
            http_client: cx.http_client(),
            device_id: read(DEVICE_ID_KEY).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            state: Arc::new(state),
            database_url: read(DATABASE_KEY),
            config: None,
            client: None,
            paused: None,
            pull_requested: false,
            report_result: false,
            is_working: false,
            worker: Task::ready(()),
            last_error: None,
            last_synced: None,
            last_pull: None,
            last_uploads: HashMap::default(),
            rows: Vec::new(),
            row_ids: HashMap::default(),
            metadata_check: None,
            poll: None,
            backfill: Default::default(),
            _subscription: cx.observe(&ThreadMetadataStore::global(cx), |this, _, cx| {
                this.check_metadata_soon(cx)
            }),
        };
        if this.database_url.is_some() {
            this.rebuild_rows();
            this.load_credentials(cx);
        }
        this
    }

    /// The real keychain even in the Dev channel, which Zzed runs as and where Zed's
    /// credentials provider writes a plain text file.
    fn load_credentials(&mut self, cx: &mut Context<Self>) {
        let read = cx.read_credentials(CREDENTIALS_URL);
        cx.spawn(async move |this, cx| {
            let config = read.await.and_then(|credentials| {
                let (_, password) = credentials.context("there are no saved credentials")?;
                Ok(serde_json::from_slice::<SyncConfig>(&password)?)
            });
            this.update(cx, |this, cx| match config {
                // Configured again while the keychain was asking.
                _ if this.config.is_some() || this.database_url.is_none() => {}
                Ok(config) => {
                    this.config = Some(config);
                    this.pull_requested = true;
                    this.wake(cx);
                }
                Err(error) => {
                    this.pause(format!("Could not read the keychain: {error}").into(), cx)
                }
            })
            .log_err();
        })
        .detach();
    }

    /// Takes over a configuration that `SyncClient::connect` accepted.
    fn configure(
        &mut self,
        config: SyncConfig,
        client: SyncClient,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let password = match serde_json::to_vec(&config) {
            Ok(password) => password,
            Err(error) => return Task::ready(Err(error.into())),
        };
        let write = cx.write_credentials(CREDENTIALS_URL, CREDENTIALS_USER, &password);
        let store = KeyValueStore::global(cx);
        let device_id = self.device_id.clone();
        let database_url = config.database_url.clone();
        cx.spawn(async move |this, cx| {
            write.await.context("saving to the keychain")?;
            store.write_kvp(DEVICE_ID_KEY.into(), device_id).await?;
            store
                .write_kvp(DATABASE_KEY.into(), database_url.clone())
                .await?;
            this.update(cx, |this, cx| {
                // Positions and revisions only mean something in the database they're from.
                if this
                    .database_url
                    .as_ref()
                    .is_some_and(|previous| *previous != database_url)
                {
                    this.state.clear();
                    this.last_uploads.clear();
                    this.last_pull = None;
                    this.last_synced = None;
                    this.backfill = Default::default();
                }
                this.database_url = Some(database_url);
                this.config = Some(config);
                this.client = Some(Arc::new(client));
                this.sync_now(cx);
            })
        })
    }

    fn disable(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.worker = Task::ready(());
        self.is_working = false;
        self.database_url = None;
        self.config = None;
        self.client = None;
        self.paused = None;
        self.report_result = false;
        self.pull_requested = false;
        self.last_error = None;
        self.last_synced = None;
        self.last_pull = None;
        self.poll = None;
        self.backfill = Default::default();
        self.last_uploads.clear();
        self.state.clear();
        self.remote_changed(cx);
        dismiss_app_notification(&NotificationId::unique::<CloudSyncPaused>(), cx);

        let delete = cx.delete_credentials(CREDENTIALS_URL);
        let store = KeyValueStore::global(cx);
        cx.spawn(async move |_, cx| {
            store.delete_kvp(DATABASE_KEY.into()).await?;
            let result = delete.await;
            let message = match &result {
                Ok(()) => "Cloud sync is off on this device.".to_string(),
                Err(error) => format!(
                    "Cloud sync is off, but its keychain entry could not be deleted: {error}"
                ),
            };
            cx.update(|cx| show_result(message, cx));
            result
        })
    }

    fn sync_now(&mut self, cx: &mut Context<Self>) {
        self.paused = None;
        self.last_error = None;
        cx.notify();
        dismiss_app_notification(&NotificationId::unique::<CloudSyncPaused>(), cx);
        self.report_result = true;
        self.pull_requested = true;
        if self.config.is_none() {
            self.load_credentials(cx);
            return;
        }
        // Also ends the wait before a retry.
        self.is_working = false;
        self.wake(cx);
    }

    fn pull_if_stale(&mut self, cx: &mut Context<Self>) {
        if self.config.is_none()
            || self
                .last_pull
                .is_some_and(|last_pull| (Utc::now() - last_pull).abs() < PULL_INTERVAL)
        {
            return;
        }
        self.pull_requested = true;
        self.wake(cx);
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        if self.poll.is_some() {
            return;
        }
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                if this.update(cx, |this, cx| this.pull_if_stale(cx)).is_err() {
                    return;
                }
            }
        }));
    }

    fn wake(&mut self, cx: &mut Context<Self>) {
        if self.config.is_some() {
            self.start_polling(cx);
        }
        if self.is_working || self.config.is_none() || self.paused.is_some() {
            return;
        }
        self.is_working = true;
        cx.notify();
        self.worker = cx.spawn(async move |this, cx| Self::work(this, cx).await);
    }

    async fn work(this: WeakEntity<Self>, cx: &mut AsyncApp) {
        let mut failures = 0;
        while let Ok(Some(step)) = this.update(cx, |this, cx| this.next_step(cx)) {
            let step = cx.background_spawn(step.run()).fuse();
            let timeout = cx.background_executor().timer(STEP_TIMEOUT).fuse();
            futures::pin_mut!(step, timeout);
            let result = futures::select_biased! {
                result = step => result,
                _ = timeout => Err(SyncError::Unavailable("no answer in time".to_string())),
            };
            let error = match result {
                Ok(result) => {
                    failures = 0;
                    if this
                        .update(cx, |this, cx| this.step_done(result, cx))
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
                Err(error) => error,
            };
            log::warn!("cloud sync: {error}");
            let needs_user = error.needs_user();
            let Ok(()) = this.update(cx, |this, cx| this.step_failed(error, cx)) else {
                return;
            };
            if needs_user {
                return;
            }
            failures += 1;
            cx.background_executor()
                .timer(retry_delay(failures, random_fraction()))
                .await;
        }
    }

    /// Uploads go first, so that a pull doesn't bring back what's about to change.
    fn next_step(&mut self, cx: &mut Context<Self>) -> Option<Step> {
        // Only with nothing left to upload, so that an offline device doesn't pile up jobs.
        if self.last_pull.is_some() && !self.pull_requested && self.state.waiting_jobs() == 0 {
            self.continue_backfill(cx);
        }
        let step = match (&self.config, &self.client) {
            (Some(config), None) => Some(Step::Connect {
                http_client: self.http_client.clone(),
                config: config.clone(),
                device_id: self.device_id.clone(),
            }),
            (Some(_), Some(client)) if self.state.waiting_jobs() > 0 => {
                Some(Step::Upload(client.clone(), self.state.clone()))
            }
            (Some(_), Some(client)) if self.pull_requested => {
                Some(Step::Pull(client.clone(), self.state.clone()))
            }
            _ => None,
        };
        if step.is_none() {
            self.is_working = false;
            if self.last_pull.is_some() {
                self.last_synced = Some(Utc::now());
            }
            cx.notify();
            if std::mem::take(&mut self.report_result) {
                show_result("Agent sessions are synced.".to_string(), cx);
            }
        }
        step
    }

    fn step_done(&mut self, result: StepResult, cx: &mut Context<Self>) {
        self.last_error = None;
        cx.notify();
        match result {
            StepResult::Connected(client) => self.client = Some(Arc::new(client)),
            StepResult::Uploaded => {}
            StepResult::Pulled { changed } => {
                self.pull_requested = false;
                self.last_pull = Some(Utc::now());
                if changed {
                    self.remote_changed(cx);
                }
            }
        }
    }

    fn step_failed(&mut self, error: SyncError, cx: &mut Context<Self>) {
        self.last_error = Some(error.to_string().into());
        cx.notify();
        if error.needs_user() {
            self.is_working = false;
            self.report_result = false;
            self.pause(error.to_string().into(), cx);
        } else if std::mem::take(&mut self.report_result) {
            show_result(format!("{error}. Zzed will keep trying."), cx);
        }
    }

    fn pause(&mut self, reason: SharedString, cx: &mut Context<Self>) {
        self.client = None;
        self.paused = Some(reason.clone());
        cx.notify();
        show_app_notification(NotificationId::unique::<CloudSyncPaused>(), cx, move |cx| {
            cx.new(|cx| {
                MessageNotification::new(format!("Cloud sync paused. {reason}"), cx)
                    .show_suppress_button(false)
                    .primary_message("Configure")
                    .primary_on_click(|window, cx| {
                        window.dispatch_action(Box::new(ConfigureCloudSync), cx);
                        cx.emit(gpui::DismissEvent);
                    })
            })
        });
    }

    fn remote_changed(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        self.rebuild_rows();
        // The sidebar already follows this store.
        ThreadMetadataStore::global(cx).update(cx, |_, cx| cx.notify());
        cx.refresh_windows();
    }

    fn rebuild_rows(&mut self) {
        self.rows = self
            .state
            .remote_sessions()
            .into_iter()
            .map(|session| {
                let thread_id = *self
                    .row_ids
                    .entry(session.session_id.clone())
                    .or_insert_with(ThreadId::new);
                thread_metadata(session, thread_id)
            })
            .collect();
    }

    /// The device whose disk holds the session, see `SessionMetadata::host_device`.
    fn host_device(&self, session_id: &str) -> String {
        self.state
            .remote(session_id)
            .map(|remote| remote.metadata.host_device)
            .or_else(|| {
                let tracked = self.state.tracked(session_id)?;
                Some(tracked.uploaded_metadata.host_device)
            })
            .filter(|device| !device.is_empty())
            .unwrap_or_else(|| self.device_id.clone())
    }

    fn enqueue_session(&self, metadata: &ThreadMetadata, claim_ownership: bool) {
        let Some(session_id) = metadata.session_id.as_ref().map(|id| id.0.to_string()) else {
            return;
        };
        let synced = session_metadata(metadata, self.host_device(&session_id));
        if let Some(tracked) = self.state.tracked(&session_id) {
            self.state.track(
                session_id.clone(),
                TrackedSession {
                    uploaded_metadata: synced.clone(),
                    ..tracked
                },
            );
        }
        self.state.update_remote(&session_id, |remote| {
            remote.metadata = synced.clone();
            if claim_ownership {
                remote.owner_device = self.device_id.clone();
            }
        });
        self.state.enqueue(Job::Session(SessionUpload {
            session_id,
            agent_id: metadata.agent_id.to_string(),
            metadata: synced,
            created_at_ms: metadata
                .created_at
                .unwrap_or(metadata.updated_at)
                .timestamp_millis(),
            updated_at_ms: metadata.updated_at.timestamp_millis(),
            claim_ownership,
        }));
    }

    /// The saved metadata of a thread that sync covers.
    fn syncable_metadata(&self, thread: &Entity<AcpThread>, cx: &App) -> Option<ThreadMetadata> {
        self.database_url.as_ref()?;
        let thread = thread.read(cx);
        if thread.parent_session_id().is_some() || thread.is_draft_thread() {
            return None;
        }
        let store = ThreadMetadataStore::try_global(cx)?;
        let metadata = store.read(cx).entry_by_session(thread.session_id())?;
        (!is_ephemeral(metadata.thread_id, cx)).then(|| metadata.clone())
    }

    fn message_sent(&mut self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) {
        let session_id = thread.read(cx).session_id().0.to_string();
        if !self.is_owned_elsewhere(&session_id) {
            return;
        }
        if let Some(metadata) = self.syncable_metadata(thread, cx) {
            self.enqueue_session(&metadata, true);
            self.wake(cx);
            cx.refresh_windows();
        }
    }

    fn turn_completed(&mut self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) {
        self.upload_turns(thread, true, cx);
        self.wake(cx);
    }

    fn upload_turns(
        &mut self,
        thread: &Entity<AcpThread>,
        claim_ownership: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(metadata) = self.syncable_metadata(thread, cx) else {
            return;
        };
        let thread_entity_id = thread.entity_id();
        let thread = thread.read(cx);
        let session_id = thread.session_id().0.to_string();
        let turns = thread.zzed_turn_ranges();
        let last = self
            .last_uploads
            .get(&session_id)
            .filter(|(entity_id, _)| *entity_id == thread_entity_id)
            .map(|(_, last)| *last);
        let next_seq = self.state.next_seq(&session_id);
        let uploads = plan_turn_upload(turns.len(), next_seq, last);
        for upload in &uploads {
            let Some(range) = turns.get(upload.turn) else {
                continue;
            };
            self.state.enqueue(Job::Chunk {
                session_id: session_id.clone(),
                seq: upload.seq,
                text: thread.zzed_turn_transcript(range.clone(), MAX_TURN_BYTES, cx),
                created_at_ms: Utc::now().timestamp_millis(),
            });
        }
        if let Some(newest) = uploads.last() {
            let tracked = self.state.tracked(&session_id).unwrap_or_default();
            self.state.track(
                session_id.clone(),
                TrackedSession {
                    next_seq: next_seq.max(newest.seq.saturating_add(1)),
                    ..tracked
                },
            );
            self.last_uploads
                .insert(session_id, (thread_entity_id, *newest));
        }
        self.enqueue_session(&metadata, claim_ownership);
    }

    fn check_metadata_soon(&mut self, cx: &mut Context<Self>) {
        if self.database_url.is_none() || self.metadata_check.is_some() {
            return;
        }
        self.metadata_check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(METADATA_DELAY).await;
            this.update(cx, |this, cx| {
                this.metadata_check = None;
                this.upload_changed_metadata(cx);
            })
            .log_err();
        }));
    }

    /// Uploads renames, archiving and moved worktrees of the sessions this device synced.
    fn upload_changed_metadata(&mut self, cx: &mut Context<Self>) {
        if self.database_url.is_none() {
            return;
        }
        let store = ThreadMetadataStore::global(cx);
        let changed: Vec<ThreadMetadata> = self
            .state
            .tracked_sessions()
            .into_iter()
            .filter_map(|(session_id, tracked)| {
                let metadata = store
                    .read(cx)
                    .entry_by_session(&acp::SessionId::new(session_id.clone()))?;
                let synced = session_metadata(metadata, self.host_device(&session_id));
                (synced != tracked.uploaded_metadata).then(|| metadata.clone())
            })
            .collect();
        for metadata in &changed {
            self.enqueue_session(metadata, false);
        }
        if !changed.is_empty() {
            self.wake(cx);
        }
    }

    fn is_owned_elsewhere(&self, session_id: &str) -> bool {
        self.state
            .remote(session_id)
            .is_some_and(|remote| remote.owner_device != self.device_id)
    }

    fn cloud_only(&self, session_id: &acp::SessionId, cx: &App) -> Option<RemoteSession> {
        self.database_url.as_ref()?;
        if is_local(session_id, cx) {
            return None;
        }
        self.state.remote(&session_id.0)
    }

    /// Whether the agent can load the session from here: its files are on this device, or
    /// on an SSH host that both devices use. Zed Agent keeps its threads on the device
    /// even for SSH projects.
    fn is_loadable(&self, remote: &RemoteSession) -> bool {
        remote.metadata.host_device == self.device_id
            || (remote.agent_id != ZED_AGENT_ID.as_ref()
                && matches!(
                    remote_connection(&remote.metadata),
                    Some(RemoteConnectionOptions::Ssh(_))
                ))
    }

    /// Saves a cloud session as a local thread, to be loaded like any other.
    fn adopt(&mut self, metadata: ThreadMetadata, remote: &RemoteSession, cx: &mut Context<Self>) {
        self.state.track(
            remote.session_id.clone(),
            TrackedSession {
                next_seq: remote.next_seq,
                uploaded_metadata: session_metadata(&metadata, remote.metadata.host_device.clone()),
            },
        );
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    }

    /// The turns of a session, from the database.
    fn transcript(&self, session_id: String, cx: &App) -> Task<Result<Vec<String>>> {
        let client = self.client.clone();
        let config = self.config.clone();
        let http_client = self.http_client.clone();
        let device_id = self.device_id.clone();
        let timeout = cx.background_executor().timer(STEP_TIMEOUT);
        let download = cx.background_spawn(async move {
            let client = match client {
                Some(client) => client,
                None => {
                    let config = config.context("Cloud sync isn't configured")?;
                    Arc::new(SyncClient::connect(http_client, &config, device_id).await?)
                }
            };
            let turns = client.transcript(&session_id).await?;
            anyhow::Ok(turns)
        });
        cx.background_spawn(async move {
            let download = download.fuse();
            let timeout = timeout.fuse();
            futures::pin_mut!(download, timeout);
            futures::select_biased! {
                turns = download => turns,
                _ = timeout => Err(anyhow::anyhow!("Turso didn't answer in time")),
            }
        })
    }
}

/// Until the local threads are loaded, any session may turn out to be one of them.
fn is_local(session_id: &acp::SessionId, cx: &App) -> bool {
    ThreadMetadataStore::try_global(cx).is_some_and(|store| {
        let store = store.read(cx);
        !store.is_loaded() || store.entry_by_session(session_id).is_some()
    })
}

fn random_fraction() -> f64 {
    let (random, _) = uuid::Uuid::new_v4().as_u64_pair();
    (random >> 32) as f64 / f64::from(u32::MAX)
}

struct CloudSyncPaused;
struct CloudSyncResult;

fn show_result(message: String, cx: &mut App) {
    show_app_notification(NotificationId::unique::<CloudSyncResult>(), cx, move |cx| {
        cx.new(|cx| MessageNotification::new(message.clone(), cx).show_suppress_button(false))
    });
}

fn session_metadata(metadata: &ThreadMetadata, host_device: String) -> SessionMetadata {
    let folder_paths = metadata.folder_paths().serialize();
    let main_worktree_paths = metadata.main_worktree_paths().serialize();
    let mut connection = metadata.remote_connection.clone();
    if let Some(RemoteConnectionOptions::Ssh(options)) = &mut connection {
        options.password = None;
    }
    SessionMetadata {
        title: metadata.title.as_ref().map(ToString::to_string),
        title_override: metadata.title_override.as_ref().map(ToString::to_string),
        folder_paths: Some(folder_paths.paths),
        folder_paths_order: Some(folder_paths.order),
        main_worktree_paths: Some(main_worktree_paths.paths),
        main_worktree_paths_order: Some(main_worktree_paths.order),
        delta_clones: metadata.worktree_paths.serialized_delta_clones(),
        remote_connection: connection
            .and_then(|connection| serde_json::to_string(&connection).log_err()),
        archived: metadata.archived,
        host_device,
    }
}

fn remote_connection(metadata: &SessionMetadata) -> Option<RemoteConnectionOptions> {
    serde_json::from_str(metadata.remote_connection.as_deref()?).log_err()
}

fn thread_metadata(session: RemoteSession, thread_id: ThreadId) -> ThreadMetadata {
    let remote_connection = remote_connection(&session.metadata);
    let metadata = session.metadata;
    let worktree_paths: WorktreePaths = thread_metadata_store::worktree_paths_from_columns((
        metadata.folder_paths,
        metadata.folder_paths_order,
        metadata.main_worktree_paths,
        metadata.main_worktree_paths_order,
        metadata.delta_clones,
    ));
    let time = |milliseconds| DateTime::<Utc>::from_timestamp_millis(milliseconds);
    ThreadMetadata {
        thread_id,
        session_id: Some(acp::SessionId::new(session.session_id)),
        agent_id: AgentId::new(session.agent_id),
        title: metadata.title.map(Into::into),
        title_override: metadata.title_override.map(Into::into),
        updated_at: time(session.updated_at_ms).unwrap_or_default(),
        created_at: time(session.created_at_ms),
        interacted_at: None,
        worktree_paths,
        remote_connection,
        archived: metadata.archived,
    }
}

/// The sessions of a project that exist only in the cloud, as sidebar rows.
pub fn cloud_threads(group_key: &ProjectGroupKey, cx: &App) -> Vec<ThreadMetadata> {
    let Some(sync) = try_global(cx) else {
        return Vec::new();
    };
    let paths = group_key.path_list();
    sync.read(cx)
        .rows
        .iter()
        .filter(|row| {
            !row.archived
                && (row.main_worktree_paths() == paths || row.folder_paths() == paths)
                && row.matches_remote_connection(group_key.host().as_ref().map(|host| *host))
                && !row
                    .session_id
                    .as_ref()
                    .is_some_and(|session_id| is_local(session_id, cx))
        })
        .cloned()
        .collect()
}

/// Whether a sidebar row stands for a session that isn't on this device.
pub fn is_cloud_only(metadata: &ThreadMetadata, cx: &App) -> bool {
    metadata.session_id.as_ref().is_some_and(|session_id| {
        try_global(cx).is_some_and(|sync| sync.read(cx).cloud_only(session_id, cx).is_some())
    })
}

pub fn is_cloud_only_id(thread_id: ThreadId, cx: &App) -> bool {
    try_global(cx).is_some_and(|sync| {
        sync.read(cx)
            .rows
            .iter()
            .any(|row| row.thread_id == thread_id && is_cloud_only(row, cx))
    })
}

/// Whether another device sent the last message of this synced thread.
pub(crate) fn continued_elsewhere(session_id: &acp::SessionId, cx: &App) -> bool {
    try_global(cx).is_some_and(|sync| sync.read(cx).is_owned_elsewhere(&session_id.0))
}

/// The user deleted a thread from the history, so other devices shouldn't list it either.
pub(crate) fn thread_deleted(session_id: Option<&acp::SessionId>, cx: &mut App) {
    let (Some(session_id), Some(sync)) = (session_id, try_global(cx)) else {
        return;
    };
    sync.update(cx, |sync, cx| {
        let is_synced = sync.state.tracked(&session_id.0).is_some()
            || sync.state.remote(&session_id.0).is_some();
        if is_synced {
            sync.last_uploads.remove(session_id.0.as_ref());
            sync.state.enqueue(Job::Delete {
                session_id: session_id.0.to_string(),
            });
            sync.remote_changed(cx);
            sync.wake(cx);
        }
    });
}

/// Archives a session that exists only in the cloud. `false` when it's a local one.
pub fn archive_cloud_thread(session_id: &acp::SessionId, cx: &mut App) -> bool {
    let Some(sync) = try_global(cx) else {
        return false;
    };
    sync.update(cx, |sync, cx| {
        if sync.cloud_only(session_id, cx).is_none() {
            return false;
        }
        let row = sync
            .rows
            .iter()
            .find(|row| row.session_id.as_ref() == Some(session_id))
            .cloned();
        if let Some(mut row) = row {
            row.archived = true;
            sync.enqueue_session(&row, false);
            sync.remote_changed(cx);
            sync.wake(cx);
        }
        true
    })
}

/// Opens a session that exists only in the cloud. If its agent can load it from here, it
/// becomes a local thread and `false` lets the caller load it the usual way. Otherwise its
/// transcript opens, and there's nothing left to do.
pub fn open_cloud_thread(
    metadata: &ThreadMetadata,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) -> bool {
    let Some((sync, remote)) = find_cloud_only(metadata, cx) else {
        return false;
    };
    let project = workspace.read(cx).project().clone();
    let agent = Agent::from(metadata.agent_id.clone());
    if sync.read(cx).is_loadable(&remote) && is_agent_installed(&agent, &project, cx) {
        let mut metadata = metadata.clone();
        // How this device reaches the host, rather than how the other one does.
        metadata.remote_connection = project.read(cx).remote_connection_options(cx).cloned();
        sync.update(cx, |sync, cx| sync.adopt(metadata, &remote, cx));
        return false;
    }
    transcript_tab::open(metadata, workspace.clone(), cx);
    true
}

/// Opens the transcript of a session that no project here could load. `false` when the
/// session is a local one, or might load once its project is open.
pub fn open_cloud_transcript(
    metadata: &ThreadMetadata,
    workspace: &Entity<Workspace>,
    cx: &mut App,
) -> bool {
    let Some((sync, remote)) = find_cloud_only(metadata, cx) else {
        return false;
    };
    if sync.read(cx).is_loadable(&remote) {
        return false;
    }
    transcript_tab::open(metadata, workspace.clone(), cx);
    true
}

fn find_cloud_only(
    metadata: &ThreadMetadata,
    cx: &App,
) -> Option<(Entity<CloudSync>, RemoteSession)> {
    let sync = try_global(cx)?;
    let remote = sync
        .read(cx)
        .cloud_only(metadata.session_id.as_ref()?, cx)?;
    Some((sync, remote))
}

/// The end of a cloud session's transcript, for "Continue in New Chat" and references.
pub(crate) fn handoff_transcript(session_id: &acp::SessionId, cx: &App) -> Option<Task<String>> {
    let sync = try_global(cx)?;
    let sync = sync.read(cx);
    let remote = sync.cloud_only(session_id, cx)?;
    let title = remote
        .metadata
        .title_override
        .or(remote.metadata.title)
        .unwrap_or_else(|| crate::DEFAULT_THREAD_TITLE.to_string());
    let turns = sync.transcript(session_id.0.to_string(), cx);
    Some(cx.background_spawn(async move {
        match turns.await {
            Ok(turns) => latest_turns(&title, &turns, acp_thread::ZZED_MAX_TRANSCRIPT_BYTES),
            Err(error) => {
                log::warn!("could not download thread {title}: {error:#}");
                format!("[Thread \"{title}\" could not be downloaded: {error}]")
            }
        }
    }))
}

fn latest_turns(title: &str, turns: &[String], max_bytes: usize) -> String {
    let mut bytes = 0;
    let kept = turns
        .iter()
        .rev()
        .take_while(|turn| {
            bytes += turn.len();
            bytes <= max_bytes
        })
        .count();
    let omitted = turns.len() - kept;
    let mut transcript = format!("# Earlier thread: {title}\n\n");
    match turns.last() {
        // The last turn alone is too long: keep its end.
        Some(last) if kept == 0 => {
            let start = last.ceil_char_boundary(last.len().saturating_sub(max_bytes));
            transcript.push_str("(earlier text omitted)\n\n");
            transcript.push_str(last.get(start..).unwrap_or_default());
        }
        _ => {
            if omitted > 0 {
                transcript.push_str(&format!("({omitted} earlier turns omitted)\n\n"));
            }
            transcript.extend(turns.iter().skip(omitted).map(String::as_str));
        }
    }
    transcript
}

/// The sidebar menu of a session that exists only in the cloud.
pub fn cloud_thread_menu(
    id: SharedString,
    thread_item: ThreadItem,
    metadata: &ThreadMetadata,
    workspace: Option<Entity<Workspace>>,
) -> AnyElement {
    let metadata = metadata.clone();
    right_click_menu(id)
        .trigger(move |_, _, _| thread_item)
        .menu(move |window, cx| {
            let metadata = metadata.clone();
            let workspace = workspace.clone();
            ContextMenu::build(window, cx, move |mut menu, _, _| {
                let Some(session_id) = metadata.session_id.clone() else {
                    return menu;
                };
                if let Some(workspace) = workspace {
                    let metadata = metadata.clone();
                    menu = menu.entry("Continue in New Chat…", None, move |window, cx| {
                        continue_in_new_chat(&metadata, workspace.downgrade(), window, cx);
                    });
                }
                menu.entry("Archive Thread", None, move |_, cx| {
                    archive_cloud_thread(&session_id, cx);
                })
            })
        })
        .into_any_element()
}

fn continue_in_new_chat(
    metadata: &ThreadMetadata,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(session_id) = metadata.session_id.clone() else {
        return;
    };
    let source = ContinueSource::from_history(
        session_id,
        metadata.display_title(),
        metadata.agent_id.clone(),
    );
    open_continue_dialog(workspace, source, window, cx);
}

/// The window showing `workspace`, which may be another one than the sidebar's.
fn update_in_window_of(
    workspace: Entity<Workspace>,
    cx: &mut App,
    update: impl FnOnce(&Entity<Workspace>, &mut Window, &mut App) + 'static,
) {
    // The caller may be in the middle of updating its window.
    cx.defer(move |cx| {
        let window = cx
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .find(|window| {
                window.read(cx).is_ok_and(|multi_workspace| {
                    multi_workspace
                        .workspaces()
                        .any(|candidate| *candidate == workspace)
                })
            });
        let Some(window) = window else {
            return;
        };
        window
            .update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                multi_workspace.activate(workspace.clone(), None, window, cx);
                window.defer(cx, move |window, cx| update(&workspace, window, cx));
            })
            .log_err();
    });
}

/// Turns sync on without credentials, so that uploads only queue up.
#[cfg(test)]
pub(crate) fn init_for_test(cx: &mut App) -> Arc<SyncState> {
    init(cx);
    let sync = cx.global::<GlobalCloudSync>().0.clone();
    sync.update(cx, |sync, _| {
        sync.database_url = Some("https://test.turso.io".to_string());
        sync.device_id = "this-device".to_string();
        sync.state.clone()
    })
}

#[cfg(test)]
mod tests;
