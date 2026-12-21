//! What this device knows about cloud sync, kept in Zed's key-value store: uploads that
//! wait for a connection, the sessions it uploads, and the sessions other devices
//! uploaded, so the sidebar can list those offline too.

use crate::{RemoteSession, SessionMetadata, SessionUpload};
use anyhow::Result;
use db::kvp::KeyValueStore;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use util::ResultExt as _;

const JOBS: &str = "zzed_sync_jobs";
const TRACKED: &str = "zzed_sync_tracked";
const REMOTE: &str = "zzed_sync_remote";
const CURSOR: &str = "zzed_sync_cursor";
const REVISION_KEY: &str = "revision";
const BACKFILL: &str = "zzed_sync_backfill";
const PENDING_KEY: &str = "pending";

/// One upload. Repeating any of them is harmless, so a job is only forgotten once the
/// database confirmed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Job {
    Chunk {
        session_id: String,
        seq: u32,
        text: String,
        created_at_ms: i64,
    },
    Session(SessionUpload),
    Delete {
        session_id: String,
    },
}

impl Job {
    /// Jobs with the same key replace each other, and run in the order of their keys:
    /// a session's turns before the row that announces them to other devices.
    fn key(&self) -> String {
        match self {
            Self::Chunk {
                session_id, seq, ..
            } => format!("chunk:{session_id}:{seq:010}"),
            Self::Session(SessionUpload { session_id, .. }) | Self::Delete { session_id } => {
                format!("session:{session_id}")
            }
        }
    }
}

/// A session this device uploads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackedSession {
    pub next_seq: u32,
    pub uploaded_metadata: SessionMetadata,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    Unchanged,
    Changed,
}

struct QueuedJob {
    job: Job,
    /// Tells a job apart from the one that replaced it while it was being uploaded.
    version: u64,
    attempts: u32,
}

#[derive(Default)]
struct Inner {
    jobs: BTreeMap<String, QueuedJob>,
    last_version: u64,
    tracked: BTreeMap<String, TrackedSession>,
    remote: BTreeMap<String, RemoteSession>,
    revision: i64,
    backfill: Option<BTreeMap<String, u32>>,
}

pub struct SyncState {
    store: KeyValueStore,
    inner: Mutex<Inner>,
}

impl SyncState {
    pub fn load(store: KeyValueStore) -> Result<Self> {
        let mut inner = Inner::default();
        for (key, job) in read_all::<Job>(&store, JOBS)? {
            inner.last_version += 1;
            let version = inner.last_version;
            inner.jobs.insert(
                key,
                QueuedJob {
                    job,
                    version,
                    attempts: 0,
                },
            );
        }
        inner.tracked = read_all(&store, TRACKED)?.into_iter().collect();
        inner.remote = read_all(&store, REMOTE)?.into_iter().collect();
        inner.revision = read_all::<i64>(&store, CURSOR)?
            .into_iter()
            .next()
            .map_or(0, |(_, revision)| revision);
        inner.backfill = read_all(&store, BACKFILL)?
            .into_iter()
            .next()
            .map(|(_, pending)| pending);
        Ok(Self {
            store,
            inner: Mutex::new(inner),
        })
    }

    /// Forgets everything. The database and the local threads are left alone.
    pub fn clear(&self) {
        *self.inner.lock() = Inner::default();
        for namespace in [JOBS, TRACKED, REMOTE, CURSOR, BACKFILL] {
            write(&self.store, move |connection| {
                connection
                    .exec_bound::<&str>("DELETE FROM scoped_kv_store WHERE namespace = (?)")?(
                    namespace,
                )
            });
        }
    }

    pub fn enqueue(&self, mut job: Job) {
        let mut inner = self.inner.lock();
        let key = job.key();
        if let Job::Session(session) = &mut job {
            if let Some(Job::Session(waiting)) = inner.jobs.get(&key).map(|queued| &queued.job) {
                session.claim_ownership |= waiting.claim_ownership;
            }
        }
        if let Job::Delete { session_id } = &job {
            let session_id = session_id.clone();
            let waiting_chunks: Vec<String> = inner
                .chunk_keys(&session_id, 0)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
            for key in waiting_chunks {
                inner.jobs.remove(&key);
                self.delete_row(JOBS, key);
            }
            inner.tracked.remove(&session_id);
            inner.remote.remove(&session_id);
            self.delete_row(TRACKED, session_id.clone());
            self.delete_row(REMOTE, session_id);
        }
        self.insert_job(&mut inner, key, job);
    }

