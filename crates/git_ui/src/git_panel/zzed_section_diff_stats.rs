use super::*;

impl GitPanel {
    /// The file's lines changed since `HEAD`, whichever section the entry was listed in.
    pub(super) fn full_diff_stat(entry: &GitStatusEntry, repo: &Repository) -> Option<DiffStat> {
        repo.status_for_path(&entry.repo_path)
            .and_then(|status| status.diff_stat)
    }

    pub(super) fn update_section_diff_stats(
        &mut self,
        section_entries: &[(Section, Vec<GitStatusEntry>)],
    ) {
        self.section_diff_stats = section_entries
            .iter()
            .filter(|(section, _)| matches!(section, Section::Staged | Section::Unstaged))
            .map(|(section, entries)| {
                let total = entries.iter().filter_map(|entry| entry.diff_stat).fold(
                    DiffStat::default(),
                    |total, diff_stat| DiffStat {
                        added: total.added.saturating_add(diff_stat.added),
                        deleted: total.deleted.saturating_add(diff_stat.deleted),
                    },
                );
                (*section, total)
            })
            .collect();
    }

    pub(super) fn render_section_diff_stat(
        &self,
        section: Section,
        cx: &App,
    ) -> Option<ui::DiffStat> {
        if !GitPanelSettings::get_global(cx).diff_stats {
            return None;
        }
        let total = self
            .section_diff_stats
            .get(&section)
            .filter(|total| **total != DiffStat::default())?;
        let id = match section {
            Section::Staged => "staged-diff-stat-total",
            _ => "unstaged-diff-stat-total",
        };
        Some(ui::DiffStat::new(
            id,
            total.added as usize,
            total.deleted as usize,
        ))
    }
}
