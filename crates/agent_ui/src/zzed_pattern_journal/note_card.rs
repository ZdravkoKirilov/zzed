//! Draws a `journal_note` call as a card in the chat. A pattern that's due
//! hides its name until the user has had a guess.

use acp_thread::{ToolCall, ToolCallStatus};
use git_ui::zzed_review_view::{ZzedAgentThreads, ZzedAskAgent};
use gpui::{AnyElement, WeakEntity};
use serde::Deserialize;
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};

use super::*;
use crate::agent_panel::zzed_thread_tab::{ask_agent, zzed_explain::explain_in_side_tab};
use crate::conversation_view::open_link;

/// What the agent passed to `journal_note`; see `zzed_journal_tools`.
#[derive(Deserialize)]
struct Note {
    pattern: String,
    situation: String,
    #[serde(default)]
    why_here: String,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    line: Option<u32>,
}

/// Precedes the entry's id in the tool's answer.
pub(crate) const LOGGED_ENTRY: &str = "Journal entry ";

enum CardState {
    Shown,
    /// Asks for the name.
    Asked(JournalEvent),
    /// Shows the answer and asks how the guess went.
    Revealed(JournalEvent),
    Answered(EventKind),
    /// Known and not due, so the agent's note wasn't logged.
    Resting,
}

/// Agents title the call their own way: "zzed: journal_note",
/// "zzed__journal_note", "Journal note".
fn is_note_call(tool_call: &ToolCall, cx: &App) -> bool {
    let label = tool_call.label.read(cx).source();
    [
        tool_call.name.as_deref(),
        tool_call.tool_name.as_deref(),
        Some(label),
    ]
    .into_iter()
    .flatten()
    .any(|name| {
        let name = name.to_lowercase().replace([' ', '\\'], "_");
        name.contains("journal_note")
    })
}

pub(crate) fn render_note_card(
    tool_call: &ToolCall,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Option<AnyElement> {
    if !matches!(tool_call.status(), ToolCallStatus::Completed) || !is_note_call(tool_call, cx) {
        return None;
    }
    if !pattern_journal_enabled(cx) {
        return Some(gpui::Empty.into_any_element());
    }
    let mut note = serde_json::from_value::<Note>(tool_call.raw_input.clone()?).ok()?;
    let journal = PatternJournal::try_global(cx)?;
    let entry = logged_entry(tool_call, journal.read(cx));
    if entry.is_some_and(|entry| !entry.is_active()) {
        return Some(muted_line("Note removed from your journal".into()));
    }
    // The entry may have been corrected since.
    if let Some(entry) = entry {
        note.pattern = entry.pattern.clone();
        note.situation = entry.situation.clone();
        note.why_here = entry.why_here.clone();
        note.file = (!entry.place.is_empty()).then(|| entry.place.clone());
        note.line = None;
    }
    let state = card_state(journal.read(cx), entry, &note);
    if let CardState::Resting = state {
        return Some(muted_line(format!(
            "Pattern: {} (in your journal)",
            note.pattern
        )));
    }

    let id = tool_call.id.0.clone();
    let hidden = matches!(state, CardState::Asked(_));
    let colors = cx.theme().colors();
    let title = if hidden {
        "What's this pattern called?".to_string()
    } else {
        note.pattern.clone()
    };
    let place = note.file.as_ref().map(|file| match note.line {
        Some(line) => format!("{file}:{line}"),
        None => file.clone(),
    });
    let result = match &state {
        CardState::Answered(EventKind::Recalled) => Some(("You knew it", Color::Success)),
        CardState::Answered(EventKind::Forgot) => Some(("Missed it", Color::Warning)),
        _ => None,
    };

    // Pulled left so the buttons' text lines up with the card's.
    let buttons = h_flex()
        .ml_neg_1()
        .gap_1()
        .flex_wrap()
        .map(|buttons| match state {
            CardState::Asked(event) => {
                let journal = journal.clone();
                buttons.child(
                    div().debug_selector(|| "zzed-note-reveal".into()).child(
                        Button::new(format!("journal-reveal-{id}"), "Reveal")
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::Small)
                            .on_click(move |_, _, cx| {
                                journal
                                    .update(cx, |journal, cx| journal.reveal(event.id.clone(), cx))
                            }),
                    ),
                )
            }
            CardState::Revealed(event) => buttons.children(
                [("Knew it", true), ("Missed it", false)].map(|(label, knew_it)| {
                    let journal = journal.clone();
                    let event = event.clone();
                    div()
                        .debug_selector(move || format!("zzed-note-{label}"))
                        .child(
                            Button::new(format!("journal-{label}-{id}"), label)
                                .style(ButtonStyle::Filled)
                                .label_size(LabelSize::Small)
                                .on_click(move |_, _, cx| {
                                    journal.update(cx, |journal, cx| {
                                        journal.answer_note(event.clone(), knew_it, cx)
                                    })
                                }),
                        )
                }),
            ),
            _ => buttons,
        })
        .when(!hidden, |buttons| {
            let pattern = pattern_key(&note.pattern);
            let journal_workspace = workspace.clone();
            buttons
                .child(
                    Button::new(format!("journal-open-{id}"), "Open in Journal")
                        .label_size(LabelSize::Small)
                        .on_click(move |_, window, cx| {
                            let pattern = pattern.clone();
                            journal_workspace
                                .update(cx, |workspace, cx| {
                                    open_journal(workspace, Some(pattern), window, cx)
                                })
                                .log_err();
                        }),
                )
                .child(discuss_menu(
                    format!("journal-discuss-{id}"),
                    note.pattern.clone(),
                    workspace.clone(),
                ))
        });

    Some(
        v_flex()
            .mx_5()
            .my_1()
            .p_2()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.element_background.opacity(0.5))
            .debug_selector(|| "zzed-pattern-note".into())
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Icon::from_path(JOURNAL_ICON)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(Label::new(title).weight(gpui::FontWeight::SEMIBOLD))
                    .children(
                        result.map(|(text, color)| {
                            Label::new(text).size(LabelSize::Small).color(color)
                        }),
                    ),
            )
            .child(div().text_ui(cx).child(note.situation.clone()))
            .when(!hidden, |card| {
                card.when(!note.why_here.is_empty(), |card| {
                    card.child(
                        div()
                            .text_ui(cx)
                            .text_color(colors.text_muted)
                            .child(format!("Why here: {}", note.why_here)),
                    )
                })
            })
            .children(
                place.map(|place| {
                    place_button(format!("journal-place-{id}"), place, workspace.clone())
                }),
            )
            .child(buttons)
            .into_any_element(),
    )
}

