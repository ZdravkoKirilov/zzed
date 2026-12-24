//! Zzed: the skills this chat activated, out of those its agent has, as a menu in the
//! strip above the message editor.

use super::*;
use crate::zzed_mcp_status::Skill;

/// What Claude Code and Droid call the tool that loads a skill.
const SKILL_TOOL: &str = "Skill";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActivatedSkill {
    pub(crate) name: SharedString,
    /// Where it was activated last.
    pub(crate) entry_ix: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SkillUsage {
    /// In the order they were first activated.
    pub(crate) activated: Vec<ActivatedSkill>,
    /// `None` when the agent hasn't said which skills it has.
    pub(crate) unused: Option<Vec<SharedString>>,
}

impl SkillUsage {
    pub(crate) fn new(thread: &AcpThread, known: Option<&[Skill]>) -> Self {
        let mut activated: Vec<ActivatedSkill> = Vec::new();
        for (entry_ix, entry) in thread.entries().iter().enumerate() {
            let name = match entry {
                AgentThreadEntry::ToolCall(tool_call) => loaded_skill(tool_call)
                    .map(|name| find_skill(known, name).unwrap_or_else(|| name.to_string().into())),
                // The agent reports no tool call for a skill the user starts, and only
                // the list tells it from other commands.
                AgentThreadEntry::UserMessage(message) => {
                    slash_command(message).and_then(|name| find_skill(known, name))
                }
                _ => None,
            };
            let Some(name) = name else {
                continue;
            };
            match activated.iter_mut().find(|skill| skill.name == name) {
                Some(skill) => skill.entry_ix = entry_ix,
                None => activated.push(ActivatedSkill { name, entry_ix }),
            }
        }
        let unused = known.map(|known| {
            known
                .iter()
                .map(|skill| skill.name.clone())
                .filter(|name| !activated.iter().any(|skill| skill.name == *name))
                .collect()
        });
        Self { activated, unused }
    }

    pub(crate) fn label(&self) -> String {
        let activated = self.activated.len();
        match &self.unused {
            Some(unused) => format!("{activated}/{} skills", activated + unused.len()),
            None => format!("{activated} {}", pluralize("skill", activated)),
        }
    }

    fn tooltip(&self) -> String {
        let activated = self.activated.len();
        match &self.unused {
            Some(unused) => format!(
                "{activated} of {} Skills Activated in This Chat",
                activated + unused.len()
            ),
            None => "Skills Activated in This Chat".to_string(),
        }
    }
}

fn loaded_skill(tool_call: &ToolCall) -> Option<&str> {
    if tool_call.tool_name.as_deref() != Some(SKILL_TOOL)
        || !matches!(tool_call.status(), ToolCallStatus::Completed)
    {
        return None;
    }
    let name = tool_call.raw_input.as_ref()?.get("skill")?.as_str()?;
    let name = name.trim().trim_start_matches('/');
    (!name.is_empty()).then_some(name)
}

fn slash_command(message: &acp_thread::UserMessage) -> Option<&str> {
    let acp_v2::ContentBlock::Text(text) = message.content.source_blocks().first()? else {
        return None;
    };
    text.text.strip_prefix('/')?.split_whitespace().next()
}

/// The listed name of a skill. Agents also accept its aliases, and its name with the
/// plugin it comes from.
fn find_skill(known: Option<&[Skill]>, name: &str) -> Option<SharedString> {
    let known = known?;
    let find = |name: &str| {
        known
            .iter()
            .find(|skill| skill.name == name)
            .or_else(|| {
                known
                    .iter()
                    .find(|skill| skill.aliases.iter().any(|alias| alias == name))
            })
            .map(|skill| skill.name.clone())
    };
    find(name).or_else(|| find(name.rsplit_once(':')?.1))
}

impl ThreadView {
    pub(crate) fn zzed_skill_usage(&self, cx: &App) -> SkillUsage {
        let servers = self.zzed_mcp.as_ref().map(|mcp| mcp.servers().read(cx));
        SkillUsage::new(
            self.thread.read(cx),
            servers.and_then(|servers| servers.skills()),
        )
    }

    pub(super) fn zzed_render_skills(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let usage = self.zzed_skill_usage(cx);
        if usage.activated.is_empty() {
            return None;
        }
        let this = cx.weak_entity();
        let trigger = Button::new("zzed-skills", usage.label())
            .label_size(LabelSize::XSmall)
            .color(Color::Muted)
            .start_icon(
                Icon::new(IconName::Sparkle)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .end_icon(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            );
        Some(
            PopoverMenu::new("zzed-skills-menu")
                .trigger_with_tooltip(trigger, Tooltip::text(usage.tooltip()))
                .anchor(gpui::Anchor::BottomLeft)
                .menu(move |window, cx| {
                    let usage = usage.clone();
                    let this = this.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        skills_menu(menu, usage, this)
                    }))
                })
                .into_any_element(),
        )
    }
}

fn skills_menu(
    mut menu: ContextMenu,
    usage: SkillUsage,
    view: WeakEntity<ThreadView>,
) -> ContextMenu {
    menu = menu.header("Activated");
    for ActivatedSkill { name, entry_ix } in usage.activated {
        let view = view.clone();
        menu = menu.item(
            ContextMenuEntry::new(name)
                .icon(IconName::Check)
                .icon_color(Color::Success)
                .handler(move |_, cx| {
                    view.update(cx, |view, cx| view.scroll_to_entry(entry_ix, cx))
                        .log_err();
                }),
        );
    }
    let unused = usage.unused.unwrap_or_default();
    if !unused.is_empty() {
        menu = menu.separator().header("Not Used in This Chat");
        for name in unused {
            menu = menu.item(ContextMenuEntry::new(name).disabled(true));
        }
    }
    menu
}
