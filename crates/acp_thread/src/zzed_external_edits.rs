//! Zzed: Review, Keep and Reject for agents that write files to disk themselves.
//!
//! Zed's review UI (the edits bar with Review, Keep and Reject) is driven by the thread's
//! [`ActionLog`](action_log::ActionLog). Agents like Gemini CLI save files through Zed
//! (`fs/write_text_file`), so the action log sees every edit. Droid and Claude Code write to
//! disk directly. Zed only notices when its file watcher reloads the buffer, and a reload
//! looks like the user's own edit, so nothing shows up for review.
//!
//! This module closes that gap:
//!
//! 1. When an edit tool call starts, we work out which files it touches (from `locations`,
//!    the ACP `diff` content (v1 old/new text, or a v2 patch), a unified diff or apply_patch
//!    text in the tool's input or output, or a path in the raw input).
//! 2. We open each file and tell the action log "an agent is editing this". Until the call
//!    finishes, every change to that buffer counts as the agent's.
//! 3. When the call finishes, we reload the buffer from disk (the watcher may be slower than
//!    the agent) and then end the edit.
//! 4. If the agent's write landed before we had the file open, we rebuild the "before" text
//!    from the agent's own diff, so the edit still shows up for review.
//!
//! Some tools (Droid's ApplyPatch, Amp's edit_file) report their change as patch text rather
//! than an ACP diff. We turn that text into diff cards, so the call shows the change instead
//! of the raw output.

use crate::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, PreparedToolCallContent, ToolCall,
    ToolCallContent, ToolCallOrigin, ToolCallStatus, ToolCallText,
    zzed_shell_edits::may_run_commands,
};
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use collections::{HashMap, HashSet};
use gpui::{App, AsyncApp, Context, Entity, Subscription, Task};
use language::{Buffer, BufferEvent};
use project::Project;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// How long to keep crediting a file to the agent while waiting for a write that the agent
/// reported before it reached the disk.
const LATE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The files that running tool calls are editing.
#[derive(Default)]
pub(crate) struct ExternalEdits {
    calls: HashMap<acp_v2::ToolCallId, HashMap<PathBuf, FileState>>,
    /// Calls whose edit is over. Agents keep sending updates for a finished call, and a call
    /// first seen already finished is tracked once, not on every update.
    finished: HashSet<acp_v2::ToolCallId>,
    /// Files whose agent write hadn't reached the buffer when the tool call finished.
    /// Ends on the buffer's next reload from disk, or after [`LATE_WRITE_TIMEOUT`].
    late_writes: HashMap<PathBuf, LateWrite>,
}

struct LateWrite {
    buffer: Entity<Buffer>,
    _reloaded: Subscription,
    _timeout: Task<()>,
}

enum FileState {
    /// Zed is still loading the file into a buffer.
    Opening,
    /// The action log is crediting this buffer's changes to the agent.
    Tracking(Entity<Buffer>),
}

impl AcpThread {
    /// Called for every event this thread emits (see the subscription in `AcpThread::new`).
    pub(crate) fn zzed_handle_external_edit_event(
        &mut self,
        event: &AcpThreadEvent,
        cx: &mut Context<Self>,
    ) {
        // Reopening a thread replays its old tool calls (Claude Code replays edits as
        // pending, then completed). Keep/Reject decisions aren't saved, so tracking them
        // would bring back edits the user already kept. Only track edits made during a live
        // turn; a subagent's turn runs on its parent thread. ACP v2 agents report their own
        // activity instead of running a turn here.
        let live_turn = self.running_turn.is_some()
            || self.activity.in_progress()
            || self.parent_session_id.is_some();
        if live_turn && !matches!(event, AcpThreadEvent::Stopped { .. }) {
            self.zzed_begin_shell_tracking(cx);
        }
        let ix = match event {
            AcpThreadEvent::EntryUpdated(ix) => *ix,
            AcpThreadEvent::NewEntry => self.entries.len().saturating_sub(1),
            // A turn ended. Normally every tool call has finished by now; this is a safety
            // net so a file never stays "being edited by the agent" forever.
            AcpThreadEvent::Stopped { .. } => {
                let ids = self
                    .zzed_external_edits
                    .calls
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                for id in ids {
                    self.zzed_finish_external_edit(&id, cx);
                }
                self.zzed_end_shell_tracking(cx);
                return;
            }
            _ => return,
        };
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        // Zed's own agent edits buffers directly and already reports to the action log.
        if call.origin == ToolCallOrigin::Native {
            return;
        }
        self.zzed_add_patch_diff_cards(ix, cx);
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        let id = call.id.clone();
        let status = call.status();
        let names_files = !edited_paths(call, cx).is_empty();
        if live_turn && !names_files && may_run_commands(call) {
            self.zzed_handle_shell_command(id.clone(), status, cx);
        }
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        match status {
            ToolCallStatus::Pending
            | ToolCallStatus::InProgress
            | ToolCallStatus::WaitingForConfirmation
            | ToolCallStatus::Paused => {
                if !live_turn {
                    return;
                }
                for path in edited_paths(call, cx) {
                    self.zzed_begin_external_edit(id.clone(), path, cx);
                }
            }
            ToolCallStatus::Completed
            | ToolCallStatus::Failed
            | ToolCallStatus::Canceled
            | ToolCallStatus::Rejected => {
                // A fast tool (Droid's ApplyPatch) can reach us already completed. Open its
                // files now; once they load, the edit is credited from the tool's diff.
                let first_seen = !self.zzed_external_edits.calls.contains_key(&id)
                    && !self.zzed_external_edits.finished.contains(&id);
                if live_turn && first_seen && status == ToolCallStatus::Completed {
                    for path in edited_paths(call, cx) {
                        self.zzed_begin_external_edit(id.clone(), path, cx);
                    }
                }
                self.zzed_finish_external_edit(&id, cx);
            }
        }
    }

