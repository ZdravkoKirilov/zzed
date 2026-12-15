//! Zzed: file checkpoints, so rewinding a thread to an earlier prompt also puts back the
//! files the agent changed after it.
//!
//! The thread starts a checkpoint for every prompt. While a checkpoint is the latest one,
//! the first time an agent touches a file we record the file's text (or that it didn't
//! exist yet). Restoring a checkpoint writes back, for every file an agent changed since
//! that prompt, the text from before its first change. Everything goes through project
//! buffers, so it works the same for local and remote (SSH, WSL) projects.

use crate::ActionLog;
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use gpui::{App, Context, Entity, Task};
use language::Buffer;
use project::{Project, ProjectPath};
use text::Rope;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CheckpointId(usize);

#[derive(Default)]
pub(crate) struct Checkpoints {
    next_id: usize,
    list: Vec<Checkpoint>,
}

struct Checkpoint {
    id: CheckpointId,
    files: HashMap<ProjectPath, CheckpointFile>,
}

struct CheckpointFile {
    /// The file's text before the agent's first change in this checkpoint, or `None` if
    /// the file didn't exist.
    content: Option<Rope>,
    /// Whether an agent actually changed the file. An agent reads a file before editing
    /// it, so we record the text on read, but restoring a file it only read could throw
    /// away the user's own later edits.
    edited: bool,
}

impl ActionLog {
    /// Starts a checkpoint: agent changes from now on are undone by restoring it.
    pub fn begin_checkpoint(&mut self) -> CheckpointId {
        let id = CheckpointId(self.checkpoints.next_id);
        self.checkpoints.next_id += 1;
        self.checkpoints.list.push(Checkpoint {
            id,
            files: HashMap::default(),
        });
        id
    }

    /// The files an agent changed since `id` began, that restoring it would put back.
    pub fn checkpoint_changed_files(&self, id: CheckpointId) -> Vec<ProjectPath> {
        let Some(start) = self.checkpoint_index(id) else {
            return Vec::new();
        };
        let mut seen = HashSet::default();
        let mut paths = Vec::new();
        for checkpoint in &self.checkpoints.list[start..] {
            for (path, file) in &checkpoint.files {
                if file.edited && seen.insert(path.clone()) {
                    paths.push(path.clone());
                }
            }
        }
        paths
    }

    pub fn has_checkpoint(&self, id: CheckpointId) -> bool {
        self.checkpoint_index(id).is_some()
    }

