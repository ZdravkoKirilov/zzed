//! Zzed: Review, Keep and Reject for files an agent changes with shell commands.
//!
//! Claude Code often edits with `sed -i` or a Python script instead of its edit tool. The
//! tool call then names no file, so `zzed_external_edits.rs` can't follow it. Instead, the
//! project's host keeps a snapshot of the files that differ from HEAD. After each command we
//! ask what changed since the last snapshot, and credit that to the agent.
//!
//! The snapshot is taken when the turn starts, not when the command does: a fast command is
//! over before we could ask. To leave out changes made between commands (by the user, or
//! another agent), only files written since the command started count.

use crate::{AcpThread, ToolCall, ToolCallStatus, zzed_external_edits::reload_from_disk};
use agent_client_protocol::v2::schema as acp_v2;
use collections::{HashMap, HashSet};
use gpui::{AsyncApp, Context, Entity, Subscription, Task, WeakEntity};
use language::{Buffer, BufferEvent, LineEnding, Rope};
use project::{
    ProjectPath, buffer_store::BufferStoreEvent, git_store::RepositoryId,
    git_store::ZzedChangedFile,
};
use std::time::{Duration, Instant};

/// How much earlier than we heard of it a command may have started. Covers the delay of the
/// agent's message and of our own request.
const START_MARGIN: Duration = Duration::from_secs(3);

/// A command that changes more files than this (a checkout, a code generator) isn't an edit
/// to review, and opening every file would be slow.
const MAX_FILES_PER_COMMAND: usize = 100;

#[derive(Default)]
pub(crate) struct ShellEdits {
    tracking: Option<Tracking>,
    finished: HashSet<acp_v2::ToolCallId>,
}

/// State for one turn.
struct Tracking {
    snapshot_id: u64,
    running: HashMap<acp_v2::ToolCallId, Command>,
    /// Text the user saved since the last snapshot, which isn't the agent's.
    user_saves: HashMap<Entity<Buffer>, Rope>,
    /// Snapshot requests run one after another, as each replaces the snapshot.
    requests: Task<()>,
    _buffer_added: Subscription,
    buffer_saves: HashMap<gpui::EntityId, Subscription>,
}

struct Command {
    started: Instant,
    /// The text each file under review is compared to. If the file watcher reloads such a
    /// file before we learn of the command's change, the action log takes the change for the
    /// user's and moves this along.
    review_bases: HashMap<Entity<Buffer>, Rope>,
}

impl AcpThread {
    /// Starts watching for shell edits, if this turn doesn't yet.
    pub(crate) fn zzed_begin_shell_tracking(&mut self, cx: &mut Context<Self>) {
        if self.zzed_shell_edits.tracking.is_some() {
            return;
        }
        let buffer_store = self.project.read(cx).buffer_store().clone();
        let buffer_added = cx.subscribe(&buffer_store, |this, _, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                this.zzed_watch_saves(buffer, cx);
            }
        });
        self.zzed_shell_edits.tracking = Some(Tracking {
            snapshot_id: uuid::Uuid::new_v4().as_u64_pair().0,
            running: HashMap::default(),
            user_saves: HashMap::default(),
            requests: Task::ready(()),
            _buffer_added: buffer_added,
            buffer_saves: HashMap::default(),
        });
        for buffer in self.project.read(cx).opened_buffers(cx) {
            self.zzed_watch_saves(&buffer, cx);
        }
        self.zzed_request_shell_changes(None, HashMap::default(), cx);
    }

    /// The turn is over. Requests already sent still finish.
    pub(crate) fn zzed_end_shell_tracking(&mut self, cx: &mut Context<Self>) {
        let unfinished = self
            .zzed_shell_edits
            .tracking
            .as_ref()
            .map(|tracking| tracking.running.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for id in unfinished {
            self.zzed_finish_shell_command(&id, cx);
        }
        if let Some(tracking) = self.zzed_shell_edits.tracking.take() {
            tracking.requests.detach();
        }
        self.zzed_shell_edits.finished.clear();
    }

    pub(crate) fn zzed_handle_shell_command(
        &mut self,
        id: acp_v2::ToolCallId,
        status: ToolCallStatus,
        cx: &mut Context<Self>,
    ) {
        if self.zzed_shell_edits.finished.contains(&id) {
            return;
        }
        let review_bases = self.action_log.read(cx).external_agent_edit_bases(cx);
        let Some(tracking) = self.zzed_shell_edits.tracking.as_mut() else {
            return;
        };
        tracking
            .running
            .entry(id.clone())
            .or_insert_with(|| Command {
                started: Instant::now(),
                review_bases,
            });
        if matches!(
            status,
            ToolCallStatus::Completed
                | ToolCallStatus::Failed
                | ToolCallStatus::Canceled
                | ToolCallStatus::Rejected
        ) {
            self.zzed_finish_shell_command(&id, cx);
        }
    }

    fn zzed_finish_shell_command(&mut self, id: &acp_v2::ToolCallId, cx: &mut Context<Self>) {
        self.zzed_shell_edits.finished.insert(id.clone());
        let Some(tracking) = self.zzed_shell_edits.tracking.as_mut() else {
            return;
        };
        // The new snapshot also swallows what other running commands did so far, so count
        // from the earliest of them.
        let Some(started) = tracking
            .running
            .values()
            .map(|command| command.started)
            .min()
        else {
            return;
        };
        let Some(command) = tracking.running.remove(id) else {
            return;
        };
        self.zzed_request_shell_changes(Some(started), command.review_bases, cx);
    }

    fn zzed_watch_saves(&mut self, buffer: &Entity<Buffer>, cx: &mut Context<Self>) {
        let subscription = cx.subscribe(buffer, |this, buffer, event, cx| {
            if matches!(event, BufferEvent::Saved)
                && let Some(tracking) = this.zzed_shell_edits.tracking.as_mut()
            {
                let text = buffer.read(cx).as_rope().clone();
                tracking.user_saves.insert(buffer, text);
            }
        });
        if let Some(tracking) = self.zzed_shell_edits.tracking.as_mut() {
            tracking
                .buffer_saves
                .insert(buffer.entity_id(), subscription);
        }
    }

    /// Asks the host what changed since the last snapshot. With no `started`, only takes the
    /// first snapshot.
    fn zzed_request_shell_changes(
        &mut self,
        started: Option<Instant>,
        review_bases: HashMap<Entity<Buffer>, Rope>,
        cx: &mut Context<Self>,
    ) {
        let Some(tracking) = self.zzed_shell_edits.tracking.as_mut() else {
            return;
        };
        let snapshot_id = tracking.snapshot_id;
        // Only saves since the last snapshot; it already holds the earlier ones.
        let user_saves = std::mem::take(&mut tracking.user_saves);
        let previous = std::mem::replace(&mut tracking.requests, Task::ready(()));
        let git_store = self.project.read(cx).git_store().clone();
        tracking.requests = cx.spawn(async move |this, cx| {
            previous.await;
            let requests = git_store.update(cx, |git_store, cx| {
                let within = started.map(|started| started.elapsed() + START_MARGIN);
                git_store
                    .repositories()
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|repository_id| {
                        (
                            repository_id,
                            git_store.zzed_track_changes(repository_id, snapshot_id, within, cx),
                        )
                    })
                    .collect::<Vec<_>>()
            });
            for (repository_id, request) in requests {
                let files = match request.await {
                    Ok(files) => files,
                    Err(error) => {
                        log::warn!("zzed: can't track an agent's shell edits: {error:#}");
                        continue;
                    }
                };
                if files.len() > MAX_FILES_PER_COMMAND {
                    log::warn!(
                        "zzed: an agent's command changed {} files; not adding them for review",
                        files.len()
                    );
                    continue;
                }
                for file in files {
                    if let Err(error) =
                        credit_file(&this, repository_id, &file, &user_saves, &review_bases, cx)
                            .await
                    {
                        log::warn!(
                            "zzed: couldn't credit an agent's shell edit to {:?}: {error:#}",
                            file.path
                        );
                    }
                }
            }
        });
    }
}