    fn zzed_begin_external_edit(
        &mut self,
        id: acp_v2::ToolCallId,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self
            .zzed_external_edits
            .calls
            .get(&id)
            .is_some_and(|files| files.contains_key(&path))
        {
            return;
        }
        // Files outside the project's folders can't be opened or reviewed.
        let Some(project_path) = self.project.read(cx).find_project_path(&path, cx) else {
            return;
        };
        self.zzed_external_edits
            .calls
            .entry(id.clone())
            .or_default()
            .insert(path.clone(), FileState::Opening);

        let open = self
            .project
            .update(cx, |project, cx| project.open_buffer(project_path, cx));
        cx.spawn(async move |this, cx| {
            let buffer = open.await;
            this.update(cx, |this, cx| {
                let state = this
                    .zzed_external_edits
                    .calls
                    .get_mut(&id)
                    .and_then(|files| files.get_mut(&path));
                match (buffer, state) {
                    (Ok(buffer), Some(state)) => {
                        *state = FileState::Tracking(buffer.clone());
                        this.action_log
                            .update(cx, |log, cx| log.begin_external_agent_edit(buffer, cx));
                    }
                    // The tool call finished while the file was loading. Over SSH the buffer
                    // may have been opened before the agent's write (for a new file, opened
                    // empty), so credit and reload it like a call that finished normally.
                    (Ok(buffer), None) => {
                        this.action_log.update(cx, |log, cx| {
                            log.begin_external_agent_edit(buffer.clone(), cx)
                        });
                        this.zzed_finish_file_edit(id.clone(), path, buffer, cx);
                    }
                    (Err(error), Some(_)) => {
                        log::warn!("zzed: can't open {path:?} to track agent edits: {error:#}");
                        if let Some(files) = this.zzed_external_edits.calls.get_mut(&id) {
                            files.remove(&path);
                        }
                    }
                    (Err(_), None) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    fn zzed_finish_external_edit(&mut self, id: &acp_v2::ToolCallId, cx: &mut Context<Self>) {
        self.zzed_external_edits.finished.insert(id.clone());
        let Some(files) = self.zzed_external_edits.calls.remove(id) else {
            return;
        };
        for (path, state) in files {
            // Files still loading are handled when they finish loading.
            let FileState::Tracking(buffer) = state else {
                continue;
            };
            self.zzed_finish_file_edit(id.clone(), path, buffer, cx);
        }
    }

    /// Ends the agent's edit of one file whose buffer the action log is crediting to it.
    fn zzed_finish_file_edit(
        &mut self,
        id: acp_v2::ToolCallId,
        path: PathBuf,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        // A watcher can miss the agent creating the file (inotify over SSH does), which
        // leaves the buffer looking unsaved and the worktree without the file. Rescan it.
        let refresh = self.project.update(cx, |project, cx| {
            project.worktree_store().update(cx, |store, cx| {
                store.zzed_refresh_if_not_on_disk(&buffer, cx)
            })
        });
        let project = self.project.clone();
        cx.spawn(async move |this, cx| {
            if let Err(error) = refresh.await {
                log::warn!("zzed: couldn't rescan {path:?} after an agent edit: {error:#}");
            }
            // Pick up the agent's final write now, rather than waiting for the file
            // watcher. Skip it if the user has unsaved changes, so we never drop them.
            // `Buffer::reload` only reads local files; the project also reloads a remote
            // (SSH, WSL) buffer from the remote server's disk.
            let is_dirty = buffer.read_with(cx, |buffer, _| buffer.is_dirty());
            if !is_dirty && let Err(error) = reload_from_disk(&project, &buffer, cx).await {
                log::warn!("zzed: couldn't reload {path:?} after an agent edit: {error:#}");
            }
            this.update(cx, |this, cx| {
                this.action_log.update(cx, |log, cx| {
                    log.end_external_agent_edit(buffer.clone(), cx)
                });
                this.zzed_rebuild_base_from_diff(&id, &path, buffer, cx);
            })
            .ok();
        })
        .detach();
    }

    /// If the agent's change to `path` reached the buffer before we started tracking it,
    /// the action log took it for the user's edit. Undo the agent's diff on the current
    /// text to get the text from before the edit, and hand that to the action log.
    fn zzed_rebuild_base_from_diff(
        &mut self,
        id: &acp_v2::ToolCallId,
        path: &PathBuf,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        let Some((_, call)) = self.tool_call(id) else {
            return;
        };
        if !matches!(call.status(), ToolCallStatus::Completed) {
            return;
        }
        // Tracking worked: the action log already has the text from before the edit.
        if self.action_log.read(cx).has_agent_changes(&buffer, cx) {
            return;
        }
        let text = buffer.read(cx).text();
        // The tool's own old/new strings are the exact text it replaced, so try them first.
        // Only fall back to the ACP diff if they don't match, so no edit is undone twice.
        let mut base = raw_input_pair(call.raw_input.as_ref(), path)
            .and_then(|(old, new)| undo_snippet(&text, &old, &new));
        let pairs = edit_pairs(call, path, cx);
        if base.is_none() {
            let mut undone_text = text.clone();
            let mut changed = false;
            for (old, new) in &pairs {
                let old = old.as_deref().unwrap_or_default();
                if old == new {
                    continue;
                }
                if let Some(undone) = undo_snippet(&undone_text, old, new) {
                    undone_text = undone;
                    changed = true;
                }
            }
            base = changed.then_some(undone_text);
        }
        let Some(base) = base else {
            // The agent reported the edit before its write reached the file: the buffer still
            // holds the old text. Keep crediting the buffer to the agent until the file
            // watcher reloads it.
            let raw_pair = raw_input_pair(call.raw_input.as_ref(), path);
            let write_pending = raw_pair
                .iter()
                .map(|(old, new)| (old.as_str(), new.as_str()))
                .chain(
                    pairs
                        .iter()
                        .map(|(old, new)| (old.as_deref().unwrap_or_default(), new.as_str())),
                )
                .any(|(old, new)| write_not_landed(&text, old, new));
            if write_pending {
                self.zzed_await_late_write(path.clone(), buffer, cx);
                return;
            }
            if !pairs.is_empty() {
                let details = pairs
                    .iter()
                    .map(|(old, new)| {
                        let old = old.as_deref().unwrap_or_default();
                        format!(
                            "old ({} bytes) {:?}, new ({} bytes) {:?}, found {} times",
                            old.len(),
                            old.chars().take(120).collect::<String>(),
                            new.len(),
                            new.chars().take(120).collect::<String>(),
                            if new.is_empty() {
                                0
                            } else {
                                text.matches(new.as_str()).count()
                            },
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                log::warn!("zzed: couldn't credit agent edit to {path:?}: {details}");
            }
            return;
        };
        self.action_log.update(cx, |log, cx| {
            log.set_external_agent_edit_base(buffer, &base, cx)
        });
    }
}

impl AcpThread {
    /// Tools that report their change as patch text (a unified diff, or a JSON result
    /// holding one) get a diff card per file, like tools that send ACP diffs, instead of
    /// showing the raw text.
    fn zzed_add_patch_diff_cards(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        let has_diff = |call: &ToolCall| {
            call.content().iter().any(|content| {
                matches!(
                    content,
                    ToolCallContent::Diff(_)
                        | ToolCallContent::LegacyDiff { .. }
                        | ToolCallContent::DiffPatch { .. }
                )
            })
        };
        let mut cards = Vec::new();
        if !has_diff(call) {
            let files = patch_files(call, cx);
            let languages = self.project.read(cx).languages().clone();
            for file in files {
                if file.kind == PatchFileKind::Delete || file.hunks.is_empty() {
                    continue;
                }
                let old = file
                    .hunks
                    .iter()
                    .map(|hunk| hunk.old.as_str())
                    .collect::<String>();
                let new = file
                    .hunks
                    .iter()
                    .map(|hunk| hunk.new.as_str())
                    .collect::<String>();
                let mut diff = acp_v1::Diff::new(file.path, new);
                if file.kind != PatchFileKind::Add {
                    diff = diff.old_text(old);
                }
                cards.push(ToolCallContent::from_prepared(
                    PreparedToolCallContent::LegacyDiff(diff),
                    &languages,
                    cx,
                ));
            }
        }
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get_mut(ix) else {
            return;
        };
        let added_cards = !cards.is_empty();
        call.structured_content.extend(cards);
        // With diff cards in place, a JSON result listing the same diffs only repeats them.
        let had_diff = added_cards || has_diff(call);
        let content_len = call.structured_content.len();
        if had_diff {
            call.structured_content.retain(|content| {
                !content_text(content, cx).is_some_and(|text| is_patch_result(&text))
            });
        }
        if added_cards || call.structured_content.len() != content_len {
            cx.emit(AcpThreadEvent::EntryUpdated(ix));
        }
    }

    fn zzed_await_late_write(
        &mut self,
        path: PathBuf,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        if self.zzed_external_edits.late_writes.contains_key(&path) {
            return;
        }
        self.action_log.update(cx, |log, cx| {
            log.begin_external_agent_edit(buffer.clone(), cx)
        });
        let reloaded = cx.subscribe(&buffer, {
            let path = path.clone();
            move |this, _, event, cx| {
                if matches!(event, BufferEvent::Reloaded) {
                    this.zzed_end_late_write(&path, cx);
                }
            }
        });
        let timeout = cx.spawn({
            let path = path.clone();
            async move |this, cx| {
                cx.background_executor().timer(LATE_WRITE_TIMEOUT).await;
                this.update(cx, |this, cx| this.zzed_end_late_write(&path, cx))
                    .ok();
            }
        });
        self.zzed_external_edits.late_writes.insert(
            path,
            LateWrite {
                buffer,
                _reloaded: reloaded,
                _timeout: timeout,
            },
        );
    }

    fn zzed_end_late_write(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(late_write) = self.zzed_external_edits.late_writes.remove(path) else {
            return;
        };
        self.action_log.update(cx, |log, cx| {
            log.end_external_agent_edit(late_write.buffer, cx)
        });
    }
}

/// Reloads a buffer the agent wrote to. The file watcher noticing the same write starts its
/// own reload, which cancels ours, so try again: returning early would end the agent's edit
/// before its text arrives.
pub(crate) async fn reload_from_disk(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> anyhow::Result<()> {
    let mut attempts = 3;
    loop {
        attempts -= 1;
        let reload = project.update(cx, |project, cx| {
            project.reload_buffers(HashSet::from_iter([buffer.clone()]), true, cx)
        });
        match reload.await {
            Ok(_) => return Ok(()),
            Err(error) if attempts == 0 => return Err(error),
            Err(_) => {}
        }
    }
}

/// Whether `text` still holds the text from before the edit: its old snippet is there
/// and its new one isn't, or for a new file, it's still empty.
fn write_not_landed(text: &str, old: &str, new: &str) -> bool {
    let (old, new) = (old.trim_end(), new.trim_end());
    if old == new {
        return false;
    }
    // A file the agent creates: its buffer is still empty.
    if old.is_empty() {
        return text.trim().is_empty();
    }
    text.contains(old) && !text.contains(new)
}

/// The files a tool call edits, or nothing if it doesn't look like an edit.
fn edited_paths(call: &ToolCall, cx: &App) -> Vec<PathBuf> {
    let diff_paths = call
        .content()
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::LegacyDiff { source, .. } => Some(source.path.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let patch_paths = patch_files(call, cx)
        .into_iter()
        .map(|file| file.path)
        .collect::<Vec<_>>();
    let is_edit = matches!(call.kind(), acp_v2::ToolKind::Edit)
        || !diff_paths.is_empty()
        || !patch_paths.is_empty();
    if !is_edit {
        return Vec::new();
    }

    let mut paths = call
        .locations
        .iter()
        .map(|location| location.path.clone())
        .chain(diff_paths)
        .chain(patch_paths)
        .collect::<Vec<_>>();

    // Last resort: a path in the raw input. Not while the call is pending, because some
    // agents (Claude Code) stream their input and the path may still be half-written.
    if paths.is_empty() && !matches!(call.status(), ToolCallStatus::Pending) {
        if let Some(input) = call.raw_input.as_ref().and_then(|input| input.as_object()) {
            for key in ["file_path", "filePath", "path", "target_file"] {
                if let Some(path) = input.get(key).and_then(|value| value.as_str()) {
                    paths.push(PathBuf::from(path));
                }
            }
        }
    }

    let mut seen = HashSet::default();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

/// (old text, new text) pairs that describe the call's change to `path`.
fn edit_pairs(call: &ToolCall, path: &PathBuf, cx: &App) -> Vec<(Option<String>, String)> {
    // A patch's hunks are each found in the file on their own. The diff cards we build from
    // a patch join its hunks, so they wouldn't be; use the hunks instead.
    let mut hunks = Vec::new();
    for file in patch_files(call, cx) {
        if &file.path != path {
            continue;
        }
        match file.kind {
            PatchFileKind::Update => hunks.extend(
                file.hunks
                    .into_iter()
                    .map(|hunk| (Some(hunk.old), hunk.new)),
            ),
            PatchFileKind::Add => {
                hunks.push((None, file.hunks.into_iter().map(|hunk| hunk.new).collect()))
            }
            PatchFileKind::Delete => {}
        }
    }
    if !hunks.is_empty() {
        return hunks;
    }
    call.content()
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::LegacyDiff { source, .. } if &source.path == path => {
                Some((source.old_text.clone(), source.new_text.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The plain text of a text content item.
fn content_text(content: &ToolCallContent, cx: &App) -> Option<String> {
    match content {
        ToolCallContent::Text { fragments, .. } => Some(ToolCallText::join(fragments)),
        ToolCallContent::ContentBlock { block, .. } => Some(block.to_markdown(cx).to_string()),
        _ => None,
    }
}

/// The files a tool call's patch text changes: an ACP v2 diff (Claude Code sends these over
/// ACP v2), or a unified diff or apply_patch text in its output (plain, or in a JSON result
/// with a `files` list) or in its input.
fn patch_files(call: &ToolCall, cx: &App) -> Vec<PatchFile> {
    let v2_files = call
        .content()
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::DiffPatch { source, .. } => Some(v2_diff_files(source)),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    if !v2_files.is_empty() {
        return v2_files;
    }
    // The output describes what really happened, so prefer it to the input.
    if let Some(output) = call.raw_output.as_ref() {
        let files = patch_files_in_value(output);
        if !files.is_empty() {
            return files;
        }
    }
    for content in call.content() {
        if let Some(text) = content_text(content, cx) {
            let files = patch_files_in_text(&text);
            if !files.is_empty() {
                return files;
            }
        }
    }
    let input_texts = match call.raw_input.as_ref() {
        Some(serde_json::Value::String(text)) => vec![text.as_str()],
        Some(serde_json::Value::Object(input)) => ["patch", "patchText", "input", "diff"]
            .iter()
            .filter_map(|key| input.get(*key).and_then(|value| value.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    input_texts
        .into_iter()
        .filter(|text| looks_like_patch(text))
        .map(parse_patch)
        .find(|files| !files.is_empty())
        .unwrap_or_default()
}

/// The files an ACP v2 diff changes. Its structured changes give the absolute paths; its
/// patch text (if any) gives the hunks, but names files relative to the repository
/// (`a/src/main.rs`), so match them by suffix.
fn v2_diff_files(diff: &acp_v2::Diff) -> Vec<PatchFile> {
    let mut patched = diff
        .patch
        .as_ref()
        .map(|patch| parse_patch(&patch.text))
        .unwrap_or_default();
    let single_file = diff.changes.len() == 1 && patched.len() == 1;
    let mut files = Vec::new();
    for change in &diff.changes {
        let (path, kind) = match &change.operation {
            acp_v2::DiffChangeOperation::Add(change) => (&change.path.0, PatchFileKind::Add),
            acp_v2::DiffChangeOperation::Modify(change) => (&change.path.0, PatchFileKind::Update),
            acp_v2::DiffChangeOperation::Delete(change) => (&change.path.0, PatchFileKind::Delete),
            acp_v2::DiffChangeOperation::Move(change)
            | acp_v2::DiffChangeOperation::Copy(change) => (&change.path.0, PatchFileKind::Update),
            _ => continue,
        };
        let patched_ix = if single_file {
            Some(0)
        } else {
            patched.iter().position(|file| {
                (file.path.is_absolute() && &file.path == path)
                    || (!file.path.as_os_str().is_empty() && path.ends_with(&file.path))
            })
        };
        let hunks = patched_ix
            .map(|ix| patched.remove(ix).hunks)
            .unwrap_or_default();
        files.push(PatchFile {
            path: path.clone(),
            kind,
            hunks,
        });
    }
    files
}

fn patch_files_in_value(value: &serde_json::Value) -> Vec<PatchFile> {
    match value {
        serde_json::Value::String(text) => patch_files_in_text(text),
        serde_json::Value::Object(_) => patch_files_in_json(value),
        _ => Vec::new(),
    }
}

/// Patch text, or a JSON result holding patches. Tool output shown as Markdown may wrap
/// the JSON in a code fence.
fn patch_files_in_text(text: &str) -> Vec<PatchFile> {
    let trimmed = text.trim();
    let json = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim_end().strip_suffix("```"))
        .unwrap_or(trimmed);
    if let Ok(value @ serde_json::Value::Object(_)) = serde_json::from_str(json.trim()) {
        return patch_files_in_json(&value);
    }
    if looks_like_patch(text) {
        parse_patch(text)
    } else {
        Vec::new()
    }
}

/// A JSON tool result listing the changed files, each with a unified diff:
/// `{"files": [{"file_path" | "path" | "uri": ..., "diff": ...}]}` (Droid's ApplyPatch,
/// Amp's edit_file). The diff's own headers may not name the file (`--- previous`,
/// `+++ current`), so the entry's path wins.
fn patch_files_in_json(value: &serde_json::Value) -> Vec<PatchFile> {
    let Some(entries) = value.get("files").and_then(|files| files.as_array()) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries {
        let Some(diff) = entry.get("diff").and_then(|diff| diff.as_str()) else {
            continue;
        };
        let path = ["file_path", "filePath", "path", "uri"]
            .iter()
            .find_map(|key| entry.get(*key).and_then(|value| value.as_str()))
            .map(|path| path.strip_prefix("file://").unwrap_or(path));
        let mut parsed = parse_patch(diff);
        if parsed.is_empty()
            && let Some(path) = path
        {
            // Bare hunks, without file headers.
            parsed = parse_patch(&format!("*** Update File: {path}\n{diff}"));
        }
        let operation = ["display_operation", "type", "operation"]
            .iter()
            .find_map(|key| entry.get(*key).and_then(|value| value.as_str()));
        let kind = match operation {
            Some("create" | "add") => Some(PatchFileKind::Add),
            Some("delete") => Some(PatchFileKind::Delete),
            _ => None,
        };
        for mut file in parsed {
            if let Some(path) = path {
                file.path = PathBuf::from(path);
            }
            if let Some(kind) = kind {
                file.kind = kind;
            }
            files.push(file);
        }
    }
    files
}

/// Whether `text` is a JSON tool result listing file diffs.
fn is_patch_result(text: &str) -> bool {
    text.trim_start().starts_with(['{', '`']) && !patch_files_in_text(text).is_empty()
}

fn looks_like_patch(text: &str) -> bool {
    text.contains("*** Begin Patch")
        || text.contains("*** Update File: ")
        || (text.contains("+++ ") && text.contains("\n@@"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchFileKind {
    Add,
    Update,
    Delete,
}

#[derive(Debug, PartialEq)]
struct PatchFile {
    path: PathBuf,
    kind: PatchFileKind,
    hunks: Vec<Hunk>,
}

/// One block of changed lines: the lines before (context and removed) and after (context
/// and added), each ending with a newline.
#[derive(Debug, Default, PartialEq)]
struct Hunk {
    old: String,
    new: String,
}

/// Parses both the apply_patch format (`*** Update File: path`, used by Codex-style tools,
/// Droid and Amp) and unified diffs (`--- a/path`, `+++ b/path`).
fn parse_patch(text: &str) -> Vec<PatchFile> {
    let mut files: Vec<PatchFile> = Vec::new();
    let lines = text.lines().collect::<Vec<_>>();
    let mut in_hunk = false;
    let mut index = 0;
    while let Some(&line) = lines.get(index) {
        index += 1;

        let mut start_file = |path: &str, kind| {
            files.push(PatchFile {
                path: PathBuf::from(path.trim()),
                kind,
                hunks: Vec::new(),
            });
        };
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            start_file(path, PatchFileKind::Update);
            in_hunk = false;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            start_file(path, PatchFileKind::Add);
            in_hunk = true;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            start_file(path, PatchFileKind::Delete);
            in_hunk = false;
            continue;
        }
        // A unified diff file header: `--- old` followed by `+++ new`.
        if let Some(old_path) = line.strip_prefix("--- ")
            && let Some(new_path) = lines.get(index).and_then(|next| next.strip_prefix("+++ "))
        {
            index += 1;
            let clean = |path: &str| {
                let path = path.split('\t').next().unwrap_or(path).trim();
                path.strip_prefix("a/")
                    .or_else(|| path.strip_prefix("b/"))
                    .unwrap_or(path)
                    .to_string()
            };
            let (old_path, new_path) = (clean(old_path), clean(new_path));
            if new_path == "/dev/null" {
                start_file(&old_path, PatchFileKind::Delete);
            } else if old_path == "/dev/null" {
                start_file(&new_path, PatchFileKind::Add);
            } else {
                start_file(&new_path, PatchFileKind::Update);
            }
            in_hunk = false;
            continue;
        }
        if line.starts_with("***") || line.starts_with("\\ ") {
            // *** Begin Patch, *** End Patch, *** End of File, \ No newline at end of file
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if line.starts_with("@@") {
            file.hunks.push(Hunk::default());
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            // Headers like `Index:`, `===`, `diff --git`, `index abc..def`.
            continue;
        }
        if file.hunks.is_empty() {
            file.hunks.push(Hunk::default());
        }
        let Some(hunk) = file.hunks.last_mut() else {
            continue;
        };
        let mut chars = line.chars();
        let prefix = chars.next();
        let rest = chars.as_str();
        match prefix {
            Some('+') => {
                hunk.new.push_str(rest);
                hunk.new.push('\n');
            }
            Some('-') => {
                hunk.old.push_str(rest);
                hunk.old.push('\n');
            }
            Some(' ') | None => {
                hunk.old.push_str(rest);
                hunk.old.push('\n');
                hunk.new.push_str(rest);
                hunk.new.push('\n');
            }
            _ => in_hunk = false,
        }
    }
    files
}

/// The old and new text from an edit tool's input, if it edits `path`: Droid sends
/// `old_str`/`new_str`, Claude Code `old_string`/`new_string`.
fn raw_input_pair(raw_input: Option<&serde_json::Value>, path: &Path) -> Option<(String, String)> {
    let input = raw_input?.as_object()?;
    let string = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| input.get(*key).and_then(|value| value.as_str()))
    };
    let input_path = string(&["file_path", "filePath", "path"])?;
    if Path::new(input_path) != path {
        return None;
    }
    let old = string(&["old_str", "old_string"])?;
    let new = string(&["new_str", "new_string"])?;
    (old != new).then(|| (old.to_string(), new.to_string()))
}

/// Undo one agent edit on `base`: the text after the edit becomes the text before it.
/// Agents report diffs differently (the whole file, a snippet, with or without the
/// trailing newline, with CRLF line endings), so try each shape in turn.
fn undo_snippet(base: &str, old: &str, new: &str) -> Option<String> {
    if base == new {
        return Some(old.to_string());
    }
    let replace_once = |old: &str, new: &str| {
        (!new.is_empty() && base.matches(new).count() == 1).then(|| base.replacen(new, old, 1))
    };
    replace_once(old, new)
        .or_else(|| replace_once(old.trim_end(), new.trim_end()))
        .or_else(|| replace_once(&old.replace("\r\n", "\n"), &new.replace("\r\n", "\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_input_pair_reads_droid_and_claude_code_inputs() {
        let path = Path::new("/repo/src/main.rs");
        let droid = serde_json::json!({
            "file_path": "/repo/src/main.rs",
            "old_str": "use std::{",
            "new_str": "// test comment\nuse std::{",
        });
        assert_eq!(
            raw_input_pair(Some(&droid), path),
            Some((
                "use std::{".to_string(),
                "// test comment\nuse std::{".to_string()
            ))
        );
        let claude_code = serde_json::json!({
            "file_path": "/repo/src/main.rs",
            "old_string": "a",
            "new_string": "b",
        });
        assert_eq!(
            raw_input_pair(Some(&claude_code), path),
            Some(("a".to_string(), "b".to_string()))
        );
        assert_eq!(
            raw_input_pair(Some(&claude_code), Path::new("/repo/other.rs")),
            None
        );
        assert_eq!(
            raw_input_pair(
                Some(&serde_json::json!({"path": "/repo/src/main.rs"})),
                path
            ),
            None
        );
        assert_eq!(raw_input_pair(None, path), None);
    }

    const DROID_SIDEBAR_PATH: &str = "/home/gosho/projects/worktrees/awe-labs/pearl-coral/awe-labs/apps/codashi/app/components/workspace/workspace-sidebar.css";

    fn droid_apply_patch_output() -> serde_json::Value {
        serde_json::json!({
            "success": true,
            "files": [{
                "file_path": DROID_SIDEBAR_PATH,
                "display_operation": "update",
                "diff": "--- previous\t\n+++ current\t\n@@ -164,7 +164,6 @@\n     .item {\n       padding: 4px;\n       &.active {\n-        background: var(--bg-raised);\n         color: var(--color-neon-cyan);\n       }\n     }\n",
            }],
        })
    }

    #[test]
    fn reads_droid_apply_patch_output() {
        let files = patch_files_in_value(&droid_apply_patch_output());
        assert_eq!(
            files,
            vec![PatchFile {
                path: PathBuf::from(DROID_SIDEBAR_PATH),
                kind: PatchFileKind::Update,
                hunks: vec![Hunk {
                    old: "    .item {\n      padding: 4px;\n      &.active {\n        background: var(--bg-raised);\n        color: var(--color-neon-cyan);\n      }\n    }\n".into(),
                    new: "    .item {\n      padding: 4px;\n      &.active {\n        color: var(--color-neon-cyan);\n      }\n    }\n".into(),
                }],
            }]
        );

        // The same result as a JSON string, and as the Markdown the thread shows for it.
        let text = droid_apply_patch_output().to_string();
        assert_eq!(
            patch_files_in_value(&serde_json::Value::String(text.clone())),
            files
        );
        let markdown = format!(
            "```json\n{}\n```",
            serde_json::to_string_pretty(&droid_apply_patch_output()).expect("json")
        );
        assert_eq!(patch_files_in_text(&markdown), files);
        assert!(is_patch_result(&text));
        assert!(is_patch_result(&markdown));
        assert!(!is_patch_result("{\"success\": true}"));
        assert!(!is_patch_result("Done."));
    }

    #[test]
    fn droid_hunk_undoes_the_edit() {
        let files = patch_files_in_value(&droid_apply_patch_output());
        let hunk = &files[0].hunks[0];
        let before = "a {}\n    .item {\n      padding: 4px;\n      &.active {\n        background: var(--bg-raised);\n        color: var(--color-neon-cyan);\n      }\n    }\nb {}\n";
        let after = "a {}\n    .item {\n      padding: 4px;\n      &.active {\n        color: var(--color-neon-cyan);\n      }\n    }\nb {}\n";
        assert_eq!(
            undo_snippet(after, &hunk.old, &hunk.new),
            Some(before.to_string())
        );
        assert!(write_not_landed(before, &hunk.old, &hunk.new));
    }

    #[test]
    fn reads_droid_apply_patch_input() {
        let input = format!(
            "*** Begin Patch\n*** Update File: {DROID_SIDEBAR_PATH}\n@@\n       &.active {{\n-        background: var(--bg-raised);\n         color: var(--color-neon-cyan);\n       }}\n*** End Patch"
        );
        assert!(looks_like_patch(&input));
        let files = parse_patch(&input);
        assert_eq!(
            files,
            vec![PatchFile {
                path: PathBuf::from(DROID_SIDEBAR_PATH),
                kind: PatchFileKind::Update,
                hunks: vec![Hunk {
                    old: "      &.active {\n        background: var(--bg-raised);\n        color: var(--color-neon-cyan);\n      }\n".into(),
                    new: "      &.active {\n        color: var(--color-neon-cyan);\n      }\n".into(),
                }],
            }]
        );
    }

    #[test]
    fn reads_json_results_by_path_or_uri() {
        let amp = serde_json::json!({
            "summary": "update",
            "files": [{
                "uri": "file:///tmp/notes.md",
                "type": "update",
                "diff": "Index: /tmp/notes.md\n===================================================================\n--- /tmp/notes.md\n+++ /tmp/notes.md\n@@ -1,3 +1,4 @@\n # Notes\n \n - first item\n+- second item\n",
            }],
        });
        let files = patch_files_in_value(&amp);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("/tmp/notes.md"));
        assert_eq!(files[0].hunks[0].old, "# Notes\n\n- first item\n");
        assert_eq!(
            files[0].hunks[0].new,
            "# Notes\n\n- first item\n- second item\n"
        );

        let created = serde_json::json!({
            "files": [{"path": "/repo/new.txt", "display_operation": "create", "diff": "@@ -0,0 +1 @@\n+hello\n"}],
        });
        let files = patch_files_in_value(&created);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("/repo/new.txt"));
        assert_eq!(files[0].kind, PatchFileKind::Add);
        assert_eq!(files[0].hunks[0].new, "hello\n");
    }

    #[test]
    fn reads_acp_v2_diffs() {
        let path = "/home/gosho/projects/worktrees/awe-labs/pearl-coral/awe-labs/apps/codashi/app/routes/use-analysis-result-tracking.ts";
        let modified = acp_v2::Diff::new(vec![acp_v2::DiffChange::modify(PathBuf::from(path))])
            .with_patch(acp_v2::DiffPatch::new(
                "diff --git a/apps/codashi/app/routes/use-analysis-result-tracking.ts b/apps/codashi/app/routes/use-analysis-result-tracking.ts\n--- a/apps/codashi/app/routes/use-analysis-result-tracking.ts\n+++ b/apps/codashi/app/routes/use-analysis-result-tracking.ts\n@@ -56,3 +56,3 @@\n   // comment\n-  const properties = {\n+  const isFirst = true;\n } else {\n",
            ));
        let files = v2_diff_files(&modified);
        assert_eq!(
            files,
            vec![PatchFile {
                path: PathBuf::from(path),
                kind: PatchFileKind::Update,
                hunks: vec![Hunk {
                    old: "  // comment\n  const properties = {\n} else {\n".into(),
                    new: "  // comment\n  const isFirst = true;\n} else {\n".into(),
                }],
            }]
        );

        // Several files: hunks go to the change whose path ends with the patch's path.
        let several = acp_v2::Diff::new(vec![
            acp_v2::DiffChange::add(PathBuf::from("/repo/src/new.rs")),
            acp_v2::DiffChange::modify(PathBuf::from("/repo/src/main.rs")),
        ])
        .with_patch(acp_v2::DiffPatch::new(
            "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old\n+new\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+hello\n",
        ));
        let files = v2_diff_files(&several);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, PathBuf::from("/repo/src/new.rs"));
        assert_eq!(files[0].kind, PatchFileKind::Add);
        assert_eq!(files[0].hunks[0].new, "hello\n");
        assert_eq!(files[1].path, PathBuf::from("/repo/src/main.rs"));
        assert_eq!(files[1].hunks[0].old, "old\n");
        assert_eq!(files[1].hunks[0].new, "new\n");

        // No patch text: the paths are still known.
        let bare = acp_v2::Diff::new(vec![acp_v2::DiffChange::modify(PathBuf::from(path))]);
        assert_eq!(v2_diff_files(&bare)[0].path, PathBuf::from(path));
    }

    #[test]
    fn parses_git_diff_add_and_delete() {
        let files = parse_patch(
            "diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1 @@\n+fn main() {}\ndiff --git a/old.rs b/old.rs\n--- a/old.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n",
        );
        assert_eq!(files[0].path, PathBuf::from("new.rs"));
        assert_eq!(files[0].kind, PatchFileKind::Add);
        assert_eq!(files[0].hunks[0].new, "fn main() {}\n");
        assert_eq!(files[1].path, PathBuf::from("old.rs"));
        assert_eq!(files[1].kind, PatchFileKind::Delete);
    }

    #[test]
    fn parse_patch_handles_multibyte_lines() {
        let files = parse_patch("*** Update File: a.txt\n@@\n-é\n+ü\nébc\n");
        assert_eq!(files[0].hunks[0].old, "é\n");
        assert_eq!(files[0].hunks[0].new, "ü\n");
    }

    #[test]
    fn write_not_landed_detects_a_buffer_still_holding_the_old_text() {
        let old = "pub mod agent_registry_store;";
        let new = "// test comment\npub mod agent_registry_store;";
        let before = "pub mod agent_registry_store;\npub mod other;\n";
        let after = "// test comment\npub mod agent_registry_store;\npub mod other;\n";
        assert!(write_not_landed(before, old, new));
        assert!(!write_not_landed(after, old, new));
        assert!(!write_not_landed("unrelated\n", old, new));
        assert!(!write_not_landed(before, "", new));
        assert!(write_not_landed("", "", new));
        assert!(!write_not_landed(new, "", new));
    }

    #[test]
    fn undo_snippet_whole_file() {
        assert_eq!(
            undo_snippet("a\nb\n", "a\n", "a\nb\n"),
            Some("a\n".to_string())
        );
    }

    #[test]
    fn undo_snippet_exact_snippet() {
        assert_eq!(
            undo_snippet("one\ntwo changed\nthree\n", "two\n", "two changed\n"),
            Some("one\ntwo\nthree\n".to_string())
        );
    }

    #[test]
    fn undo_snippet_trailing_whitespace() {
        assert_eq!(
            undo_snippet("one\ntwo changed\nthree\n", "two\n\n", "two changed\n\n"),
            Some("one\ntwo\nthree\n".to_string())
        );
    }

    #[test]
    fn undo_snippet_crlf() {
        assert_eq!(
            undo_snippet(
                "one\ntwo changed\nthree\n",
                "one\r\ntwo\r\n",
                "one\r\ntwo changed\r\n"
            ),
            Some("one\ntwo\nthree\n".to_string())
        );
    }

    #[test]
    fn undo_snippet_not_found_or_ambiguous() {
        assert_eq!(undo_snippet("x\nx\n", "y", "x"), None);
        assert_eq!(undo_snippet("abc", "y", "zzz"), None);
        assert_eq!(undo_snippet("abc", "y", ""), None);
    }
}
