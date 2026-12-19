//! Grouped duplicate file waste view with potential savings summary,
//! one-click "Keep Oldest / Select Rest" selection, and safe Recycle Bin trashing.

use crate::types::{DiskTree, DuplicateGroup};
use crate::ui::theme::TangoTheme;
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::{Align, Frame, Margin, Rounding, ScrollArea, Sense, Stroke, Ui, Vec2};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// User interaction emitted by [`render_duplicates_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicatesAction {
    /// No user action triggered this frame.
    None,
    /// User clicked a duplicate file path to preview it in the inspector.
    SelectPath(PathBuf),
    /// User requested moving the checked duplicate files to the OS Recycle Bin.
    TrashPaths(Vec<PathBuf>),
    /// User requested re-running duplicate detection.
    RescanDuplicates,
}

/// Result summary returned by [`safe_trash_paths`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrashReport {
    pub trashed: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
}

/// Persistent UI state for the duplicates manager view.
#[derive(Debug, Clone, Default)]
pub struct DuplicatesViewState {
    pub selected_for_trash: HashSet<PathBuf>,
    pub active_path: Option<PathBuf>,
    pub filter_text: String,
    pub last_status: Option<String>,
}

impl DuplicatesViewState {
    /// Create an empty duplicates view state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Prune any selected paths that no longer exist in `groups`.
    pub fn sync_with_groups(&mut self, groups: &[DuplicateGroup]) {
        let valid: HashSet<&PathBuf> = groups.iter().flat_map(|g| g.paths.iter()).collect();
        self.selected_for_trash.retain(|p| valid.contains(p));
        if let Some(active) = &self.active_path {
            if !valid.contains(active) {
                self.active_path = None;
            }
        }
    }
}

/// Sum total reclaimable waste bytes across all duplicate clusters.
pub fn total_wasted_bytes(groups: &[DuplicateGroup]) -> u64 {
    groups
        .iter()
        .fold(0u64, |acc, g| acc.saturating_add(g.wasted_bytes))
}

/// Compute how many bytes will be reclaimed by trashing `selected`, capping per-group
/// savings cleanly if every copy in a cluster were checked.
pub fn selected_reclaimable_bytes(groups: &[DuplicateGroup], selected: &HashSet<PathBuf>) -> u64 {
    let mut total = 0u64;
    for group in groups {
        let selected_in_group = group.paths.iter().filter(|p| selected.contains(*p)).count();
        if selected_in_group > 0 {
            total = total.saturating_add(group.size_bytes.saturating_mul(selected_in_group as u64));
        }
    }
    total
}

/// Look up the best-known modification timestamp (UNIX seconds) for `path`.
fn resolve_modified_unix(path: &Path, tree: Option<&DiskTree>) -> i64 {
    if let Some(disk_tree) = tree {
        if let Some(id) = disk_tree.find_by_path(path) {
            if let Some(entry) = disk_tree.get(id) {
                if entry.modified_unix > 0 {
                    return entry.modified_unix;
                }
            }
        }
    }

    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(i64::MAX)
}

/// For every duplicate cluster, keep the oldest file (tie-broken deterministically
/// by lexicographical path order) and mark all remaining copies for trashing.
pub fn select_keep_oldest(groups: &[DuplicateGroup], tree: Option<&DiskTree>) -> HashSet<PathBuf> {
    let mut selected = HashSet::new();
    for group in groups {
        if group.paths.len() < 2 {
            continue;
        }
        let mut best_idx = 0usize;
        let mut best_ts = resolve_modified_unix(&group.paths[0], tree);
        for (idx, path) in group.paths.iter().enumerate().skip(1) {
            let ts = resolve_modified_unix(path, tree);
            if ts < best_ts || (ts == best_ts && path < &group.paths[best_idx]) {
                best_idx = idx;
                best_ts = ts;
            }
        }
        for (idx, path) in group.paths.iter().enumerate() {
            if idx != best_idx {
                selected.insert(path.clone());
            }
        }
    }
    selected
}