    fn insert_job(&self, inner: &mut Inner, key: String, job: Job) {
        self.write_row(JOBS, key.clone(), &job);
        inner.last_version += 1;
        let version = inner.last_version;
        inner.jobs.insert(
            key,
            QueuedJob {
                job,
                version,
                attempts: 0,
            },
        );
    }

    pub fn waiting_jobs(&self) -> usize {
        self.inner.lock().jobs.len()
    }

    pub(crate) fn next_job(&self) -> Option<(String, u64, Job)> {
        let inner = self.inner.lock();
        let (key, queued) = inner.jobs.first_key_value()?;
        Some((key.clone(), queued.version, queued.job.clone()))
    }

    /// Removes an uploaded job, unless a newer one took its place in the meantime.
    pub(crate) fn finish_job(&self, key: &str, version: u64) {
        let mut inner = self.inner.lock();
        if inner
            .jobs
            .get(key)
            .is_some_and(|queued| queued.version == version)
        {
            inner.jobs.remove(key);
            self.delete_row(JOBS, key.to_string());
        }
    }

    pub(crate) fn count_failed_attempt(&self, key: &str) -> u32 {
        let mut inner = self.inner.lock();
        inner.jobs.get_mut(key).map_or(0, |queued| {
            queued.attempts += 1;
            queued.attempts
        })
    }

    /// Moves the waiting chunks from `first_seq` on to `next_seq` and up, after the
    /// chunks another device uploaded meanwhile.
    pub(crate) fn move_chunks_after(&self, session_id: &str, first_seq: u32, next_seq: u32) {
        let shift = next_seq.saturating_sub(first_seq).max(1);
        let mut inner = self.inner.lock();
        let mut moved = Vec::new();
        for (key, _) in inner.chunk_keys(session_id, first_seq) {
            if let Some(queued) = inner.jobs.remove(&key) {
                self.delete_row(JOBS, key);
                moved.push(queued.job);
            }
        }
        for mut job in moved {
            if let Job::Chunk { seq, .. } = &mut job {
                *seq = seq.saturating_add(shift);
            }
            self.insert_job(&mut inner, job.key(), job);
        }
        if let Some(tracked) = inner.tracked.get_mut(session_id) {
            tracked.next_seq = tracked.next_seq.saturating_add(shift);
            self.write_row(TRACKED, session_id.to_string(), tracked);
        }
    }

    /// The sessions from before sync was set up whose transcripts still have to be
    /// uploaded, with the failed attempts so far. `None` until the backfill started.
    pub fn backfill(&self) -> Option<BTreeMap<String, u32>> {
        self.inner.lock().backfill.clone()
    }

    pub fn set_backfill(&self, pending: BTreeMap<String, u32>) {
        self.write_row(BACKFILL, PENDING_KEY.to_string(), &pending);
        self.inner.lock().backfill = Some(pending);
    }

    pub fn tracked(&self, session_id: &str) -> Option<TrackedSession> {
        self.inner.lock().tracked.get(session_id).cloned()
    }

    pub fn tracked_sessions(&self) -> Vec<(String, TrackedSession)> {
        self.inner
            .lock()
            .tracked
            .iter()
            .map(|(session_id, tracked)| (session_id.clone(), tracked.clone()))
            .collect()
    }

    pub fn track(&self, session_id: String, tracked: TrackedSession) {
        self.write_row(TRACKED, session_id.clone(), &tracked);
        self.inner.lock().tracked.insert(session_id, tracked);
    }

    /// Where this device's next turn goes, after its own and other devices' turns.
    pub fn next_seq(&self, session_id: &str) -> u32 {
        let inner = self.inner.lock();
        let tracked = inner
            .tracked
            .get(session_id)
            .map_or(0, |tracked| tracked.next_seq);
        let remote = inner
            .remote
            .get(session_id)
            .map_or(0, |remote| remote.next_seq);
        tracked.max(remote)
    }

    pub fn remote(&self, session_id: &str) -> Option<RemoteSession> {
        self.inner.lock().remote.get(session_id).cloned()
    }

    pub fn remote_sessions(&self) -> Vec<RemoteSession> {
        self.inner.lock().remote.values().cloned().collect()
    }

    /// Records a local change to a pulled session before the database confirms it.
    pub fn update_remote(&self, session_id: &str, update: impl FnOnce(&mut RemoteSession)) {
        let mut inner = self.inner.lock();
        if let Some(remote) = inner.remote.get_mut(session_id) {
            update(remote);
            self.write_row(REMOTE, session_id.to_string(), remote);
        }
    }

