//! Zzed: a journal of the design patterns the user is learning. Agents write
//! short notes while they plan and review (see `zzed_journal_tools`), and the
//! journal decides which patterns are new, recent or due for a recall.
//!
//! It stores one row per event and derives everything else, so the history
//! can be read back whole and two machines' journals could be merged. There is
//! one journal for all repositories; events are tagged with theirs.

use std::any::TypeId;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Local, NaiveDate, TimeDelta, Utc};
use collections::{HashMap, HashSet};
use command_palette_hooks::CommandPaletteFilter;
use db::kvp::KeyValueStore;
use db::sqlez::bindable::{Bind, Column, StaticColumnCount};
use db::sqlez::domain::Domain;
use db::sqlez::statement::Statement;
use db::sqlez::thread_safe_connection::ThreadSafeConnection;
use db::sqlez_macros::sql;
use fs::Fs;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, Task, TaskExt as _, actions};
use project::{DisableAiSettings, Project, ProjectPath};
use settings::{RegisterSetting, Settings, SettingsStore};
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::Workspace;

mod import;
mod journal_tab;
mod note_card;
mod status_item;

pub(crate) use journal_tab::open_journal;
#[cfg(test)]
pub(crate) use note_card::discuss_pattern;
pub(crate) use note_card::{LOGGED_ENTRY, render_note_card};
pub use status_item::PatternJournalStatusItem;

actions!(
    zzed,
    [
        /// Opens the journal of the design patterns you're learning.
        OpenPatternJournal,
    ]
);

/// In its own folder because upstream wants an `IconName` for every file in `icons`.
const JOURNAL_ICON: &str = "icons/zzed/graduation_cap.svg";
const NOTES_OFF_KEY: &str = "zzed_pattern_notes_off";
const CURRICULUM_KEY: &str = "zzed_pattern_curriculum";

/// Where a repository keeps the mentor skill's files.
const SKILL_FOLDERS: &[&str] = &[
    ".agents/skills/pattern-mentor",
    ".claude/skills/pattern-mentor",
    ".zk-mentor",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EventKind {
    /// An agent showed a note about it.
    Seen,
    /// An agent showed the situation and asked for the name. Doesn't count as
    /// seen until it's answered.
    Asked,
    Recalled,
    Forgot,
    /// A reviewer named it on the user's pull request.
    ReviewerMissed,
}

impl EventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Seen => "seen",
            Self::Asked => "asked",
            Self::Recalled => "recalled",
            Self::Forgot => "forgot",
            Self::ReviewerMissed => "reviewer_missed",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        Ok(match text {
            "seen" => Self::Seen,
            "asked" => Self::Asked,
            "recalled" => Self::Recalled,
            "forgot" => Self::Forgot,
            "reviewer_missed" => Self::ReviewerMissed,
            other => anyhow::bail!("unknown journal event {other:?}"),
        })
    }

    /// Whether the user had the pattern in front of them, which restarts its window.
    fn surfaced(self) -> bool {
        matches!(self, Self::Seen | Self::Recalled | Self::Forgot)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JournalEvent {
    pub id: String,
    pub pattern: String,
    pub kind: EventKind,
    /// Unix milliseconds. Imported misses may have no date.
    pub happened_at: Option<i64>,
    pub repo: String,
    /// What was going on: "plan", "review", …
    pub trigger: String,
    pub situation: String,
    pub why_here: String,
    /// Where it was met: a path with an optional line, or text naming some.
    pub place: String,
    /// The `Asked` event this answers.
    pub answers: Option<String>,
    /// Removed entries are kept, so they can be restored.
    pub removed_at: Option<i64>,
}

impl JournalEvent {
    pub(crate) fn new(
        pattern: impl Into<String>,
        kind: EventKind,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            pattern: pattern.into(),
            kind,
            happened_at: Some(Utc::now().timestamp_millis()),
            repo: repo.into(),
            trigger: String::new(),
            situation: String::new(),
            why_here: String::new(),
            place: String::new(),
            answers: None,
            removed_at: None,
        }
    }

    fn is_active(&self) -> bool {
        self.removed_at.is_none()
    }

    pub(crate) fn day(&self) -> Option<NaiveDate> {
        Some(self.date()?.with_timezone(&Local).date_naive())
    }

    fn date(&self) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp_millis(self.happened_at?)
    }
}

impl StaticColumnCount for JournalEvent {
    fn column_count() -> usize {
        11
    }
}

impl Bind for JournalEvent {
    fn bind(&self, statement: &Statement, start_index: i32) -> Result<i32> {
        let next = statement.bind(&self.id, start_index)?;
        let next = statement.bind(&self.pattern, next)?;
        let next = statement.bind(&self.kind.as_str(), next)?;
        let next = statement.bind(&self.happened_at, next)?;
        let next = statement.bind(&self.repo, next)?;
        let next = statement.bind(&self.trigger, next)?;
        let next = statement.bind(&self.situation, next)?;
        let next = statement.bind(&self.why_here, next)?;
        let next = statement.bind(&self.place, next)?;
        let next = statement.bind(&self.answers, next)?;
        statement.bind(&self.removed_at, next)
    }
}

