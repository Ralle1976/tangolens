//! Dual-pane Compare & Sync diff table with color-coded status badges,
//! summary counts, status/path filters, and dry-run sync plan controls.

use crate::types::{
    CompareSummary, DiffEntry, DiffSideMeta, DiffStatus, FolderSyncPlan, SyncActionKind,
};
use crate::ui::theme::TangoTheme;
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::{
    Align, Align2, Color32, FontId, Frame, Id, Layout, Margin, Pos2, Rect, Rounding, ScrollArea,
    Sense, Stroke, Ui, Vec2,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// User intent emitted by [`render_diff_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffViewAction {
    /// No action triggered this frame.
    None,
    /// User clicked Compare / Refresh to diff the selected left and right roots.
    CompareRoots { left: PathBuf, right: PathBuf },
    /// User clicked Swap to exchange left and right directory roots.
    SwapSides,
    /// User selected a diff row (relative path) to inspect.
    SelectEntry(PathBuf),
    /// User confirmed executing or previewing the filtered/overridden sync plan.
    ExecuteSyncPlan(FolderSyncPlan),
    /// User cycled the planned sync action on an individual row.
    ToggleActionOverride {
        relative_path: PathBuf,
        next_action: SyncActionKind,
    },
}

/// Persistent UI state for the Compare / Sync dual-pane diff view.
#[derive(Debug, Clone)]
pub struct DiffViewState {
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub hide_identical: bool,
    pub show_only_left: bool,
    pub show_only_right: bool,
    pub show_newer: bool,
    pub show_diff: bool,
    pub filter_text: String,
    pub dry_run: bool,
    pub selected_relative: Option<PathBuf>,
    pub action_overrides: HashMap<PathBuf, SyncActionKind>,
}

impl Default for DiffViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl DiffViewState {
    /// Initialize diff view state with sensible filter defaults (`hide_identical = true`).
    pub fn new() -> Self {
        Self {
            left_root: PathBuf::new(),
            right_root: PathBuf::new(),
            hide_identical: true,
            show_only_left: true,
            show_only_right: true,
            show_newer: true,
            show_diff: true,
            filter_text: String::new(),
            dry_run: true,
            selected_relative: None,
            action_overrides: HashMap::new(),
        }
    }

    /// Construct diff view state pre-seeded with left and right root directories.
    pub fn with_roots(left_root: PathBuf, right_root: PathBuf) -> Self {
        let mut state = Self::new();
        state.left_root = left_root;
        state.right_root = right_root;
        state
    }

    /// Resolve the active [`SyncActionKind`] for `entry`, factoring in any user override.
    pub fn effective_action(&self, entry: &DiffEntry) -> SyncActionKind {
        self.action_overrides
            .get(&entry.relative_path)
            .copied()
            .unwrap_or(entry.planned_action)
    }

    /// Return `true` when `entry` passes the active status checkboxes and text filter.
    pub fn matches_entry(&self, entry: &DiffEntry) -> bool {
        let status_ok = match entry.status {
            DiffStatus::Identical => !self.hide_identical,
            DiffStatus::OnlyLeft => self.show_only_left,
            DiffStatus::OnlyRight => self.show_only_right,
            DiffStatus::NewerLeft | DiffStatus::NewerRight => self.show_newer,
            DiffStatus::SizeMismatch => self.show_diff,
        };
        if !status_ok {
            return false;
        }

        let needle = self.filter_text.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return true;
        }

        entry
            .relative_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(&needle)
            || entry.name.to_ascii_lowercase().contains(&needle)
    }

    /// Filter `entries` according to the active checkboxes and search string.
    pub fn filtered_entries<'a>(&self, entries: &'a [DiffEntry]) -> Vec<&'a DiffEntry> {
        entries.iter().filter(|e| self.matches_entry(e)).collect()
    }

    /// Materialize a [`FolderSyncPlan`] applying any per-row action overrides and `dry_run`.
    pub fn build_sync_plan(&self, plan: &FolderSyncPlan) -> FolderSyncPlan {
        let entries: Vec<DiffEntry> = plan
            .entries
            .iter()
            .map(|e| {
                let mut cloned = e.clone();
                cloned.planned_action = self.effective_action(e);
                cloned
            })
            .collect();
        let summary = compute_summary(&entries);
        FolderSyncPlan {
            left_root: if self.left_root.as_os_str().is_empty() {
                plan.left_root.clone()
            } else {
                self.left_root.clone()
            },
            right_root: if self.right_root.as_os_str().is_empty() {
                plan.right_root.clone()
            } else {
                self.right_root.clone()
            },
            entries,
            summary,
            dry_run: self.dry_run,
        }
    }
}