/// Puts a file changed by an agent's command up for review.
async fn credit_file(
    this: &WeakEntity<AcpThread>,
    repository_id: RepositoryId,
    file: &ZzedChangedFile,
    user_saves: &HashMap<Entity<Buffer>, Rope>,
    review_bases: &HashMap<Entity<Buffer>, Rope>,
    cx: &mut AsyncApp,
) -> anyhow::Result<()> {
    let project = this.read_with(cx, |this, _| this.project.clone())?;
    let project_path: Option<ProjectPath> = project.read_with(cx, |project, cx| {
        let repository = project
            .git_store()
            .read(cx)
            .repositories()
            .get(&repository_id)?;
        repository
            .read(cx)
            .repo_path_to_project_path(&file.path, cx)
    });
    let Some(project_path) = project_path else {
        return Ok(());
    };
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(project_path, cx))
        .await?;
    project
        .update(cx, |project, cx| {
            project.worktree_store().update(cx, |store, cx| {
                store.zzed_refresh_if_not_on_disk(&buffer, cx)
            })
        })
        .await?;
    // Reloading would drop the user's unsaved changes, and without it the buffer doesn't show
    // the agent's.
    if buffer.read_with(cx, |buffer, _| buffer.is_dirty()) {
        return Ok(());
    }
    this.update(cx, |this, cx| {
        this.action_log.update(cx, |log, cx| {
            log.begin_external_agent_edit(buffer.clone(), cx)
        })
    })?;
    let reloaded = reload_from_disk(&project, &buffer, cx).await;
    this.update(cx, |this, cx| {
        this.action_log.update(cx, |log, cx| {
            log.end_external_agent_edit(buffer.clone(), cx);
            if reloaded.is_err() {
                return;
            }
            let text = buffer.read(cx).text();
            let saved = user_saves.get(&buffer).map(|saved| saved.to_string());
            let review_base = match saved {
                Some(_) => None,
                None => review_bases.get(&buffer),
            };
            let old_text = match saved {
                // The user's save is the change we found.
                Some(saved) if saved == text => return,
                Some(saved) => Some(saved),
                None => file.old_text.clone().map(|mut old_text| {
                    LineEnding::normalize(&mut old_text);
                    old_text
                        .strip_prefix('\u{feff}')
                        .map(str::to_owned)
                        .unwrap_or(old_text)
                }),
            };
            if let Some(base) = review_base {
                log.set_external_agent_edit_base(buffer, &base.to_string(), cx);
            } else if log.has_agent_changes(&buffer, cx) {
                // Already under review, from an edit tool that ran alongside the command.
            } else if let Some(old_text) = old_text {
                if old_text != text {
                    log.set_external_agent_edit_base(buffer, &old_text, cx);
                }
            } else {
                log.set_external_agent_created(buffer, cx);
            }
        });
    })?;
    reloaded?;
    Ok(())
}

/// Whether the call may change files without saying which. Edit tools name theirs.
pub(crate) fn may_run_commands(call: &ToolCall) -> bool {
    !matches!(
        call.kind(),
        acp_v2::ToolKind::Read
            | acp_v2::ToolKind::Edit
            | acp_v2::ToolKind::Search
            | acp_v2::ToolKind::Think
            | acp_v2::ToolKind::Fetch
            | acp_v2::ToolKind::SwitchMode
    )
}