impl Column for JournalEvent {
    fn column(statement: &mut Statement, start_index: i32) -> Result<(Self, i32)> {
        let (id, next) = String::column(statement, start_index)?;
        let (pattern, next) = String::column(statement, next)?;
        let (kind, next) = String::column(statement, next)?;
        let (happened_at, next) = Option::<i64>::column(statement, next)?;
        let (repo, next) = String::column(statement, next)?;
        let (trigger, next) = String::column(statement, next)?;
        let (situation, next) = String::column(statement, next)?;
        let (why_here, next) = String::column(statement, next)?;
        let (place, next) = String::column(statement, next)?;
        let (answers, next) = Option::<String>::column(statement, next)?;
        let (removed_at, next) = Option::<i64>::column(statement, next)?;
        Ok((
            Self {
                id,
                pattern,
                kind: EventKind::parse(&kind)?,
                happened_at,
                repo,
                trigger,
                situation,
                why_here,
                place,
                answers,
                removed_at,
            },
            next,
        ))
    }
}

pub struct ZzedPatternJournalDb(ThreadSafeConnection);

impl Domain for ZzedPatternJournalDb {
    const NAME: &str = stringify!(ZzedPatternJournalDb);

    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE zzed_pattern_events (
                id TEXT NOT NULL PRIMARY KEY,
                pattern TEXT NOT NULL,
                kind TEXT NOT NULL,
                happened_at INTEGER,
                repo TEXT NOT NULL,
                trigger_name TEXT NOT NULL,
                situation TEXT NOT NULL,
                why_here TEXT NOT NULL,
                place TEXT NOT NULL,
                answers TEXT
            ) STRICT;
        ),
        sql!(ALTER TABLE zzed_pattern_events ADD COLUMN removed_at INTEGER;),
    ];
}

db::static_connection!(ZzedPatternJournalDb, []);

impl ZzedPatternJournalDb {
    fn events(&self) -> Result<Vec<JournalEvent>> {
        self.select::<JournalEvent>(
            "SELECT id, pattern, kind, happened_at, repo, trigger_name, situation, why_here, \
             place, answers, removed_at FROM zzed_pattern_events ORDER BY rowid",
        )?()
    }

    /// Adds all of `events` or none.
    async fn add(&self, events: Vec<JournalEvent>) -> Result<()> {
        self.write(move |connection| {
            connection.with_savepoint("zzed_add_pattern_events", || {
                let mut insert = connection.exec_bound::<JournalEvent>(
                    "INSERT INTO zzed_pattern_events(id, pattern, kind, happened_at, repo, \
                     trigger_name, situation, why_here, place, answers, \
                     removed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )?;
                for event in events {
                    insert(event)?;
                }
                Ok(())
            })
        })
        .await
    }
}

impl ZzedPatternJournalDb {
    /// Overwrites all of `events` or none.
    async fn update(&self, events: Vec<JournalEvent>) -> Result<()> {
        self.write(move |connection| {
            connection.with_savepoint("zzed_update_pattern_events", || {
                let mut update = connection.exec_bound::<JournalEvent>(
                    "UPDATE zzed_pattern_events SET pattern = ?2, kind = ?3, happened_at = ?4, \
                     repo = ?5, trigger_name = ?6, situation = ?7, why_here = ?8, place = ?9, \
                     answers = ?10, removed_at = ?11 WHERE id = ?1",
                )?;
                for event in events {
                    update(event)?;
                }
                Ok(())
            })
        })
        .await
    }
}

/// Names that mean the same pattern: "Cache stampede (request coalescing)" and
/// "Cache stampede / request coalescing" are one.
pub(crate) fn pattern_key(name: &str) -> String {
    let name = name.split(" (").next().unwrap_or(name);
    let name = name.split(" / ").next().unwrap_or(name);
    let name = name.split(';').next().unwrap_or(name);
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    Due,
    Learning,
    Solid,
}

/// One pattern's history, in every repository.
#[derive(Clone, Debug)]
pub(crate) struct PatternSummary {
    pub key: String,
    pub name: String,
    pub standing: Standing,
    pub last_seen: Option<DateTime<Utc>>,
    pub due_at: Option<DateTime<Utc>>,
    pub recalled: usize,
    pub missed: usize,
    /// Oldest first, without the questions still waiting for an answer.
    pub events: Vec<JournalEvent>,
}

impl PatternSummary {
    pub(crate) fn reminder(&self) -> Option<&str> {
        self.events
            .iter()
            .map(|event| event.situation.as_str())
            .find(|situation| !situation.is_empty())
    }

