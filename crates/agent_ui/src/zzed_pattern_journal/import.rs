//! Brings in the Markdown journal of the mentor skill (`zk-mentor` in the
//! home folder, `pattern-mentor` in a repository). The file is moved aside
//! afterwards, never deleted, and only once everything read from it was found
//! back in the database.

use fs::RenameOptions;

use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JournalFile {
    Home(PathBuf),
    Project(ProjectPath),
}

#[derive(Clone, Debug)]
pub(crate) struct FoundJournal {
    pub file: JournalFile,
    pub label: String,
    pub patterns: usize,
    text: String,
    /// The repository of entries that don't name one.
    repo: String,
}

pub(crate) struct Imported {
    pub added: usize,
    pub skipped_lines: usize,
    pub moved_to: String,
}

pub(crate) async fn find_journals(
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> Vec<FoundJournal> {
    let (fs, repo) = cx.update(|cx| {
        (
            <dyn Fs>::global(cx),
            repo_name(project, cx).unwrap_or_default(),
        )
    });
    let mut candidates = Vec::new();
    let home = paths::home_dir().join(".claude/zk-mentor/journal.md");
    if fs.is_file(&home).await
        && let Some(text) = fs.load(&home).await.log_err()
    {
        let label = "~/.claude/zk-mentor/journal.md".to_string();
        candidates.push((JournalFile::Home(home), label, text));
    }
    for path in cx.update(|cx| skill_files(project, "JOURNAL.md", cx)) {
        let label = path.path.as_unix_str().to_string();
        if let Some(text) = read_project_file(project, path.clone(), cx).await.log_err() {
            candidates.push((JournalFile::Project(path), label, text));
        }
    }
    candidates
        .into_iter()
        .filter_map(|(file, label, text)| {
            let patterns = parse_journal(&text, &repo).patterns;
            (patterns > 0).then_some(FoundJournal {
                file,
                label,
                patterns,
                text,
                repo: repo.clone(),
            })
        })
        .collect()
}

pub(crate) async fn import(
    found: FoundJournal,
    project: Entity<Project>,
    cx: &mut AsyncApp,
) -> Result<Imported> {
    let (journal, fs) = cx.update(|cx| {
        let journal = PatternJournal::try_global(cx).context("The journal isn't available")?;
        anyhow::Ok((journal, <dyn Fs>::global(cx)))
    })?;
    let parsed = parse_journal(&found.text, &found.repo);
    let (db, new) = journal.read_with(cx, |journal, _| {
        let known = journal.events.iter().map(identity).collect::<HashSet<_>>();
        let new = parsed
            .events
            .iter()
            .filter(|event| !known.contains(&identity(event)))
            .cloned()
            .collect::<Vec<_>>();
        (journal.db.clone(), new)
    });
    let added = new.len();
    journal
        .update(cx, |journal, cx| journal.add(new, cx))
        .await
        .context("Couldn't save the journal")?;

    let saved = cx
        .background_spawn(async move { db.events() })
        .await?
        .iter()
        .map(identity)
        .collect::<HashSet<_>>();
    ensure!(
        parsed
            .events
            .iter()
            .all(|event| saved.contains(&identity(event))),
        "Some entries weren't saved, so {} was left where it is",
        found.label
    );

    let moved_to = move_aside(&found, &project, fs, cx)
        .await
        .with_context(|| format!("Imported, but couldn't move {} aside", found.label))?;
    Ok(Imported {
        added,
        skipped_lines: parsed.skipped_lines,
        moved_to,
    })
}

/// What makes two rows the same event, so importing a file again adds nothing.
fn identity(event: &JournalEvent) -> (String, EventKind, Option<i64>, String, String) {
    (
        pattern_key(&event.pattern),
        event.kind,
        event.happened_at,
        event.repo.to_lowercase(),
        event.trigger.clone(),
    )
}

async fn move_aside(
    found: &FoundJournal,
    project: &Entity<Project>,
    fs: Arc<dyn Fs>,
    cx: &mut AsyncApp,
) -> Result<String> {
    // Unique, so a journal started after an earlier import gets its own name.
    let id = uuid::Uuid::new_v4().simple().to_string();
    let name = format!(
        "journal-{}-{}.md",
        Local::now().format("%Y-%m-%d"),
        id.get(..8).unwrap_or(&id)
    );
    match &found.file {
        JournalFile::Home(path) => {
            let folder = path.parent().context("The journal has no folder")?;
            ensure!(
                fs.load(path).await? == found.text,
                "it changed while it was imported; import it again"
            );
            let target = folder.join("imported").join(&name);
            fs.rename(
                path,
                &target,
                RenameOptions {
                    create_parents: true,
                    ..Default::default()
                },
            )
            .await?;
            Ok(format!("~/.claude/zk-mentor/imported/{name}"))
        }
        JournalFile::Project(path) => {
            let folder = path.path.parent().context("The journal has no folder")?;
            let folder = format!("{}/imported", folder.as_unix_str());
            // The journal is gitignored by its name, so its new home ignores
            // itself: a personal file shouldn't show up in the repository.
            let ignore = RelPath::from_unix_str(&format!("{folder}/.gitignore"))?.into_arc();
            let target = RelPath::from_unix_str(&format!("{folder}/{name}"))?.into_arc();
            let (worktree, has_ignore, entry) = project.read_with(cx, |project, cx| {
                let worktree = project
                    .worktree_for_id(path.worktree_id, cx)
                    .context("The project was closed")?;
                let has_ignore = worktree.read(cx).entry_for_path(&ignore).is_some();
                let entry = project
                    .entry_for_path(path, cx)
                    .context("The journal is gone")?
                    .id;
                anyhow::Ok((worktree, has_ignore, entry))
            })?;
            if !has_ignore {
                worktree
                    .update(cx, |worktree, cx| {
                        worktree.create_entry(ignore, false, Some(b"*\n".to_vec()), cx)
                    })
                    .await?;
            }
            let new_path = ProjectPath {
                worktree_id: path.worktree_id,
                path: target,
            };
            project
                .update(cx, |project, cx| project.rename_entry(entry, new_path, cx))
                .await?;
            Ok(format!("{folder}/{name}"))
        }
    }
}

struct ParsedJournal {
    patterns: usize,
    events: Vec<JournalEvent>,
    skipped_lines: usize,
}

fn parse_journal(text: &str, default_repo: &str) -> ParsedJournal {
    let mut events: Vec<JournalEvent> = Vec::new();
    let mut patterns = 0;
    let mut skipped_lines = 0;
    let mut pattern: Option<String> = None;
    let mut shape = String::new();
    let mut entry_start = 0;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("## ") {
            pattern = Some(name.trim().to_string());
            shape.clear();
            entry_start = events.len();
            patterns += 1;
            continue;
        }
        let Some(pattern) = pattern.as_ref().filter(|_| !line.is_empty()) else {
            continue;
        };
        let line = line.strip_prefix("- ").unwrap_or(line);
        let Some((field, value)) = line.split_once(':') else {
            skipped_lines += 1;
            continue;
        };
        let value = value.trim();
        match field.trim().to_lowercase().as_str() {
            "shape" => {
                shape = value.to_string();
                for event in &mut events[entry_start..] {
                    event.situation = shape.clone();
                }
            }
            "seen" | "missed" => {
                let mut event = parse_occurrence(value, default_repo);
                event.pattern = pattern.clone();
                event.situation = shape.clone();
                if field.trim().eq_ignore_ascii_case("missed") {
                    event.kind = EventKind::ReviewerMissed;
                }
                events.push(event);
            }
            "local" => {
                let (repo, place) = value.split_once('→').unwrap_or((default_repo, value));
                let entry = &mut events[entry_start..];
                let index = entry
                    .iter()
                    .position(|event| event.repo.eq_ignore_ascii_case(repo.trim()))
                    .unwrap_or(0);
                match entry.get_mut(index) {
                    Some(event) => event.place = place.trim().to_string(),
                    None => skipped_lines += 1,
                }
            }
            _ => skipped_lines += 1,
        }
    }
    ParsedJournal {
        patterns,
        events,
        skipped_lines,
    }
}

