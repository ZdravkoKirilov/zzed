//! Zzed: optional cloud copy of agent sessions in the user's own Turso database.
//!
//! Local storage stays the source of truth. This crate holds everything that doesn't
//! need the UI: encryption, the Turso client, and the local record of what was
//! uploaded, what still has to be, and what other devices uploaded.
//! `agent_ui::zzed_cloud_sync` connects it to threads and the sidebar.
//!
//! TODO, left out of the first version:
//! - Syncing the agents' own session files (`~/.claude/projects`, `~/.factory/sessions`),
//!   which native resume on a different host would need.
//! - Zed Agent's `threads.db`; its chats sync as transcripts only.
//! - Realtime updates; other devices' changes arrive when a window gets focus.

mod crypto;
mod sync_state;
mod turso;

pub use crypto::EncryptionKey;
pub use sync_state::{Job, MergeOutcome, SyncState, TrackedSession, TurnUpload, plan_turn_upload};
pub use turso::{SyncClient, normalize_database_url};

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// What the user enters in the "Configure Cloud Sync" dialog. Kept in the system keychain.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncConfig {
    pub database_url: String,
    pub auth_token: String,
    pub passphrase: String,
}

/// The encrypted part of a session row. Every field has a default, so that a device
/// running another version can still read it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionMetadata {
    pub title: Option<String>,
    pub title_override: Option<String>,
    pub folder_paths: Option<String>,
    pub folder_paths_order: Option<String>,
    pub main_worktree_paths: Option<String>,
    pub main_worktree_paths_order: Option<String>,
    pub delta_clones: Option<String>,
    /// `RemoteConnectionOptions` as JSON, without its password.
    pub remote_connection: Option<String>,
    pub archived: bool,
    /// The device whose disk holds the agent's own session file. Meaningless for SSH
    /// projects, where the file is on the remote host.
    pub host_device: String,
}

/// A session row as this device pushes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionUpload {
    pub session_id: String,
    pub agent_id: String,
    pub metadata: SessionMetadata,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Makes this device the session's owner, because the user continued it here.
    pub claim_ownership: bool,
}

/// A session row as pulled, decrypted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteSession {
    pub session_id: String,
    pub agent_id: String,
    pub metadata: SessionMetadata,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub owner_device: String,
    /// One past the last uploaded transcript chunk.
    pub next_seq: u32,
    pub deleted: bool,
}

#[derive(Debug)]
pub enum SyncError {
    /// The token was refused. Retrying can't help.
    Unauthorized(String),
    /// The database was encrypted with another passphrase.
    WrongPassphrase,
    /// The database answered, and refused this statement.
    Rejected(String),
    /// Offline, a timeout, or a server error: worth retrying.
    Unavailable(String),
}

impl SyncError {
    /// Whether only the user can fix it, by configuring cloud sync again.
    pub fn needs_user(&self) -> bool {
        matches!(self, Self::Unauthorized(_) | Self::WrongPassphrase)
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(message) => {
                write!(formatter, "Turso refused the token: {message}")
            }
            Self::WrongPassphrase => write!(
                formatter,
                "This database was set up with a different passphrase"
            ),
            Self::Rejected(message) => write!(formatter, "Turso refused the request: {message}"),
            Self::Unavailable(message) => write!(formatter, "Could not reach Turso: {message}"),
        }
    }
}

impl std::error::Error for SyncError {}

const MAX_JOB_ATTEMPTS: u32 = 5;

/// Uploads the next waiting job. `Ok(false)` means nothing is waiting.
pub async fn upload_next(client: &SyncClient, state: &SyncState) -> Result<bool, SyncError> {
    let Some((key, version, job)) = state.next_job() else {
        return Ok(false);
    };
    let result = match &job {
        Job::Chunk {
            session_id,
            seq,
            text,
            created_at_ms,
        } => {
            let stored = client
                .push_chunk(session_id, *seq, text, *created_at_ms)
                .await;
            match stored {
                // Another device wrote this position first: go after its chunks.
                Ok(false) => {
                    let next_seq = client.next_seq(session_id).await?;
                    state.move_chunks_after(session_id, *seq, next_seq);
                    return Ok(true);
                }
                Ok(true) => Ok(()),
                Err(error) => Err(error),
            }
        }
        Job::Session(session) => client.push_session(session).await,
        Job::Delete { session_id } => client.delete_session(session_id).await,
    };
    match result {
        Ok(()) => {
            state.finish_job(&key, version);
            Ok(true)
        }
        Err(error) => {
            // A job the database keeps refusing must not block the ones behind it.
            if matches!(error, SyncError::Rejected(_))
                && state.count_failed_attempt(&key) >= MAX_JOB_ATTEMPTS
            {
                log::error!("cloud sync: giving up on {key}: {error}");
                state.finish_job(&key, version);
                return Ok(true);
            }
            Err(error)
        }
    }
}

/// Fetches the sessions that changed since the last pull. Returns whether any did.
pub async fn pull(client: &SyncClient, state: &SyncState) -> Result<bool, SyncError> {
    let mut changed = false;
    loop {
        let (sessions, revision, is_last_page) = client.pull_sessions(state.revision()).await?;
        changed |= state.merge(sessions, revision) == MergeOutcome::Changed;
        if is_last_page {
            return Ok(changed);
        }
    }
}

/// The wait before retry number `attempt` (from 1): doubling from 5 seconds up to 5
/// minutes. `jitter` (0 to 1) shortens it by up to a half, so that devices that lost the
/// network together don't all come back at once.
pub fn retry_delay(attempt: u32, jitter: f64) -> Duration {
    let full = 5u64
        .saturating_mul(1 << attempt.saturating_sub(1).min(10))
        .min(300) as f64;
    Duration::from_secs_f64(full * (1. - jitter.clamp(0., 1.) / 2.))
}

#[cfg(test)]
mod tests;