    fn met_in(&self, repo: &str) -> bool {
        self.events
            .iter()
            .any(|event| event.repo.eq_ignore_ascii_case(repo))
    }
}

/// How long a pattern rests after being surfaced `times` times.
fn window(times: usize, misses: usize, hits: usize) -> TimeDelta {
    let days = match times {
        0 => 0,
        1 => 14,
        2 => 30,
        _ => 90,
    };
    if misses > hits {
        TimeDelta::days(days / 2)
    } else {
        TimeDelta::days(days)
    }
}

pub(crate) fn summarize(events: &[JournalEvent], now: DateTime<Utc>) -> Vec<PatternSummary> {
    let mut order = Vec::new();
    let mut by_key: HashMap<String, Vec<JournalEvent>> = HashMap::default();
    for event in events {
        if event.kind == EventKind::Asked || !event.is_active() {
            continue;
        }
        let key = pattern_key(&event.pattern);
        by_key
            .entry(key.clone())
            .or_insert_with(|| {
                order.push(key);
                Vec::new()
            })
            .push(event.clone());
    }
    order
        .into_iter()
        .filter_map(|key| {
            let mut events = by_key.remove(&key)?;
            events.sort_by_key(|event| event.happened_at);
            let name = events.first()?.pattern.clone();
            let count = |kind| events.iter().filter(|event| event.kind == kind).count();
            let recalled = count(EventKind::Recalled);
            let missed = count(EventKind::Forgot) + count(EventKind::ReviewerMissed);
            let hits = recalled + count(EventKind::Seen);
            let surfaced = events.iter().filter(|event| event.kind.surfaced()).count();
            let last_seen = events
                .iter()
                .filter(|event| event.kind.surfaced())
                .filter_map(JournalEvent::date)
                .max();
            let due_at = last_seen.map(|last_seen| last_seen + window(surfaced, missed, hits));
            let standing = if due_at.is_none_or(|due_at| due_at <= now) {
                Standing::Due
            } else if surfaced >= 3 && missed <= recalled {
                Standing::Solid
            } else {
                Standing::Learning
            };
            Some(PatternSummary {
                key,
                name,
                standing,
                last_seen,
                due_at,
                recalled,
                missed,
                events,
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CurriculumTopic {
    pub section: String,
    pub name: String,
}

fn parse_curriculum(text: &str) -> Vec<CurriculumTopic> {
    let mut section = String::new();
    let mut topics: Vec<CurriculumTopic> = Vec::new();
    let mut in_topic = false;
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            section = heading.trim().to_string();
            in_topic = false;
        } else if let Some(name) = line.strip_prefix("- ").or(line.strip_prefix("* ")) {
            topics.push(CurriculumTopic {
                section: section.clone(),
                name: name.trim().to_string(),
            });
            in_topic = true;
        } else if line.starts_with("  ") && in_topic {
            if let Some(topic) = topics.last_mut() {
                topic.name.push(' ');
                topic.name.push_str(line.trim());
            }
        } else {
            in_topic = false;
        }
    }
    topics
}

/// The words that tell topics apart, cut to a common stem.
fn topic_words(text: &str) -> HashSet<String> {
    const COMMON: &[&str] = &[
        "and",
        "the",
        "vs",
        "with",
        "why",
        "how",
        "what",
        "where",
        "when",
        "each",
        "they",
        "last",
        "that",
        "them",
        "for",
        "not",
        "are",
        "pattern",
        "strategie",
        "principle",
        "design",
        "version",
        "textbook",
        "letter",
        "wrong",
        "guarantee",
        "level",
        "give",
        "data",
        "message",
        "read",
        "write",
        "family",
        "solid",
        "model",
    ];
    text.to_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .map(|word| word.trim_end_matches('s').to_string())
        .filter(|word| word.len() > 2 && !COMMON.contains(&word.as_str()))
        .collect()
}

/// Whether a pattern in the journal covers a curriculum topic. The curriculum
/// is prose ("Lost update: optimistic locking, SELECT FOR UPDATE"), so this
/// compares words: all of a short name's, or two of a longer one's. "SOLID:
/// open/closed principle" covers "SOLID, each letter with …".
fn covers(pattern: &str, topic: &str) -> bool {
    let key = pattern_key(pattern);
    if let Some((family, _)) = key.split_once(':')
        && topic.to_lowercase().starts_with(family)
    {
        return true;
    }
    let topic = topic_words(topic);
    let name = topic_words(&key);
    let shared = name.intersection(&topic).count();
    shared >= 2 || (shared == 1 && name.len() == 1)
}

pub(crate) struct PatternJournal {
    db: ZzedPatternJournalDb,
    events: Vec<JournalEvent>,
    curriculum: Vec<CurriculumTopic>,
    notes_off: bool,
    /// Answers the user uncovered but hasn't graded yet: event ids and pattern keys.
    revealed: HashSet<String>,
}

#[derive(Clone, RegisterSetting)]
struct PatternJournalSettings {
    enabled: bool,
}

impl Settings for PatternJournalSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            enabled: content
                .agent
                .as_ref()
                .and_then(|agent| agent.pattern_journal)
                .unwrap_or(true),
        }
    }
}

/// Whether the `agent.pattern_journal` setting is on, and AI with it.
pub(crate) fn pattern_journal_enabled(cx: &App) -> bool {
    PatternJournalSettings::get_global(cx).enabled && !DisableAiSettings::get_global(cx).disable_ai
}

/// Hides the command and Droid's skill while the journal is off. Elsewhere, such
/// as over SSH, the skill goes when the next chat starts.
fn setting_changed(enabled: bool, cx: &mut App) {
    CommandPaletteFilter::update_global(cx, |filter, _| {
        let command = [TypeId::of::<OpenPatternJournal>()];
        if enabled {
            filter.show_action_types(command.iter());
        } else {
            filter.hide_action_types(&command);
        }
    });
    // Tests would change the skills of whoever runs them.
    if !cfg!(test) {
        cx.background_spawn(async move {
            askpass::update_pattern_skill(util::paths::home_dir(), enabled)
                .context("updating the pattern journal skill")
        })
        .detach_and_log_err(cx);
    }
}

struct GlobalPatternJournal(Entity<PatternJournal>);

impl Global for GlobalPatternJournal {}

pub fn init(cx: &mut App) {
    let journal = cx.new(PatternJournal::new);
    cx.set_global(GlobalPatternJournal(journal));
    let mut enabled = pattern_journal_enabled(cx);
    if !enabled {
        setting_changed(enabled, cx);
    }
    cx.observe_global::<SettingsStore>(move |cx| {
        let now_enabled = pattern_journal_enabled(cx);
        if now_enabled != enabled {
            enabled = now_enabled;
            setting_changed(enabled, cx);
        }
    })
    .detach();
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenPatternJournal, window, cx| {
            open_journal(workspace, None, window, cx)
        });
    })
    .detach();
}

