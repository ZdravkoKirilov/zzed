//! Zzed: tells agents how to use the pattern journal. Most read it from the
//! instructions of Zed's MCP server, but Droid ignores those, so it gets them
//! as a skill, on the machine it runs on.

use std::io;
use std::path::Path;

pub const PATTERN_JOURNAL_INSTRUCTIONS: &str = include_str!("zzed_pattern_journal.md");

const SKILL_HEADER: &str = "---
name: zzed-pattern-journal
description: Use before writing any plan (even a short one), reviewing a diff, or choosing between two real alternatives, in any repository. Shows the user a short design-pattern note through Zzed's journal tools when the work matches a topic they're learning.
---

<!-- Zzed writes this file and replaces it when it changes. -->

";

/// Writes the skill for Droid, if it's set up in `home`.
pub(crate) fn install_pattern_skill(home: &Path) -> io::Result<()> {
    let droid = home.join(".factory");
    if !droid.is_dir() {
        return Ok(());
    }
    let folder = droid.join("skills").join("zzed-pattern-journal");
    let file = folder.join("SKILL.md");
    let skill = format!("{SKILL_HEADER}{PATTERN_JOURNAL_INSTRUCTIONS}");
    if std::fs::read_to_string(&file).is_ok_and(|current| current == skill) {
        return Ok(());
    }
    std::fs::create_dir_all(&folder)?;
    std::fs::write(file, skill)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_the_skill_only_for_droid() {
        let home = tempfile::tempdir().expect("a folder");
        install_pattern_skill(home.path()).expect("nothing to do");
        assert!(!home.path().join(".factory").exists());

        std::fs::create_dir(home.path().join(".factory")).expect("a folder");
        install_pattern_skill(home.path()).expect("installed");
        let file = home
            .path()
            .join(".factory/skills/zzed-pattern-journal/SKILL.md");
        let skill = std::fs::read_to_string(&file).expect("the skill");
        assert!(skill.starts_with("---\nname: zzed-pattern-journal\n"));
        assert!(skill.contains("journal_topics"));
    }
}
