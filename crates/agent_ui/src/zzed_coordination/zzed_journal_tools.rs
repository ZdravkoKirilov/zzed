//! Zzed: tools that let an agent write notes in the user's pattern journal
//! while it plans and reviews.

use super::*;
use crate::zzed_pattern_journal::{
    EntryEdit, EventKind, JournalEvent, LOGGED_ENTRY, NoteOutcome, PatternJournal, Standing,
    refresh_curriculum, repo_name,
};

/// Sent when an agent connects, so it knows when to use the tools.
pub(super) fn instructions(cx: &App) -> Option<String> {
    let is_on = pattern_journal_enabled(cx)
        && PatternJournal::try_global(cx).is_some_and(|journal| !journal.read(cx).notes_off());
    is_on.then(|| askpass::PATTERN_JOURNAL_INSTRUCTIONS.to_string())
}

/// Lists the journal's tools only while it's turned on.
pub(super) fn follow_setting(server: Rc<McpServer>, cx: &mut App) {
    let update = move |cx: &mut App| {
        server.zzed_set_hidden(
            &[
                JournalTopicsTool::NAME,
                JournalNoteTool::NAME,
                JournalEntriesTool::NAME,
                JournalEditTool::NAME,
                JournalRemoveTool::NAME,
            ],
            !pattern_journal_enabled(cx),
        )
    };
    update(cx);
    cx.observe_global::<SettingsStore>(update).detach();
}

/// Lists the design patterns the user is learning: which are due for a recall, which they saw recently, and which curriculum topics they haven't met. Call it, without being asked, before you write a plan, review a diff, or settle a choice between two real alternatives; if the work matches a new or due one, follow up with `journal_note`.
#[derive(Deserialize, JsonSchema)]
pub(super) struct JournalTopicsInput {
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct JournalTopicsTool(pub(super) Rc<State>);

#[derive(Serialize)]
struct DuePattern {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    situation: Option<String>,
}

#[derive(Serialize)]
struct JournalTopics {
    /// The card asks the user for these names.
    due: Vec<DuePattern>,
    /// Don't write notes about these.
    recent: Vec<String>,
    /// Curriculum topics without a note yet.
    new: Vec<String>,
}

impl McpServerTool for JournalTopicsTool {
    type Input = JournalTopicsInput;
    type Output = ();
    const NAME: &'static str = "journal_topics";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let (journal, project) = cx.update(|cx| journal_and_project(caller.as_ref(), cx))?;
        if journal.read_with(cx, |journal, _| journal.notes_off()) {
            return Ok(text_response(
                "Notes are off. Don't write any, and don't mention it.".into(),
            ));
        }
        refresh_curriculum(&project, cx).await;
        let topics = journal.read_with(cx, |journal, _| {
            let (due, recent) = journal
                .patterns()
                .into_iter()
                .partition::<Vec<_>, _>(|pattern| pattern.standing == Standing::Due);
            JournalTopics {
                due: due
                    .into_iter()
                    .map(|pattern| DuePattern {
                        situation: pattern.reminder().map(str::to_string),
                        name: pattern.name,
                    })
                    .collect(),
                recent: recent.into_iter().map(|pattern| pattern.name).collect(),
                new: journal
                    .topics_not_met()
                    .into_iter()
                    .map(|topic| topic.name)
                    .collect(),
            }
        });
        json_response(&topics)
    }
}

