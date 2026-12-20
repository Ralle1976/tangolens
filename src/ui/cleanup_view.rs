//! Interactive "Smart Cleanup (System-1 Suggestions)" workspace rendered inside `CentralPanel`.
//!
//! # Safety Invariant
//! All items shown here are advisory suggestions only. Protected system paths cannot be checked,
//! nothing is ever deleted automatically, and moving checked items to the OS Recycle Bin
//! requires a two-step inline confirmation.

use crate::triage::{TriageCategory, TriageReport};
use crate::ui::theme::TangoTheme;
use crate::ui::{format_bytes, truncate_middle};
use egui::{Align, Color32, Frame, Margin, Rounding, ScrollArea, Sense, Stroke, Ui, Vec2};
use std::collections::HashSet;
use std::path::PathBuf;

/// User interaction emitted by [`render_cleanup_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupAction {
    /// No user action triggered during this frame.
    None,
    /// User clicked a suggestion row to inspect it in the preview pane.
    SelectPath(PathBuf),
    /// User explicitly confirmed moving the listed paths to the OS Recycle Bin.
    MoveSelectedToRecycleBin(Vec<PathBuf>),
    /// User requested switching to the grouped duplicates view.
    OpenDuplicatesView,
}

/// Persistent UI state for the Smart Cleanup view.
#[derive(Debug, Clone, Default)]
pub struct CleanupViewState {
    pub selected_paths: HashSet<PathBuf>,
    pub category_filter: Option<TriageCategory>,
    pub confirm_pending: bool,
    pub last_status: Option<String>,
}

impl CleanupViewState {
    /// Retain only selectable non-protected paths still present in `report`.
    /// Resets `confirm_pending` whenever the selection becomes empty.
    pub fn sync_with_report(&mut self, report: &TriageReport) {
        let valid: HashSet<&PathBuf> = report
            .items
            .iter()
            .filter(|item| item.category.is_selectable_for_cleanup())
            .map(|item| &item.path)
            .collect();
        self.selected_paths.retain(|p| valid.contains(p));
        if self.selected_paths.is_empty() {
            self.confirm_pending = false;
        }
    }

    fn select_only_safe_caches(&mut self, report: &TriageReport) {
        self.selected_paths.clear();
        for item in &report.items {
            if item.category == TriageCategory::SafeTempCache
                && item.category.is_selectable_for_cleanup()
            {
                self.selected_paths.insert(item.path.clone());
            }
        }
        self.confirm_pending = false;
    }

    fn selected_stats(&self, report: &TriageReport) -> (usize, u64) {
        let mut count = 0usize;
        let mut bytes = 0u64;
        for item in &report.items {
            if item.category.is_selectable_for_cleanup() && self.selected_paths.contains(&item.path)
            {
                count += 1;
                bytes = bytes.saturating_add(item.size_bytes);
            }
        }
        (count, bytes)
    }
}

/// Return WCAG-verified `(foreground, background)` badge colors for a [`TriageCategory`].
const fn category_badge_colors(theme: &TangoTheme, category: TriageCategory) -> (Color32, Color32) {
    match category {
        TriageCategory::SafeTempCache => (theme.diff_newer_fg, theme.diff_newer_bg),
        TriageCategory::DuplicateWaste => (theme.diff_only_left_fg, theme.diff_only_left_bg),
        TriageCategory::OldInstaller => (theme.diff_mismatch_fg, theme.diff_mismatch_bg),
        TriageCategory::DormantLargeBlob => (theme.diff_only_right_fg, theme.diff_only_right_bg),
        TriageCategory::SystemProtected => (theme.text_secondary, theme.bg_elevated),
    }
}