/// Corrections to an entry; what's `None` stays as it is.
#[derive(Clone, Debug, Default)]
pub(crate) struct EntryEdit {
    pub pattern: Option<String>,
    pub kind: Option<EventKind>,
    pub day: Option<NaiveDate>,
    pub repo: Option<String>,
    pub situation: Option<String>,
    pub why_here: Option<String>,
    pub place: Option<String>,
}

/// What a note is shown as, decided when the agent logs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoteOutcome {
    Shown,
    /// The pattern is due, so the card asks for its name.
    Asked,
    /// Seen too recently to explain again; nothing was logged.
    Resting,
}

impl PatternJournal {
    fn new(cx: &mut Context<Self>) -> Self {
        let db = ZzedPatternJournalDb::global(cx);
        let key_value_store = KeyValueStore::global(cx);
        let read = |key| key_value_store.read_kvp(key).log_err().flatten();
        Self {
            events: db.events().log_err().unwrap_or_default(),
            curriculum: read(CURRICULUM_KEY)
                .map(|text| parse_curriculum(&text))
                .unwrap_or_default(),
            notes_off: read(NOTES_OFF_KEY).is_some(),
            revealed: HashSet::default(),
            db,
        }
    }

    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        Some(cx.try_global::<GlobalPatternJournal>()?.0.clone())
    }

    pub(crate) fn notes_off(&self) -> bool {
        self.notes_off
    }

    fn set_notes_off(&mut self, off: bool, cx: &mut Context<Self>) {
        self.notes_off = off;
        let store = KeyValueStore::global(cx);
        cx.background_spawn(async move {
            if off {
                store.write_kvp(NOTES_OFF_KEY.into(), "1".into()).await
            } else {
                store.delete_kvp(NOTES_OFF_KEY.into()).await
            }
        })
        .detach_and_log_err(cx);
        cx.notify();
    }

    pub(crate) fn patterns(&self) -> Vec<PatternSummary> {
        summarize(&self.events, Utc::now())
    }

    pub(crate) fn has_due_in(&self, repo: &str) -> bool {
        self.patterns()
            .iter()
            .any(|pattern| pattern.standing == Standing::Due && pattern.met_in(repo))
    }

    /// Curriculum topics that no pattern in the journal covers.
    pub(crate) fn topics_not_met(&self) -> Vec<CurriculumTopic> {
        let names = self
            .events
            .iter()
            .filter(|event| event.is_active())
            .map(|event| event.pattern.as_str())
            .collect::<HashSet<_>>();
        self.curriculum
            .iter()
            .filter(|topic| !names.iter().any(|name| covers(name, &topic.name)))
            .cloned()
            .collect()
    }

    /// Shows events at once, so a second click finds the first one's answer,
    /// and takes them back if they can't be saved.
    fn add(&mut self, events: Vec<JournalEvent>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let db = self.db.clone();
        self.events.extend(events.iter().cloned());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ids = events
                .iter()
                .map(|event| event.id.clone())
                .collect::<HashSet<_>>();
            let result = db.add(events).await;
            if result.is_err() {
                this.update(cx, |this, cx| {
                    this.events.retain(|event| !ids.contains(&event.id));
                    cx.notify();
                })?;
            }
            result
        })
    }

    /// Logs an agent's note and decides how its card shows it.
    pub(crate) fn log_note(
        &mut self,
        mut event: JournalEvent,
        cx: &mut Context<Self>,
    ) -> Task<Result<NoteOutcome>> {
        let key = pattern_key(&event.pattern);
        let known = self
            .patterns()
            .into_iter()
            .find(|pattern| pattern.key == key);
        let outcome = match (&known, event.kind) {
            (_, EventKind::ReviewerMissed) | (None, _) => NoteOutcome::Shown,
            (Some(known), _) if known.standing == Standing::Due => NoteOutcome::Asked,
            (Some(_), _) => NoteOutcome::Resting,
        };
        if let Some(known) = known {
            event.pattern = known.name;
        }
        match outcome {
            NoteOutcome::Resting => return Task::ready(Ok(outcome)),
            NoteOutcome::Asked => event.kind = EventKind::Asked,
            NoteOutcome::Shown => {}
        }
        let add = self.add(vec![event], cx);
        cx.spawn(async move |_, _| {
            add.await?;
            Ok(outcome)
        })
    }

    fn is_revealed(&self, key: &str) -> bool {
        self.revealed.contains(key)
    }

    fn reveal(&mut self, key: String, cx: &mut Context<Self>) {
        self.revealed.insert(key);
        cx.notify();
    }

    /// The event behind a note's card, by what the note says.
    fn note_event(&self, pattern: &str, situation: &str) -> Option<&JournalEvent> {
        let key = pattern_key(pattern);
        self.events.iter().rev().find(|event| {
            event.answers.is_none()
                && event.is_active()
                && event.situation == situation
                && pattern_key(&event.pattern) == key
        })
    }

    fn answer_to(&self, asked: &JournalEvent) -> Option<EventKind> {
        self.events
            .iter()
            .find(|event| event.is_active() && event.answers.as_deref() == Some(asked.id.as_str()))
            .map(|event| event.kind)
    }

    fn answer_note(&mut self, asked: JournalEvent, knew_it: bool, cx: &mut Context<Self>) {
        if self.answer_to(&asked).is_some() {
            return;
        }
        let answer = JournalEvent {
            id: uuid::Uuid::new_v4().to_string(),
            kind: answer_kind(knew_it),
            happened_at: Some(Utc::now().timestamp_millis()),
            answers: Some(asked.id.clone()),
            ..asked
        };
        self.add(vec![answer], cx).detach_and_log_err(cx);
    }

    /// Logs a guess made in the journal tab.
    fn answer_pattern(&mut self, pattern: &str, repo: &str, knew_it: bool, cx: &mut Context<Self>) {
        let mut answer = JournalEvent::new(pattern, answer_kind(knew_it), repo);
        answer.trigger = "journal".into();
        self.revealed.remove(&pattern_key(pattern));
        self.add(vec![answer], cx).detach_and_log_err(cx);
    }

    pub(crate) fn entry(&self, id: &str) -> Option<&JournalEvent> {
        self.events.iter().find(|event| event.id == id)
    }

    /// Entries that aren't questions with an answer, which stands for both.
    pub(crate) fn entries(&self, removed: bool) -> impl Iterator<Item = &JournalEvent> {
        let answered = self
            .events
            .iter()
            .filter_map(|event| event.answers.as_deref())
            .collect::<HashSet<_>>();
        self.events.iter().filter(move |event| {
            event.is_active() != removed && !answered.contains(event.id.as_str())
        })
    }

    /// An entry with the question it answers, or the answer to it: they change together.
    fn with_counterpart(&self, id: &str) -> Result<Vec<JournalEvent>> {
        let entry = self
            .entry(id)
            .with_context(|| format!("There's no journal entry {id}"))?;
        let question = entry.answers.as_deref().unwrap_or(&entry.id);
        Ok(self
            .events
            .iter()
            .filter(|event| event.id == question || event.answers.as_deref() == Some(question))
            .cloned()
            .collect())
    }

    pub(crate) fn edit_entry(
        &mut self,
        id: &str,
        edit: EntryEdit,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        match self.edited(id, edit) {
            Ok(changed) => self.update_events(changed, cx),
            Err(error) => Task::ready(Err(error)),
        }
    }

    fn edited(&self, id: &str, edit: EntryEdit) -> Result<Vec<JournalEvent>> {
        let mut changed = self.with_counterpart(id)?;
        ensure!(
            changed.iter().all(JournalEvent::is_active),
            "That entry was removed; restore it first"
        );
        if edit.kind.is_some() || edit.day.is_some() {
            ensure!(
                changed.iter().any(|event| event.kind != EventKind::Asked),
                "That note is still waiting for the user's answer, so only its text can change"
            );
        }
        if let Some(day) = edit.day {
            ensure!(
                day <= Local::now().date_naive(),
                "That date is in the future"
            );
        }
        let pattern = edit.pattern.as_deref().map(str::trim);
        ensure!(pattern != Some(""), "A pattern needs a name");
        let mut renamed_from = None;
        let mut name = pattern.map(str::to_string);
        if let Some(pattern) = pattern {
            let key = pattern_key(pattern);
            if changed
                .iter()
                .any(|event| pattern_key(&event.pattern) == key)
            {
                // Only spelled differently, so it's the pattern's name that changes.
                renamed_from = Some(key);
            } else if let Some(known) = self.patterns().into_iter().find(|known| known.key == key) {
                name = Some(known.name);
            }
        }

        for event in &mut changed {
            let set = |field: &mut String, value: &Option<String>| {
                if let Some(value) = value {
                    *field = value.trim().to_string();
                }
            };
            set(&mut event.pattern, &name);
            set(&mut event.repo, &edit.repo);
            set(&mut event.situation, &edit.situation);
            set(&mut event.why_here, &edit.why_here);
            set(&mut event.place, &edit.place);
            if event.kind == EventKind::Asked {
                continue;
            }
            if let Some(kind) = edit.kind {
                event.kind = kind;
            }
            if let Some(day) = edit.day.filter(|day| event.day() != Some(*day)) {
                event.happened_at = import::day_to_millis(&day.to_string());
            }
        }
        if let Some((key, name)) = renamed_from.zip(name) {
            let ids = changed
                .iter()
                .map(|event| event.id.clone())
                .collect::<HashSet<_>>();
            changed.extend(
                self.events
                    .iter()
                    .filter(|event| pattern_key(&event.pattern) == key && !ids.contains(&event.id))
                    .cloned()
                    .map(|event| JournalEvent {
                        pattern: name.clone(),
                        ..event
                    }),
            );
        }
        Ok(changed)
    }

    /// Removes entries, or restores them.
    pub(crate) fn set_removed(
        &mut self,
        ids: &[String],
        removed: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let now = Utc::now().timestamp_millis();
        let mut changed: Vec<JournalEvent> = Vec::new();
        for id in ids {
            match self.with_counterpart(id) {
                Ok(events) => changed.extend(events),
                Err(error) => return Task::ready(Err(error)),
            }
        }
        for event in &mut changed {
            event.removed_at = removed.then_some(now);
        }
        self.update_events(changed, cx)
    }

    /// Shows the changes at once, as [`Self::add`] does.
    fn update_events(
        &mut self,
        changed: Vec<JournalEvent>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let db = self.db.clone();
        let previous = self.swap_in(changed.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = db.update(changed).await;
            if result.is_err() {
                this.update(cx, |this, cx| {
                    this.swap_in(previous);
                    cx.notify();
                })?;
            }
            result
        })
    }

    /// Replaces the events with the same ids and returns the old ones.
    fn swap_in(&mut self, changed: Vec<JournalEvent>) -> Vec<JournalEvent> {
        let mut previous = Vec::new();
        for event in changed {
            if let Some(current) = self.events.iter_mut().find(|known| known.id == event.id) {
                previous.push(std::mem::replace(current, event));
            }
        }
        // An id listed twice is put back to its oldest value.
        previous.reverse();
        previous
    }

    fn set_curriculum(&mut self, text: String, cx: &mut Context<Self>) {
        let curriculum = parse_curriculum(&text);
        if curriculum.is_empty() || curriculum == self.curriculum {
            return;
        }
        self.curriculum = curriculum;
        let store = KeyValueStore::global(cx);
        cx.background_spawn(async move { store.write_kvp(CURRICULUM_KEY.into(), text).await })
            .detach_and_log_err(cx);
        cx.notify();
    }
}

