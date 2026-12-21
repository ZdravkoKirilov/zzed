//! Zzed: a thread as plain text, for thread references pasted into another
//! chat, and a registry of the threads that are open right now.
//!
//! The transcript keeps user prompts and agent replies in full, reduces each
//! tool call to one line, and drops thinking. It is capped by trimming the
//! oldest turns first.

use std::fmt::Write as _;
use std::ops::Range;

use agent_client_protocol::v2::schema as acp_v2;
use collections::HashMap;
use gpui::{App, Context, Entity, Global, WeakEntity};

use itertools::Itertools as _;

use crate::{
    AcpThread, AgentThreadEntry, AssistantMessageChunk, Plan, PlanContent, ToolCallContent,
};

/// The most transcript text a thread reference adds to a prompt.
pub const ZZED_MAX_TRANSCRIPT_BYTES: usize = 40 * 1024;

#[derive(Default)]
struct ZzedLiveThreads {
    threads: HashMap<acp_v2::SessionId, WeakEntity<AcpThread>>,
}

impl Global for ZzedLiveThreads {}

pub(crate) fn register_live_thread(session_id: &acp_v2::SessionId, cx: &mut Context<AcpThread>) {
    let thread = cx.weak_entity();
    let live_threads = cx.default_global::<ZzedLiveThreads>();
    live_threads
        .threads
        .retain(|_, thread| thread.upgrade().is_some());
    live_threads.threads.insert(session_id.clone(), thread);
}

/// The open thread for `session_id`, wherever it's shown (agent panel,
/// background, a tab), if any.
pub fn zzed_live_thread(session_id: &acp_v2::SessionId, cx: &App) -> Option<Entity<AcpThread>> {
    cx.try_global::<ZzedLiveThreads>()?
        .threads
        .get(session_id)?
        .upgrade()
}

impl AcpThread {
    pub fn zzed_condensed_transcript(&self, cx: &App) -> String {
        self.zzed_condensed_transcript_through(
            self.entries.len().saturating_sub(1),
            ZZED_MAX_TRANSCRIPT_BYTES,
            cx,
        )
    }

    /// The condensed transcript of the entries up to and including `entry_index`, keeping
    /// the most recent turns that fit in `max_bytes`.
    pub fn zzed_condensed_transcript_through(
        &self,
        entry_index: usize,
        max_bytes: usize,
        cx: &App,
    ) -> String {
        let turns = self.zzed_transcript_turns(self.zzed_entries_through(entry_index), None, cx);
        self.zzed_assemble_transcript(&turns, max_bytes)
    }

