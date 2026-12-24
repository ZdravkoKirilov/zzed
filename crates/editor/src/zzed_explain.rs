//! Zzed: "Explain" asks an agent to explain code, from the editor's context
//! menu (the selection), a diff view's review bar (the files it shows) or text
//! selected in an agent chat. The style and where the answer goes are remembered across restarts. `agent_ui`
//! handles [`ExplainCode`], since this crate can't depend on it.

use db::kvp::KeyValueStore;
use gpui::{Action, App, AppContext as _, Global, SharedString, TaskExt as _};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{ExplainStyleContent, RegisterSetting, Settings};
use ui::{ContextMenu, IconPosition, Window};
use util::ResultExt as _;

#[derive(Clone, Debug, PartialEq)]
pub struct ExplainStyle {
    pub name: SharedString,
    pub instruction: SharedString,
}

const BUILT_IN_STYLES: &[(&str, &str)] = &[
    (
        "Normal",
        "Explain it for an experienced developer who didn't write it: what it does, \
         why it's done this way, and anything surprising or risky.",
    ),
    (
        "Simpler",
        "Explain it simply: plain words, short sentences, no jargon, and leave out \
         details that don't change the big picture.",
    ),
    (
        "Like I'm 5",
        "Explain it like I'm five: an everyday analogy, very short sentences and no \
         programming terms.",
    ),
    (
        "Caveman",
        "Explain it caveman style: tiny broken sentences, only the key ideas, no \
         filler. Like: \"Function take list. Throw out bad thing. Give back rest.\"",
    ),
];

/// The custom styles from the `agent.explain_styles` setting.
#[derive(Clone, RegisterSetting)]
struct ExplainSettings {
    custom_styles: Vec<ExplainStyleContent>,
}

impl Settings for ExplainSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            custom_styles: content
                .agent
                .as_ref()
                .and_then(|agent| agent.explain_styles.clone())
                .unwrap_or_default(),
        }
    }
}

/// The built-in styles, then the custom ones from settings. A custom style
/// named like a built-in one replaces its prompt.
pub fn explain_styles(cx: &App) -> Vec<ExplainStyle> {
    let mut styles = BUILT_IN_STYLES
        .iter()
        .map(|(name, instruction)| ExplainStyle {
            name: SharedString::new_static(name),
            instruction: SharedString::new_static(instruction),
        })
        .collect::<Vec<_>>();
    for custom in &ExplainSettings::get_global(cx).custom_styles {
        let name = custom.name.trim();
        let instruction = custom.prompt.trim();
        if name.is_empty() || instruction.is_empty() {
            continue;
        }
        let style = ExplainStyle {
            name: SharedString::from(name.to_string()),
            instruction: SharedString::from(instruction.to_string()),
        };
        match styles
            .iter_mut()
            .find(|existing| existing.name == style.name)
        {
            Some(existing) => *existing = style,
            None => styles.push(style),
        }
    }
    styles
}

