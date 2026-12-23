//! The journal tab: the patterns met in this repository, grouped by how well
//! they're known, and the curriculum topics not met yet.

use gpui::{
    EventEmitter, FocusHandle, Focusable, ScrollHandle, SharedString, Subscription, WeakEntity,
    Window,
};
use ui::{Disclosure, Tooltip, WithScrollbar as _, prelude::*};
use workspace::Item;
use workspace::item::ItemEvent;

use super::import::{FoundJournal, find_journals, import};
use super::note_card::{discuss_menu, place_button};
use super::*;

pub(super) struct JournalTab {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    journal: Entity<PatternJournal>,
    /// Patterns whose history is unfolded.
    expanded: HashSet<String>,
    found: Vec<FoundJournal>,
    message: Option<(SharedString, Color)>,
    importing: bool,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    task: Task<()>,
    _subscription: Subscription,
}

/// Opens the journal, unfolding `pattern` (a [`pattern_key`]) if given.
pub(crate) fn open_journal(
    workspace: &mut Workspace,
    pattern: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(journal) = PatternJournal::try_global(cx) else {
        return;
    };
    let existing = workspace.items_of_type::<JournalTab>(cx).next();
    let tab = match existing {
        Some(tab) => {
            workspace.activate_item(&tab, true, true, window, cx);
            tab
        }
        None => {
            let weak_workspace = workspace.weak_handle();
            let project = workspace.project().clone();
            let tab = cx.new(|cx| JournalTab::new(weak_workspace, project, journal, cx));
            workspace.add_item_to_active_pane(Box::new(tab.clone()), None, true, window, cx);
            tab
        }
    };
    tab.update(cx, |tab, cx| {
        if let Some(pattern) = pattern {
            tab.expanded.clear();
            tab.expanded.insert(pattern);
        }
        tab.look_for_files(cx);
        cx.notify();
    });
}

