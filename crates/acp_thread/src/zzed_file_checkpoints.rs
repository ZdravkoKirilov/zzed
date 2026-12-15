//! Zzed: every user message starts a file checkpoint in the thread's action log, so the
//! files agents changed after it can be put back. See `action_log::zzed_checkpoints`.

use crate::{AcpThread, AgentThreadEntry};
use anyhow::{Result, anyhow};
use gpui::{App, Context, Task};
use project::ProjectPath;

impl AcpThread {
    pub(crate) fn zzed_begin_checkpoint(&mut self, entry_index: usize, cx: &mut Context<Self>) {
        let checkpoint = self.action_log.update(cx, |log, _| log.begin_checkpoint());
        if let Some(AgentThreadEntry::UserMessage(message)) = self.entries.get_mut(entry_index) {
            message.checkpoint = Some(checkpoint);
        }
    }

    /// The files agents changed since the user message at `entry_index`, which
    /// [`Self::restore_checkpoint`] would put back.
    pub fn checkpoint_changed_files(&self, entry_index: usize, cx: &App) -> Vec<ProjectPath> {
        let Some(checkpoint) = self
            .entries
            .get(entry_index)
            .and_then(|entry| entry.user_message())
            .and_then(|message| message.checkpoint)
        else {
            return Vec::new();
        };
        self.action_log
            .read(cx)
            .checkpoint_changed_files(checkpoint)
    }

    /// Puts the files agents changed since the user message at `entry_index` back the way
    /// they were before it. The conversation is left as it is, so this works for agents
    /// that can't rewind their history. Returns how many files were restored.
    pub fn restore_checkpoint(
        &mut self,
        entry_index: usize,
        cx: &mut Context<Self>,
    ) -> Task<Result<usize>> {
        let Some(checkpoint) = self
            .entries
            .get(entry_index)
            .and_then(|entry| entry.user_message())
            .and_then(|message| message.checkpoint)
        else {
            return Task::ready(Err(anyhow!("this message has no checkpoint")));
        };
        let restore = self
            .action_log
            .update(cx, |log, cx| log.restore_checkpoint(checkpoint, cx));
        cx.spawn(async move |this, cx| {
            let restored = restore.await?;
            this.update(cx, |_, cx| cx.notify())?;
            Ok(restored.len())
        })
    }
}
