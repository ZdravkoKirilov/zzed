use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitFileVersion {
    Head,
    Index,
    WorkingTree,
}

impl GitFileVersion {
    pub(super) fn to_proto(self) -> proto::GitFileVersion {
        match self {
            GitFileVersion::Head => proto::GitFileVersion::Head,
            GitFileVersion::Index => proto::GitFileVersion::Index,
            GitFileVersion::WorkingTree => proto::GitFileVersion::WorkingTree,
        }
    }

    pub(super) fn from_proto(version: proto::GitFileVersion) -> Self {
        match version {
            proto::GitFileVersion::Head => GitFileVersion::Head,
            proto::GitFileVersion::Index => GitFileVersion::Index,
            proto::GitFileVersion::WorkingTree => GitFileVersion::WorkingTree,
        }
    }
}

impl GitStore {
    /// Rescans every known repository's status and branch now, rather than
    /// waiting for a file-system event. On a remote project the host rescans.
    pub fn refresh_repositories(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        match &self.state {
            GitStoreState::Local { downstream, .. } => {
                let updates_tx = downstream
                    .as_ref()
                    .map(|downstream| downstream.updates_tx.clone());
                let scans = self
                    .repositories
                    .values()
                    .map(|repository| {
                        repository
                            .update(cx, |repository, cx| repository.scan(updates_tx.clone(), cx))
                    })
                    .collect::<Vec<_>>();
                let rescan_worktrees = self
                    .worktree_store
                    .update(cx, |store, cx| store.zzed_rescan_worktrees(cx));
                cx.background_spawn(async move {
                    for scan in scans {
                        scan.await.context("git scan was canceled")??;
                    }
                    rescan_worktrees.await
                })
            }
            GitStoreState::Remote {
                upstream_client,
                upstream_project_id,
                ..
            } => {
                let request = upstream_client.request(proto::RefreshGitRepositories {
                    project_id: *upstream_project_id,
                });
                cx.background_spawn(async move {
                    request.await?;
                    Ok(())
                })
            }
        }
    }

    pub(super) async fn handle_refresh_repositories(
        this: Entity<Self>,
        _envelope: TypedEnvelope<proto::RefreshGitRepositories>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        this.update(&mut cx, |this, cx| this.refresh_repositories(cx))
            .await?;
        Ok(proto::Ack {})
    }

    pub(super) async fn handle_load_git_file_bytes(
        this: Entity<Self>,
        request: TypedEnvelope<proto::LoadGitFileBytes>,
        mut cx: AsyncApp,
    ) -> Result<proto::LoadGitFileBytesResponse> {
        let repository_id = RepositoryId(request.payload.repository_id);
        let path = RepoPath::from_proto(&request.payload.path)?;
        let version = GitFileVersion::from_proto(request.payload.version());
        let content = this
            .update(&mut cx, |this, cx| {
                let repository = this.repositories().get(&repository_id)?;
                Some(repository.read(cx).load_file_bytes(path, version, cx))
            })
            .context("missing repository")?
            .await?;
        Ok(proto::LoadGitFileBytesResponse { content })
    }
}

impl Repository {
    /// Raw bytes of one version of a file, for content git diffs can't show as text, such as
    /// images. `None` when that version doesn't exist, for example HEAD of an added file.
    pub fn load_file_bytes(
        &self,
        path: RepoPath,
        version: GitFileVersion,
        cx: &App,
    ) -> Task<Result<Option<Vec<u8>>>> {
        let repository_id = self.snapshot.id;
        let work_directory_abs_path = self.snapshot.work_directory_abs_path.clone();
        let repository_state = self.repository_state.clone();
        let object_read_limiter = self.object_read_limiter.clone();
        cx.background_spawn(async move {
            let _permit = object_read_limiter.acquire_arc().await;
            match repository_state.await.map_err(|err| anyhow::anyhow!(err))? {
                RepositoryState::Local(LocalRepositoryState { backend, fs, .. }) => {
                    Ok(match version {
                        GitFileVersion::Head => backend.load_committed_text(path).await,
                        GitFileVersion::Index => backend.load_index_text(path).await,
                        GitFileVersion::WorkingTree => {
                            let abs_path = work_directory_abs_path.join(path.as_std_path());
                            if fs.is_file(&abs_path).await {
                                Some(fs.load_bytes(&abs_path).await?)
                            } else {
                                None
                            }
                        }
                    })
                }
                RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                    let response = client
                        .request(proto::LoadGitFileBytes {
                            project_id: project_id.to_proto(),
                            repository_id: repository_id.0,
                            path: path.as_unix_str().to_owned(),
                            version: version.to_proto() as i32,
                        })
                        .await?;
                    Ok(response.content)
                }
            }
        })
    }
}