/// Compact uppercase status badge caption for a [`DiffStatus`].
pub const fn diff_status_badge(status: DiffStatus) -> &'static str {
    match status {
        DiffStatus::OnlyLeft => "ONLY L",
        DiffStatus::OnlyRight => "ONLY R",
        DiffStatus::NewerLeft | DiffStatus::NewerRight => "NEWER",
        DiffStatus::SizeMismatch => "DIFF",
        DiffStatus::Identical => "SAME",
    }
}

/// Detailed tooltip describing the exact direction/cause of a [`DiffStatus`].
pub const fn diff_status_tooltip(status: DiffStatus) -> &'static str {
    match status {
        DiffStatus::OnlyLeft => "Exists only in Left directory",
        DiffStatus::OnlyRight => "Exists only in Right directory",
        DiffStatus::NewerLeft => "Left side has a newer modification timestamp",
        DiffStatus::NewerRight => "Right side has a newer modification timestamp",
        DiffStatus::SizeMismatch => "Same path differs in byte size",
        DiffStatus::Identical => "Identical size and modification timestamp",
    }
}

/// Cycle through valid [`SyncActionKind`] choices for a given [`DiffStatus`].
pub const fn next_sync_action(status: DiffStatus, current: SyncActionKind) -> SyncActionKind {
    match status {
        DiffStatus::OnlyLeft => match current {
            SyncActionKind::CopyLeftToRight => SyncActionKind::Skip,
            _ => SyncActionKind::CopyLeftToRight,
        },
        DiffStatus::OnlyRight => match current {
            SyncActionKind::CopyRightToLeft => SyncActionKind::Skip,
            _ => SyncActionKind::CopyRightToLeft,
        },
        DiffStatus::NewerLeft | DiffStatus::NewerRight | DiffStatus::SizeMismatch => {
            match current {
                SyncActionKind::Skip => SyncActionKind::OverwriteRight,
                SyncActionKind::OverwriteRight => SyncActionKind::OverwriteLeft,
                _ => SyncActionKind::Skip,
            }
        }
        DiffStatus::Identical => SyncActionKind::Skip,
    }
}

/// Compute aggregate [`CompareSummary`] counts and planned transfer volume from `entries`.
pub fn compute_summary(entries: &[DiffEntry]) -> CompareSummary {
    let mut summary = CompareSummary::default();
    for entry in entries {
        match entry.status {
            DiffStatus::OnlyLeft => summary.only_left += 1,
            DiffStatus::OnlyRight => summary.only_right += 1,
            DiffStatus::NewerLeft => summary.newer_left += 1,
            DiffStatus::NewerRight => summary.newer_right += 1,
            DiffStatus::SizeMismatch => summary.size_mismatch += 1,
            DiffStatus::Identical => summary.identical += 1,
        }
        let transfer = match entry.planned_action {
            SyncActionKind::CopyLeftToRight | SyncActionKind::OverwriteRight => {
                entry.left.as_ref().map(|m| m.size_bytes).unwrap_or(0)
            }
            SyncActionKind::CopyRightToLeft | SyncActionKind::OverwriteLeft => {
                entry.right.as_ref().map(|m| m.size_bytes).unwrap_or(0)
            }
            SyncActionKind::Skip => 0,
        };
        summary.total_transfer_bytes = summary.total_transfer_bytes.saturating_add(transfer);
    }
    summary
}