/// The instruction for the style called `name`, or the first style's when
/// there's no such style (for example a custom one since removed).
pub fn explain_style_instruction(name: &str, cx: &App) -> SharedString {
    let styles = explain_styles(cx);
    styles
        .iter()
        .find(|style| style.name == name)
        .or(styles.first())
        .map(|style| style.instruction.clone())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExplainAnswerIn {
    /// A new tab, forked from the chat where the agent can, so the main chat stays clean.
    #[default]
    SideTab,
    /// The chat itself, with the prompt filled in for the user to send.
    Chat,
}

/// Asks an agent to explain the selected code.
#[derive(Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ExplainCode {
    /// One of the style names; the last one used when unset.
    #[serde(default)]
    pub style: Option<String>,
    /// Where the answer goes; the last choice when unset.
    #[serde(default)]
    pub answer_in: Option<ExplainAnswerIn>,
    /// What to explain, written for the agent; the editor's selection when unset.
    #[serde(default)]
    #[schemars(skip)]
    pub scope: Option<String>,
    /// The chat to use, as the review bar names it; the last used chat when unset.
    #[serde(default)]
    #[schemars(skip)]
    pub thread: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExplainChoices {
    pub style: String,
    pub answer_in: ExplainAnswerIn,
}

impl Default for ExplainChoices {
    fn default() -> Self {
        Self {
            style: BUILT_IN_STYLES[0].0.to_string(),
            answer_in: ExplainAnswerIn::default(),
        }
    }
}

struct RememberedExplainChoices(ExplainChoices);

impl Global for RememberedExplainChoices {}

const EXPLAIN_CHOICES_KEY: &str = "zzed_explain_choices";

pub fn explain_choices(cx: &App) -> ExplainChoices {
    if let Some(remembered) = cx.try_global::<RememberedExplainChoices>() {
        return remembered.0.clone();
    }
    KeyValueStore::global(cx)
        .read_kvp(EXPLAIN_CHOICES_KEY)
        .log_err()
        .flatten()
        .and_then(|value| serde_json::from_str(&value).log_err())
        .unwrap_or_default()
}

pub fn remember_explain_choices(choices: ExplainChoices, cx: &mut App) {
    if cx
        .try_global::<RememberedExplainChoices>()
        .is_some_and(|remembered| remembered.0 == choices)
    {
        return;
    }
    let Some(value) = serde_json::to_string(&choices).log_err() else {
        return;
    };
    cx.set_global(RememberedExplainChoices(choices));
    let store = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .write_kvp(EXPLAIN_CHOICES_KEY.to_string(), value)
            .await
    })
    .detach_and_log_err(cx);
}

/// Adds the styles, which explain right away, and the choice of where answers go.
pub fn explain_menu(
    mut menu: ContextMenu,
    chat_label: SharedString,
    explain: impl Fn(Option<String>, &mut Window, &mut App) + Clone + 'static,
    cx: &App,
) -> ContextMenu {
    let choices = explain_choices(cx);
    for style in explain_styles(cx) {
        let explain = explain.clone();
        let name = style.name;
        menu = menu.toggleable_entry(
            name.clone(),
            choices.style == name.as_ref(),
            IconPosition::Start,
            None,
            move |window, cx| explain(Some(name.to_string()), window, cx),
        );
    }
    menu = menu.separator().header("Answer in");
    for (label, answer_in) in [
        (
            SharedString::new_static("Side tab"),
            ExplainAnswerIn::SideTab,
        ),
        (chat_label, ExplainAnswerIn::Chat),
    ] {
        let style = choices.style.clone();
        menu = menu.toggleable_entry(
            label,
            choices.answer_in == answer_in,
            IconPosition::Start,
            None,
            move |_, cx| {
                remember_explain_choices(
                    ExplainChoices {
                        style: style.clone(),
                        answer_in,
                    },
                    cx,
                );
                cx.refresh_windows();
            },
        );
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _};
    use settings::SettingsStore;

    #[gpui::test]
    fn custom_styles_follow_the_built_in_ones(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent.get_or_insert_default().explain_styles = Some(vec![
                        ExplainStyleContent {
                            name: "Pirate".into(),
                            prompt: "Explain it like a pirate.".into(),
                        },
                        ExplainStyleContent {
                            name: "Simpler".into(),
                            prompt: "Explain it in one sentence.".into(),
                        },
                        ExplainStyleContent {
                            name: " ".into(),
                            prompt: "Ignored.".into(),
                        },
                    ]);
                });
            });
            let names = explain_styles(cx)
                .into_iter()
                .map(|style| style.name.to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                names,
                ["Normal", "Simpler", "Like I'm 5", "Caveman", "Pirate"]
            );
            assert_eq!(
                explain_style_instruction("Simpler", cx),
                "Explain it in one sentence."
            );
            assert_eq!(
                explain_style_instruction("Pirate", cx),
                "Explain it like a pirate."
            );
            assert_eq!(
                explain_style_instruction("Removed", cx),
                explain_style_instruction("Normal", cx)
            );
        });
    }
}