/// Render a clickable summary card for one cleanup bucket.
fn render_summary_card(
    ui: &mut Ui,
    theme: &TangoTheme,
    title: &str,
    bytes: u64,
    hint: &str,
    category: TriageCategory,
    state: &mut CleanupViewState,
) {
    let is_active = state.category_filter == Some(category);
    let (badge_fg, badge_bg) = category_badge_colors(theme, category);
    let bg = if is_active {
        theme.bg_selected
    } else {
        theme.bg_panel
    };
    let stroke = if is_active {
        Stroke::new(1.5_f32, theme.accent)
    } else {
        Stroke::new(1.0_f32, theme.border_subtle)
    };

    let card_resp = Frame::none()
        .fill(bg)
        .stroke(stroke)
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(12.0, 9.0))
        .show(ui, |ui| {
            ui.set_min_width(156.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                Frame::none()
                    .fill(badge_bg)
                    .rounding(Rounding::same(3.0))
                    .inner_margin(Margin::symmetric(5.0, 1.5))
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(title).small().strong().color(badge_fg));
                    });
                ui.label(
                    egui::RichText::new(format_bytes(bytes))
                        .size(16.0)
                        .strong()
                        .color(theme.text_primary),
                );
                ui.label(egui::RichText::new(hint).small().color(theme.text_muted));
            });
        })
        .response
        .interact(Sense::click());

    if card_resp.clicked() {
        state.category_filter = if is_active { None } else { Some(category) };
        state.confirm_pending = false;
    }
}