    /// Puts every file an agent changed since `id` began back the way it was before the
    /// change. Files the agent created are deleted. Returns the files that were restored.
    pub fn restore_checkpoint(
        &mut self,
        id: CheckpointId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ProjectPath>>> {
        let Some(start) = self.checkpoint_index(id) else {
            return Task::ready(Err(anyhow::anyhow!("checkpoint no longer exists")));
        };
        let mut originals: HashMap<ProjectPath, Option<Rope>> = HashMap::default();
        for checkpoint in &mut self.checkpoints.list[start..] {
            for (path, file) in checkpoint.files.drain() {
                if file.edited {
                    originals.entry(path).or_insert(file.content);
                }
            }
        }

        let project = self.project.clone();
        cx.spawn(async move |_, cx| {
            let mut restored = Vec::new();
            let mut errors = Vec::new();
            for (path, content) in originals {
                let result = match content {
                    Some(content) => restore_file(&project, path.clone(), content, cx).await,
                    None => delete_file(&project, path.clone(), cx).await,
                };
                match result {
                    Ok(()) => restored.push(path),
                    Err(error) => errors.push(format!("{}: {error:#}", path.path.as_unix_str())),
                }
            }
            if !errors.is_empty() {
                anyhow::bail!("couldn't restore {}", errors.join("; "));
            }
            Ok(restored)
        })
    }

    fn checkpoint_index(&self, id: CheckpointId) -> Option<usize> {
        self.checkpoints
            .list
            .iter()
            .position(|checkpoint| checkpoint.id == id)
    }

    /// An agent is about to change `buffer`: remember its current text, unless we already
    /// have the text from before an earlier change in the current checkpoint.
    pub(crate) fn checkpoint_before_agent_edit(
        &mut self,
        buffer: &Entity<Buffer>,
        edited: bool,
        cx: &App,
    ) {
        let Some((path, content)) = buffer_state(buffer, cx) else {
            return;
        };
        let Some(checkpoint) = self.checkpoints.list.last_mut() else {
            return;
        };
        match checkpoint.files.get_mut(&path) {
            Some(file) if file.edited => {}
            Some(file) => {
                file.content = content;
                file.edited = edited;
            }
            None => {
                checkpoint
                    .files
                    .insert(path, CheckpointFile { content, edited });
            }
        }
    }

    /// An agent changed `buffer`, so restoring the current checkpoint should put it back.
    pub(crate) fn checkpoint_agent_edited(&mut self, buffer: &Entity<Buffer>, cx: &App) {
        let Some(file) = buffer.read(cx).file() else {
            return;
        };
        let path = ProjectPath::from_file(file.as_ref(), cx);
        if let Some(file) = self
            .checkpoints
            .list
            .last_mut()
            .and_then(|checkpoint| checkpoint.files.get_mut(&path))
        {
            file.edited = true;
        }
    }

    /// The agent's write landed before we recorded the file, so we recorded its new text.
    /// `base_text` is the text from before the write.
    pub(crate) fn checkpoint_late_agent_edit(
        &mut self,
        buffer: &Entity<Buffer>,
        base_text: &str,
        cx: &App,
    ) {
        let Some((path, current)) = buffer_state(buffer, cx) else {
            return;
        };
        let Some(checkpoint) = self.checkpoints.list.last_mut() else {
            return;
        };
        let file = checkpoint.files.entry(path).or_insert(CheckpointFile {
            content: current.clone(),
            edited: false,
        });
        // When the recorded text differs from the current text, it's from before an
        // earlier change in this checkpoint, and is the one to restore.
        let recorded_current_text = match (&file.content, &current) {
            (Some(recorded), Some(current)) => {
                recorded.len() == current.len() && recorded.to_string() == current.to_string()
            }
            (None, None) => true,
            _ => false,
        };
        if recorded_current_text {
            file.content = Some(Rope::from(base_text));
        }
        file.edited = true;
    }
}

fn buffer_state(buffer: &Entity<Buffer>, cx: &App) -> Option<(ProjectPath, Option<Rope>)> {
    let buffer = buffer.read(cx);
    let file = buffer.file()?;
    let path = ProjectPath::from_file(file.as_ref(), cx);
    let content = file.disk_state().exists().then(|| buffer.as_rope().clone());
    Some((path, content))
}

async fn restore_file(
    project: &Entity<Project>,
    path: ProjectPath,
    content: Rope,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path, cx))
        .await
        .context("opening file")?;
    let unchanged = buffer.read_with(cx, |buffer, _| {
        buffer.file().is_some_and(|file| file.disk_state().exists())
            && !buffer.is_dirty()
            && buffer.as_rope().len() == content.len()
            && buffer.as_rope().to_string() == content.to_string()
    });
    if unchanged {
        return Ok(());
    }
    buffer.update(cx, |buffer, cx| buffer.set_text(content.to_string(), cx));
    project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
        .context("saving file")
}

