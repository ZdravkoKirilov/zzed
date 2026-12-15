//! Zzed: Review, Keep and Reject for agents that write files to disk themselves.
//!
//! Zed's review UI (the edits bar with Review, Keep and Reject) is driven by the thread's
//! [`ActionLog`](action_log::ActionLog). Agents like Gemini CLI save files through Zed
//! (`fs/write_text_file`), so the action log sees every edit. Droid, Claude Code, Codex and
//! Amp write to disk directly. Zed only notices when its file watcher reloads the buffer,
//! and a reload looks like the user's own edit, so nothing shows up for review.
//!
//! This module closes that gap for any agent:
//!
//! 1. When an edit tool call starts, we work out which files it touches (from `locations`,
//!    the ACP `diff` content, or an apply_patch / unified diff in the input or output).
//! 2. We open each file and tell the action log "an agent is editing this". Until the call
//!    finishes, every change to that buffer counts as the agent's.
//! 3. When the call finishes, we reload the buffer from disk (the watcher may be slower than
//!    the agent) and then end the edit.
//! 4. If the agent's write landed before we had the file open, we rebuild the "before" text
//!    from the agent's own diff, so the edit still shows up for review.
//!
//! It also turns patch text (Amp sends `kind: "other"` with an apply_patch input and a JSON
//! summary holding a unified diff) into real diff cards.

use crate::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, PreparedToolCallContent, ToolCall,
    ToolCallContent, ToolCallOrigin, ToolCallStatus, ToolCallText,
};
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use collections::HashMap;
use gpui::{Context, Entity};
use language::Buffer;
use std::path::PathBuf;

/// The files that running tool calls are editing.
#[derive(Default)]
pub(crate) struct ExternalEdits {
    calls: HashMap<acp_v2::ToolCallId, HashMap<PathBuf, FileState>>,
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