/// Render the `Compare / Sync` dual-pane diff workspace and return any emitted [`DiffViewAction`].
pub fn render_diff_view(
    ui: &mut Ui,
    theme: &TangoTheme,
    plan: Option<&FolderSyncPlan>,
    state: &mut DiffViewState,
) -> DiffViewAction {
    let mut action = DiffViewAction::None;

    if let Some(p) = plan {
        if state.left_root.as_os_str().is_empty() {
            state.left_root = p.left_root.clone();
        }
        if state.right_root.as_os_str().is_empty() {
            state.right_root = p.right_root.clone();
        }
    }

    let entries: &[DiffEntry] = plan.map(|p| p.entries.as_slice()).unwrap_or(&[]);
    let summary = if entries.is_empty() {
        plan.map(|p| p.summary.clone()).unwrap_or_default()
    } else {
        let overridden: Vec<DiffEntry> = entries
            .iter()
            .map(|e| {
                let mut c = e.clone();
                c.planned_action = state.effective_action(e);
                c
            })
            .collect();
        compute_summary(&overridden)
    };
    let filtered = state.filtered_entries(entries);

    Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_min_height(ui.available_height());

            // 1. Header: title, Left/Right root indicators, Swap + Compare controls
            let header_act = render_header(ui, theme, state);
            if header_act != DiffViewAction::None {
                action = header_act;
            }

            ui.add_space(8.0);

            // 2. Summary counts & transfer volume strip
            render_summary_strip(ui, theme, &summary, entries.len(), filtered.len());

            ui.add_space(8.0);

            // 3. Filter checkboxes (hide identical + status toggles + text filter + sync trigger)
            let filter_act = render_filter_toolbar(ui, theme, plan, state, &summary);
            if action == DiffViewAction::None && filter_act != DiffViewAction::None {
                action = filter_act;
            }

            ui.add_space(8.0);

            // 4. Dual-pane diff table
            let table_act = render_diff_table(ui, theme, plan.is_some(), &filtered, state);
            if action == DiffViewAction::None && table_act != DiffViewAction::None {
                action = table_act;
            }
        });

    action
}

fn render_header(ui: &mut Ui, theme: &TangoTheme, state: &mut DiffViewState) -> DiffViewAction {
    let mut action = DiffViewAction::None;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

        ui.label(
            egui::RichText::new("Compare / Sync")
                .strong()
                .size(15.0)
                .color(theme.text_primary),
        );

        ui.separator();

        render_root_pill(ui, theme, "L", &state.left_root, theme.diff_only_left_fg);
        ui.label(egui::RichText::new("vs").small().color(theme.text_muted));
        render_root_pill(ui, theme, "R", &state.right_root, theme.diff_only_right_fg);

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let compare_btn = egui::Button::new(
                egui::RichText::new("Compare")
                    .size(12.0)
                    .color(theme.text_on_accent),
            )
            .fill(theme.accent)
            .stroke(Stroke::NONE)
            .rounding(Rounding::same(4.0));

            if ui
                .add(compare_btn)
                .on_hover_text("Compare Left and Right directories")
                .clicked()
            {
                action = DiffViewAction::CompareRoots {
                    left: state.left_root.clone(),
                    right: state.right_root.clone(),
                };
            }

            let swap_btn = egui::Button::new(
                egui::RichText::new("Swap L <-> R")
                    .size(12.0)
                    .color(theme.text_primary),
            )
            .fill(theme.bg_elevated)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(4.0));

            if ui
                .add(swap_btn)
                .on_hover_text("Swap Left and Right directory roots")
                .clicked()
            {
                std::mem::swap(&mut state.left_root, &mut state.right_root);
                action = DiffViewAction::SwapSides;
            }
        });
    });

    action
}

fn render_root_pill(ui: &mut Ui, theme: &TangoTheme, side: &str, path: &Path, side_color: Color32) {
    let display = if path.as_os_str().is_empty() {
        "Not selected".to_string()
    } else {
        truncate_middle(&path.to_string_lossy(), 34)
    };
    Frame::none()
        .fill(theme.bg_elevated)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(7.0, 3.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(
                    egui::RichText::new(side)
                        .small()
                        .strong()
                        .monospace()
                        .color(side_color),
                );
                ui.label(
                    egui::RichText::new(display)
                        .small()
                        .monospace()
                        .color(theme.text_primary),
                );
            });
        })
        .response
        .on_hover_text(path.to_string_lossy().as_ref());
}