impl JournalTab {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        journal: Entity<PatternJournal>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            workspace,
            project,
            _subscription: cx.observe(&journal, |_, _, cx| cx.notify()),
            journal,
            expanded: HashSet::default(),
            found: Vec::new(),
            message: None,
            importing: false,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            task: Task::ready(()),
        }
    }

    fn look_for_files(&mut self, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }
        let project = self.project.clone();
        self.task = cx.spawn(async move |this, cx| {
            refresh_curriculum(&project, cx).await;
            let found = find_journals(&project, cx).await;
            this.update(cx, |this, cx| {
                this.found = found;
                cx.notify();
            })
            .log_err();
        });
    }

    fn import(&mut self, found: FoundJournal, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }
        self.importing = true;
        self.message = None;
        let project = self.project.clone();
        self.task = cx.spawn(async move |this, cx| {
            let result = import(found, project, cx).await;
            this.update(cx, |this, cx| {
                this.importing = false;
                this.message = Some(match result {
                    Ok(imported) => {
                        let skipped = match imported.skipped_lines {
                            0 => String::new(),
                            1 => " 1 line couldn't be read.".to_string(),
                            lines => format!(" {lines} lines couldn't be read."),
                        };
                        (
                            format!(
                                "Imported {} entries.{skipped} The file is now {}.",
                                imported.added, imported.moved_to
                            )
                            .into(),
                            Color::Success,
                        )
                    }
                    Err(error) => (format!("{error:#}").into(), Color::Error),
                });
                this.look_for_files(cx);
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn render_header(&self, repo: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let notes_off = self.journal.read(cx).notes_off();
        h_flex()
            .justify_between()
            .child(Headline::new(format!("Patterns in {repo}")))
            .child(
                Button::new(
                    "journal-notes",
                    if notes_off {
                        "Notes While You Work: Off"
                    } else {
                        "Notes While You Work: On"
                    },
                )
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(
                    "Whether agents write pattern notes when they plan and review",
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.journal
                        .update(cx, |journal, cx| journal.set_notes_off(!notes_off, cx))
                })),
            )
    }

    fn render_found(
        &self,
        index: usize,
        found: &FoundJournal,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let to_import = found.clone();
        h_flex()
            .p_2()
            .gap_2()
            .justify_between()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border)
            .child(
                v_flex()
                    .child(Label::new(format!(
                        "Found a journal with {} patterns",
                        found.patterns
                    )))
                    .child(
                        Label::new(format!(
                            "{} is moved aside once it's imported.",
                            found.label
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(
                Button::new(("journal-import", index), "Import")
                    .style(ButtonStyle::Filled)
                    .disabled(self.importing)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.import(to_import.clone(), cx)),
                    ),
            )
    }

    fn render_pattern(
        &self,
        pattern: &PatternSummary,
        repo: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let key = pattern.key.clone();
        let is_due = pattern.standing == Standing::Due;
        let is_revealed = self.journal.read(cx).is_revealed(&key);
        let hides_answer = is_due && !is_revealed;
        let is_expanded = !hides_answer && self.expanded.contains(&key);
        let reminder = pattern.reminder().map(str::to_string);

        let mut facts = Vec::new();
        if let Some(last_seen) = pattern.last_seen {
            facts.push(format!("last seen {}", format_day(last_seen)));
        }
        if pattern.recalled > 0 {
            facts.push(format!("recalled {}", pattern.recalled));
        }
        if pattern.missed > 0 {
            facts.push(format!("missed {}", pattern.missed));
        }
        if let Some(due_at) = pattern.due_at.filter(|_| !is_due) {
            facts.push(format!("due {}", format_day(due_at)));
        }

        v_flex()
            .py_1p5()
            .gap_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Disclosure::new(
                            SharedString::from(format!("journal-toggle-{key}")),
                            is_expanded,
                        )
                        .disabled(hides_answer)
                        .on_click(cx.listener({
                            let key = key.clone();
                            move |this, _, _, cx| {
                                if !this.expanded.remove(&key) {
                                    this.expanded.insert(key.clone());
                                }
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .flex_wrap()
                            .gap_x_1()
                            .child(Label::new(pattern.name.clone()))
                            .child(
                                Label::new(facts.join(" · "))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(discuss_menu(
                        format!("journal-tab-discuss-{key}"),
                        pattern.name.clone(),
                        self.workspace.clone(),
                    )),
            )
            .child(
                v_flex()
                    .pl_6()
                    .gap_1()
                    .when(hides_answer, |this| {
                        let journal = self.journal.clone();
                        let key = key.clone();
                        this.child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Label::new("What situation is it for?").size(LabelSize::Small),
                                )
                                .child(
                                    Button::new(format!("journal-tab-reveal-{key}"), "Reveal")
                                        .style(ButtonStyle::Filled)
                                        .label_size(LabelSize::Small)
                                        .on_click(move |_, _, cx| {
                                            journal.update(cx, |journal, cx| {
                                                journal.reveal(key.clone(), cx)
                                            })
                                        }),
                                ),
                        )
                    })
                    .when(!hides_answer, |this| {
                        this.children(reminder.map(|reminder| div().text_ui_sm(cx).child(reminder)))
                    })
                    .when(is_due && is_revealed, |this| {
                        this.child(h_flex().gap_1().children(
                            [("Knew it", true), ("Missed it", false)].map(|(label, knew_it)| {
                                let journal = self.journal.clone();
                                let name = pattern.name.clone();
                                let repo = repo.to_string();
                                Button::new(format!("journal-tab-{label}-{key}"), label)
                                    .style(ButtonStyle::Filled)
                                    .label_size(LabelSize::Small)
                                    .on_click(move |_, _, cx| {
                                        journal.update(cx, |journal, cx| {
                                            journal.answer_pattern(&name, &repo, knew_it, cx)
                                        })
                                    })
                            }),
                        ))
                    })
                    .when(is_expanded, |this| {
                        this.children(self.render_history(pattern, repo, cx))
                    }),
            )
            .into_any_element()
    }

    fn render_history(
        &self,
        pattern: &PatternSummary,
        repo: &str,
        cx: &App,
    ) -> Vec<gpui::AnyElement> {
        pattern
            .events
            .iter()
            .rev()
            .filter(|event| event.repo.eq_ignore_ascii_case(repo))
            .map(|event| {
                let what = match event.kind {
                    EventKind::Seen | EventKind::Asked => "Seen",
                    EventKind::Recalled => "Recalled",
                    EventKind::Forgot => "Missed",
                    EventKind::ReviewerMissed => "Flagged by a reviewer",
                };
                let mut line = what.to_string();
                if let Some(date) = event.date() {
                    line.push_str(&format!(" {}", format_day(date)));
                }
                if !event.trigger.is_empty() {
                    line.push_str(&format!(": {}", event.trigger));
                }
                let paths = place_paths(&event.place);
                v_flex()
                    .child(div().text_ui_sm(cx).child(line))
                    .when(!event.why_here.is_empty(), |this| {
                        this.child(
                            div()
                                .text_ui_sm(cx)
                                .text_color(cx.theme().colors().text_muted)
                                .child(event.why_here.clone()),
                        )
                    })
                    .when(paths.is_empty() && !event.place.is_empty(), |this| {
                        this.child(
                            div()
                                .text_ui_sm(cx)
                                .text_color(cx.theme().colors().text_muted)
                                .child(event.place.clone()),
                        )
                    })
                    .children(paths.into_iter().enumerate().map(|(index, path)| {
                        place_button(
                            format!("journal-place-{}-{index}", event.id),
                            path,
                            self.workspace.clone(),
                        )
                    }))
                    .into_any_element()
            })
            .collect()
    }
}

impl Render for JournalTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo = repo_name(&self.project, cx).unwrap_or_default();
        let (all, not_met) = {
            let journal = self.journal.read(cx);
            (journal.patterns(), journal.topics_not_met())
        };
        let total = all.len();
        let mut patterns = all
            .into_iter()
            .filter(|pattern| pattern.met_in(&repo))
            .collect::<Vec<_>>();
        patterns.sort_by_key(|pattern| std::cmp::Reverse(pattern.last_seen));
        let elsewhere = total - patterns.len();

        let mut content = v_flex()
            .w_full()
            .max_w(rems(52.))
            .mx_auto()
            .p_4()
            .gap_4()
            .child(self.render_header(&repo, cx));
        for (index, found) in self.found.iter().enumerate() {
            content = content.child(self.render_found(index, found, cx));
        }
        if let Some((message, color)) = &self.message {
            content = content.child(
                Label::new(message.clone())
                    .size(LabelSize::Small)
                    .color(*color),
            );
        }
        if patterns.is_empty() {
            content = content.child(
                Label::new("No patterns met here yet. Agents add them while they plan and review.")
                    .color(Color::Muted),
            );
        }
        for (title, standing) in [
            ("Due Now", Standing::Due),
            ("Learning", Standing::Learning),
            ("Solid", Standing::Solid),
        ] {
            let group = patterns
                .iter()
                .filter(|pattern| pattern.standing == standing)
                .collect::<Vec<_>>();
            if group.is_empty() {
                continue;
            }
            content = content.child(
                v_flex()
                    .child(Label::new(title).color(Color::Muted))
                    .children(
                        group
                            .into_iter()
                            .map(|pattern| self.render_pattern(pattern, &repo, cx)),
                    ),
            );
        }
        if elsewhere > 0 {
            content = content.child(
                Label::new(match elsewhere {
                    1 => "1 more pattern was met in another repository.".to_string(),
                    count => format!("{count} more patterns were met in other repositories."),
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        if !not_met.is_empty() {
            let mut section = String::new();
            let mut topics = v_flex()
                .gap_0p5()
                .child(Label::new("Not Met Yet").color(Color::Muted));
            for topic in not_met {
                if topic.section != section {
                    section = topic.section.clone();
                    topics = topics.child(
                        div().pt_1().child(
                            Label::new(topic.section)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                    );
                }
                topics = topics.child(div().text_ui_sm(cx).child(topic.name));
            }
            content = content.child(topics);
        }

        div()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus_handle)
            .child(
                div()
                    .id("zzed-journal-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(content),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}

impl EventEmitter<ItemEvent> for JournalTab {}

impl Focusable for JournalTab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for JournalTab {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        "Pattern Journal".into()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::from_path(JOURNAL_ICON))
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        emit(*event);
    }
}