    /// What a chat forked into another agent at `entry_index` starts with: the whole
    /// earlier chat with trimmed tool output and the todo list, plus its latest images.
    pub fn zzed_fork_handover(&self, entry_index: usize, cx: &App) -> ZzedForkHandover {
        let entries = self.zzed_entries_through(entry_index);
        let mut detail = ForkDetail {
            tool_outputs: fork_tool_outputs(entries, cx),
            images: Vec::new(),
        };
        let turns = self.zzed_transcript_turns(entries, Some(&mut detail), cx);
        let mut transcript = self.zzed_assemble_transcript(&turns, usize::MAX);

        // The plan is only the agent's current one, which may describe turns after an
        // earlier fork point.
        let forks_at_latest_turn = !self
            .entries
            .iter()
            .skip(entry_index.saturating_add(1))
            .any(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)));
        if forks_at_latest_turn && let Some(plan) = self.plan() {
            let todo_list = plan_markdown(plan, cx);
            if !todo_list.trim().is_empty() {
                writeln!(transcript, "## Todo list\n\n{}\n", todo_list.trim()).ok();
            }
        }

        let mut images = detail.images;
        let older_images = images.len().saturating_sub(ZZED_FORK_MAX_IMAGES);
        let images = images.split_off(older_images);
        if !images.is_empty() {
            writeln!(
                transcript,
                "(The last {} image(s) of this thread are attached below, oldest first.)",
                images.len()
            )
            .ok();
        }
        ZzedForkHandover { transcript, images }
    }

    /// The entries of each turn: a user message and everything up to the next one.
    pub fn zzed_turn_ranges(&self) -> Vec<Range<usize>> {
        let mut starts: Vec<usize> = self
            .entries
            .iter()
            .positions(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
            .collect();
        // Whatever the agent sent before the first message belongs to that turn.
        if let Some(first) = starts.first_mut() {
            *first = 0;
        }
        let ends = starts
            .iter()
            .skip(1)
            .copied()
            .chain([self.entries.len()])
            .collect::<Vec<_>>();
        starts
            .into_iter()
            .zip(ends)
            .map(|(start, end)| start..end)
            .collect()
    }

    /// One turn as cloud sync uploads it: like a fork handover, with trimmed tool output,
    /// and without images.
    pub fn zzed_turn_transcript(&self, turn: Range<usize>, max_bytes: usize, cx: &App) -> String {
        let entries = self.entries.get(turn).unwrap_or_default();
        let mut detail = ForkDetail {
            tool_outputs: fork_tool_outputs(entries, cx),
            images: Vec::new(),
        };
        let text = self
            .zzed_transcript_turns(entries, Some(&mut detail), cx)
            .concat();
        trim_middle(&text, max_bytes)
    }

    fn zzed_entries_through(&self, entry_index: usize) -> &[AgentThreadEntry] {
        self.entries
            .get(..=entry_index)
            .unwrap_or(self.entries.as_slice())
    }

    fn zzed_transcript_turns(
        &self,
        entries: &[AgentThreadEntry],
        mut fork_detail: Option<&mut ForkDetail>,
        cx: &App,
    ) -> Vec<String> {
        let mut turns: Vec<String> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let text = match entry {
                AgentThreadEntry::UserMessage(message) => {
                    turns.push(String::new());
                    let mut text =
                        format!("## User\n\n{}\n\n", message.content.to_markdown(cx).trim());
                    if let Some(detail) = fork_detail.as_deref_mut() {
                        for block in message.content.source_blocks() {
                            if matches!(block, acp_v2::ContentBlock::Image(_)) {
                                detail.images.push(block.clone());
                                text.push_str("[image]\n\n");
                            }
                        }
                    }
                    text
                }
                AgentThreadEntry::AssistantMessage(message) => {
                    let reply = message
                        .chunks
                        .iter()
                        .filter_map(|chunk| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                Some(block.to_markdown(cx))
                            }
                            AssistantMessageChunk::Thought { .. } => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if reply.trim().is_empty() {
                        continue;
                    }
                    format!("## Assistant\n\n{}\n\n", reply.trim())
                }
                AgentThreadEntry::ToolCall(tool_call) => {
                    let label = tool_call.label.read(cx).source().replace('\n', " ");
                    let mut text =
                        format!("- [tool: {} — {:?}]\n", label.trim(), tool_call.status());
                    if let Some(detail) = fork_detail.as_deref_mut() {
                        if let Some(output) = detail.tool_outputs.remove(&index) {
                            write!(text, "\n```\n{output}\n```\n\n").ok();
                        }
                        for content in tool_call.content() {
                            if let Some(image) = tool_image(content) {
                                detail.images.push(image.clone());
                                text.push_str("  [image]\n");
                            }
                        }
                    }
                    text
                }
                AgentThreadEntry::SessionMessage(message) => message.to_markdown(cx),
                AgentThreadEntry::Elicitation(_) | AgentThreadEntry::ContextCompaction(_) => {
                    continue;
                }
            };
            match turns.last_mut() {
                Some(turn) => turn.push_str(&text),
                None => turns.push(text),
            }
        }
        turns
    }

    fn zzed_assemble_transcript(&self, turns: &[String], max_bytes: usize) -> String {
        let title = self.title().unwrap_or_else(|| "Untitled thread".into());
        let mut kept: Vec<&str> = Vec::new();
        let mut kept_bytes: usize = 0;
        for turn in turns.iter().rev() {
            if kept_bytes.saturating_add(turn.len()) > max_bytes {
                if kept.is_empty() {
                    // A single turn over the cap keeps its end.
                    kept.push(tail(turn, max_bytes));
                }
                break;
            }
            kept_bytes += turn.len();
            kept.push(turn);
        }
        let omitted = turns.len() - kept.len();

        let mut transcript = String::new();
        writeln!(transcript, "# Earlier thread: {title}\n").ok();
        if omitted > 0 {
            writeln!(transcript, "({omitted} earlier turns omitted)\n").ok();
        }
        if kept.is_empty() {
            transcript.push_str("(This thread has no messages yet.)\n");
        }
        for turn in kept.iter().rev() {
            transcript.push_str(turn);
        }
        transcript
    }
}

