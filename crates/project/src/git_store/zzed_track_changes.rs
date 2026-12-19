//! Finds the files a shell command changed, for crediting them to the agent that ran it.
//!
//! An agent's edit tool says which file it edits. A shell command (`sed -i`, a Python script)
//! doesn't, so we compare the working tree before and after. The host keeps the "before"
//! state, so over SSH or WSL only the files that changed cross the network.

use super::*;
use parking_lot::Mutex;
use std::time::{Duration, SystemTime};

/// Larger files aren't reviewed as text.
const MAX_FILE_LEN: u64 = 1024 * 1024;
const MAX_DIRTY_FILES: usize = 2000;
/// Snapshots live on the host, which can't tell when a client is gone, so drop the oldest.
const MAX_SNAPSHOTS: usize = 64;

pub(super) type Snapshots = Arc<Mutex<Vec<(SnapshotKey, Arc<Snapshot>)>>>;

type SnapshotKey = (RepositoryId, u64);

/// The files that differ from HEAD, as they were on disk.
#[derive(Default)]
pub(super) struct Snapshot {
    head: Option<String>,
    files: HashMap<RepoPath, DiskFile>,
}

#[derive(Clone)]
struct DiskFile {
    /// `None` if the file doesn't exist.
    version: Option<(fs::MTime, u64)>,
    content: Content,
}

#[derive(Clone, PartialEq)]
enum Content {
    Missing,
    Text(Arc<str>),
    /// Binary or too large to review.
    Opaque,
}

/// A file whose text changed since the last snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZzedChangedFile {
    pub path: RepoPath,
    /// The text before the change, or `None` if the file didn't exist.
    pub old_text: Option<String>,
}

impl GitStore {
    /// Compares the repository's working tree with the snapshot stored under `snapshot_id`,
    /// and stores the current state there for the next call. Reports files written `within`
    /// that long ago; `None` starts a new snapshot and reports nothing.
    ///
    /// Deleted files aren't reported.
    pub fn zzed_track_changes(
        &self,
        repository_id: RepositoryId,
        snapshot_id: u64,
        within: Option<Duration>,
        cx: &App,
    ) -> Task<Result<Vec<ZzedChangedFile>>> {
        let Some(repository) = self.repositories.get(&repository_id) else {
            return Task::ready(Err(anyhow!("missing repository")));
        };
        let repository = repository.read(cx);
        let work_directory = repository.snapshot.work_directory_abs_path.clone();
        let repository_state = repository.repository_state.clone();
        let snapshots = self.zzed_snapshots.clone();
        // Measured now, so time spent on git below doesn't count against `within`.
        let written_after = within.and_then(|within| SystemTime::now().checked_sub(within));
        cx.background_spawn(async move {
            match repository_state.await.map_err(|error| anyhow!(error))? {
                RepositoryState::Local(LocalRepositoryState { backend, fs, .. }) => {
                    let key = (repository_id, snapshot_id);
                    let previous = snapshots
                        .lock()
                        .iter()
                        .find(|(existing, _)| *existing == key)
                        .map(|(_, snapshot)| snapshot.clone());
                    let current = Arc::new(
                        Snapshot::take(
                            backend.as_ref(),
                            fs.as_ref(),
                            &work_directory,
                            previous.as_deref(),
                        )
                        .await?,
                    );
                    let changed = match (within, &previous) {
                        (Some(_), Some(previous)) => {
                            current
                                .changes_since(previous, written_after, backend.as_ref())
                                .await
                        }
                        _ => Vec::new(),
                    };
                    let mut snapshots = snapshots.lock();
                    snapshots.retain(|(existing, _)| *existing != key);
                    if snapshots.len() >= MAX_SNAPSHOTS {
                        snapshots.remove(0);
                    }
                    snapshots.push((key, current));
                    Ok(changed)
                }
                RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                    let response = client
                        .request(proto::ZzedTrackChanges {
                            project_id: project_id.to_proto(),
                            repository_id: repository_id.0,
                            snapshot_id,
                            within_ms: within.map(|within| within.as_millis() as u64),
                        })
                        .await?;
                    response
                        .files
                        .into_iter()
                        .map(|file| {
                            Ok(ZzedChangedFile {
                                path: RepoPath::from_proto(&file.path)?,
                                old_text: file.old_text,
                            })
                        })
                        .collect()
                }
            }
        })
    }

    pub(super) async fn handle_zzed_track_changes(
        this: Entity<Self>,
        request: TypedEnvelope<proto::ZzedTrackChanges>,
        cx: AsyncApp,
    ) -> Result<proto::ZzedTrackChangesResponse> {
        let files = this
            .read_with(&cx, |this, cx| {
                this.zzed_track_changes(
                    RepositoryId(request.payload.repository_id),
                    request.payload.snapshot_id,
                    request.payload.within_ms.map(Duration::from_millis),
                    cx,
                )
            })
            .await?;
        Ok(proto::ZzedTrackChangesResponse {
            files: files
                .into_iter()
                .map(|file| proto::ZzedChangedFile {
                    path: file.path.as_unix_str().to_owned(),
                    old_text: file.old_text,
                })
                .collect(),
        })
    }
}

