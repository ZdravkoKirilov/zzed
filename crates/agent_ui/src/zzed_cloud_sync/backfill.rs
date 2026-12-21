//! Uploads the chats from before sync was set up: first every chat's metadata, then the
//! transcripts of the recent ones. Saved chats keep their messages with their agent, so
//! each transcript means loading that chat in the background, one at a time, while a
//! window has its project open. The rest wait for their project.

use std::time::Duration;

use collections::HashSet;

use super::*;
use crate::zzed_thread_reference::load_thread_in_background;

const RECENT_DAYS: i64 = 30;
/// Between two chats, so that agents and the user's work come first.
pub(super) const PAUSE: Duration = Duration::from_secs(5);
/// How often a chat is tried, once per launch, before it's left out.
const MAX_ATTEMPTS: u32 = 3;

#[derive(Default)]
pub(super) struct Backfill {
    pub(super) task: Option<Task<()>>,
    /// Tried since Zed started.
    tried: HashSet<String>,
}

impl CloudSync {
    /// Starts the next piece of the backfill, if there's one that can run now. Call it
    /// after a pull, which tells what other devices already uploaded.
    pub(super) fn continue_backfill(&mut self, cx: &mut Context<Self>) {
        if self.database_url.is_none() || self.backfill.task.is_some() {
            return;
        }
        let Some(store) = ThreadMetadataStore::try_global(cx) else {
            return;
        };
        if !store.read(cx).is_loaded() {
            return;
        }
        let Some(mut pending) = self.state.backfill() else {
            self.backfill_metadata(&store, cx);
            return;
        };

        let waiting = pending.len();
        let oldest = Utc::now() - TimeDelta::days(RECENT_DAYS);
        pending.retain(|session_id, attempts| {
            *attempts < MAX_ATTEMPTS
                && self.state.next_seq(session_id) == 0
                && store
                    .read(cx)
                    .entry_by_session(&acp::SessionId::new(session_id.clone()))
                    .is_some_and(|metadata| !metadata.archived && metadata.updated_at >= oldest)
        });
        if pending.len() != waiting {
            self.state.set_backfill(pending.clone());
        }

        let next = pending
            .into_iter()
            .filter(|(session_id, _)| !self.backfill.tried.contains(session_id))
            .find_map(|(session_id, attempts)| {
                let metadata = store
                    .read(cx)
                    .entry_by_session(&acp::SessionId::new(session_id.clone()))?
                    .clone();
                let load = load_thread_in_background(metadata, PAUSE, cx)?;
                Some((session_id, attempts, load))
            });
        let Some((session_id, attempts, load)) = next else {
            return;
        };
        self.backfill.tried.insert(session_id.clone());
        self.backfill.task = Some(cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| {
                match &loaded {
                    // A running turn is uploaded with the earlier ones when it completes.
                    Ok(thread) if thread.read(cx).status() == ThreadStatus::Generating => {}
                    Ok(thread) => {
                        if this.state.next_seq(&session_id) == 0 {
                            this.upload_turns(thread, false, cx);
                        }
                        this.set_backfill_attempts(&session_id, None);
                    }
                    Err(error) => {
                        log::warn!("cloud sync: could not load an earlier chat: {error:#}");
                        this.set_backfill_attempts(&session_id, Some(attempts + 1));
                    }
                }
                this.backfill.task = None;
                this.wake(cx);
            })
            .log_err();
        }));
    }

    fn set_backfill_attempts(&self, session_id: &str, attempts: Option<u32>) {
        let Some(mut pending) = self.state.backfill() else {
            return;
        };
        match attempts {
            Some(attempts) => pending.insert(session_id.to_string(), attempts),
            None => pending.remove(session_id),
        };
        self.state.set_backfill(pending);
    }

    fn backfill_metadata(&mut self, store: &Entity<ThreadMetadataStore>, cx: &mut Context<Self>) {
        let threads: Vec<ThreadMetadata> = store
            .read(cx)
            .entries()
            .filter(|metadata| !is_ephemeral(metadata.thread_id, cx))
            .cloned()
            .collect();
        let mut pending = std::collections::BTreeMap::new();
        for metadata in threads {
            let Some(session_id) = metadata.session_id.as_ref().map(|id| id.0.to_string()) else {
                continue;
            };
            pending.insert(session_id.clone(), 0);
            if self.state.tracked(&session_id).is_some() {
                continue;
            }
            if let Some(remote) = self.state.remote(&session_id) {
                // Another device uploaded this SSH session. Follow it from here on.
                self.state.track(
                    session_id,
                    TrackedSession {
                        next_seq: remote.next_seq,
                        uploaded_metadata: session_metadata(&metadata, remote.metadata.host_device),
                    },
                );
                continue;
            }
            self.state.track(session_id, TrackedSession::default());
            self.enqueue_session(&metadata, false);
        }
        self.state.set_backfill(pending);
    }
}