/// What a chat forked into another agent starts with: the earlier chat as text, and
/// its most recent images as ACP image blocks.
pub struct ZzedForkHandover {
    pub transcript: String,
    pub images: Vec<acp_v2::ContentBlock>,
}

/// The most of one tool call's output a fork hands over.
const ZZED_FORK_TOOL_OUTPUT_BYTES: usize = 2 * 1024;
/// The most tool output a fork hands over in all, spent on the most recent calls first.
const ZZED_FORK_TOOL_OUTPUT_BUDGET: usize = 64 * 1024;
/// The most images a fork attaches, keeping the most recent.
const ZZED_FORK_MAX_IMAGES: usize = 4;

struct ForkDetail {
    tool_outputs: HashMap<usize, String>,
    images: Vec<acp_v2::ContentBlock>,
}

fn tool_image(content: &ToolCallContent) -> Option<&acp_v2::ContentBlock> {
    match content {
        ToolCallContent::ContentBlock { block, .. } => match &block.source {
            Some(image @ acp_v2::ContentBlock::Image(_)) => Some(image),
            _ => None,
        },
        _ => None,
    }
}

/// Each tool call's trimmed output by entry index, for as many of the latest calls as
/// fit the overall budget.
fn fork_tool_outputs(entries: &[AgentThreadEntry], cx: &App) -> HashMap<usize, String> {
    let mut outputs = HashMap::default();
    let mut remaining = ZZED_FORK_TOOL_OUTPUT_BUDGET;
    for (index, entry) in entries.iter().enumerate().rev() {
        let AgentThreadEntry::ToolCall(tool_call) = entry else {
            continue;
        };
        let output = tool_call
            .content()
            .iter()
            .filter(|content| tool_image(content).is_none())
            .map(|content| content.to_markdown(cx))
            .filter(|text| !text.trim().is_empty())
            .join("\n\n");
        let output = output.trim();
        if output.is_empty() {
            continue;
        }
        let output = trim_middle(output, ZZED_FORK_TOOL_OUTPUT_BYTES);
        if output.len() > remaining {
            break;
        }
        remaining -= output.len();
        outputs.insert(index, output);
    }
    outputs
}

fn plan_markdown(plan: &Plan, cx: &App) -> String {
    match &plan.content {
        PlanContent::Items(entries) => entries
            .iter()
            .map(|entry| {
                let mark = match entry.source.status {
                    acp_v2::PlanEntryStatus::Completed => "[x]",
                    acp_v2::PlanEntryStatus::InProgress => "[~]",
                    acp_v2::PlanEntryStatus::Cancelled => "[-]",
                    _ => "[ ]",
                };
                format!("- {mark} {}", entry.source.content.replace('\n', " "))
            })
            .join("\n"),
        PlanContent::Markdown { markdown, .. } => markdown.read(cx).source().to_string(),
    }
}

/// Keeps the start and end of `text`, where a command's invocation and its result
/// usually are.
fn trim_middle(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let half = max_bytes / 2;
    format!(
        "{}\n… (output trimmed) …\n{}",
        head(text, half),
        tail(text, half)
    )
}

fn head(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn tail(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
