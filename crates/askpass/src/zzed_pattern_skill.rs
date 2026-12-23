//! Zzed: tells agents how to use the pattern journal. Most read it from the
//! instructions of Zed's MCP server, but Droid ignores those, so it gets them
//! as a skill, on the machine it runs on.

use std::io;
use std::path::Path;

pub const PATTERN_JOURNAL_INSTRUCTIONS: &str = include_str!("zzed_pattern_journal.md");

/// Set for the MCP bridge while the journal is turned off, since the bridge may
/// run on a machine without Zed's settings.
pub const PATTERN_JOURNAL_OFF_ENV: &str = "ZZED_PATTERN_JOURNAL_OFF";

const SKILL_MARK: &str = "<!-- Zzed writes this file";

const SKILL_HEADER: &str = "---
name: zzed-pattern-journal
description: Use before writing any plan (even a short one), reviewing a diff, or choosing between two real alternatives, in any repository. Shows the user a short design-pattern note through Zzed's journal tools when the work matches a topic they're learning.
---

<!-- Zzed writes this file and replaces it when it changes. -->

";

/// Writes the skill for Droid, if it's set up in `home`, or removes it while the
/// journal is off.
pub fn update_pattern_skill(home: &Path, is_on: bool) -> io::Result<()> {
    let droid = home.join(".factory");
    if !droid.is_dir() {
        return Ok(());
    }
    let folder = droid.join("skills").join("zzed-pattern-journal");
    let file = folder.join("SKILL.md");
    if !is_on {
        if std::fs::read_to_string(&file).is_ok_and(|current| current.contains(SKILL_MARK)) {
            std::fs::remove_file(&file)?;
            // Fails if the user keeps something else in there, which should stay.
            std::fs::remove_dir(&folder).ok();
        }
        return Ok(());
    }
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
        update_pattern_skill(home.path(), true).expect("nothing to do");
        assert!(!home.path().join(".factory").exists());

        std::fs::create_dir(home.path().join(".factory")).expect("a folder");
        update_pattern_skill(home.path(), true).expect("installed");
        let file = home
            .path()
            .join(".factory/skills/zzed-pattern-journal/SKILL.md");
        let skill = std::fs::read_to_string(&file).expect("the skill");
        assert!(skill.starts_with("---\nname: zzed-pattern-journal\n"));
        assert!(skill.contains("journal_topics"));

        update_pattern_skill(home.path(), false).expect("removed");
        assert!(
            !home
                .path()
                .join(".factory/skills/zzed-pattern-journal")
                .exists()
        );
        update_pattern_skill(home.path(), false).expect("nothing to do");

        let folder = file.parent().expect("a folder");
        std::fs::create_dir_all(folder).expect("a folder");
        std::fs::write(&file, "the user's own").expect("written");
        update_pattern_skill(home.path(), false).expect("nothing to do");
        assert!(file.exists(), "only Zzed's own file is removed");
    }
}