fn render_summary_strip(
    ui: &mut Ui,
    theme: &TangoTheme,
    summary: &CompareSummary,
    total_count: usize,
    visible_count: usize,
) {
    Frame::none()
        .fill(theme.bg_canvas)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(5.0))
        .inner_margin(Margin::symmetric(10.0, 6.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);

                ui.label(
                    egui::RichText::new(format!("{visible_count} / {total_count} items"))
                        .small()
                        .strong()
                        .color(theme.text_secondary),
                );

                ui.separator();

                render_count_badge(
                    ui,
                    theme,
                    DiffStatus::OnlyLeft,
                    "ONLY L",
                    summary.only_left,
                    "Items present only on Left side",
                );
                render_count_badge(
                    ui,
                    theme,
                    DiffStatus::OnlyRight,
                    "ONLY R",
                    summary.only_right,
                    "Items present only on Right side",
                );
                let newer_total = summary.newer_left + summary.newer_right;
                let newer_tip = format!(
                    "{} newer on Left, {} newer on Right",
                    summary.newer_left, summary.newer_right
                );
                render_count_badge(
                    ui,
                    theme,
                    DiffStatus::NewerLeft,
                    "NEWER",
                    newer_total,
                    &newer_tip,
                );
                render_count_badge(
                    ui,
                    theme,
                    DiffStatus::SizeMismatch,
                    "DIFF",
                    summary.size_mismatch,
                    "Items with differing sizes",
                );
                render_count_badge(
                    ui,
                    theme,
                    DiffStatus::Identical,
                    "SAME",
                    summary.identical,
                    "Identical items across both sides",
                );

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Planned transfer: {}",
                            format_bytes(summary.total_transfer_bytes)
                        ))
                        .small()
                        .monospace()
                        .color(if summary.total_transfer_bytes > 0 {
                            theme.text_primary
                        } else {
                            theme.text_muted
                        }),
                    );
                });
            });
        });
}

fn render_count_badge(
    ui: &mut Ui,
    theme: &TangoTheme,
    status: DiffStatus,
    caption: &str,
    count: usize,
    tooltip: &str,
) {
    let (fg, bg) = theme.diff_badge_colors(status);
    Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(7.0, 2.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(
                    egui::RichText::new(caption)
                        .size(10.5)
                        .strong()
                        .monospace()
                        .color(fg),
                );
                ui.label(
                    egui::RichText::new(count.to_string())
                        .size(11.0)
                        .strong()
                        .monospace()
                        .color(fg),
                );
            });
        })
        .response
        .on_hover_text(tooltip);
}

fn render_filter_toolbar(
    ui: &mut Ui,
    theme: &TangoTheme,
    plan: Option<&FolderSyncPlan>,
    state: &mut DiffViewState,
    summary: &CompareSummary,
) -> DiffViewAction {
    let mut action = DiffViewAction::None;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(10.0, 4.0);

        ui.checkbox(&mut state.hide_identical, "Hide identical")
            .on_hover_text("Hide matching identical files and folders");

        ui.separator();

        ui.checkbox(&mut state.show_only_left, "ONLY L");
        ui.checkbox(&mut state.show_only_right, "ONLY R");
        ui.checkbox(&mut state.show_newer, "NEWER");
        ui.checkbox(&mut state.show_diff, "DIFF");

        ui.separator();

        Frame::none()
            .fill(theme.bg_canvas)
            .stroke(Stroke::new(1.0_f32, theme.border_strong))
            .rounding(Rounding::same(4.0))
            .inner_margin(Margin::symmetric(6.0, 3.0))
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut state.filter_text)
                        .desired_width(150.0)
                        .frame(false)
                        .hint_text(
                            egui::RichText::new("Filter relative path...").color(theme.text_muted),
                        ),
                );
            });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let has_transfers = summary.total_transfer_bytes > 0
                || plan
                    .map(|p| {
                        p.entries
                            .iter()
                            .any(|e| state.effective_action(e) != SyncActionKind::Skip)
                    })
                    .unwrap_or(false);

            let sync_label = if state.dry_run {
                "Dry-Run Plan"
            } else {
                "Apply Sync"
            };
            let sync_btn = egui::Button::new(egui::RichText::new(sync_label).size(12.0).color(
                if has_transfers {
                    theme.text_on_accent
                } else {
                    theme.text_muted
                },
            ))
            .fill(if has_transfers {
                theme.accent
            } else {
                theme.bg_elevated
            })
            .stroke(Stroke::new(
                1.0_f32,
                if has_transfers {
                    theme.accent
                } else {
                    theme.border_subtle
                },
            ))
            .rounding(Rounding::same(4.0));

            if let Some(p) = plan {
                if ui
                    .add_enabled(has_transfers, sync_btn)
                    .on_hover_text("Emit FolderSyncPlan with current action selections")
                    .clicked()
                {
                    action = DiffViewAction::ExecuteSyncPlan(state.build_sync_plan(p));
                }
            } else {
                let _ = ui.add_enabled(false, sync_btn);
            }

            ui.checkbox(&mut state.dry_run, "Dry run")
                .on_hover_text("Preview sync plan without modifying files");
        });
    });

    action
}