/// Reads `2026-10-13 (hogwarts, plan, recall missed, what it was about)`.
fn parse_occurrence(value: &str, default_repo: &str) -> JournalEvent {
    let (day, details) = value.split_once(' ').unwrap_or((value, ""));
    let happened_at = day_to_millis(day);
    let details = if happened_at.is_some() {
        details
    } else {
        value
    }
    .trim();
    let details = details
        .strip_prefix('(')
        .map(|details| details.strip_suffix(')').unwrap_or(details))
        .unwrap_or(details);
    let first = details.split(',').next().unwrap_or_default().trim();
    let names_repo = !first.is_empty()
        && !first.contains(' ')
        && !matches!(
            first.to_lowercase().as_str(),
            "plan" | "review" | "mid-task" | "brainstorm" | "recall" | "quiz"
        );
    // "ada worktree" is ada.
    let worktree_of = first.strip_suffix(" worktree");
    let (repo, trigger) = if names_repo || worktree_of.is_some() {
        let rest = details.split_once(',').map_or("", |(_, rest)| rest);
        (worktree_of.unwrap_or(first), rest.trim())
    } else {
        (default_repo, details)
    };
    let mut event = JournalEvent::new("", recall_kind(trigger), repo);
    event.happened_at = happened_at;
    event.trigger = trigger.to_string();
    event
}