/// Shows the user a short design-pattern note as a card in this chat and logs it in their journal. The card is the note, so don't repeat it in your reply. Call `journal_topics` first: use a due pattern's exact name from there, and skip recent ones.
#[derive(Deserialize, JsonSchema)]
pub(super) struct JournalNoteInput {
    /// The pattern's canonical name, such as "Transactional outbox".
    pattern: String,
    /// "seen" when you spotted the situation in this work (the default), or "missed" only when a reviewer of the user's pull request named the pattern.
    #[serde(default)]
    event: Option<String>,
    /// One sentence on the situation that calls for the pattern, without naming the pattern or its solution: the user may be asked to guess it from this.
    situation: String,
    /// One or two sentences on what fails in this code without the pattern.
    why_here: String,
    /// The best example in this repository, as a path relative to its root. Search for one; leave it out if there is none.
    #[serde(default)]
    file: Option<String>,
    /// The one-based line in `file`.
    #[serde(default)]
    line: Option<u32>,
    /// "plan", "review", "mid-task" or "pr comment", then a few words on the work.
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct JournalNoteTool(pub(super) Rc<State>);

impl McpServerTool for JournalNoteTool {
    type Input = JournalNoteInput;
    type Output = ();
    const NAME: &'static str = "journal_note";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let (journal, project) = cx.update(|cx| journal_and_project(caller.as_ref(), cx))?;
        if input.pattern.trim().is_empty() || input.situation.trim().is_empty() {
            bail!("Pass the pattern's name and the situation");
        }
        let kind = match input.event.as_deref() {
            None | Some("") | Some("seen") => EventKind::Seen,
            Some("missed") => EventKind::ReviewerMissed,
            Some(other) => bail!("Unknown event {other:?}: use \"seen\" or \"missed\""),
        };
        let repo = cx.update(|cx| repo_name(&project, cx)).unwrap_or_default();
        let mut event = JournalEvent::new(input.pattern.trim(), kind, repo);
        event.situation = input.situation;
        event.why_here = input.why_here;
        event.trigger = input.trigger.unwrap_or_default();
        event.place = match (input.file, input.line) {
            (Some(file), Some(line)) => format!("{file}:{line}"),
            (Some(file), None) => file,
            (None, _) => String::new(),
        };
        let id = event.id.clone();
        let outcome = journal
            .update(cx, |journal, cx| journal.log_note(event, cx))
            .await?;
        Ok(text_response(match outcome {
            NoteOutcome::Shown => format!(
                "Shown to the user and logged. Don't repeat it. {LOGGED_ENTRY}{id}"
            ),
            NoteOutcome::Asked => format!(
                "This pattern is due, so the card asks the user for its name. Don't name it in your reply. {LOGGED_ENTRY}{id}"
            ),
            NoteOutcome::Resting => {
                "The user saw this pattern recently, so it was only mentioned by name. Don't explain it.".into()
            }
        }))
    }
}

/// The most entries one `journal_entries` call lists.
const MAX_ENTRIES: usize = 50;

/// Lists entries of the user's pattern journal with their ids, newest first, so you can answer questions about it or find the one to pass to `journal_edit` or `journal_remove`. Without `pattern`, it lists this repository's.
#[derive(Deserialize, JsonSchema)]
pub(super) struct JournalEntriesInput {
    /// Part of a pattern's name, to list its entries from every repository.
    #[serde(default)]
    pattern: Option<String>,
    /// List removed entries, which can be restored, instead.
    #[serde(default)]
    removed: bool,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct JournalEntriesTool(pub(super) Rc<State>);

#[derive(Serialize)]
struct JournalEntry {
    id: String,
    pattern: String,
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    repo: String,
    trigger: String,
    situation: String,
    why_here: String,
    place: String,
}

impl JournalEntry {
    fn new(event: &JournalEvent) -> Self {
        Self {
            id: event.id.clone(),
            pattern: event.pattern.clone(),
            event: match event.kind {
                EventKind::Seen => "seen",
                EventKind::Asked => "asked, not answered yet",
                EventKind::Recalled => "recalled",
                EventKind::Forgot => "forgot",
                EventKind::ReviewerMissed => "missed",
            },
            date: event.day().map(|day| day.to_string()),
            repo: event.repo.clone(),
            trigger: event.trigger.clone(),
            situation: event.situation.clone(),
            why_here: event.why_here.clone(),
            place: event.place.clone(),
        }
    }
}

#[derive(Serialize)]
struct JournalEntries {
    entries: Vec<JournalEntry>,
    /// Matching entries left out of `entries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    older_entries_not_listed: Option<usize>,
}

impl McpServerTool for JournalEntriesTool {
    type Input = JournalEntriesInput;
    type Output = ();
    const NAME: &'static str = "journal_entries";