#[derive(Debug, Clone, Copy)]
struct DiffColumns {
    status_w: f32,
    path_w: f32,
    left_size_w: f32,
    left_mod_w: f32,
    action_w: f32,
    right_size_w: f32,
    right_mod_w: f32,
}

fn compute_diff_columns(total_width: f32) -> DiffColumns {
    let status_w = 66.0;
    let left_size_w = 76.0;
    let left_mod_w = 110.0;
    let action_w = 96.0;
    let right_size_w = 76.0;
    let right_mod_w = 110.0;
    let reserved =
        status_w + left_size_w + left_mod_w + action_w + right_size_w + right_mod_w + 32.0;
    let path_w = (total_width - reserved).max(140.0);

    DiffColumns {
        status_w,
        path_w,
        left_size_w,
        left_mod_w,
        action_w,
        right_size_w,
        right_mod_w,
    }
}

fn render_diff_table(
    ui: &mut Ui,
    theme: &TangoTheme,
    has_plan: bool,
    rows: &[&DiffEntry],
    state: &mut DiffViewState,
) -> DiffViewAction {
    let mut action = DiffViewAction::None;
    let cols = compute_diff_columns(ui.available_width());

    // Column Header Strip
    Frame::none()
        .fill(theme.bg_elevated)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(6.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                draw_header_cell(ui, theme, "Status", cols.status_w, Align::LEFT);
                draw_header_cell(ui, theme, "Relative Path", cols.path_w, Align::LEFT);
                draw_header_cell(ui, theme, "Left Size", cols.left_size_w, Align::RIGHT);
                draw_header_cell(ui, theme, "Left Modified", cols.left_mod_w, Align::RIGHT);
                draw_header_cell(ui, theme, "Action", cols.action_w, Align::Center);
                draw_header_cell(ui, theme, "Right Size", cols.right_size_w, Align::RIGHT);
                draw_header_cell(ui, theme, "Right Modified", cols.right_mod_w, Align::RIGHT);
            });
        });

    ui.add_space(4.0);

    if rows.is_empty() {
        ui.add_space(28.0);
        ui.vertical_centered(|ui| {
            let (title, hint) = if !has_plan {
                (
                    "No folder comparison loaded",
                    "Select Left and Right directories and click Compare to inspect differences.",
                )
            } else {
                (
                    "No differences match the current filters",
                    "Uncheck 'Hide identical' or adjust status/path filters to see more entries.",
                )
            };
            ui.label(
                egui::RichText::new(title)
                    .size(13.5)
                    .strong()
                    .color(theme.text_primary),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(hint)
                    .size(12.0)
                    .color(theme.text_secondary),
            );
        });
        return action;
    }

    let row_height = 28.0;
    let scroll_id = Id::new("tangolens_diff_table_scroll");
    let mut select_target: Option<PathBuf> = None;
    let mut override_target: Option<(PathBuf, SyncActionKind)> = None;

    ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for idx in range {
                let entry = rows[idx];
                let is_selected = state.selected_relative.as_ref() == Some(&entry.relative_path);
                let eff_action = state.effective_action(entry);
                let (clicked_row, clicked_action) = render_diff_row(
                    ui,
                    theme,
                    idx,
                    entry,
                    eff_action,
                    is_selected,
                    row_height,
                    cols,
                );
                if clicked_action {
                    let next = next_sync_action(entry.status, eff_action);
                    override_target = Some((entry.relative_path.clone(), next));
                } else if clicked_row {
                    select_target = Some(entry.relative_path.clone());
                }
            }
        });

    if let Some((rel, next_action)) = override_target {
        state.action_overrides.insert(rel.clone(), next_action);
        action = DiffViewAction::ToggleActionOverride {
            relative_path: rel,
            next_action,
        };
    } else if let Some(rel) = select_target {
        state.selected_relative = Some(rel.clone());
        action = DiffViewAction::SelectEntry(rel);
    }

    action
}

