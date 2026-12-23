//! Zzed: "Explain" asks an agent to explain code, from the editor's context
//! menu (the selection) or a diff view's review bar (the files it shows). The
//! style and where the answer goes are remembered across restarts. `agent_ui`
//! handles [`ExplainCode`], since this crate can't depend on it.

use db::kvp::KeyValueStore;
use gpui::{Action, App, AppContext as _, Global, TaskExt as _};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use util::ResultExt as _;

pub struct ExplainStyle {
    pub name: &'static str,
    pub instruction: &'static str,
}

pub const EXPLAIN_STYLES: &[ExplainStyle] = &[
    ExplainStyle {
        name: "Normal",
        instruction: "Explain it for an experienced developer who didn't write it: what it does, \
                      why it's done this way, and anything surprising or risky.",
    },
    ExplainStyle {
        name: "Simpler",
        instruction: "Explain it simply: plain words, short sentences, no jargon, and leave out \
                      details that don't change the big picture.",
    },
    ExplainStyle {
        name: "Like I'm 5",
        instruction: "Explain it like I'm five: an everyday analogy, very short sentences and no \
                      programming terms.",
    },
    ExplainStyle {
        name: "Caveman",
        instruction: "Explain it caveman style: tiny broken sentences, only the key ideas, no \
                      filler. Like: \"Function take list. Throw out bad thing. Give back rest.\"",
    },
];

/// The instruction for the style called `name`, or the first style's.
pub fn explain_style_instruction(name: &str) -> &'static str {
    EXPLAIN_STYLES
        .iter()
        .find(|style| style.name == name)
        .unwrap_or(&EXPLAIN_STYLES[0])
        .instruction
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
            style: EXPLAIN_STYLES[0].name.to_string(),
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