    pub(crate) fn revision(&self) -> i64 {
        self.inner.lock().revision
    }

    /// Takes over pulled sessions, which reach up to `revision`.
    pub fn merge(&self, sessions: Vec<RemoteSession>, revision: i64) -> MergeOutcome {
        let mut inner = self.inner.lock();
        let mut outcome = MergeOutcome::Unchanged;
        for session in sessions {
            let session_id = session.session_id.clone();
            let changed = if session.deleted {
                self.delete_row(REMOTE, session_id.clone());
                inner.remote.remove(&session_id).is_some()
            } else {
                self.write_row(REMOTE, session_id.clone(), &session);
                inner.remote.insert(session_id, session.clone()).as_ref() != Some(&session)
            };
            if changed {
                outcome = MergeOutcome::Changed;
            }
        }
        // After the sessions: if Zed quits in between, they're pulled again.
        if inner.revision != revision {
            inner.revision = revision;
            self.write_row(CURSOR, REVISION_KEY.to_string(), &revision);
        }
        outcome
    }

    fn write_row(&self, namespace: &'static str, key: String, value: &impl Serialize) {
        let Some(json) = serde_json::to_string(value).log_err() else {
            return;
        };
        write(&self.store, move |connection| {
            connection.exec_bound::<(&str, &str, &str)>(
                "INSERT OR REPLACE INTO scoped_kv_store(namespace, key, value) VALUES ((?), (?), (?))",
            )?((namespace, &key, &json))
        });
    }

    fn delete_row(&self, namespace: &'static str, key: String) {
        write(&self.store, move |connection| {
            connection.exec_bound::<(&str, &str)>(
                "DELETE FROM scoped_kv_store WHERE namespace = (?) AND key = (?)",
            )?((namespace, &key))
        });
    }

    #[cfg(test)]
    pub(crate) async fn flush_writes(&self) {
        self.store.write(|_| ()).await;
    }
}

impl Inner {
    fn chunk_keys(&self, session_id: &str, first_seq: u32) -> Vec<(String, u32)> {
        self.jobs
            .iter()
            .filter_map(|(key, queued)| match &queued.job {
                Job::Chunk {
                    session_id: chunk_session,
                    seq,
                    ..
                } if chunk_session == session_id && *seq >= first_seq => Some((key.clone(), *seq)),
                _ => None,
            })
            .collect()
    }
}

/// `ThreadSafeConnection::write` queues the write when it's called, not when its future is
/// polled, so writes reach the disk in the order the state changed.
fn write(
    store: &KeyValueStore,
    callback: impl 'static + Send + FnOnce(&db::sqlez::connection::Connection) -> Result<()>,
) {
    drop(store.write(move |connection| {
        callback(connection).log_err();
    }));
}

fn read_all<T: DeserializeOwned>(
    store: &KeyValueStore,
    namespace: &str,
) -> Result<Vec<(String, T)>> {
    let rows = store.select_bound::<&str, (String, String)>(
        "SELECT key, value FROM scoped_kv_store WHERE namespace = (?) ORDER BY key",
    )?(namespace)?;
    Ok(rows
        .into_iter()
        .filter_map(|(key, value)| Some((key, serde_json::from_str(&value).log_err()?)))
        .collect())
}

/// A turn of the open thread and the chunk it's uploaded as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnUpload {
    pub turn: usize,
    pub seq: u32,
}

/// Which turns to upload now that the thread holds `turn_count` completed ones. `last` is
/// the newest turn uploaded from this open thread, if any, and `next_seq` the first free
/// position in the cloud.
///
/// Positions aren't always turn numbers: an agent that compacted its history loads fewer
/// turns than were uploaded. Turns are only ever added after what the cloud has.
pub fn plan_turn_upload(
    turn_count: usize,
    next_seq: u32,
    last: Option<TurnUpload>,
) -> Vec<TurnUpload> {
    let Some(newest) = turn_count.checked_sub(1) else {
        return Vec::new();
    };
    let first = match last {
        // The agent went on without a new message, so the turn grew.
        Some(last) if last.turn == newest => return vec![last],
        Some(last) if last.turn < newest => last.turn + 1,
        Some(_) => newest,
        None => (next_seq as usize).min(newest),
    };
    (first..turn_count)
        .zip(next_seq..)
        .map(|(turn, seq)| TurnUpload { turn, seq })
        .collect()
}