fn draw_header_cell(ui: &mut Ui, theme: &TangoTheme, text: &str, width: f32, align: Align) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let (anchor, pos) = match align {
        Align::RIGHT => (
            Align2::RIGHT_CENTER,
            Pos2::new(rect.max.x - 4.0, rect.center().y),
        ),
        Align::Center => (Align2::CENTER_CENTER, rect.center()),
        _ => (
            Align2::LEFT_CENTER,
            Pos2::new(rect.min.x + 4.0, rect.center().y),
        ),
    };
    ui.painter().text(
        pos,
        anchor,
        text,
        FontId::proportional(11.5),
        theme.text_secondary,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_diff_row(
    ui: &mut Ui,
    theme: &TangoTheme,
    row_idx: usize,
    entry: &DiffEntry,
    effective_action: SyncActionKind,
    is_selected: bool,
    row_height: f32,
    cols: DiffColumns,
) -> (bool, bool) {
    let total_width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(total_width, row_height), Sense::click());

    let mut action_clicked = false;
    let action_rect_x = rect.min.x
        + 6.0
        + cols.status_w
        + 4.0
        + cols.path_w
        + 4.0
        + cols.left_size_w
        + 4.0
        + cols.left_mod_w
        + 4.0;
    let action_pill_rect = Rect::from_min_size(
        Pos2::new(action_rect_x + 4.0, rect.min.y + 4.0),
        Vec2::new((cols.action_w - 8.0).max(40.0), row_height - 8.0),
    );

    if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            if action_pill_rect.contains(pos) && entry.status != DiffStatus::Identical {
                action_clicked = true;
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let bg = if is_selected {
            theme.bg_selected
        } else if response.hovered() {
            theme.bg_hover
        } else if row_idx % 2 == 1 {
            theme.bg_canvas.linear_multiply(0.55)
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, Rounding::same(3.0), bg);
        }

        let mut x = rect.min.x + 6.0;
        let cy = rect.center().y;

        // 1. Color-coded Status Badge
        let (badge_fg, badge_bg) = theme.diff_badge_colors(entry.status);
        let badge_rect = Rect::from_min_size(
            Pos2::new(x + 2.0, rect.min.y + 5.0),
            Vec2::new(cols.status_w - 6.0, row_height - 10.0),
        );
        painter.rect(
            badge_rect,
            Rounding::same(3.0),
            badge_bg,
            Stroke::new(1.0_f32, theme.border_subtle),
        );
        painter.text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            diff_status_badge(entry.status),
            FontId::monospace(10.0),
            badge_fg,
        );
        x += cols.status_w + 4.0;

        // 2. Relative Path (+ [D] folder marker)
        let rel_str = entry.relative_path.to_string_lossy();
        let path_prefix = if entry.is_dir { "[D] " } else { "" };
        let max_chars = ((cols.path_w / 7.2) as usize).max(12);
        let path_caption = format!(
            "{path_prefix}{}",
            truncate_middle(&rel_str, max_chars.saturating_sub(path_prefix.len()))
        );
        painter.text(
            Pos2::new(x + 4.0, cy),
            Align2::LEFT_CENTER,
            path_caption,
            FontId::monospace(11.5),
            if entry.is_dir {
                theme.folder_tint
            } else {
                theme.text_primary
            },
        );
        x += cols.path_w + 4.0;

        // 3. Left Size & Left Modified
        paint_side_cells(
            painter,
            theme,
            entry.left.as_ref(),
            x,
            cy,
            cols.left_size_w,
            cols.left_mod_w,
            entry.status == DiffStatus::NewerLeft,
        );
        x += cols.left_size_w + 4.0 + cols.left_mod_w + 4.0;

        // 4. Sync Action Pill
        let (act_fg, act_bg, act_border) = if effective_action == SyncActionKind::Skip {
            (theme.text_muted, theme.bg_elevated, theme.border_subtle)
        } else {
            (theme.accent, theme.bg_selected, theme.accent)
        };
        painter.rect(
            action_pill_rect,
            Rounding::same(3.0),
            act_bg,
            Stroke::new(1.0_f32, act_border),
        );
        painter.text(
            action_pill_rect.center(),
            Align2::CENTER_CENTER,
            effective_action.label(),
            FontId::proportional(10.5),
            act_fg,
        );
        x += cols.action_w + 4.0;

        // 5. Right Size & Right Modified
        paint_side_cells(
            painter,
            theme,
            entry.right.as_ref(),
            x,
            cy,
            cols.right_size_w,
            cols.right_mod_w,
            entry.status == DiffStatus::NewerRight,
        );
    }

    let tip = format!(
        "{}\n{}",
        entry.relative_path.display(),
        diff_status_tooltip(entry.status)
    );
    let resp_clicked = response.on_hover_text(tip).clicked();
    (resp_clicked, action_clicked)
}

