//! Zzed: tools that let an agent write notes in the user's pattern journal
//! while it plans and reviews.

use super::*;
use crate::zzed_pattern_journal::{
    EventKind, JournalEvent, NoteOutcome, PatternJournal, Standing, refresh_curriculum, repo_name,
};

/// Sent when an agent connects, so it knows when to use the tools.
pub(super) fn instructions(cx: &App) -> Option<String> {
    let is_on = PatternJournal::try_global(cx).is_some_and(|journal| !journal.read(cx).notes_off());
    is_on.then(|| askpass::PATTERN_JOURNAL_INSTRUCTIONS.to_string())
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
        let outcome = journal
            .update(cx, |journal, cx| journal.log_note(event, cx))
            .await?;
        Ok(text_response(
            match outcome {
                NoteOutcome::Shown => "Shown to the user and logged. Don't repeat it.",
                NoteOutcome::Asked => {
                    "This pattern is due, so the card asks the user for its name. Don't name it in your reply."
                }
                NoteOutcome::Resting => {
                    "The user saw this pattern recently, so it was only mentioned by name. Don't explain it."
                }
            }
            .into(),
        ))
    }
}

fn journal_and_project(
    caller: Option<&acp::SessionId>,
    cx: &App,
) -> Result<(Entity<PatternJournal>, Entity<Project>)> {
    let journal = PatternJournal::try_global(cx).context("The journal isn't available")?;
    let workspace = caller_workspace(caller, cx)?;
    let project = workspace.read(cx).project().clone();
    Ok((journal, project))
}
