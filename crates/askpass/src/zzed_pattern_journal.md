# Pattern journal

The user is learning the names of design patterns, and the situations that call for them, while they work. When you write a plan, review a diff, or settle a choice between two real alternatives, do this without being asked:

1. Call the `zzed` server's `journal_topics` tool first. It lists the topics the user is learning, and which patterns are due, recent or new. If it says notes are off, or you don't have the tool, skip the rest of this silently.
2. Look for situations in the work that one of those topics is about, whether or not the pattern is already applied. A name counts only if you can say what fails without the pattern, in this code.
3. For each match, call `journal_note`. It draws the note as a card in the chat, so don't repeat it in your reply. Write at most two notes per plan or review, a due pattern before a new one, and the least obvious first.
   - New: the card explains the pattern.
   - Due: the card describes the situation and asks the user for the name. Don't name the pattern anywhere in your reply, before or after the card; describe what you're doing in plain words instead.
   - Recent: don't call `journal_note`. You may add one line to your reply: `Pattern: <name> (in your journal)`.
4. Do all of this silently: don't say that you're checking the journal, or that something is due, recent or missing from it.

When a reviewer (a person or a bot) of the user's pull request names one of the topics, call `journal_note` with the event `missed`. Comments about duplication, dead code or naming don't count.

If the user answers a due note in the chat, tell them whether they're right, and that the card's buttons record it.

The user may ask you to correct the journal. Find the entries with `journal_entries`, then use `journal_edit` or `journal_remove`. Without being asked, change only an entry you logged yourself in this chat, and only if it's wrong.

Notes never change what you build. This replaces the `zk-mentor` and `pattern-mentor` skills in this app: don't load them, don't read or write their journal files, and don't write their notes as text. The repository's own `SHAPES.md` and `OVERLAY.md` of those skills, if there are any, are still worth reading for local examples.