async fn delete_file(
    project: &Entity<Project>,
    path: ProjectPath,
    cx: &mut gpui::AsyncApp,
) -> Result<()> {
    let delete = project.update(cx, |project, cx| project.delete_file(path, cx));
    match delete {
        Some(delete) => delete.await.context("deleting file"),
        // The file is already gone.
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext};
    use project::{FakeFs, Fs as _};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn setup(
        tree: serde_json::Value,
        cx: &mut TestAppContext,
    ) -> (std::sync::Arc<FakeFs>, Entity<Project>, Entity<ActionLog>) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/dir"), tree).await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        (fs, project, action_log)
    }

    async fn open(
        project: &Entity<Project>,
        name: &str,
        cx: &mut TestAppContext,
    ) -> Entity<Buffer> {
        let path = project
            .read_with(cx, |project, cx| {
                project.find_project_path(format!("dir/{name}"), cx)
            })
            .unwrap();
        project
            .update(cx, |project, cx| project.open_buffer(path, cx))
            .await
            .unwrap()
    }

    async fn agent_writes(
        project: &Entity<Project>,
        action_log: &Entity<ActionLog>,
        buffer: &Entity<Buffer>,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .unwrap();
        cx.run_until_parked();
    }

    async fn restore(
        action_log: &Entity<ActionLog>,
        id: CheckpointId,
        cx: &mut TestAppContext,
    ) -> usize {
        let restored = action_log
            .update(cx, |log, cx| log.restore_checkpoint(id, cx))
            .await
            .unwrap();
        cx.run_until_parked();
        restored.len()
    }

    async fn disk_text(fs: &FakeFs, name: &str) -> Option<String> {
        fs.load(&Path::new(path!("/dir")).join(name)).await.ok()
    }

    #[gpui::test]
    async fn test_restore_puts_back_text_from_before_each_prompt(cx: &mut TestAppContext) {
        let (fs, project, action_log) = setup(json!({"a.txt": "one"}), cx).await;
        let buffer = open(&project, "a.txt", cx).await;

        let first = action_log.update(cx, |log, _| log.begin_checkpoint());
        agent_writes(&project, &action_log, &buffer, "two", cx).await;
        // Keeping the edit doesn't take it out of the checkpoint.
        action_log.update(cx, |log, cx| log.keep_all_edits(None, cx));
        let second = action_log.update(cx, |log, _| log.begin_checkpoint());
        agent_writes(&project, &action_log, &buffer, "three", cx).await;

        assert_eq!(
            action_log.read_with(cx, |log, _| log.checkpoint_changed_files(first).len()),
            1
        );
        assert_eq!(restore(&action_log, second, cx).await, 1);
        assert_eq!(disk_text(&fs, "a.txt").await.as_deref(), Some("two"));
        assert_eq!(restore(&action_log, first, cx).await, 1);
        assert_eq!(disk_text(&fs, "a.txt").await.as_deref(), Some("one"));
        assert!(action_log.read_with(cx, |log, _| log.checkpoint_changed_files(first).is_empty()));
    }

    #[gpui::test]
    async fn test_restore_deletes_created_files_and_skips_files_only_read(cx: &mut TestAppContext) {
        let (fs, project, action_log) = setup(json!({"read.txt": "original"}), cx).await;
        let checkpoint = action_log.update(cx, |log, _| log.begin_checkpoint());

        let read = open(&project, "read.txt", cx).await;
        action_log.update(cx, |log, cx| log.buffer_read(read.clone(), cx));
        // The user's own edit to a file the agent only read stays.
        read.update(cx, |buffer, cx| buffer.set_text("user edit", cx));
        project
            .update(cx, |project, cx| project.save_buffer(read.clone(), cx))
            .await
            .unwrap();

        let created = open(&project, "new.txt", cx).await;
        cx.update(|cx| {
            action_log.update(cx, |log, cx| log.buffer_created(created.clone(), cx));
            created.update(cx, |buffer, cx| buffer.set_text("hello", cx));
            action_log.update(cx, |log, cx| log.buffer_edited(created.clone(), cx));
        });
        project
            .update(cx, |project, cx| project.save_buffer(created.clone(), cx))
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(disk_text(&fs, "new.txt").await.as_deref(), Some("hello"));

        assert_eq!(restore(&action_log, checkpoint, cx).await, 1);
        assert_eq!(disk_text(&fs, "new.txt").await, None);
        assert_eq!(
            disk_text(&fs, "read.txt").await.as_deref(),
            Some("user edit")
        );
    }

    #[gpui::test]
    async fn test_restore_recreates_deleted_files(cx: &mut TestAppContext) {
        let (fs, project, action_log) = setup(json!({"gone.txt": "keep me"}), cx).await;
        let checkpoint = action_log.update(cx, |log, _| log.begin_checkpoint());
        let buffer = open(&project, "gone.txt", cx).await;
        action_log.update(cx, |log, cx| log.will_delete_buffer(buffer.clone(), cx));
        fs.remove_file(
            &Path::new(path!("/dir")).join("gone.txt"),
            Default::default(),
        )
        .await
        .unwrap();
        cx.run_until_parked();

        assert_eq!(restore(&action_log, checkpoint, cx).await, 1);
        assert_eq!(disk_text(&fs, "gone.txt").await.as_deref(), Some("keep me"));
    }

    #[gpui::test]
    async fn test_restore_external_agent_writes(cx: &mut TestAppContext) {
        let (fs, project, action_log) =
            setup(json!({"early.txt": "before", "late.txt": "old"}), cx).await;
        let file = |name: &str| Path::new(path!("/dir")).join(name);
        let checkpoint = action_log.update(cx, |log, _| log.begin_checkpoint());

        // Tracked before the agent's write lands on disk.
        let early = open(&project, "early.txt", cx).await;
        action_log.update(cx, |log, cx| {
            log.begin_external_agent_edit(early.clone(), cx)
        });
        fs.save(&file("early.txt"), &"after".into(), Default::default())
            .await
            .unwrap();
        cx.run_until_parked();
        action_log.update(cx, |log, cx| log.end_external_agent_edit(early.clone(), cx));

        // The write landed before the file was opened, so its text before the write comes
        // from the agent's diff.
        fs.save(&file("late.txt"), &"new".into(), Default::default())
            .await
            .unwrap();
        cx.run_until_parked();
        let late = open(&project, "late.txt", cx).await;
        action_log.update(cx, |log, cx| {
            log.begin_external_agent_edit(late.clone(), cx)
        });
        action_log.update(cx, |log, cx| log.end_external_agent_edit(late.clone(), cx));
        action_log.update(cx, |log, cx| {
            log.set_external_agent_edit_base(late.clone(), "old", cx)
        });
        cx.run_until_parked();

        assert_eq!(restore(&action_log, checkpoint, cx).await, 2);
        assert_eq!(disk_text(&fs, "early.txt").await.as_deref(), Some("before"));
        assert_eq!(disk_text(&fs, "late.txt").await.as_deref(), Some("old"));
    }
}
