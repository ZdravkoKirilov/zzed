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
//!    the ACP `diff` content, or a path in the raw input).
//! 2. We open each file and tell the action log "an agent is editing this". Until the call
//!    finishes, every change to that buffer counts as the agent's.
//! 3. When the call finishes, we reload the buffer from disk (the watcher may be slower than
//!    the agent) and then end the edit.
//! 4. If the agent's write landed before we had the file open, we rebuild the "before" text
//!    from the agent's own diff, so the edit still shows up for review.

use crate::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, ToolCall, ToolCallContent, ToolCallOrigin,
    ToolCallStatus,
};
use agent_client_protocol::v2::schema as acp_v2;
use collections::HashMap;
use gpui::{Context, Entity, Subscription, Task};
use language::{Buffer, BufferEvent};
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
        let ix = match event {
            AcpThreadEvent::EntryUpdated(ix) => *ix,
            AcpThreadEvent::NewEntry => self.entries.len().saturating_sub(1),
            // A turn ended. Normally every tool call has finished by now; this is a safety
            // net so a file never stays "being edited by the agent" forever.
            AcpThreadEvent::Stopped { .. } => {
                let ids = self.zzed_external_edits.calls.keys().cloned().collect::<Vec<_>>();
                for id in ids {
                    self.zzed_finish_external_edit(&id, cx);
                }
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
        let id = call.id.clone();
        match call.status() {
            ToolCallStatus::Pending
            | ToolCallStatus::InProgress
            | ToolCallStatus::WaitingForConfirmation
            | ToolCallStatus::Paused => {
                // Reopening a thread replays its old tool calls (Claude Code replays edits as
                // pending, then completed). Keep/Reject decisions aren't saved, so tracking
                // them would bring back edits the user already kept. Only track edits made
                // during a live turn; a subagent's turn runs on its parent thread.
                if self.running_turn.is_none() && self.parent_session_id.is_none() {
                    return;
                }
                for path in edited_paths(call) {
                    self.zzed_begin_external_edit(id.clone(), path, cx);
                }
            }
            ToolCallStatus::Completed
            | ToolCallStatus::Failed
            | ToolCallStatus::Canceled
            | ToolCallStatus::Rejected => self.zzed_finish_external_edit(&id, cx),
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
                        this.action_log.update(cx, |log, cx| {
                            log.begin_external_agent_edit(buffer, cx)
                        });
                    }
                    // The tool call finished while the file was loading, so the agent's
                    // write is probably already in the buffer we just loaded.
                    (Ok(buffer), None) => this.zzed_rebuild_base_from_diff(&id, &path, buffer, cx),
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
        let Some(files) = self.zzed_external_edits.calls.remove(id) else {
            return;
        };
        for (path, state) in files {
            // Files still loading are handled when they finish loading.
            let FileState::Tracking(buffer) = state else {
                continue;
            };
            // Pick up the agent's final write now, rather than waiting for the file
            // watcher. Skip it if the user has unsaved changes, so we never drop them.
            let reload = buffer.update(cx, |buffer, cx| {
                (!buffer.is_dirty()).then(|| buffer.reload(cx))
            });
            let id = id.clone();
            cx.spawn(async move |this, cx| {
                if let Some(reload) = reload {
                    reload.await.ok();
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
        let pairs = edit_pairs(call, path);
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
                            if new.is_empty() { 0 } else { text.matches(new.as_str()).count() },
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

/// Whether `text` still holds the text from before the edit: its old snippet is there
/// and its new one isn't.
fn write_not_landed(text: &str, old: &str, new: &str) -> bool {
    let (old, new) = (old.trim_end(), new.trim_end());
    !old.is_empty() && old != new && text.contains(old) && !text.contains(new)
}

/// The files a tool call edits, or nothing if it doesn't look like an edit.
fn edited_paths(call: &ToolCall) -> Vec<PathBuf> {
    let diff_paths = call
        .content()
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::LegacyDiff { source, .. } => Some(source.path.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !matches!(call.kind(), acp_v2::ToolKind::Edit) && diff_paths.is_empty() {
        return Vec::new();
    }

    let mut paths = call
        .locations
        .iter()
        .map(|location| location.path.clone())
        .chain(diff_paths)
        .collect::<Vec<_>>();

    // Last resort: a path in the raw input. Only once the call is running, because some
    // agents (Claude Code) stream their input and the path may still be half-written.
    if paths.is_empty() && matches!(call.status(), ToolCallStatus::InProgress) {
        if let Some(input) = call.raw_input.as_ref().and_then(|input| input.as_object()) {
            for key in ["file_path", "filePath", "path", "target_file"] {
                if let Some(path) = input.get(key).and_then(|value| value.as_str()) {
                    paths.push(PathBuf::from(path));
                }
            }
        }
    }

    let mut seen = collections::HashSet::default();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

/// (old text, new text) pairs from the agent's ACP diffs that describe its change to `path`.
fn edit_pairs(call: &ToolCall, path: &PathBuf) -> Vec<(Option<String>, String)> {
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
            Some(("use std::{".to_string(), "// test comment\nuse std::{".to_string()))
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
        assert_eq!(raw_input_pair(Some(&claude_code), Path::new("/repo/other.rs")), None);
        assert_eq!(raw_input_pair(Some(&serde_json::json!({"path": "/repo/src/main.rs"})), path), None);
        assert_eq!(raw_input_pair(None, path), None);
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