fn answer_kind(knew_it: bool) -> EventKind {
    if knew_it {
        EventKind::Recalled
    } else {
        EventKind::Forgot
    }
}

/// The repository a project works in, the same for all its worktrees.
pub(crate) fn repo_name(project: &Entity<Project>, cx: &App) -> Option<String> {
    let project = project.read(cx);
    let path = project
        .active_repository(cx)
        .and_then(|repository| {
            repository
                .read(cx)
                .snapshot()
                .main_worktree_abs_path()
                .map(Path::to_path_buf)
        })
        .or_else(|| {
            let worktree = project.visible_worktrees(cx).next()?;
            Some(worktree.read(cx).abs_path().to_path_buf())
        })?;
    let path = path.to_str()?;
    let name = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Reads the curriculum the project's repository keeps, else the user's own,
/// and remembers it for projects that have none.
pub(crate) async fn refresh_curriculum(project: &Entity<Project>, cx: &mut AsyncApp) {
    let Some((journal, fs)) =
        cx.update(|cx| Some((PatternJournal::try_global(cx)?, <dyn Fs>::global(cx))))
    else {
        return;
    };
    let mut text = None;
    for path in cx.update(|cx| skill_files(project, "CURRICULUM.md", cx)) {
        text = read_project_file(project, path, cx).await.log_err();
        if text.is_some() {
            break;
        }
    }
    if text.is_none() {
        let path = paths::home_dir().join(".claude/skills/zk-mentor/curriculum.md");
        if fs.is_file(&path).await {
            text = fs.load(&path).await.log_err();
        }
    }
    if let Some(text) = text {
        journal.update(cx, |journal, cx| journal.set_curriculum(text, cx));
    }
}

fn skill_files(project: &Entity<Project>, name: &str, cx: &App) -> Vec<ProjectPath> {
    let project = project.read(cx);
    let mut files = Vec::new();
    for worktree in project.visible_worktrees(cx) {
        let worktree = worktree.read(cx);
        for folder in SKILL_FOLDERS {
            let Some(path) = RelPath::from_unix_str(&format!("{folder}/{name}"))
                .log_err()
                .map(|path| path.into_arc())
            else {
                continue;
            };
            if worktree.entry_for_path(&path).is_some() {
                files.push(ProjectPath {
                    worktree_id: worktree.id(),
                    path,
                });
            }
        }
    }
    files
}

async fn read_project_file(
    project: &Entity<Project>,
    path: ProjectPath,
    cx: &mut AsyncApp,
) -> Result<String> {
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path, cx))
        .await?;
    Ok(buffer.read_with(cx, |buffer, _| buffer.text()))
}