fn muted_line(text: String) -> AnyElement {
    div()
        .mx_5()
        .my_1()
        .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
        .into_any_element()
}

/// The entry that `journal_note` told the agent it logged.
fn logged_entry<'a>(tool_call: &ToolCall, journal: &'a PatternJournal) -> Option<&'a JournalEvent> {
    let output = tool_call.raw_output.as_ref()?.to_string();
    let (_, id) = output.split_once(LOGGED_ENTRY)?;
    journal.entry(id.get(..36)?)
}

fn card_state(journal: &PatternJournal, entry: Option<&JournalEvent>, note: &Note) -> CardState {
    let event = entry.or_else(|| journal.note_event(&note.pattern, &note.situation));
    let Some(event) = event else {
        let key = pattern_key(&note.pattern);
        let is_known = journal
            .events
            .iter()
            .any(|event| event.is_active() && pattern_key(&event.pattern) == key);
        return if is_known {
            CardState::Resting
        } else {
            CardState::Shown
        };
    };
    if event.kind != EventKind::Asked {
        CardState::Shown
    } else if let Some(answer) = journal.answer_to(event) {
        CardState::Answered(answer)
    } else if journal.is_revealed(&event.id) {
        CardState::Revealed(event.clone())
    } else {
        CardState::Asked(event.clone())
    }
}

pub(super) fn place_button(
    id: String,
    place: String,
    workspace: WeakEntity<Workspace>,
) -> impl IntoElement {
    let link = place_link(&place);
    h_flex().ml_neg_1().child(
        Button::new(id, place)
            .label_size(LabelSize::Small)
            .color(Color::Accent)
            .tooltip(Tooltip::text("Open File"))
            .on_click(move |_, window, cx| open_link(link.clone().into(), &workspace, window, cx)),
    )
}

/// "Discuss in…": a side tab, or one of the open chats, as Explain offers.
pub(super) fn discuss_menu(
    id: String,
    pattern: String,
    workspace: WeakEntity<Workspace>,
) -> impl IntoElement {
    PopoverMenu::new(SharedString::from(format!("{id}-menu")))
        .trigger(
            Button::new(id, "Discuss in…")
                .label_size(LabelSize::Small)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
        )
        .menu(move |window, cx| {
            let threads = workspace
                .upgrade()
                .zip(cx.try_global::<ZzedAgentThreads>())
                .map(|(workspace, threads)| (threads.0)(&workspace, cx))
                .unwrap_or_default();
            let pattern = pattern.clone();
            let workspace = workspace.clone();
            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                let discuss = move |thread: Option<String>| {
                    let pattern = pattern.clone();
                    let workspace = workspace.clone();
                    move |window: &mut Window, cx: &mut App| {
                        let pattern = pattern.clone();
                        let workspace = workspace.clone();
                        let thread = thread.clone();
                        // Once the menu has closed, which moves the focus.
                        window.defer(cx, move |window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    discuss_pattern(workspace, &pattern, thread, window, cx)
                                })
                                .log_err();
                        });
                    }
                };
                let mut menu = menu.entry("Side Tab", None, discuss(None));
                if !threads.is_empty() {
                    menu = menu.separator();
                }
                for thread in threads {
                    menu = menu.entry(
                        thread.title.clone(),
                        None,
                        discuss(Some(thread.key.to_string())),
                    );
                }
                menu
            }))
        })
}

/// Asks in a side tab, or fills in the prompt of the chat `thread` names. Not
/// `ExplainCode`, which would remember the choice as the one for explanations.
pub(crate) fn discuss_pattern(
    workspace: &mut Workspace,
    pattern: &str,
    thread: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let prompt = discuss_prompt(pattern);
    if thread.is_some() {
        ask_agent(workspace, &ZzedAskAgent { prompt, thread }, window, cx);
    } else {
        let title = SharedString::from(format!("Discuss: {pattern}"));
        explain_in_side_tab(workspace, Some(title), prompt, None, None, window, cx);
    }
}

fn discuss_prompt(pattern: &str) -> String {
    format!(
        "I'm learning the design pattern \"{pattern}\" and want to discuss it. Search this \
         repository for real places that use it, or that have the situation it's for, and link \
         them. For each, say why the pattern fits there and what would go wrong without it. Then \
         say where in this repository it would be the wrong choice. Don't change any files."
    )
}
