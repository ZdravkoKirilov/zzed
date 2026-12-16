//! Rescans chosen paths on the host, for changes its file watcher missed.
//!
//! A watcher can drop events, as inotify does for a file an agent writes over SSH. Until
//! something else touches the path, the worktree lacks the file and an empty buffer opened
//! before it existed never reloads. Rescanning the path brings both up to date.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use collections::HashSet;
use futures::StreamExt as _;
use gpui::{AppContext as _, AsyncApp, Context, Entity, Task};
use language::{Buffer, DiskState};
use rpc::{TypedEnvelope, proto};
use util::rel_path::RelPath;
use worktree::{EntryKind, File, WorktreeId};

use super::{WorktreeStore, WorktreeStoreState};

impl WorktreeStore {
    /// Rescans `paths` of a worktree on the host, one directory level each.
    pub fn zzed_refresh_paths(
        &self,
        worktree_id: WorktreeId,
        paths: Vec<Arc<RelPath>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if paths.is_empty() {
            return Task::ready(Ok(()));
        }
        match &self.state {
            WorktreeStoreState::Local { .. } => {
                let Some(worktree) = self.worktree_for_id(worktree_id, cx) else {
                    return Task::ready(Ok(()));
                };
                let Some(local) = worktree.read(cx).as_local() else {
                    return Task::ready(Ok(()));
                };
                let mut done = local.refresh_entries_for_paths(paths);
                cx.background_spawn(async move {
                    postage::prelude::Stream::recv(&mut done).await;
                    Ok(())
                })
            }
            WorktreeStoreState::Remote {
                upstream_client,
                upstream_project_id,
                ..
            } => {
                let request = upstream_client.request(proto::ZzedRefreshPaths {
                    project_id: *upstream_project_id,
                    worktree_id: worktree_id.to_proto(),
                    paths: paths
                        .iter()
                        .map(|path| path.as_unix_str().to_owned())
                        .collect(),
                });
                cx.background_spawn(async move {
                    request.await?;
                    Ok(())
                })
            }
        }
    }

    /// Rescans every loaded directory of every visible worktree, on the host, so files the
    /// watcher missed show up and ones it missed the removal of go away.
    pub fn zzed_rescan_worktrees(&self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let worktree_ids = self
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).id())
            .collect::<Vec<_>>();
        if matches!(self.state, WorktreeStoreState::Remote { .. }) {
            let rescans = worktree_ids
                .into_iter()
                .map(|worktree_id| {
                    self.zzed_refresh_paths(worktree_id, vec![RelPath::empty_arc()], cx)
                })
                .collect::<Vec<_>>();
            return cx.background_spawn(async move {
                for rescan in rescans {
                    rescan.await?;
                }
                Ok(())
            });
        }
        let WorktreeStoreState::Local { fs } = &self.state else {
            return Task::ready(Ok(()));
        };
        let fs = fs.clone();
        cx.spawn(async move |this, cx| {
            for worktree_id in worktree_ids {
                // A refresh reloads the paths it's given, not what's inside them, so list
                // each loaded directory on disk, and repeat for directories that turn up.
                let mut listed = HashSet::default();
                loop {
                    let directories = this.read_with(cx, |this, cx| {
                        this.worktree_for_id(worktree_id, cx)
                            .map(|worktree| {
                                let worktree = worktree.read(cx);
                                worktree
                                    .entries(false, 0)
                                    .filter(|entry| {
                                        matches!(entry.kind, EntryKind::Dir | EntryKind::PendingDir)
                                    })
                                    .filter(|entry| !listed.contains(&entry.path))
                                    .map(|entry| {
                                        (entry.path.clone(), worktree.absolutize(&entry.path))
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    })?;
                    if directories.is_empty() {
                        break;
                    }
                    let mut paths = Vec::new();
                    for (directory, abs_path) in directories {
                        listed.insert(directory.clone());
                        let Ok(mut children) = fs.read_dir(&abs_path).await else {
                            paths.push(directory);
                            continue;
                        };
                        while let Some(child) = children.next().await {
                            let Some(name) = child
                                .ok()
                                .and_then(|child| child.file_name()?.to_str().map(str::to_owned))
                            else {
                                continue;
                            };
                            if let Ok(name) = RelPath::from_unix_str(&name) {
                                paths.push(directory.join(name).as_rel_path().into_arc());
                            }
                        }
                    }
                    this.update(cx, |this, cx| {
                        this.zzed_refresh_paths(worktree_id, paths, cx)
                    })?
                    .await?;
                }
            }
            Ok(())
        })
    }

    /// Reopening a buffer whose file wasn't on disk yet rescans its path, so a file created
    /// behind the watcher's back shows its content instead of the empty buffer.
    pub fn zzed_refresh_if_not_on_disk(
        &self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(file) = File::from_dyn(buffer.read(cx).file()) else {
            return Task::ready(Ok(()));
        };
        if file.disk_state != DiskState::New {
            return Task::ready(Ok(()));
        }
        let worktree_id = file.worktree_id(cx);
        let path = file.path.clone();
        self.zzed_refresh_paths(worktree_id, vec![path], cx)
    }

    pub(super) async fn handle_zzed_refresh_paths(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ZzedRefreshPaths>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
        let paths = envelope
            .payload
            .paths
            .iter()
            .map(|path| RelPath::from_unix_str(path).map(RelPath::into_arc))
            .collect::<Result<Vec<_>>>()
            .context("invalid path to refresh")?;
        let rescan_all = paths.iter().any(|path| path.is_empty());
        this.update(&mut cx, |this, cx| {
            if rescan_all {
                this.zzed_rescan_worktrees(cx)
            } else {
                this.zzed_refresh_paths(worktree_id, paths, cx)
            }
        })
        .await?;
        Ok(proto::Ack {})
    }
}