impl Snapshot {
    async fn take(
        backend: &dyn GitRepository,
        fs: &dyn Fs,
        work_directory: &Path,
        previous: Option<&Snapshot>,
    ) -> Result<Self> {
        let head = backend.head_sha().await;
        let status = backend
            .status(&[RepoPath::from_rel_path(RelPath::empty())])
            .await?;
        let mut paths = status
            .entries
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<HashSet<_>>();
        // A file that was dirty and now isn't, for example after `git checkout -- file`.
        if let Some(previous) = previous {
            paths.extend(previous.files.keys().cloned());
        }
        anyhow::ensure!(
            paths.len() <= MAX_DIRTY_FILES,
            "too many changed files to track ({})",
            paths.len()
        );
        let mut files = HashMap::default();
        for path in paths {
            let previous = previous.and_then(|previous| previous.files.get(&path));
            let file =
                DiskFile::load(fs, &work_directory.join(path.as_std_path()), previous).await?;
            files.insert(path, file);
        }
        Ok(Self { head, files })
    }

    async fn changes_since(
        &self,
        previous: &Snapshot,
        written_after: Option<SystemTime>,
        backend: &dyn GitRepository,
    ) -> Vec<ZzedChangedFile> {
        let mut changed = Vec::new();
        for (path, file) in &self.files {
            let (Content::Text(text), Some((mtime, _))) = (&file.content, file.version) else {
                continue;
            };
            if written_after.is_some_and(|after| mtime.timestamp_for_user() < after) {
                continue;
            }
            let old = match previous.files.get(path) {
                Some(old) => old.content.clone(),
                // It wasn't dirty before, so it matched HEAD.
                None => match backend.load_committed_text(path.clone()).await {
                    Some(bytes) => Content::from_bytes(bytes),
                    None => Content::Missing,
                },
            };
            let old_text = match old {
                Content::Text(old) if old == *text => continue,
                Content::Text(old) => Some(old.to_string()),
                Content::Missing => None,
                Content::Opaque => continue,
            };
            changed.push(ZzedChangedFile {
                path: path.clone(),
                old_text,
            });
        }
        if self.head != previous.head {
            log::debug!("zzed: HEAD moved while an agent's command ran");
        }
        changed.sort_by(|a, b| a.path.cmp(&b.path));
        changed
    }
}

impl DiskFile {
    async fn load(fs: &dyn Fs, path: &Path, previous: Option<&DiskFile>) -> Result<Self> {
        let metadata = fs.metadata(path).await?;
        let Some(metadata) = metadata.filter(|metadata| !metadata.is_dir) else {
            return Ok(Self {
                version: None,
                content: Content::Missing,
            });
        };
        let version = Some((metadata.mtime, metadata.len));
        if let Some(previous) = previous
            && previous.version == version
        {
            return Ok(previous.clone());
        }
        let content = if metadata.is_symlink || metadata.is_fifo || metadata.len > MAX_FILE_LEN {
            Content::Opaque
        } else {
            // It may have been deleted since we listed it.
            match fs.load_bytes(path).await {
                Ok(bytes) => Content::from_bytes(bytes),
                Err(_) => Content::Opaque,
            }
        };
        Ok(Self { version, content })
    }
}

impl Content {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.len() as u64 > MAX_FILE_LEN || bytes.contains(&0) {
            return Content::Opaque;
        }
        match String::from_utf8(bytes) {
            Ok(text) => Content::Text(text.into()),
            Err(_) => Content::Opaque,
        }
    }
}