/// Move `paths` safely to the OS Recycle Bin via `trash::delete`, returning per-path outcomes.
pub fn safe_trash_paths(paths: &[PathBuf]) -> TrashReport {
    let mut report = TrashReport::default();
    for path in paths {
        match trash::delete(path) {
            Ok(()) => report.trashed.push(path.clone()),
            Err(err) => report.failed.push((path.clone(), err.to_string())),
        }
    }
    report
}

/// Render the grouped duplicate waste table, quick "Keep Oldest / Select Rest" helper,
/// potential space savings bar, and safe Recycle Bin trash button.
pub fn render_duplicates_view(
    ui: &mut Ui,
    theme: &TangoTheme,
    groups: &[DuplicateGroup],
    tree: Option<&DiskTree>,
    state: &mut DuplicatesViewState,
) -> DuplicatesAction {
    state.sync_with_groups(groups);
    let mut action = DuplicatesAction::None;

    let total_waste = total_wasted_bytes(groups);
    let selected_count = state.selected_for_trash.len();
    let selected_bytes = selected_reclaimable_bytes(groups, &state.selected_for_trash);
    let any_group_all_selected = groups.iter().any(|g| {
        !g.paths.is_empty() && g.paths.iter().all(|p| state.selected_for_trash.contains(p))
    });

    // 1. Top summary & bulk actions bar.
    Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(12.0, 8.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 6.0);

                ui.label(
                    egui::RichText::new("Duplicate Clusters")
                        .strong()
                        .size(14.5)
                        .color(theme.text_primary),
                );

                ui.separator();

                ui.label(
                    egui::RichText::new(format!("{} groups", groups.len()))
                        .small()
                        .color(theme.text_secondary),
                );

                ui.label(
                    egui::RichText::new(format!("Potential Savings: {}", format_bytes(total_waste)))
                        .small()
                        .strong()
                        .color(if total_waste > 0 {
                            theme.space_warn
                        } else {
                            theme.space_ok
                        }),
                );

                if selected_count > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "Selected: {} ({})",
                            selected_count,
                            format_bytes(selected_bytes)
                        ))
                        .small()
                        .strong()
                        .color(theme.accent),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let can_trash = selected_count > 0;
                    let trash_btn = egui::Button::new(
                        egui::RichText::new(if selected_count > 0 {
                            format!("Trash Selected ({selected_count})")
                        } else {
                            "Trash Selected".to_string()
                        })
                        .color(if can_trash {
                            theme.danger_text
                        } else {
                            theme.text_muted
                        }),
                    )
                    .fill(if can_trash {
                        theme.danger_bg
                    } else {
                        theme.bg_elevated
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if can_trash {
                            theme.space_critical
                        } else {
                            theme.border_subtle
                        },
                    ));

                    if ui
                        .add_enabled(can_trash, trash_btn)
                        .on_hover_text("Move checked duplicates safely to the Windows Recycle Bin")
                        .clicked()
                    {
                        let mut paths: Vec<PathBuf> =
                            state.selected_for_trash.iter().cloned().collect();
                        paths.sort();
                        action = DuplicatesAction::TrashPaths(paths);
                    }

                    if ui
                        .add_enabled(selected_count > 0, egui::Button::new("Clear"))
                        .clicked()
                    {
                        state.selected_for_trash.clear();
                    }

                    if ui
                        .add_enabled(!groups.is_empty(), egui::Button::new("Keep Oldest / Select Rest"))
                        .on_hover_text("Preserve the oldest file in each cluster and mark all other copies for Trash")
                        .clicked()
                    {
                        state.selected_for_trash = select_keep_oldest(groups, tree);
                        state.last_status = Some(format!(
                            "Selected {} duplicate(s) across {} cluster(s).",
                            state.selected_for_trash.len(),
                            groups.len()
                        ));
                    }

                    if ui
                        .button("Rescan")
                        .on_hover_text("Re-run size + BLAKE3 duplicate detection")
                        .clicked()
                    {
                        action = DuplicatesAction::RescanDuplicates;
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Filter:")
                        .small()
                        .color(theme.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.filter_text)
                        .desired_width(240.0)
                        .hint_text("Filter by file name or path…"),
                );

                if any_group_all_selected {
                    ui.label(
                        egui::RichText::new(
                            "Warning: all copies in at least one cluster are checked!",
                        )
                        .small()
                        .strong()
                        .color(theme.space_critical),
                    );
                } else if let Some(status) = &state.last_status {
                    ui.label(
                        egui::RichText::new(status)
                            .small()
                            .color(theme.text_secondary),
                    );
                }
            });
        });

    ui.add_space(6.0);

    // 2. Empty state.
    if groups.is_empty() {
        Frame::none()
            .fill(theme.bg_panel)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::same(24.0))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("No duplicate file clusters found.")
                            .strong()
                            .color(theme.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Scan a directory or click Rescan to detect identical files by size and BLAKE3 hash.",
                        )
                        .small()
                        .color(theme.text_secondary),
                    );
                });
            });
        return action;
    }

    // 3. Grouped duplicate waste table.
    let needle = state.filter_text.trim().to_ascii_lowercase();
    ScrollArea::vertical()
        .id_salt("duplicates_groups_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (group_idx, group) in groups.iter().enumerate() {
                if !needle.is_empty()
                    && !group
                        .paths
                        .iter()
                        .any(|p| p.to_string_lossy().to_ascii_lowercase().contains(&needle))
                {
                    continue;
                }

                let hash_short: String = group.hash_hex.chars().take(12).collect();
                let all_checked = !group.paths.is_empty()
                    && group
                        .paths
                        .iter()
                        .all(|p| state.selected_for_trash.contains(p));

                let card_stroke = if all_checked {
                    Stroke::new(1.0_f32, theme.space_critical)
                } else {
                    Stroke::new(1.0_f32, theme.border_subtle)
                };

                Frame::none()
                    .fill(theme.bg_panel)
                    .stroke(card_stroke)
                    .rounding(Rounding::same(6.0))
                    .inner_margin(Margin::same(10.0))
                    .show(ui, |ui| {
                        // Cluster header row
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(format!("#{}", group_idx + 1))
                                    .strong()
                                    .color(theme.accent),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} copies  •  {} each",
                                    group.paths.len(),
                                    format_bytes(group.size_bytes)
                                ))
                                .strong()
                                .color(theme.text_primary),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "Save {}",
                                    format_bytes(group.wasted_bytes)
                                ))
                                .small()
                                .strong()
                                .color(theme.space_warn),
                            );
                            ui.label(
                                egui::RichText::new(format!("blake3:{hash_short}"))
                                    .small()
                                    .monospace()
                                    .color(theme.text_muted),
                            );

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .small_button("Keep First")
                                    .on_hover_text(
                                        "Keep first row and check other copies in this group",
                                    )
                                    .clicked()
                                {
                                    for (idx, p) in group.paths.iter().enumerate() {
                                        if idx == 0 {
                                            state.selected_for_trash.remove(p);
                                        } else {
                                            state.selected_for_trash.insert(p.clone());
                                        }
                                    }
                                }
                            });
                        });

                        ui.add_space(4.0);

                        // Cluster file rows
                        for path in &group.paths {
                            let mut checked = state.selected_for_trash.contains(path);
                            let is_active = state.active_path.as_ref() == Some(path);
                            let row_bg = if is_active {
                                theme.bg_selected
                            } else if checked {
                                theme.danger_bg
                            } else {
                                theme.bg_elevated
                            };

                            let row_resp = Frame::none()
                                .fill(row_bg)
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if is_active {
                                        theme.accent
                                    } else {
                                        theme.border_subtle
                                    },
                                ))
                                .rounding(Rounding::same(4.0))
                                .inner_margin(Margin::symmetric(8.0, 4.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if ui.checkbox(&mut checked, "").changed() {
                                            if checked {
                                                state.selected_for_trash.insert(path.clone());
                                            } else {
                                                state.selected_for_trash.remove(path);
                                            }
                                        }

                                        let badge = if checked { "TRASH" } else { "KEEP" };
                                        let badge_color = if checked {
                                            theme.danger_text
                                        } else {
                                            theme.space_ok
                                        };
                                        ui.label(
                                            egui::RichText::new(badge)
                                                .small()
                                                .strong()
                                                .monospace()
                                                .color(badge_color),
                                        );

                                        let file_name = path
                                            .file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| path.to_string_lossy().into_owned());

                                        let name_resp = ui
                                            .selectable_label(
                                                is_active,
                                                egui::RichText::new(truncate_middle(
                                                    &file_name, 34,
                                                ))
                                                .strong()
                                                .color(theme.text_primary),
                                            )
                                            .on_hover_text(path.to_string_lossy().as_ref());

                                        if name_resp.clicked() {
                                            state.active_path = Some(path.clone());
                                            action = DuplicatesAction::SelectPath(path.clone());
                                        }

                                        let parent_str = path
                                            .parent()
                                            .map(|p| p.to_string_lossy().into_owned())
                                            .unwrap_or_default();
                                        ui.label(
                                            egui::RichText::new(truncate_middle(&parent_str, 52))
                                                .small()
                                                .monospace()
                                                .color(theme.text_secondary),
                                        );

                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                let ts = resolve_modified_unix(path, tree);
                                                let ts_label = if ts == i64::MAX {
                                                    "—".to_string()
                                                } else {
                                                    format_unix_timestamp(ts)
                                                };
                                                ui.label(
                                                    egui::RichText::new(ts_label)
                                                        .small()
                                                        .color(theme.text_muted),
                                                );
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(Sense::click());

                            if row_resp.clicked() {
                                state.active_path = Some(path.clone());
                                action = DuplicatesAction::SelectPath(path.clone());
                            }
                            ui.add_space(3.0);
                        }
                    });
                ui.add_space(6.0);
            }
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, FileEntry, NodeId, ThemeMode};

    fn make_groups_and_tree() -> (DiskTree, Vec<DuplicateGroup>) {
        let root = PathBuf::from("C:/test");
        let mut tree = DiskTree::new(root.clone());

        let older = root.join("archive_2022.zip");
        let newer = root.join("copy_2024.zip");
        let newest = root.join("copy_2025.zip");

        for (name, path, ts) in [
            ("archive_2022.zip", &older, 1_650_000_000),
            ("copy_2024.zip", &newer, 1_710_000_000),
            ("copy_2025.zip", &newest, 1_740_000_000),
        ] {
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: path.clone(),
                parent: Some(tree.root),
                is_dir: false,
                size_bytes: 1_000_000,
                allocated_bytes: 1_003_520,
                modified_unix: ts,
                extension: "zip".to_string(),
                category: FileCategory::Archive,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }

        let groups = vec![DuplicateGroup {
            size_bytes: 1_000_000,
            hash_hex: "abcdef0123456789abcdef0123456789".to_string(),
            paths: vec![newer.clone(), older.clone(), newest.clone()],
            wasted_bytes: 2_000_000,
        }];
        (tree, groups)
    }

    #[test]
    fn keep_oldest_preserves_oldest_and_selects_rest() {
        let (tree, groups) = make_groups_and_tree();
        let selected = select_keep_oldest(&groups, Some(&tree));

        let older = PathBuf::from("C:/test/archive_2022.zip");
        let newer = PathBuf::from("C:/test/copy_2024.zip");
        let newest = PathBuf::from("C:/test/copy_2025.zip");

        assert!(!selected.contains(&older));
        assert!(selected.contains(&newer));
        assert!(selected.contains(&newest));
        assert_eq!(selected_reclaimable_bytes(&groups, &selected), 2_000_000);
        assert_eq!(total_wasted_bytes(&groups), 2_000_000);
    }

    #[test]
    fn safe_trash_paths_handles_missing_files_without_panicking() {
        let ghost = PathBuf::from("C:/nonexistent_tangolens_dir/ghost_file_987654.bin");
        let report = safe_trash_paths(std::slice::from_ref(&ghost));
        assert!(report.trashed.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, ghost);
    }

    #[test]
    fn headless_render_smoke_test_dark_and_light() {
        let (tree, groups) = make_groups_and_tree();
        let ctx = egui::Context::default();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = TangoTheme::for_mode(mode);
            let mut state = DuplicatesViewState::new();
            state.selected_for_trash = select_keep_oldest(&groups, Some(&tree));
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_duplicates_view(ui, &theme, &groups, Some(&tree), &mut state);
                    assert_eq!(act, DuplicatesAction::None);
                });
            });
        }
    }
}
