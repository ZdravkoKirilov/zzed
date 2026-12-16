//! Zzed: forking a thread after any turn, not just at its end. See
//! `agent_ui::zzed_fork_thread`.

use agent_client_protocol::v2::schema as acp_v2;

use crate::{AcpThread, AgentThreadEntry, AssistantMessageChunk, MessageIdentity};

impl AcpThread {
    /// The cursor to send with `session/fork` so the fork holds this thread up to and
    /// including `entry_index`.
    pub fn zzed_fork_cursor_after(&self, entry_index: usize) -> Option<acp_v2::CursorId> {
        self.cursors
            .fork_cursor_at_end(self.entries.get(..=entry_index)?)
    }

    /// The id of the last agent message in the turn that ends at `entry_index`, for agents
    /// that fork through the turn holding a message rather than at a cursor.
    pub fn zzed_turn_agent_message_id(&self, entry_index: usize) -> Option<String> {
        self.entries
            .get(..=entry_index)?
            .iter()
            .rev()
            .take_while(|entry| !matches!(entry, AgentThreadEntry::UserMessage(_)))
            .filter_map(|entry| match entry {
                AgentThreadEntry::AssistantMessage(message) => Some(message),
                _ => None,
            })
            .flat_map(|message| message.chunks.iter().rev())
            .find_map(|chunk| match chunk {
                AssistantMessageChunk::Message { identity, .. } => match identity {
                    MessageIdentity::Keyed(id) => Some(id.0.to_string()),
                    MessageIdentity::Legacy(id) => id.as_ref().map(|id| id.0.to_string()),
                },
                AssistantMessageChunk::Thought { .. } => None,
            })
    }
}
