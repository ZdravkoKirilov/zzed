//! Zzed: the "Continue in New Chat…" dialog. The agent on top, the old
//! thread's own preselected, and below it what the new chat gets of the old
//! one: its transcript, or a summary written by a model. The dialog opens with
//! the choice made last time.

use std::cell::RefCell;
use std::rc::Rc;

use fs::Fs;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, MouseDownEvent,
    SharedString, WeakEntity, Window,
};
use language_model::{LanguageModel, LanguageModelRegistry};
use language_model_selector::{LanguageModelSelector, language_model_picker, toggle_in_settings};
use project::Project;
use settings::update_settings_file;
use ui::{
    ContextMenu, DropdownMenu, DropdownStyle, IconPosition, KeyBinding, Modal, ModalFooter,
    ModalHeader, Section, ToggleButtonGroup, ToggleButtonGroupStyle, ToggleButtonSimple,
    prelude::*,
};
use workspace::{ModalView, MultiWorkspace, Workspace};

use super::{
    ContinueSource, Place, SummaryModel, continue_thread, installed_agents, last_summary_model,
    new_thread_menu_entry,
};
use crate::Agent;

/// Deferred, because callers may be inside an update of the workspace or of
/// the tab being continued, and the dialog reads both.
pub(super) fn open(
    workspace: WeakEntity<Workspace>,
    source: ContinueSource,
    agent: Option<Agent>,
    place: Place,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(thread_workspace) = workspace.upgrade() else {
            return;
        };
        let project = thread_workspace.read(cx).project().clone();
        // The sidebar also lists threads of workspaces that aren't showing;
        // a modal opened in one of those would be invisible.
        let visible_workspace = window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
            .unwrap_or(thread_workspace);
        visible_workspace.update(cx, |visible_workspace, cx| {
            visible_workspace.toggle_modal(window, cx, |window, cx| {
                ContinueDialog::new(workspace, project, source, agent, place, window, cx)
            });
        });
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ContextTransfer {
    Transcript,
    Summary,
}

pub(crate) struct ContinueDialog {
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    source: ContinueSource,
    place: Place,
    agents: Vec<(Agent, SharedString, Option<Option<SharedString>>)>,
    pub(crate) agent: Agent,
    pub(crate) transfer: ContextTransfer,
    /// Shared with the model selector, whose callbacks run while this dialog
    /// may be mid-update.
    summary_model: Rc<RefCell<Option<LanguageModel>>>,
    model_selector: Entity<LanguageModelSelector>,
    focus_handle: FocusHandle,
}

impl ContinueDialog {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        source: ContinueSource,
        agent: Option<Agent>,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_model = last_summary_model(cx);
        let transfer = if last_model.is_some() {
            ContextTransfer::Summary
        } else {
            ContextTransfer::Transcript
        };
        let summary_model =
            Rc::new(RefCell::new(last_model.or_else(|| {
                LanguageModelRegistry::read_global(cx).thread_summary_model(cx)
            })));
        let focus_handle = cx.focus_handle();
        let dialog = cx.weak_entity();
        let picker = cx.new(|cx| {
            let fs = <dyn Fs>::global(cx);
            language_model_picker(
                {
                    let summary_model = summary_model.clone();
                    move |_| summary_model.borrow().clone()
                },
                {
                    let summary_model = summary_model.clone();
                    move |model, cx| {
                        *summary_model.borrow_mut() = Some(model);
                        cx.notify(dialog.entity_id());
                    }
                },
                move |model, should_be_favorite, cx| {
                    toggle_in_settings(model, should_be_favorite, fs.clone(), cx)
                },
                true,
                focus_handle.clone(),
                window,
                cx,
            )
        });
        Self {
            agents: installed_agents(&project, cx),
            agent: agent.unwrap_or_else(|| source.agent.clone()),
            workspace,
            project: project.downgrade(),
            source,
            place,
            transfer,
            summary_model,
            model_selector: cx
                .new(|_| LanguageModelSelector::new(picker).cycle_favorite_models_enabled(false)),
            focus_handle,
        }
    }

    fn set_transfer(&mut self, transfer: ContextTransfer, cx: &mut Context<Self>) {
        self.transfer = transfer;
        cx.notify();
    }

    fn step_agent(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.agents.len();
        let current = self
            .agents
            .iter()
            .position(|(agent, _, _)| *agent == self.agent)
            .unwrap_or(0);
        let next = if forward {
            current + 1
        } else {
            current + count.saturating_sub(1)
        };
        if let Some((agent, _, _)) = next
            .checked_rem(count)
            .and_then(|index| self.agents.get(index))
        {
            self.agent = agent.clone();
            cx.notify();
        }
    }

    /// `None` when a summary is wanted but there's no model to write it.
    fn chosen_summary_model(&self, cx: &App) -> Option<Option<SummaryModel>> {
        match self.transfer {
            ContextTransfer::Transcript => Some(None),
            ContextTransfer::Summary => {
                let model = self.summary_model.borrow().clone()?;
                let provider =
                    LanguageModelRegistry::read_global(cx).provider(&model.provider_id())?;
                Some(Some((model, provider)))
            }
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(summary_model) = self.chosen_summary_model(cx) else {
            return;
        };
        remember_choice(summary_model.as_ref().map(|(model, _)| model), cx);
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let source = self.source.clone();
        let agent = self.agent.clone();
        let place = self.place;
        cx.emit(DismissEvent);
        // After the modal has closed and handed focus back.
        window.defer(cx, move |window, cx| {
            continue_thread(
                workspace,
                project,
                source,
                agent,
                summary_model,
                place,
                window,
                cx,
            );
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn agent_dropdown(&self, window: &mut Window, cx: &mut Context<Self>) -> DropdownMenu {
        let label = self
            .agents
            .iter()
            .find(|(agent, _, _)| *agent == self.agent)
            .map(|(_, label, _)| label.clone())
            .unwrap_or_else(|| self.agent.id().0);
        let agents = self.agents.clone();
        let selected = self.agent.clone();
        let current = self.source.agent.clone();
        let dialog = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            for (agent, label, icon_path) in agents {
                let label = if agent == current {
                    SharedString::from(format!("{label} (current)"))
                } else {
                    label
                };
                let dialog = dialog.clone();
                let is_selected = agent == selected;
                menu = menu.item(
                    new_thread_menu_entry(label, icon_path, None)
                        .toggleable(IconPosition::End, is_selected)
                        .handler(move |_window, cx| {
                            dialog
                                .update(cx, |dialog, cx| {
                                    dialog.agent = agent.clone();
                                    cx.notify();
                                })
                                .ok();
                        }),
                );
            }
            menu
        });
        DropdownMenu::new("zzed-continue-agent", label, menu)
            .style(DropdownStyle::Outlined)
            .full_width(true)
            .aria_label("Agent")
    }
}

/// `agent.handoff_summary_model` holds the last choice: a model for a summary,
/// nothing for the transcript.
fn remember_choice(summary_model: Option<&LanguageModel>, cx: &App) {
    let choice =
        summary_model.map(|model| (model.provider_id().0.to_string(), model.id().0.to_string()));
    update_settings_file(
        <dyn Fs>::global(cx),
        cx,
        move |settings, _cx| match choice {
            Some((provider, model)) => settings
                .agent
                .get_or_insert_default()
                .set_handoff_summary_model(provider, model),
            None => {
                if let Some(agent) = settings.agent.as_mut() {
                    agent.handoff_summary_model = None;
                }
            }
        },
    );
}

impl EventEmitter<DismissEvent> for ContinueDialog {}

impl Focusable for ContinueDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ContinueDialog {}

impl Render for ContinueDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_summary = self.transfer == ContextTransfer::Summary;
        let can_continue = self.chosen_summary_model(cx).is_some();
        let explanation = if is_summary {
            "A model summarizes this chat first. The new chat gets the summary."
        } else {
            "The new chat gets this chat's condensed transcript."
        };
        let field_label =
            |label: &'static str| Label::new(label).size(LabelSize::Small).color(Color::Muted);

        v_flex()
            .id("zzed-continue-dialog")
            .key_context("ZzedContinueDialog")
            .w(rems(28.))
            .elevation_3(cx)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &menu::SelectNext, _, cx| this.step_agent(true, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectPrevious, _, cx| this.step_agent(false, cx)),
            )
            .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.focus_handle.focus(window, cx);
            }))
            .child(
                Modal::new("zzed-continue", None)
                    .header(
                        ModalHeader::new()
                            .headline("Continue in New Chat")
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(field_label("Agent"))
                                        .child(self.agent_dropdown(window, cx)),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(field_label("What to carry over"))
                                        .child(
                                            ToggleButtonGroup::single_row(
                                                "zzed-continue-transfer",
                                                [
                                                    ToggleButtonSimple::new(
                                                        "Transcript",
                                                        cx.listener(|this, _, _, cx| {
                                                            this.set_transfer(
                                                                ContextTransfer::Transcript,
                                                                cx,
                                                            )
                                                        }),
                                                    ),
                                                    ToggleButtonSimple::new(
                                                        "Summary",
                                                        cx.listener(|this, _, _, cx| {
                                                            this.set_transfer(
                                                                ContextTransfer::Summary,
                                                                cx,
                                                            )
                                                        }),
                                                    ),
                                                ],
                                            )
                                            .style(ToggleButtonGroupStyle::Outlined)
                                            .selected_index(usize::from(is_summary)),
                                        )
                                        .child(field_label(explanation)),
                                )
                                .when(is_summary, |this| {
                                    this.child(
                                        h_flex()
                                            .justify_between()
                                            .child(field_label("Summary model"))
                                            .child(self.model_selector.clone()),
                                    )
                                }),
                        ),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .child(Button::new("cancel", "Cancel").on_click(cx.listener(
                                    |this, _, window, cx| this.cancel(&menu::Cancel, window, cx),
                                )))
                                .child(
                                    Button::new("continue", "Continue")
                                        .style(ButtonStyle::Filled)
                                        .disabled(!can_continue)
                                        .key_binding(
                                            KeyBinding::for_action(&menu::Confirm, cx)
                                                .map(|binding| binding.size(rems_from_px(12_f32))),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm(&menu::Confirm, window, cx)
                                        })),
                                ),
                        ),
                    ),
            )
    }
}