#[allow(clippy::too_many_arguments)]
fn paint_side_cells(
    painter: &egui::Painter,
    theme: &TangoTheme,
    meta: Option<&DiffSideMeta>,
    start_x: f32,
    center_y: f32,
    size_w: f32,
    mod_w: f32,
    highlight_newer: bool,
) {
    let (size_text, mod_text, size_color, mod_color) = match meta {
        Some(m) => {
            let sz = if m.is_dir {
                "DIR".to_string()
            } else {
                format_bytes(m.size_bytes)
            };
            let ts = format_unix_timestamp(m.modified_unix);
            let ts_col = if highlight_newer {
                theme.diff_newer_fg
            } else {
                theme.text_secondary
            };
            (sz, ts, theme.text_primary, ts_col)
        }
        None => (
            "—".to_string(),
            "—".to_string(),
            theme.text_muted,
            theme.text_muted,
        ),
    };

    painter.text(
        Pos2::new(start_x + size_w - 4.0, center_y),
        Align2::RIGHT_CENTER,
        size_text,
        FontId::monospace(11.0),
        size_color,
    );
    painter.text(
        Pos2::new(start_x + size_w + 4.0 + mod_w - 4.0, center_y),
        Align2::RIGHT_CENTER,
        mod_text,
        FontId::monospace(11.0),
        mod_color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ThemeMode;

    fn sample_meta(path: &str, size: u64, modified: i64, is_dir: bool) -> DiffSideMeta {
        DiffSideMeta {
            full_path: PathBuf::from(path),
            size_bytes: size,
            modified_unix: modified,
            is_dir,
        }
    }

    fn sample_plan() -> FolderSyncPlan {
        let entries = vec![
            DiffEntry {
                relative_path: PathBuf::from("src/only_left.rs"),
                name: "only_left.rs".to_string(),
                is_dir: false,
                status: DiffStatus::OnlyLeft,
                left: Some(sample_meta(
                    "L:/src/only_left.rs",
                    2048,
                    1_700_000_100,
                    false,
                )),
                right: None,
                planned_action: SyncActionKind::CopyLeftToRight,
            },
            DiffEntry {
                relative_path: PathBuf::from("assets/only_right.png"),
                name: "only_right.png".to_string(),
                is_dir: false,
                status: DiffStatus::OnlyRight,
                left: None,
                right: Some(sample_meta(
                    "R:/assets/only_right.png",
                    4096,
                    1_700_000_200,
                    false,
                )),
                planned_action: SyncActionKind::CopyRightToLeft,
            },
            DiffEntry {
                relative_path: PathBuf::from("Cargo.toml"),
                name: "Cargo.toml".to_string(),
                is_dir: false,
                status: DiffStatus::NewerLeft,
                left: Some(sample_meta("L:/Cargo.toml", 1024, 1_700_000_900, false)),
                right: Some(sample_meta("R:/Cargo.toml", 1000, 1_700_000_100, false)),
                planned_action: SyncActionKind::OverwriteRight,
            },
            DiffEntry {
                relative_path: PathBuf::from("data/blob.bin"),
                name: "blob.bin".to_string(),
                is_dir: false,
                status: DiffStatus::SizeMismatch,
                left: Some(sample_meta("L:/data/blob.bin", 8192, 1_700_000_300, false)),
                right: Some(sample_meta("R:/data/blob.bin", 4096, 1_700_000_300, false)),
                planned_action: SyncActionKind::Skip,
            },
            DiffEntry {
                relative_path: PathBuf::from("README.md"),
                name: "README.md".to_string(),
                is_dir: false,
                status: DiffStatus::Identical,
                left: Some(sample_meta("L:/README.md", 512, 1_700_000_000, false)),
                right: Some(sample_meta("R:/README.md", 512, 1_700_000_000, false)),
                planned_action: SyncActionKind::Skip,
            },
        ];

        let summary = compute_summary(&entries);
        FolderSyncPlan {
            left_root: PathBuf::from("L:/"),
            right_root: PathBuf::from("R:/"),
            entries,
            summary,
            dry_run: true,
        }
    }

    #[test]
    fn badge_captions_and_summary_counts_match_contract() {
        assert_eq!(diff_status_badge(DiffStatus::OnlyLeft), "ONLY L");
        assert_eq!(diff_status_badge(DiffStatus::OnlyRight), "ONLY R");
        assert_eq!(diff_status_badge(DiffStatus::NewerLeft), "NEWER");
        assert_eq!(diff_status_badge(DiffStatus::NewerRight), "NEWER");
        assert_eq!(diff_status_badge(DiffStatus::SizeMismatch), "DIFF");
        assert_eq!(diff_status_badge(DiffStatus::Identical), "SAME");

        let plan = sample_plan();
        assert_eq!(plan.summary.only_left, 1);
        assert_eq!(plan.summary.only_right, 1);
        assert_eq!(plan.summary.newer_left, 1);
        assert_eq!(plan.summary.newer_right, 0);
        assert_eq!(plan.summary.size_mismatch, 1);
        assert_eq!(plan.summary.identical, 1);
        assert_eq!(plan.summary.total_transfer_bytes, 2048 + 4096 + 1024);
    }

    #[test]
    fn filter_checkboxes_hide_identical_and_filter_statuses() {
        let plan = sample_plan();
        let mut state = DiffViewState::new();

        // By default `hide_identical` is true, so 4 of 5 rows are visible.
        assert_eq!(state.filtered_entries(&plan.entries).len(), 4);

        state.hide_identical = false;
        assert_eq!(state.filtered_entries(&plan.entries).len(), 5);

        state.show_only_left = false;
        state.show_diff = false;
        let filtered = state.filtered_entries(&plan.entries);
        assert_eq!(filtered.len(), 3);
        assert!(filtered
            .iter()
            .all(|e| !matches!(e.status, DiffStatus::OnlyLeft | DiffStatus::SizeMismatch)));

        state.filter_text = "cargo".to_string();
        let text_filtered = state.filtered_entries(&plan.entries);
        assert_eq!(text_filtered.len(), 1);
        assert_eq!(text_filtered[0].name, "Cargo.toml");
    }

    #[test]
    fn next_sync_action_cycles_safely_and_overrides_update_summary() {
        assert_eq!(
            next_sync_action(DiffStatus::OnlyLeft, SyncActionKind::CopyLeftToRight),
            SyncActionKind::Skip
        );
        assert_eq!(
            next_sync_action(DiffStatus::OnlyLeft, SyncActionKind::Skip),
            SyncActionKind::CopyLeftToRight
        );
        assert_eq!(
            next_sync_action(DiffStatus::SizeMismatch, SyncActionKind::Skip),
            SyncActionKind::OverwriteRight
        );
        assert_eq!(
            next_sync_action(DiffStatus::Identical, SyncActionKind::Skip),
            SyncActionKind::Skip
        );

        let plan = sample_plan();
        let mut state = DiffViewState::new();
        state.action_overrides.insert(
            PathBuf::from("data/blob.bin"),
            SyncActionKind::OverwriteRight,
        );
        let built = state.build_sync_plan(&plan);
        assert_eq!(
            built.summary.total_transfer_bytes,
            2048 + 4096 + 1024 + 8192
        );
    }

    #[test]
    fn headless_render_diff_view_dark_and_light_and_empty() {
        let plan = sample_plan();
        let ctx = egui::Context::default();

        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = TangoTheme::for_mode(mode);
            let mut state = DiffViewState::new();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_diff_view(ui, &theme, Some(&plan), &mut state);
                    assert_eq!(act, DiffViewAction::None);
                });
            });

            // Empty state (no comparison loaded yet)
            let mut empty_state =
                DiffViewState::with_roots(PathBuf::from("C:/left"), PathBuf::from("D:/right"));
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_diff_view(ui, &theme, None, &mut empty_state);
                    assert_eq!(act, DiffViewAction::None);
                });
            });
        }
    }
}
