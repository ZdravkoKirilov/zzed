//! Zzed: a thread as plain text, for thread references pasted into another
//! chat, and a registry of the threads that are open right now.
//!
//! The transcript keeps user prompts and agent replies in full, reduces each
//! tool call to one line, and drops thinking. It is capped by trimming the
//! oldest turns first.

use std::fmt::Write as _;

use agent_client_protocol::v2::schema as acp_v2;
use collections::HashMap;
use gpui::{App, Context, Entity, Global, WeakEntity};

use crate::{AcpThread, AgentThreadEntry, AssistantMessageChunk};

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
        let entries = self
            .entries
            .get(..=entry_index)
            .unwrap_or(self.entries.as_slice());
        let mut turns: Vec<String> = Vec::new();
        for entry in entries {
            let text = match entry {
                AgentThreadEntry::UserMessage(message) => {
                    turns.push(String::new());
                    format!("## User\n\n{}\n\n", message.content.to_markdown(cx).trim())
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
                    format!("- [tool: {} — {:?}]\n", label.trim(), tool_call.status())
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

fn tail(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