        self.zzed_add_patch_diff_cards(ix, cx);

        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        match call.status() {
            ToolCallStatus::Pending
            | ToolCallStatus::InProgress
            | ToolCallStatus::WaitingForConfirmation
            | ToolCallStatus::Paused => {
                for path in edited_paths(call, cx) {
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
        let mut base = buffer.read(cx).text();
        let mut changed = false;
        for (old, new) in edit_pairs(call, path, cx) {
            let old = old.unwrap_or_default();
            if old == new {
                continue;
            }
            if base == new {
                // The diff holds the whole file (Gemini-style).
                base = old;
                changed = true;
            } else if !new.is_empty() && base.matches(new.as_str()).count() == 1 {
                // The diff holds only the changed snippet: put the old snippet back.
                base = base.replacen(new.as_str(), &old, 1);
                changed = true;
            }
        }
        if changed {
            self.action_log.update(cx, |log, cx| {
                log.set_external_agent_edit_base(buffer, &base, cx)
            });
        }
    }

    /// Agents like Amp describe edits as patch text instead of ACP diffs. Turn that text
    /// into real diff cards, one per file, and drop Amp's raw JSON summary.
    fn zzed_add_patch_diff_cards(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get(ix) else {
            return;
        };
        if call.diffs().next().is_some()
            || call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }))
        {
            return;
        }
        let files = patch_files(call, cx);
        if files.is_empty() {
            return;
        }
        let languages = self.project.read(cx).languages().clone();
        let cards = files
            .into_iter()
            .filter(|file| file.kind != PatchFileKind::Delete && !file.hunks.is_empty())
            .map(|file| {
                let old = file.hunks.iter().map(|hunk| hunk.old.as_str()).collect::<String>();
                let new = file.hunks.iter().map(|hunk| hunk.new.as_str()).collect::<String>();
                let mut diff = acp_v1::Diff::new(file.path, new);
                if file.kind != PatchFileKind::Add {
                    diff = diff.old_text(old);
                }
                ToolCallContent::from_prepared(
                    PreparedToolCallContent::LegacyDiff(diff),
                    &languages,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        if cards.is_empty() {
            return;
        }
        let Some(AgentThreadEntry::ToolCall(call)) = self.entries.get_mut(ix) else {
            return;
        };
        let summaries = call
            .structured_content
            .iter()
            .map(|content| {
                content_text(content, cx).is_some_and(|text| parse_amp_summary(&text).is_some())
            })
            .collect::<Vec<_>>();
        let mut summaries = summaries.into_iter();
        call.structured_content
            .retain(|_| !summaries.next().unwrap_or(false));
        call.structured_content.extend(cards);
        cx.emit(AcpThreadEvent::EntryUpdated(ix));
    }
}

/// The files a tool call edits, or nothing if it doesn't look like an edit.
fn edited_paths(call: &ToolCall, cx: &gpui::App) -> Vec<PathBuf> {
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

/// (old text, new text) pairs that describe the call's change to `path`.
fn edit_pairs(call: &ToolCall, path: &PathBuf, cx: &gpui::App) -> Vec<(Option<String>, String)> {
    let mut pairs = call
        .content()
        .iter()
        .filter_map(|content| match content {
            ToolCallContent::LegacyDiff { source, .. } if &source.path == path => {
                Some((source.old_text.clone(), source.new_text.clone()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    // Cards we built from patch text join all hunks into one snippet, which won't be found
    // in the file. Use the separate hunks instead.
    for file in patch_files(call, cx) {
        if &file.path == path && file.kind == PatchFileKind::Update {
            pairs.extend(
                file.hunks
                    .into_iter()
                    .map(|hunk| (Some(hunk.old), hunk.new)),
            );
        }
    }
    pairs
}

/// The plain text of a text content item.
fn content_text(content: &ToolCallContent, cx: &gpui::App) -> Option<String> {
    match content {
        ToolCallContent::Text { fragments, .. } => Some(ToolCallText::join(fragments)),
        ToolCallContent::ContentBlock { block, .. } => Some(block.to_markdown(cx).to_string()),
        _ => None,
    }
}

/// Patches found in the tool call's input (apply_patch text) or output (Amp's JSON summary,
/// or a plain unified diff).
fn patch_files(call: &ToolCall, cx: &gpui::App) -> Vec<PatchFile> {
    // The output describes what really happened, so prefer it to the input.
    for content in call.content() {
        let Some(text) = content_text(content, cx) else {
            continue;
        };
        if let Some(diffs) = parse_amp_summary(&text) {
            let files = diffs
                .iter()
                .flat_map(|diff| parse_patch(diff))
                .collect::<Vec<_>>();
            if !files.is_empty() {
                return files;
            }
        }
        if looks_like_patch(&text) {
            let files = parse_patch(&text);
            if !files.is_empty() {
                return files;
            }
        }
    }

    let input_texts = match call.raw_input.as_ref() {
        Some(serde_json::Value::String(text)) => vec![text.as_str()],
        Some(serde_json::Value::Object(input)) => ["patchText", "patch", "input", "diff"]
            .iter()
            .filter_map(|key| input.get(*key).and_then(|value| value.as_str()))
            .collect(),
        _ => Vec::new(),
    };
    for text in input_texts {
        if looks_like_patch(text) {
            let files = parse_patch(text);
            if !files.is_empty() {
                return files;
            }
        }
    }
    Vec::new()
}

/// Amp's edit result is a JSON string: `{summary, files: [{uri, type, diff}]}`.
/// Returns the unified diffs it holds.
fn parse_amp_summary(text: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let files = value.get("files")?.as_array()?;
    let diffs = files
        .iter()
        .filter_map(|file| file.get("diff")?.as_str().map(str::to_string))
        .collect::<Vec<_>>();
    (!diffs.is_empty()).then_some(diffs)
}

fn looks_like_patch(text: &str) -> bool {
    text.contains("*** Begin Patch") || (text.contains("\n+++ ") && text.contains("\n@@"))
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

/// Parses both the apply_patch format (`*** Update File: path`, used by Codex-style tools
/// and Amp) and unified diffs (`--- a/path`, `+++ b/path`).
fn parse_patch(text: &str) -> Vec<PatchFile> {
    let mut files: Vec<PatchFile> = Vec::new();
    let lines = text.lines().collect::<Vec<_>>();
    let mut in_hunk = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;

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
            && let Some(new_path) = lines.get(i).and_then(|next| next.strip_prefix("+++ "))
        {
            i += 1;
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
        let hunk = file.hunks.last_mut().unwrap();
        let (prefix, rest) = line.split_at(line.len().min(1));
        match prefix {
            "+" => {
                hunk.new.push_str(rest);
                hunk.new.push('\n');
            }
            "-" => {
                hunk.old.push_str(rest);
                hunk.old.push('\n');
            }
            " " | "" => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_amp_apply_patch() {
        let files = parse_patch(
            "*** Begin Patch\n*** Update File: /tmp/notes.md\n@@\n - first item\n+- second item\n*** End Patch",
        );
        assert_eq!(
            files,
            vec![PatchFile {
                path: PathBuf::from("/tmp/notes.md"),
                kind: PatchFileKind::Update,
                hunks: vec![Hunk {
                    old: "- first item\n".into(),
                    new: "- first item\n- second item\n".into(),
                }],
            }]
        );
    }

    #[test]
    fn parses_amp_unified_summary() {
        let summary = r#"{"summary":"update","files":[{"uri":"file:///tmp/notes.md","type":"update","diff":"Index: /tmp/notes.md\n===================================================================\n--- /tmp/notes.md\n+++ /tmp/notes.md\n@@ -1,3 +1,4 @@\n # Notes\n \n - first item\n+- second item\n"}]}"#;
        let diffs = parse_amp_summary(summary).unwrap();
        let files = parse_patch(&diffs[0]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, PathBuf::from("/tmp/notes.md"));
        assert_eq!(files[0].hunks[0].old, "# Notes\n\n- first item\n");
        assert_eq!(files[0].hunks[0].new, "# Notes\n\n- first item\n- second item\n");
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
}