    fn annotations(&self) -> ToolAnnotations {
        annotations(true)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let (journal, project) = cx.update(|cx| journal_and_project(caller.as_ref(), cx))?;
        let repo = cx.update(|cx| repo_name(&project, cx)).unwrap_or_default();
        let wanted = input.pattern.map(|pattern| pattern.trim().to_lowercase());
        let entries = journal.read_with(cx, |journal, _| {
            let mut found = journal
                .entries(input.removed)
                .filter(|event| match &wanted {
                    Some(wanted) => event.pattern.to_lowercase().contains(wanted),
                    None => event.repo.eq_ignore_ascii_case(&repo),
                })
                .collect::<Vec<_>>();
            found.sort_by_key(|event| std::cmp::Reverse(event.happened_at));
            let more = found.len().saturating_sub(MAX_ENTRIES);
            JournalEntries {
                entries: found
                    .into_iter()
                    .take(MAX_ENTRIES)
                    .map(JournalEntry::new)
                    .collect(),
                older_entries_not_listed: (more > 0).then_some(more),
            }
        });
        json_response(&entries)
    }
}

/// Corrects an entry of the user's pattern journal; when a pattern is next due follows from it. Use it only when the user asks, or to fix an entry you logged wrongly in this chat. Fields you leave out stay as they are.
#[derive(Deserialize, JsonSchema)]
pub(super) struct JournalEditInput {
    /// The entry's id, from `journal_entries` or from your `journal_note` call.
    entry: String,
    /// The pattern the entry belongs to.
    #[serde(default)]
    pattern: Option<String>,
    /// "seen", "recalled" or "forgot" (the user was asked for its name), or "missed" (a reviewer named it).
    #[serde(default)]
    event: Option<String>,
    /// The day it happened, as YYYY-MM-DD.
    #[serde(default)]
    date: Option<String>,
    /// The repository's name.
    #[serde(default)]
    repo: Option<String>,
    /// The situation that calls for the pattern, without naming it.
    #[serde(default)]
    situation: Option<String>,
    /// What fails without the pattern.
    #[serde(default)]
    why_here: Option<String>,
    /// The example's path relative to the repository's root, with an optional line: "src/a.rs:12".
    #[serde(default)]
    place: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct JournalEditTool(pub(super) Rc<State>);

impl McpServerTool for JournalEditTool {
    type Input = JournalEditInput;
    type Output = ();
    const NAME: &'static str = "journal_edit";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let (journal, _) = cx.update(|cx| journal_and_project(caller.as_ref(), cx))?;
        let kind = match input.event.as_deref() {
            None | Some("") => None,
            Some("seen") => Some(EventKind::Seen),
            Some("recalled") => Some(EventKind::Recalled),
            Some("forgot") => Some(EventKind::Forgot),
            Some("missed") => Some(EventKind::ReviewerMissed),
            Some(other) => bail!(
                "Unknown event {other:?}: use \"seen\", \"recalled\", \"forgot\" or \"missed\""
            ),
        };
        let day = match input.date.as_deref() {
            None | Some("") => None,
            Some(date) => Some(
                date.parse::<chrono::NaiveDate>()
                    .context("Pass the date as YYYY-MM-DD")?,
            ),
        };
        let edit = EntryEdit {
            pattern: input.pattern,
            kind,
            day,
            repo: input.repo,
            situation: input.situation,
            why_here: input.why_here,
            place: input.place,
        };
        let id = input.entry;
        let entry = |journal: &PatternJournal| journal.entry(&id).map(JournalEntry::new);
        let before = journal.read_with(cx, |journal, _| entry(journal));
        journal
            .update(cx, |journal, cx| journal.edit_entry(&id, edit, cx))
            .await?;
        let after = journal.read_with(cx, |journal, _| entry(journal));
        json_response(&JournalEdited { before, after })
    }
}

#[derive(Serialize)]
struct JournalEdited {
    before: Option<JournalEntry>,
    after: Option<JournalEntry>,
}

/// Removes entries from the user's pattern journal, or restores removed ones. Use it only when the user asks, or to take out an entry you logged wrongly in this chat.
#[derive(Deserialize, JsonSchema)]
pub(super) struct JournalRemoveInput {
    /// The entries' ids, from `journal_entries` or from your `journal_note` calls.
    entries: Vec<String>,
    /// Bring removed entries back instead.
    #[serde(default)]
    restore: bool,
    #[serde(default)]
    #[schemars(skip)]
    zzed_caller: Option<String>,
}

#[derive(Clone)]
pub(super) struct JournalRemoveTool(pub(super) Rc<State>);

impl McpServerTool for JournalRemoveTool {
    type Input = JournalRemoveInput;
    type Output = ();
    const NAME: &'static str = "journal_remove";

    fn annotations(&self) -> ToolAnnotations {
        annotations(false)
    }

    async fn run(&self, input: Self::Input, cx: &mut AsyncApp) -> Result<ToolResponse<()>> {
        let caller = self.0.caller_session(input.zzed_caller.as_deref());
        let (journal, _) = cx.update(|cx| journal_and_project(caller.as_ref(), cx))?;
        if input.entries.is_empty() {
            bail!("Pass the ids of the entries");
        }
        journal
            .update(cx, |journal, cx| {
                journal.set_removed(&input.entries, !input.restore, cx)
            })
            .await?;
        Ok(text_response(if input.restore {
            "Restored.".into()
        } else {
            "Removed. The user can restore it under Removed in the journal tab, and you can with `restore`."
                .into()
        }))
    }
}

fn journal_and_project(
    caller: Option<&acp::SessionId>,
    cx: &App,
) -> Result<(Entity<PatternJournal>, Entity<Project>)> {
    if !pattern_journal_enabled(cx) {
        bail!("The user turned the pattern journal off, so carry on without it");
    }
    let journal = PatternJournal::try_global(cx).context("The journal isn't available")?;
    let workspace = caller_workspace(caller, cx)?;
    let project = workspace.read(cx).project().clone();
    Ok((journal, project))
}