/// Render the Smart Cleanup workspace inside the central panel.
pub fn render_cleanup_view(
    ui: &mut Ui,
    theme: &TangoTheme,
    report: &TriageReport,
    is_scanning: bool,
    state: &mut CleanupViewState,
) -> CleanupAction {
    state.sync_with_report(report);
    let mut action = CleanupAction::None;

    let (selected_count, selected_bytes) = state.selected_stats(report);

    // 1. Header and safety reassurance banner.
    Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(12.0, 9.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 4.0);
                ui.label(
                    egui::RichText::new("Smart Cleanup (System-1 Suggestions)")
                        .strong()
                        .size(15.0)
                        .color(theme.text_primary),
                );
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "Reclaimable: {}",
                        format_bytes(report.summary.total_reclaimable_bytes)
                    ))
                    .small()
                    .strong()
                    .color(if report.summary.total_reclaimable_bytes > 0 {
                        theme.space_warn
                    } else {
                        theme.space_ok
                    }),
                );
                ui.label(
                    egui::RichText::new(format!("· {} nodes evaluated", report.evaluated_nodes))
                        .small()
                        .color(theme.text_muted),
                );
            });
            ui.add_space(4.0);
            Frame::none()
                .fill(theme.bg_elevated)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::symmetric(8.0, 4.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(
                            "Advisory suggestions only — nothing is ever deleted automatically.",
                        )
                        .small()
                        .color(theme.text_secondary),
                    );
                });
        });

    ui.add_space(8.0);

    // 2. Clickable category summary cards (filter toggle).
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
        render_summary_card(
            ui,
            theme,
            "Temp & Caches",
            report.summary.safe_cache_bytes,
            "Click to filter",
            TriageCategory::SafeTempCache,
            state,
        );
        render_summary_card(
            ui,
            theme,
            "Duplicate Waste",
            report.summary.duplicate_waste_bytes,
            "Excludes copy #1",
            TriageCategory::DuplicateWaste,
            state,
        );
        render_summary_card(
            ui,
            theme,
            "Old Installers",
            report.summary.old_installer_bytes,
            ">30d · >=10 MB",
            TriageCategory::OldInstaller,
            state,
        );
        render_summary_card(
            ui,
            theme,
            "Large Dormant Files",
            report.summary.dormant_blob_bytes,
            "Review manually",
            TriageCategory::DormantLargeBlob,
            state,
        );
    });

    ui.add_space(8.0);

    // 3. Action toolbar with 2-click inline Recycle Bin confirmation.
    Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(10.0, 7.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

                if ui.button("Select Safe Caches").clicked() {
                    state.select_only_safe_caches(report);
                }

                if ui
                    .add_enabled(selected_count > 0, egui::Button::new("Clear Selection"))
                    .clicked()
                {
                    state.selected_paths.clear();
                    state.confirm_pending = false;
                }

                if state.category_filter.is_some() && ui.button("Show All").clicked() {
                    state.category_filter = None;
                }

                if report.summary.duplicate_waste_bytes > 0
                    && ui.button("Open Duplicates").clicked()
                {
                    action = CleanupAction::OpenDuplicatesView;
                }

                ui.separator();

                if !state.confirm_pending || selected_count == 0 {
                    let label = format!(
                        "Move Selected to Recycle Bin ({selected_count} · {})",
                        format_bytes(selected_bytes)
                    );
                    if ui
                        .add_enabled(selected_count > 0, egui::Button::new(label))
                        .clicked()
                    {
                        state.confirm_pending = true;
                    }
                } else {
                    let confirm_btn = egui::Button::new(
                        egui::RichText::new(format!("Confirm Recycle Bin ({selected_count})"))
                            .strong()
                            .color(theme.danger_text),
                    )
                    .fill(theme.danger_bg)
                    .stroke(Stroke::new(1.0_f32, theme.space_critical));

                    if ui.add(confirm_btn).clicked() {
                        let mut paths: Vec<PathBuf> =
                            state.selected_paths.iter().cloned().collect();
                        paths.sort();
                        state.confirm_pending = false;
                        action = CleanupAction::MoveSelectedToRecycleBin(paths);
                    }
                    if ui.button("Cancel").clicked() {
                        state.confirm_pending = false;
                    }
                }
            });

            if let Some(status) = &state.last_status {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(status)
                        .small()
                        .color(theme.text_secondary),
                );
            }
        });

    ui.add_space(8.0);

    // 4. Empty / scanning states.
    if is_scanning && report.items.is_empty() {
        Frame::none()
            .fill(theme.bg_panel)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::same(16.0))
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Scan in progress — cleanup suggestions populate automatically when complete.",
                    )
                    .color(theme.text_secondary),
                );
            });
        return action;
    }

    let filtered: Vec<_> = report
        .items
        .iter()
        .filter(|item| {
            state
                .category_filter
                .is_none_or(|filter| item.category == filter)
        })
        .collect();

    if filtered.is_empty() {
        Frame::none()
            .fill(theme.bg_panel)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::same(16.0))
            .show(ui, |ui| {
                let message = if report.items.is_empty() {
                    "No cleanup suggestions found for this scan."
                } else {
                    "No suggestions match the active category filter."
                };
                ui.label(egui::RichText::new(message).color(theme.text_secondary));
            });
        return action;
    }

    // 5. Scrollable suggestion list.
    ScrollArea::vertical()
        .id_salt("tangolens_cleanup_list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for item in filtered {
                let selectable = item.category.is_selectable_for_cleanup();
                let mut checked = selectable && state.selected_paths.contains(&item.path);
                let (badge_fg, badge_bg) = category_badge_colors(theme, item.category);
                let row_bg = if checked {
                    theme.bg_selected
                } else {
                    theme.bg_panel
                };
                let row_stroke = if checked {
                    Stroke::new(1.0_f32, theme.accent)
                } else {
                    Stroke::new(1.0_f32, theme.border_subtle)
                };

                let row_resp = Frame::none()
                    .fill(row_bg)
                    .stroke(row_stroke)
                    .rounding(Rounding::same(5.0))
                    .inner_margin(Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let cb_resp =
                                ui.add_enabled(selectable, egui::Checkbox::new(&mut checked, ""));
                            if selectable && cb_resp.changed() {
                                if checked {
                                    state.selected_paths.insert(item.path.clone());
                                } else {
                                    state.selected_paths.remove(&item.path);
                                }
                                state.confirm_pending = false;
                            }

                            Frame::none()
                                .fill(badge_bg)
                                .rounding(Rounding::same(3.0))
                                .inner_margin(Margin::symmetric(6.0, 2.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(item.category.label())
                                            .small()
                                            .strong()
                                            .color(badge_fg),
                                    );
                                });

                            ui.label(
                                egui::RichText::new(format!("{}%", item.confidence))
                                    .small()
                                    .monospace()
                                    .color(theme.text_muted),
                            );

                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.5;
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(truncate_middle(&item.name, 38))
                                            .strong()
                                            .color(theme.text_primary),
                                    );
                                    let path_str = item.path.to_string_lossy();
                                    ui.label(
                                        egui::RichText::new(truncate_middle(&path_str, 64))
                                            .small()
                                            .monospace()
                                            .color(theme.text_muted),
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(&item.reason)
                                        .small()
                                        .color(theme.text_secondary),
                                );
                            });

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    egui::RichText::new(format_bytes(item.size_bytes))
                                        .strong()
                                        .monospace()
                                        .color(theme.text_primary),
                                );
                            });
                        });
                    })
                    .response
                    .interact(Sense::click());

                if row_resp.clicked() {
                    action = CleanupAction::SelectPath(item.path.clone());
                }

                ui.add_space(4.0);
            }
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triage::{TriageItem, TriageSummary};
    use crate::types::ThemeMode;

    fn win_path(drive: char, parts: &[&str]) -> PathBuf {
        PathBuf::from(format!("{drive}:\\{}", parts.join("\\")))
    }

    fn sample_report() -> TriageReport {
        let items = vec![
            TriageItem {
                path: win_path('C', &["Users", "sample", "AppData", "Local", "Temp"]),
                name: "Temp".to_string(),
                is_dir: true,
                size_bytes: 120 * 1024 * 1024,
                modified_unix: 1_750_000_000,
                category: TriageCategory::SafeTempCache,
                confidence: 90,
                reason: "Temporary files directory".to_string(),
            },
            TriageItem {
                path: win_path('C', &["Users", "sample", "Downloads", "OldSetup.exe"]),
                name: "OldSetup.exe".to_string(),
                is_dir: false,
                size_bytes: 40 * 1024 * 1024,
                modified_unix: 1_740_000_000,
                category: TriageCategory::OldInstaller,
                confidence: 85,
                reason: "Old .exe installer (45 days old)".to_string(),
            },
            TriageItem {
                path: win_path('C', &["Users", "sample", "Downloads", "dup.zip"]),
                name: "dup.zip".to_string(),
                is_dir: false,
                size_bytes: 15 * 1024 * 1024,
                modified_unix: 1_745_000_000,
                category: TriageCategory::DuplicateWaste,
                confidence: 95,
                reason: "Redundant duplicate copy".to_string(),
            },
            TriageItem {
                path: PathBuf::from(r"D:\VMs\old.vhdx"),
                name: "old.vhdx".to_string(),
                is_dir: false,
                size_bytes: 600 * 1024 * 1024,
                modified_unix: 1_720_000_000,
                category: TriageCategory::DormantLargeBlob,
                confidence: 65,
                reason: "Large .vhdx file untouched for 220 days".to_string(),
            },
            TriageItem {
                path: win_path('C', &["Windows", "System32", "kernel32.dll"]),
                name: "kernel32.dll".to_string(),
                is_dir: false,
                size_bytes: 1_000_000,
                modified_unix: 1_700_000_000,
                category: TriageCategory::SystemProtected,
                confidence: 100,
                reason: "Protected OS/system path".to_string(),
            },
        ];

        TriageReport {
            items,
            summary: TriageSummary {
                safe_cache_bytes: 120 * 1024 * 1024,
                old_installer_bytes: 40 * 1024 * 1024,
                duplicate_waste_bytes: 15 * 1024 * 1024,
                dormant_blob_bytes: 600 * 1024 * 1024,
                total_reclaimable_bytes: 175 * 1024 * 1024,
            },
            evaluated_nodes: 42,
        }
    }

    #[test]
    fn headless_smoke_dark_and_light_and_scanning_state() {
        let report = sample_report();
        let empty = TriageReport::default();
        let ctx = egui::Context::default();

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = TangoTheme::for_mode(mode);
            let mut state = CleanupViewState::default();
            state
                .selected_paths
                .insert(win_path('C', &["Windows", "System32", "kernel32.dll"]));

            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_cleanup_view(ui, &theme, &report, false, &mut state);
                    assert_eq!(act, CleanupAction::None);
                });
            });
            // sync_with_report must strip protected paths.
            assert!(state
                .selected_paths
                .iter()
                .all(|p| !p.to_string_lossy().contains("kernel32.dll")));

            let mut scan_state = CleanupViewState::default();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_cleanup_view(ui, &theme, &empty, true, &mut scan_state);
                    assert_eq!(act, CleanupAction::None);
                });
            });
        }
    }

    #[test]
    fn select_safe_caches_and_two_step_confirmation_flow() {
        let report = sample_report();
        let mut state = CleanupViewState::default();
        state
            .selected_paths
            .insert(PathBuf::from(r"D:\VMs\old.vhdx"));

        // Selecting safe caches checks ONLY SafeTempCache items.
        state.select_only_safe_caches(&report);
        assert_eq!(state.selected_paths.len(), 1);
        assert!(state.selected_paths.contains(&win_path(
            'C',
            &["Users", "sample", "AppData", "Local", "Temp"]
        )));
        assert!(!state.confirm_pending);

        // First render shows "Move Selected to Recycle Bin"; clicking it arms confirm_pending.
        let ctx = egui::Context::default();
        let theme = TangoTheme::dark();
        let raw_click = |pos: egui::Pos2| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };

        // Prime layout and verify no deletion fires on initial frame.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_cleanup_view(ui, &theme, &report, false, &mut state);
                    assert_eq!(act, CleanupAction::None);
                });
            },
        );

        // Click "Move Selected to Recycle Bin" by scanning rendered text shapes.
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_cleanup_view(ui, &theme, &report, false, &mut state);
                    assert_eq!(act, CleanupAction::None);
                });
            },
        );
        let move_pos = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(text)
                    if text
                        .galley
                        .job
                        .text
                        .contains("Move Selected to Recycle Bin") =>
                {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("Move Selected button text should be rendered");

        // Click 1: arms confirmation without emitting MoveSelectedToRecycleBin.
        let mut click1_action = CleanupAction::None;
        let _ = ctx.run(raw_click(move_pos), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                click1_action = render_cleanup_view(ui, &theme, &report, false, &mut state);
            });
        });
        assert_eq!(click1_action, CleanupAction::None);
        assert!(state.confirm_pending);

        // Next frame renders the armed "Confirm Recycle Bin (1)" button.
        let confirm_output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_cleanup_view(ui, &theme, &report, false, &mut state);
                    assert_eq!(act, CleanupAction::None);
                });
            },
        );

        let confirm_pos = confirm_output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(text)
                    if text.galley.job.text.contains("Confirm Recycle Bin (1)") =>
                {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("Confirm Recycle Bin button should be rendered");

        // Click 2: confirms and emits MoveSelectedToRecycleBin.
        let mut click2_action = CleanupAction::None;
        let _ = ctx.run(raw_click(confirm_pos), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                click2_action = render_cleanup_view(ui, &theme, &report, false, &mut state);
            });
        });
        assert!(!state.confirm_pending);
        assert_eq!(
            click2_action,
            CleanupAction::MoveSelectedToRecycleBin(vec![win_path(
                'C',
                &["Users", "sample", "AppData", "Local", "Temp"]
            )])
        );
    }
}
