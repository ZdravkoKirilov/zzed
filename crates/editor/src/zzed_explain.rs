//! Zzed: "Explain" asks an agent to explain code, from the editor's context
//! menu (the selection), a diff view's review bar (the files it shows) or text
//! selected in an agent chat. The user picks a style, and a chat unless the
//! text is from one, and the request waits as a chip in its message box. The last style is remembered across
//! restarts. `agent_ui` handles [`ExplainCode`], since this crate can't depend
//! on it.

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

/// What to explain when it isn't the editor's selection.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ExplainScope {
    /// Written for the agent.
    pub prompt: String,
    /// A few words for the chip.
    pub label: String,
}

/// Asks an agent to explain the selected code, in the style and chat you pick.
/// The request waits in the chat's message box for you to send.
#[derive(Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ExplainCode {
    /// One of the style names, picked when the menu opens; the last one used when unset.
    #[serde(default)]
    pub style: Option<String>,
    /// What to explain; the editor's selection when unset.
    #[serde(default)]
    #[schemars(skip)]
    pub scope: Option<ExplainScope>,
    /// The chat to use, as the review bar names it; asks when it or the style is unset.
    #[serde(default)]
    #[schemars(skip)]
    pub thread: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RememberedExplainStyle {
    style: String,
}

impl Global for RememberedExplainStyle {}

const EXPLAIN_CHOICES_KEY: &str = "zzed_explain_choices";

pub fn last_explain_style(cx: &App) -> String {
    if let Some(remembered) = cx.try_global::<RememberedExplainStyle>() {
        return remembered.style.clone();
    }
    KeyValueStore::global(cx)
        .read_kvp(EXPLAIN_CHOICES_KEY)
        .log_err()
        .flatten()
        .and_then(|value| serde_json::from_str::<RememberedExplainStyle>(&value).log_err())
        .map(|remembered| remembered.style)
        .unwrap_or_else(|| BUILT_IN_STYLES[0].0.to_string())
}

pub fn remember_explain_style(style: &str, cx: &mut App) {
    let remembered = RememberedExplainStyle {
        style: style.to_string(),
    };
    if cx.try_global::<RememberedExplainStyle>() == Some(&remembered) {
        return;
    }
    let Some(value) = serde_json::to_string(&remembered).log_err() else {
        return;
    };
    cx.set_global(remembered);
    let store = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .write_kvp(EXPLAIN_CHOICES_KEY.to_string(), value)
            .await
    })
    .detach_and_log_err(cx);
}

/// Adds the styles, with the last one used ticked. Picking one calls `explain`.
pub fn explain_menu(
    mut menu: ContextMenu,
    explain: impl Fn(&str, &mut Window, &mut App) + Clone + 'static,
    cx: &App,
) -> ContextMenu {
    let last_style = last_explain_style(cx);
    for style in explain_styles(cx) {
        let explain = explain.clone();
        let name = style.name;
        menu = menu.toggleable_entry(
            name.clone(),
            last_style == name.as_ref(),
            IconPosition::Start,
            None,
            move |window, cx| explain(&name, window, cx),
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