/// How a recall went, from the skill's free text about it.
fn recall_kind(details: &str) -> EventKind {
    const FORGOT: &[&str] = &[
        "recall missed",
        "remind me",
        "tell me",
        "not named",
        "didn't recall",
        "asked for the answer",
    ];
    const RECALLED: &[&str] = &["recall correct", "named it unprompted"];
    let details = details.to_lowercase();
    if FORGOT.iter().any(|words| details.contains(words)) {
        EventKind::Forgot
    } else if RECALLED.iter().any(|words| details.contains(words)) {
        EventKind::Recalled
    } else {
        EventKind::Seen
    }
}

/// Midday, so the day stays the same in every nearby time zone.
pub(super) fn day_to_millis(day: &str) -> Option<i64> {
    let day = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(day.and_hms_opt(12, 0, 0)?.and_utc().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOURNAL: &str = "# journal\n\nOne entry per concept. `seen` lines: appended.\n\n\
        ## Transactional outbox\n\
        shape: DB write + message publish\n\
        seen: 2026-10-13 (hogwarts, brainstorm, allocate-gift-card)\n\
        seen: 2026-12-22 (hogwarts, recall missed (answered \"progressive, disclosure\"), DEV-1)\n\
        missed: 2026-10-08 (hogwarts, minerva on PR 13484: left live)\n\
        missed: minerva on an old PR\n\
        local: hogwarts → remus/lib/temporal/deferred.ts\n\n\
        ## Idempotent receiver\n\
        seen: 2026-12-22 (ada worktree, recall correct, page)\n\
        seen: 2026-12-23 (plan, something here)\n\
        local: lib/a.ts\n\
        shape: delivered twice\n\
        gibberish\n";

    #[test]
    fn reads_the_skill_journal() {
        let parsed = parse_journal(JOURNAL, "shop");
        assert_eq!((parsed.patterns, parsed.skipped_lines), (2, 1));
        let events = parsed
            .events
            .iter()
            .map(|event| (event.kind, event.repo.as_str(), event.happened_at.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                (EventKind::Seen, "hogwarts", true),
                (EventKind::Forgot, "hogwarts", true),
                (EventKind::ReviewerMissed, "hogwarts", true),
                (EventKind::ReviewerMissed, "shop", false),
                (EventKind::Recalled, "ada", true),
                (EventKind::Seen, "shop", true),
            ]
        );
        assert_eq!(parsed.events[0].trigger, "brainstorm, allocate-gift-card");
        assert_eq!(parsed.events[0].place, "remus/lib/temporal/deferred.ts");
        assert_eq!(parsed.events[4].situation, "delivered twice");
        assert_eq!(parsed.events[5].place, "lib/a.ts");
    }

    #[gpui::test]
    async fn imports_once_and_moves_the_file_aside(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
        });
        let fs = fs::FakeFs::new(cx.executor());
        let folder = ".agents/skills/pattern-mentor";
        fs.insert_tree(
            util::path!("/shop"),
            serde_json::json!({ ".agents": { "skills": { "pattern-mentor": {
                "JOURNAL.md": JOURNAL,
                "CURRICULUM.md": "## Data\n- Transactional outbox\n- Sagas\n",
            }}}}),
        )
        .await;
        cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            init(cx);
        });
        let project = Project::test(fs.clone(), [Path::new(util::path!("/shop"))], cx).await;
        cx.run_until_parked();
        let mut async_cx = cx.to_async();

        refresh_curriculum(&project, &mut async_cx).await;
        let found = find_journals(&project, &mut async_cx).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].patterns, 2);
        let again = found[0].clone();
        let imported = import(found[0].clone(), project.clone(), &mut async_cx)
            .await
            .expect("the journal is imported");
        assert_eq!((imported.added, imported.skipped_lines), (6, 1));
        assert!(
            imported
                .moved_to
                .starts_with(&format!("{folder}/imported/"))
        );
        cx.run_until_parked();

        let root = Path::new(util::path!("/shop"));
        assert!(!fs.is_file(&root.join(folder).join("JOURNAL.md")).await);
        assert_eq!(
            fs.load(&root.join(&imported.moved_to)).await.expect("kept"),
            JOURNAL
        );
        assert_eq!(
            fs.load(&root.join(folder).join("imported/.gitignore"))
                .await
                .expect("ignored"),
            "*\n"
        );
        assert!(find_journals(&project, &mut async_cx).await.is_empty());

        fs.insert_file(root.join(folder).join("JOURNAL.md"), JOURNAL.into())
            .await;
        cx.run_until_parked();
        let imported = import(again, project, &mut async_cx)
            .await
            .expect("the journal is imported again");
        assert_eq!(imported.added, 0, "known events aren't added twice");

        cx.update(|cx| {
            let journal = PatternJournal::try_global(cx).expect("a journal");
            let not_met = journal.read(cx).topics_not_met();
            assert_eq!(not_met.len(), 1);
            assert_eq!(not_met[0].name, "Sagas");
        });
    }
}
