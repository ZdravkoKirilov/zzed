use super::*;

/// Badges after a thread's timestamp: open as a center tab, and synced from
/// another device. `separator` goes before the tab badge when the row has a timestamp or
/// diff stats.
pub(super) fn render(
    open_in_tab: bool,
    in_cloud: bool,
    separator: Option<impl IntoElement>,
) -> Vec<AnyElement> {
    let mut badges = Vec::new();
    if open_in_tab {
        if let Some(separator) = separator {
            badges.push(separator.into_any_element());
        }
        badges.push(
            div()
                .id("open-in-tab")
                .flex_shrink_0()
                .child(
                    Icon::new(IconName::Tab)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text("Open in a tab"))
                .into_any_element(),
        );
    }
    if in_cloud {
        badges.push(
            div()
                .id("in-cloud")
                .flex_shrink_0()
                .child(
                    Icon::new(IconName::CloudDownload)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text("Synced from another device"))
                .into_any_element(),
        );
    }
    badges
}