fn format_day(date: DateTime<Utc>) -> String {
    let date = date.with_timezone(&Local);
    let this_year = Local::now().format("%Y").to_string();
    if date.format("%Y").to_string() == this_year {
        date.format("%b %-d").to_string()
    } else {
        date.format("%b %-d, %Y").to_string()
    }
}

/// The file paths named in an event's place, such as
/// "remus/lib/temporal/deferred.ts, used from allocate.ts:12".
fn place_paths(place: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for word in place.split(|character: char| character.is_whitespace() || character == ',') {
        let word = word.trim_matches(|character: char| {
            !character.is_alphanumeric() && !matches!(character, '/' | '.' | '_' | '~')
        });
        let word = word.trim_end_matches(['.', ':']);
        let path = word.split(':').next().unwrap_or(word);
        let has_extension = path
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && (1..=5).contains(&extension.len())
                    && extension
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric())
            });
        if path.contains('/') && has_extension && !paths.iter().any(|known| known == word) {
            paths.push(word.to_string());
        }
    }
    paths
}

/// `path:12` as the link the chat opens files with.
fn place_link(place: &str) -> String {
    match place.rsplit_once(':') {
        Some((path, line)) if line.parse::<u32>().is_ok() => format!("{path}#L{line}"),
        _ => place.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(pattern: &str, kind: EventKind, day: &str) -> JournalEvent {
        let mut event = JournalEvent::new(pattern, kind, "shop");
        event.happened_at = import::day_to_millis(day);
        event
    }

    fn at(day: &str) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(import::day_to_millis(day).expect("a date"))
            .expect("a timestamp")
    }

    #[test]
    fn rests_longer_each_time_and_half_as_long_when_missed() {
        let mut events = vec![event("Saga", EventKind::Seen, "2026-10-01")];
        let due = |events: &[JournalEvent]| {
            format_iso(summarize(events, at("2026-10-02"))[0].due_at.expect("due"))
        };
        assert_eq!(due(&events), "2026-10-15");
        events.push(event("saga (compensation)", EventKind::Seen, "2026-10-20"));
        assert_eq!(due(&events), "2026-11-19");
        events.push(event("Saga", EventKind::Recalled, "2026-11-20"));
        assert_eq!(due(&events), "2027-02-18");

        let missed = vec![
            event("Outbox", EventKind::ReviewerMissed, "2026-09-01"),
            event("Outbox", EventKind::Forgot, "2026-10-01"),
        ];
        assert_eq!(due(&missed), "2026-10-08");
    }

    fn format_iso(date: DateTime<Utc>) -> String {
        date.format("%Y-%m-%d").to_string()
    }

    #[test]
    fn groups_by_standing() {
        let standing = |events: &[JournalEvent], day| summarize(events, at(day))[0].standing;
        let mut events = vec![event("Saga", EventKind::Seen, "2026-10-01")];
        assert_eq!(standing(&events, "2026-10-02"), Standing::Learning);
        assert_eq!(standing(&events, "2026-10-15"), Standing::Due);
        events.push(event("Saga", EventKind::Asked, "2026-10-15"));
        assert_eq!(
            standing(&events, "2026-10-15"),
            Standing::Due,
            "an unanswered question isn't a sighting"
        );
        events.push(event("Saga", EventKind::Recalled, "2026-10-15"));
        events.push(event("Saga", EventKind::Recalled, "2026-11-20"));
        assert_eq!(standing(&events, "2026-11-21"), Standing::Solid);
        let missed = [event("Outbox", EventKind::ReviewerMissed, "2026-10-01")];
        assert_eq!(
            standing(&missed, "2026-10-01"),
            Standing::Due,
            "a reviewer's miss is due at once"
        );
    }

    #[test]
    fn keys_ignore_asides() {
        for name in [
            "Cache stampede (request coalescing)",
            "Cache stampede / request coalescing",
            "cache  stampede",
        ] {
            assert_eq!(pattern_key(name), "cache stampede");
        }
        assert_eq!(
            pattern_key("SOLID: open/closed principle (data-level variant)"),
            "solid: open/closed principle"
        );
    }

    #[test]
    fn matches_patterns_to_curriculum_prose() {
        let topics = parse_curriculum(
            "# Curriculum\n\nIntro.\n\n## Data\n- Transactional outbox; the family: side effect vs\n  commit, cache vs commit\n- Idempotency keys and idempotent receivers\n- Lost update: optimistic locking, SELECT FOR UPDATE, compare-and-set\n- Event sourcing and CQRS, and when they are overkill\n\n## Design\n- CAP and PACELC\n- SOLID, each letter with where it is wrong\n",
        );
        assert_eq!(topics.len(), 6);
        assert_eq!(topics[4].section, "Design");
        assert!(topics[0].name.ends_with("cache vs commit"));
        let covered = |pattern: &str| topics.iter().position(|topic| covers(pattern, &topic.name));
        assert_eq!(covered("Transactional outbox"), Some(0));
        assert_eq!(
            covered("Idempotent receiver (at-least-once delivery)"),
            Some(1)
        );
        assert_eq!(covered("Lost update / atomic upsert"), Some(2));
        assert_eq!(covered("CQRS (separate read and write models)"), Some(3));
        assert_eq!(covered("Event delegation (and when not to delegate)"), None);
        assert_eq!(covered("SOLID: open/closed principle"), Some(5));
        assert_eq!(covered("Mediator"), None);
    }

    #[test]
    fn finds_paths_in_a_place() {
        assert_eq!(
            place_paths(
                "resolveX in remus/lib/a.ts (worker: `lib/b.ts:12`); and/or c.ts, AGENTS.md"
            ),
            ["remus/lib/a.ts", "lib/b.ts:12"]
        );
        assert_eq!(place_link("lib/b.ts:12"), "lib/b.ts#L12");
        assert_eq!(place_link("lib/b.ts"), "lib/b.ts");
    }

    #[gpui::test]
    async fn edits_removes_and_restores_entries(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            init(cx);
        });
        let journal = cx
            .update(|cx| PatternJournal::try_global(cx))
            .expect("a journal");
        let asked = event("Outbox", EventKind::Asked, "2026-10-20");
        let answer = JournalEvent {
            answers: Some(asked.id.clone()),
            ..event("Outbox", EventKind::Forgot, "2026-10-20")
        };
        let first = event("Outbox", EventKind::Seen, "2026-10-01");
        let events = vec![first.clone(), asked.clone(), answer.clone()];
        journal
            .update(cx, |journal, cx| journal.add(events, cx))
            .await
            .expect("added");
        let summary = |cx: &mut gpui::TestAppContext| {
            journal.read_with(cx, |journal, _| {
                summarize(&journal.events, at("2026-11-01"))
                    .into_iter()
                    .map(|pattern| {
                        let due = pattern.due_at.map(format_iso).unwrap_or_default();
                        (pattern.name, pattern.recalled, pattern.missed, due)
                    })
                    .collect::<Vec<_>>()
            })
        };
        let row = |name: &str, recalled, missed, due: &str| {
            (name.to_string(), recalled, missed, due.to_string())
        };
        assert_eq!(summary(cx), [row("Outbox", 0, 1, "2026-11-19")]);

        let edit = |id: &str, edit: EntryEdit, cx: &mut gpui::TestAppContext| {
            journal.update(cx, |journal, cx| journal.edit_entry(id, edit, cx))
        };
        let correction = EntryEdit {
            kind: Some(EventKind::Recalled),
            day: NaiveDate::from_ymd_opt(2026, 10, 25),
            ..Default::default()
        };
        edit(&asked.id, correction, cx).await.expect("edited");
        assert_eq!(
            summary(cx),
            [row("Outbox", 1, 0, "2026-11-24")],
            "what's due follows the corrected entry"
        );
        let rename = |name: &str| EntryEdit {
            pattern: Some(name.into()),
            ..Default::default()
        };
        edit(&answer.id, rename("OUTBOX"), cx)
            .await
            .expect("respelled");
        assert_eq!(summary(cx), [row("OUTBOX", 1, 0, "2026-11-24")]);
        edit(&first.id, rename("Saga"), cx).await.expect("moved");
        assert_eq!(
            summary(cx),
            [
                row("Saga", 0, 0, "2026-10-15"),
                row("OUTBOX", 1, 0, "2026-11-08")
            ]
        );
        assert!(edit(&first.id, rename(" "), cx).await.is_err());
        assert!(edit("nothing", rename("Saga"), cx).await.is_err());

        let set_removed = |removed, cx: &mut gpui::TestAppContext| {
            let ids = [answer.id.clone()];
            journal.update(cx, |journal, cx| journal.set_removed(&ids, removed, cx))
        };
        set_removed(true, cx).await.expect("removed");
        assert_eq!(summary(cx), [row("Saga", 0, 0, "2026-10-15")]);
        journal.read_with(cx, |journal, _| {
            let removed = journal.entries(true).collect::<Vec<_>>();
            assert_eq!(removed.len(), 1, "the question goes with its answer");
            assert_eq!(removed[0].id, answer.id);
            assert_eq!(journal.db.events().expect("read"), journal.events);
        });
        set_removed(false, cx).await.expect("restored");
        assert_eq!(summary(cx).len(), 2);
        journal.read_with(cx, |journal, _| {
            assert_eq!(journal.db.events().expect("read"), journal.events);
        });
    }

    #[gpui::test]
    fn the_setting_turns_the_journal_off(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            command_palette_hooks::init(cx);
            init(cx);
        });
        let is_command_hidden = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                CommandPaletteFilter::try_global(cx)
                    .is_some_and(|filter| filter.is_hidden(&OpenPatternJournal))
            })
        };
        assert!(cx.update(|cx| pattern_journal_enabled(cx)), "on by default");
        assert!(!is_command_hidden(cx));
        for enabled in [false, true] {
            cx.update_global(|store: &mut SettingsStore, cx| {
                store.update_user_settings(cx, |content| {
                    content.agent.get_or_insert_default().pattern_journal = Some(enabled);
                })
            });
            cx.run_until_parked();
            assert_eq!(cx.update(|cx| pattern_journal_enabled(cx)), enabled);
            assert_eq!(is_command_hidden(cx), !enabled);
        }
    }

    #[gpui::test]
    async fn stores_events(_: &mut gpui::TestAppContext) {
        let db = ZzedPatternJournalDb::open_test_db("zzed_pattern_journal").await;
        let mut undated = event("Outbox", EventKind::ReviewerMissed, "2026-10-01");
        undated.happened_at = None;
        let events = vec![
            JournalEvent {
                situation: "a write and a publish".into(),
                why_here: "it can be lost".into(),
                place: "orders.py:8".into(),
                answers: Some("other".into()),
                ..event("Outbox", EventKind::Seen, "2026-10-01")
            },
            undated,
        ];
        db.add(events.clone()).await.expect("events are added");
        assert_eq!(db.events().expect("events are read"), events);
        assert!(
            db.add(vec![
                event("New", EventKind::Seen, "2026-10-02"),
                events[0].clone()
            ])
            .await
            .is_err()
        );
        assert_eq!(db.events().expect("events are read").len(), 2);
    }
}
