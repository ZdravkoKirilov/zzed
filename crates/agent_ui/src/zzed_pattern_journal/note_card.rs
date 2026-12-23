//! Draws a `journal_note` call as a card in the chat. A pattern that's due
//! hides its name until the user has had a guess.

use acp_thread::{ToolCall, ToolCallStatus};
use editor::zzed_explain::{ExplainAnswerIn, ExplainCode};
use git_ui::zzed_review_view::ZzedAgentThreads;
use gpui::{AnyElement, WeakEntity};
use serde::Deserialize;
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};

use super::*;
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
    let note = serde_json::from_value::<Note>(tool_call.raw_input.clone()?).ok()?;
    let journal = PatternJournal::try_global(cx)?;
    let state = card_state(journal.read(cx), &note);
    if let CardState::Resting = state {
        return Some(
            div()
                .mx_5()
                .my_1()
                .child(
                    Label::new(format!("Pattern: {} (in your journal)", note.pattern))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
        );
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
        CardState::Answered(_) => Some(("Missed it", Color::Warning)),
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

fn card_state(journal: &PatternJournal, note: &Note) -> CardState {
    let Some(event) = journal.note_event(&note.pattern, &note.situation) else {
        let key = pattern_key(&note.pattern);
        let is_known = journal
            .events
            .iter()
            .any(|event| pattern_key(&event.pattern) == key);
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
            Some(ContextMenu::build(window, cx, move |menu, _, _| {
                let discuss = move |answer_in, thread: Option<String>| {
                    let scope = discuss_prompt(&pattern);
                    move |window: &mut Window, cx: &mut App| {
                        window.dispatch_action(
                            Box::new(ExplainCode {
                                style: None,
                                answer_in: Some(answer_in),
                                scope: Some(scope.clone()),
                                thread: thread.clone(),
                            }),
                            cx,
                        );
                    }
                };
                let mut menu =
                    menu.entry("Side Tab", None, discuss(ExplainAnswerIn::SideTab, None));
                if !threads.is_empty() {
                    menu = menu.separator();
                }
                for thread in threads {
                    menu = menu.entry(
                        thread.title.clone(),
                        None,
                        discuss(ExplainAnswerIn::Chat, Some(thread.key.to_string())),
                    );
                }
                menu
            }))
        })
}

fn discuss_prompt(pattern: &str) -> String {
    format!(
        "I'm learning the design pattern \"{pattern}\" and want to discuss it. Search this \
         repository for real places that use it, or that have the situation it's for, and link \
         them. For each, say why the pattern fits there and what would go wrong without it. Then \
         say where in this repository it would be the wrong choice. Don't change any files."
    )
}
