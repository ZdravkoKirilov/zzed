use super::*;

impl ActionLog {
    /// Zzed: an agent that writes files to disk itself (instead of through Zed) is about
    /// to edit `buffer`. Until [`Self::end_external_agent_edit`] is called, every change
    /// to the buffer counts as the agent's, so Review, Keep and Reject work for it.
    pub fn begin_external_agent_edit(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        if let Some(linked_action_log) = &self.linked_action_log {
            linked_action_log.update(cx, |log, cx| {
                log.begin_external_agent_edit(buffer.clone(), cx)
            });
        }
        if !self.tracked_buffers.contains_key(&buffer) {
            let exists_on_disk = buffer
                .read(cx)
                .file()
                .is_some_and(|file| file.disk_state().exists());
            // A file that doesn't exist yet is one the agent is about to create.
            self.track_buffer_internal(buffer.clone(), !exists_on_disk, cx);
        }
        *self.external_agent_edits.entry(buffer).or_default() += 1;
    }

    /// Zzed: the external agent's edit of `buffer` is over. Call this after reloading the
    /// buffer from disk, so the agent's final write has been credited to it.
    pub fn end_external_agent_edit(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        if let Some(linked_action_log) = &self.linked_action_log {
            linked_action_log.update(cx, |log, cx| {
                log.end_external_agent_edit(buffer.clone(), cx)
            });
        }
        if let Some(count) = self.external_agent_edits.get_mut(&buffer) {
            *count -= 1;
            if *count == 0 {
                self.external_agent_edits.remove(&buffer);
            }
        }
        // We guessed this was a new file, but the agent never wrote it: stop tracking,
        // or it would show up as an empty created file.
        let never_created = buffer
            .read(cx)
            .file()
            .is_some_and(|file| !file.disk_state().exists());
        if never_created
            && let Some(tracked_buffer) = self.tracked_buffers.get(&buffer)
            && matches!(
                tracked_buffer.status,
                TrackedBufferStatus::Created {
                    existing_file_content: None
                }
            )
        {
            self.tracked_buffers.remove(&buffer);
        }
        cx.notify();
    }

    /// Zzed: the agent's write reached the buffer before we started tracking it, so it
    /// was taken for the user's. Record `base_text` as the text before the agent's edit,
    /// so the difference shows up for review again.
    pub fn set_external_agent_edit_base(
        &mut self,
        buffer: Entity<Buffer>,
        base_text: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(linked_action_log) = &self.linked_action_log {
            linked_action_log.update(cx, |log, cx| {
                log.set_external_agent_edit_base(buffer.clone(), base_text, cx)
            });
        }
        let tracked_buffer = self.track_buffer_internal(buffer, false, cx);
        tracked_buffer.diff_base = Rope::from(base_text);
        tracked_buffer.schedule_diff_update(ChangeAuthor::Agent, cx);
        cx.notify();
    }

    /// Zzed: the external agent created this file, and we only found out afterwards. Track it
    /// as a new file, so rejecting it deletes it.
    pub fn set_external_agent_created(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        if let Some(linked_action_log) = &self.linked_action_log {
            linked_action_log.update(cx, |log, cx| {
                log.set_external_agent_created(buffer.clone(), cx)
            });
        }
        let tracked_buffer = self.track_buffer_internal(buffer, false, cx);
        tracked_buffer.status = TrackedBufferStatus::Created {
            existing_file_content: None,
        };
        tracked_buffer.diff_base = Rope::default();
        tracked_buffer.schedule_diff_update(ChangeAuthor::Agent, cx);
        cx.notify();
    }

    /// Zzed: the buffers with agent changes to review, with the text each is compared to.
    pub fn external_agent_edit_bases(&self, cx: &App) -> HashMap<Entity<Buffer>, Rope> {
        self.tracked_buffers
            .iter()
            .filter(|(buffer, tracked)| {
                !matches!(tracked.status, TrackedBufferStatus::Deleted)
                    && self.has_agent_changes(buffer, cx)
            })
            .map(|(buffer, tracked)| (buffer.clone(), tracked.diff_base.clone()))
            .collect()
    }

    /// Zzed: whether the buffer's text differs from the text the agent started from, that
    /// is, whether there's an agent change for the user to review. Unlike the review diff,
    /// this doesn't wait for a background diff to finish.
    pub fn has_agent_changes(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.tracked_buffers.get(buffer).is_some_and(|tracked| {
            let text = buffer.read(cx).as_rope();
            tracked.diff_base.len() != text.len()
                || tracked.diff_base.to_string() != text.to_string()
        })
    }
}
