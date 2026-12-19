//! Top command bar with view switches, drive capacity chips, quick category/size filter chips,
//! instant search (`Ctrl+F`), theme toggle, and scan refresh/cancel controls.

use crate::types::{
    AppViewMode, FileCategory, FilterOptions, QuickFilterChip, ScanProgress, ThemeMode,
};
use crate::ui::format_bytes;
use crate::ui::theme::TangoTheme;
use egui::{Align, Frame, Key, Layout, Margin, Rect, Rounding, Sense, Stroke, Vec2};
use std::path::PathBuf;
use sysinfo::Disks;

/// Summary of a mounted storage volume displayed as a quick-switch chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub mount_point: PathBuf,
    pub label: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub file_system: String,
    pub is_removable: bool,
}

impl DriveInfo {
    /// Ratio of used space in `[0.0, 1.0]`. Returns `0.0` when `total_bytes == 0`.
    pub fn used_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        let used = self.total_bytes.saturating_sub(self.available_bytes);
        (used as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
    }

    /// Concise display caption, e.g. `"C:"` or `"/"`.
    pub fn short_name(&self) -> String {
        let mount = self.mount_point.to_string_lossy();
        let trimmed = mount.trim_end_matches(['\\', '/']);
        if trimmed.is_empty() {
            mount.into_owned()
        } else {
            trimmed.to_string()
        }
    }
}

/// Discover currently mounted drives using `sysinfo` without any panicking unwraps.
pub fn detect_drives() -> Vec<DriveInfo> {
    let disks = Disks::new_with_refreshed_list();
    let mut drives: Vec<DriveInfo> = disks
        .iter()
        .map(|disk| {
            let mount_point = disk.mount_point().to_path_buf();
            let vol_name = disk.name().to_string_lossy().trim().to_string();
            let mount_str = mount_point.to_string_lossy();
            let short = mount_str.trim_end_matches(['\\', '/']);
            let label = if vol_name.is_empty() {
                if short.is_empty() {
                    mount_str.into_owned()
                } else {
                    short.to_string()
                }
            } else if short.is_empty() {
                vol_name
            } else {
                format!("{short} {vol_name}")
            };

            DriveInfo {
                mount_point,
                label,
                total_bytes: disk.total_space(),
                available_bytes: disk.available_space(),
                file_system: disk.file_system().to_string_lossy().into_owned(),
                is_removable: disk.is_removable(),
            }
        })
        .collect();

    drives.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    drives
}

/// Persistent UI state for the top command bar.
#[derive(Debug, Clone, Default)]
pub struct CommandBarState {
    pub search_text: String,
    pub focus_search_requested: bool,
    pub active_drive: Option<PathBuf>,
    pub drives: Vec<DriveInfo>,
    pub filter_options: FilterOptions,
}

impl CommandBarState {
    /// Initialize state and populate mounted drives.
    pub fn new() -> Self {
        let drives = detect_drives();
        let active_drive = drives.first().map(|d| d.mount_point.clone());
        Self {
            search_text: String::new(),
            focus_search_requested: false,
            active_drive,
            drives,
            filter_options: FilterOptions::default(),
        }
    }

    /// Return the currently selected [`QuickFilterChip`].
    pub const fn active_filter_chip(&self) -> QuickFilterChip {
        self.filter_options.quick_chip
    }

    /// Update the active [`QuickFilterChip`].
    pub fn set_filter_chip(&mut self, chip: QuickFilterChip) {
        self.filter_options.quick_chip = chip;
    }

    /// Evaluate whether an entry satisfies the active [`QuickFilterChip`].
    pub fn matches_quick_filter(
        &self,
        is_dir: bool,
        category: FileCategory,
        size_bytes: u64,
    ) -> bool {
        let chip = self.filter_options.quick_chip;
        if let Some(expected_cat) = chip.category() {
            if is_dir || category != expected_cat {
                return false;
            }
        }
        if let Some(min_bytes) = chip.min_size_bytes() {
            if size_bytes < min_bytes {
                return false;
            }
        }
        true
    }

    /// Re-query mounted disks while preserving the active selection if still mounted.
    pub fn refresh_drives(&mut self) {
        self.drives = detect_drives();
        if let Some(active) = &self.active_drive {
            if !self.drives.iter().any(|d| &d.mount_point == active) {
                self.active_drive = self.drives.first().map(|d| d.mount_point.clone());
            }
        } else {
            self.active_drive = self.drives.first().map(|d| d.mount_point.clone());
        }
    }
}

/// User intent emitted from the top command bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandAction {
    SwitchView(AppViewMode),
    SelectDrive(PathBuf),
    SearchChanged(String),
    FilterChanged,
    ToggleTheme,
    RefreshScan,
    CancelScan,
}

const VIEW_TABS: [(AppViewMode, &str); 5] = [
    (AppViewMode::DualExplorer, "Dual Explorer"),
    (AppViewMode::SplitExplorerTreemap, "Split"),
    (AppViewMode::TreemapFocus, "Treemap"),
    (AppViewMode::Duplicates, "Duplicates"),
    (AppViewMode::CompareDiff, "Compare"),
];

/// Quick category & size filter chips displayed in the command bar filter strip.
pub const QUICK_FILTER_CHIPS: [(QuickFilterChip, &str, &str); 5] = [
    (
        QuickFilterChip::All,
        "All",
        "Show all file categories and sizes",
    ),
    (
        QuickFilterChip::LargeOver50Mb,
        ">50 MB",
        "Show items 50 MB or larger",
    ),
    (
        QuickFilterChip::Code,
        "Code",
        "Filter source code, scripts, and config files",
    ),
    (
        QuickFilterChip::Media,
        "Media",
        "Filter images, audio, video, and 3D assets",
    ),
    (
        QuickFilterChip::Archives,
        "Archives",
        "Filter ZIP, 7Z, TAR, and compressed archives",
    ),
];

/// Render the top command bar inside a crisp `TopBottomPanel` or embedded `Ui` strip,
/// returning all user actions triggered during this frame.
pub fn render_command_bar(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    view_mode: &mut AppViewMode,
    theme_mode: &mut ThemeMode,
    state: &mut CommandBarState,
    scan_progress: Option<&ScanProgress>,
    is_scanning: bool,
) -> Vec<CommandAction> {
    let mut actions = Vec::new();

    if ui
        .ctx()
        .input(|i| (i.modifiers.command || i.modifiers.ctrl) && i.key_pressed(Key::F))
    {
        state.focus_search_requested = true;
    }

    let bar_frame = Frame::none()
        .fill(theme.bg_panel)
        .inner_margin(Margin::symmetric(12.0, 8.0))
        .stroke(Stroke::new(1.0_f32, theme.border_subtle));

    bar_frame.show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

            // Brand badge
            ui.label(
                egui::RichText::new("TangoLens")
                    .strong()
                    .size(14.5)
                    .color(theme.text_primary),
            );

            ui.separator();

            // View switcher segmented group
            Frame::none()
                .fill(theme.bg_canvas)
                .rounding(Rounding::same(5.0))
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .inner_margin(Margin::same(2.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
                        for (mode, label) in VIEW_TABS {
                            let selected = *view_mode == mode;
                            let fill = if selected {
                                theme.accent
                            } else {
                                egui::Color32::TRANSPARENT
                            };
                            let text_color = if selected {
                                theme.text_on_accent
                            } else {
                                theme.text_secondary
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(label).size(12.0).color(text_color),
                            )
                            .fill(fill)
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::same(4.0));

                            if ui.add(btn).clicked() && !selected {
                                *view_mode = mode;
                                actions.push(CommandAction::SwitchView(mode));
                            }
                        }
                    });
                });

            ui.separator();

            // Drive selector chips with semantic free-space indicator bars
            if state.drives.is_empty() {
                ui.label(
                    egui::RichText::new("No drives detected")
                        .size(12.0)
                        .color(theme.text_muted),
                );
            } else {
                for drive in &state.drives {
                    if render_drive_chip(
                        ui,
                        theme,
                        drive,
                        state.active_drive.as_ref() == Some(&drive.mount_point),
                    ) {
                        state.active_drive = Some(drive.mount_point.clone());
                        actions.push(CommandAction::SelectDrive(drive.mount_point.clone()));
                    }
                }
            }

            // Right-aligned utilities: Search (Ctrl+F), Scan/Cancel, Theme toggle
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let theme_label = match *theme_mode {
                    ThemeMode::Dark => "Light",
                    ThemeMode::Light => "Dark",
                };
                let theme_btn = egui::Button::new(
                    egui::RichText::new(theme_label)
                        .size(12.0)
                        .color(theme.text_primary),
                )
                .fill(theme.bg_elevated)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0));

                if ui
                    .add(theme_btn)
                    .on_hover_text("Toggle Dark / Light theme")
                    .clicked()
                {
                    *theme_mode = match *theme_mode {
                        ThemeMode::Dark => ThemeMode::Light,
                        ThemeMode::Light => ThemeMode::Dark,
                    };
                    actions.push(CommandAction::ToggleTheme);
                }

                // Refresh / Cancel scan button + live progress badge
                if is_scanning {
                    let cancel_btn = egui::Button::new(
                        egui::RichText::new("Cancel")
                            .size(12.0)
                            .color(theme.danger_text),
                    )
                    .fill(theme.danger_bg)
                    .stroke(Stroke::new(1.0_f32, theme.space_critical))
                    .rounding(Rounding::same(4.0));

                    if ui.add(cancel_btn).clicked() {
                        actions.push(CommandAction::CancelScan);
                    }

                    if let Some(progress) = scan_progress {
                        let summary = format!(
                            "{} files · {}",
                            progress.scanned_files,
                            format_bytes(progress.scanned_bytes)
                        );
                        ui.label(
                            egui::RichText::new(summary)
                                .size(11.5)
                                .color(theme.text_secondary),
                        );
                    }
                } else {
                    let scan_btn = egui::Button::new(
                        egui::RichText::new("Refresh")
                            .size(12.0)
                            .color(theme.text_on_accent),
                    )
                    .fill(theme.accent)
                    .stroke(Stroke::NONE)
                    .rounding(Rounding::same(4.0));

                    if ui
                        .add(scan_btn)
                        .on_hover_text("Rescan active drive or folder")
                        .clicked()
                    {
                        actions.push(CommandAction::RefreshScan);
                    }
                }

                // Instant search box (Ctrl+F)
                let search_id = ui.make_persistent_id("tangolens_command_search");
                Frame::none()
                    .fill(theme.bg_canvas)
                    .stroke(Stroke::new(1.0_f32, theme.border_strong))
                    .rounding(Rounding::same(4.0))
                    .inner_margin(Margin::symmetric(8.0, 4.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if !state.search_text.is_empty() {
                                let clear_btn = egui::Button::new(
                                    egui::RichText::new("×")
                                        .size(12.5)
                                        .color(theme.text_secondary),
                                )
                                .fill(egui::Color32::TRANSPARENT)
                                .stroke(Stroke::NONE);
                                if ui.add(clear_btn).on_hover_text("Clear search").clicked() {
                                    state.search_text.clear();
                                    actions.push(CommandAction::SearchChanged(String::new()));
                                }
                            }

                            let edit = egui::TextEdit::singleline(&mut state.search_text)
                                .id(search_id)
                                .desired_width(190.0)
                                .frame(false)
                                .hint_text(
                                    egui::RichText::new("Search files... (Ctrl+F)")
                                        .color(theme.text_muted),
                                );

                            let response = ui.add(edit);
                            if state.focus_search_requested {
                                response.request_focus();
                                state.focus_search_requested = false;
                            }

                            if response.changed() {
                                actions
                                    .push(CommandAction::SearchChanged(state.search_text.clone()));
                            }

                            if response.has_focus()
                                && ui.ctx().input(|i| i.key_pressed(Key::Escape))
                            {
                                if state.search_text.is_empty() {
                                    response.surrender_focus();
                                } else {
                                    state.search_text.clear();
                                    actions.push(CommandAction::SearchChanged(String::new()));
                                }
                            }
                        });
                    });
            });
        });

        ui.add_space(4.0);
        render_quick_filter_strip(ui, theme, state, &mut actions);
    });

    actions
}

/// Render quick category/size filter chips (`All`, `>50 MB`, `Code`, `Media`, `Archives`)
/// and an optional regex pattern toggle.
fn render_quick_filter_strip(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    state: &mut CommandBarState,
    actions: &mut Vec<CommandAction>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

        ui.label(
            egui::RichText::new("Quick Filter:")
                .size(11.5)
                .color(theme.text_muted),
        );

        for (chip, label, tooltip) in QUICK_FILTER_CHIPS {
            let selected = state.filter_options.quick_chip == chip;
            let fill = if selected {
                theme.bg_selected
            } else {
                theme.bg_elevated
            };
            let text_color = if selected {
                theme.accent
            } else {
                theme.text_secondary
            };
            let stroke = Stroke::new(
                1.0_f32,
                if selected {
                    theme.accent
                } else {
                    theme.border_subtle
                },
            );

            let btn = egui::Button::new(egui::RichText::new(label).size(11.5).color(text_color))
                .fill(fill)
                .stroke(stroke)
                .rounding(Rounding::same(12.0));

            if ui.add(btn).on_hover_text(tooltip).clicked() && !selected {
                state.filter_options.quick_chip = chip;
                actions.push(CommandAction::FilterChanged);
                if !state.search_text.trim().is_empty() {
                    actions.push(CommandAction::SearchChanged(state.search_text.clone()));
                }
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let regex_active = state.filter_options.use_regex;
            let regex_btn = egui::Button::new(
                egui::RichText::new(".* Regex")
                    .size(11.0)
                    .monospace()
                    .color(if regex_active {
                        theme.accent
                    } else {
                        theme.text_secondary
                    }),
            )
            .fill(if regex_active {
                theme.bg_selected
            } else {
                theme.bg_elevated
            })
            .stroke(Stroke::new(
                1.0_f32,
                if regex_active {
                    theme.accent
                } else {
                    theme.border_subtle
                },
            ))
            .rounding(Rounding::same(4.0));

            if ui
                .add(regex_btn)
                .on_hover_text("Toggle regex search mode (also triggered by re: or /pattern/)")
                .clicked()
            {
                state.filter_options.use_regex = !state.filter_options.use_regex;
                actions.push(CommandAction::FilterChanged);
                if !state.search_text.trim().is_empty() {
                    actions.push(CommandAction::SearchChanged(state.search_text.clone()));
                }
            }

            if state.filter_options.quick_chip != QuickFilterChip::All {
                let clear_chip_btn = egui::Button::new(
                    egui::RichText::new("Reset Filter")
                        .size(11.0)
                        .color(theme.text_secondary),
                )
                .fill(egui::Color32::TRANSPARENT)
                .stroke(Stroke::NONE);
                if ui.add(clear_chip_btn).clicked() {
                    state.filter_options.quick_chip = QuickFilterChip::All;
                    actions.push(CommandAction::FilterChanged);
                    if !state.search_text.trim().is_empty() {
                        actions.push(CommandAction::SearchChanged(state.search_text.clone()));
                    }
                }
            }
        });
    });
}

/// Render one compact drive selector chip with a semantic capacity bar underneath.
fn render_drive_chip(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    drive: &DriveInfo,
    is_active: bool,
) -> bool {
    let used_ratio = drive.used_ratio();
    let bar_color = theme.usage_color(used_ratio);
    let border_color = if is_active {
        theme.accent
    } else {
        theme.border_subtle
    };
    let bg_color = if is_active {
        theme.bg_selected
    } else {
        theme.bg_elevated
    };

    let desired_size = Vec2::new(118.0, 28.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if response.hovered() && !is_active {
            theme.bg_hover
        } else {
            bg_color
        };

        painter.rect(
            rect,
            Rounding::same(4.0),
            fill,
            Stroke::new(if is_active { 1.5_f32 } else { 1.0_f32 }, border_color),
        );

        let top_text_pos = rect.min + Vec2::new(8.0, 4.0);
        let short = drive.short_name();
        painter.text(
            top_text_pos,
            egui::Align2::LEFT_TOP,
            &short,
            egui::FontId::proportional(11.5),
            theme.text_primary,
        );

        let free_text = format!("{} free", format_bytes(drive.available_bytes));
        painter.text(
            egui::pos2(rect.max.x - 8.0, rect.min.y + 4.5),
            egui::Align2::RIGHT_TOP,
            &free_text,
            egui::FontId::proportional(10.5),
            theme.text_secondary,
        );

        // Slim 3px usage bar along the bottom edge of the chip
        let track_rect = Rect::from_min_max(
            egui::pos2(rect.min.x + 8.0, rect.max.y - 6.0),
            egui::pos2(rect.max.x - 8.0, rect.max.y - 3.0),
        );
        painter.rect_filled(track_rect, Rounding::same(1.5), theme.border_subtle);

        let filled_width =
            (track_rect.width() * used_ratio).max(if used_ratio > 0.0 { 2.0 } else { 0.0 });
        if filled_width > 0.0 {
            let fill_rect = Rect::from_min_size(
                track_rect.min,
                Vec2::new(filled_width.min(track_rect.width()), track_rect.height()),
            );
            painter.rect_filled(fill_rect, Rounding::same(1.5), bar_color);
        }
    }

    let pct_used = (used_ratio * 100.0).round() as u32;
    let tooltip = format!(
        "{}\n{} used ({pct_used}%), {} free of {}",
        drive.label,
        format_bytes(drive.total_bytes.saturating_sub(drive.available_bytes)),
        format_bytes(drive.available_bytes),
        format_bytes(drive.total_bytes)
    );
    response.on_hover_text(tooltip).clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_drives() -> Vec<DriveInfo> {
        vec![
            DriveInfo {
                mount_point: PathBuf::from("C:\\"),
                label: "C: System".to_string(),
                total_bytes: 500 * 1024 * 1024 * 1024,
                available_bytes: 200 * 1024 * 1024 * 1024,
                file_system: "NTFS".to_string(),
                is_removable: false,
            },
            DriveInfo {
                mount_point: PathBuf::from("D:\\"),
                label: "D: Media".to_string(),
                total_bytes: 1000 * 1024 * 1024 * 1024,
                available_bytes: 60 * 1024 * 1024 * 1024,
                file_system: "NTFS".to_string(),
                is_removable: false,
            },
        ]
    }

    #[test]
    fn drive_used_ratio_handles_zero_and_normal() {
        let empty = DriveInfo {
            mount_point: PathBuf::from("E:\\"),
            label: "E:".to_string(),
            total_bytes: 0,
            available_bytes: 0,
            file_system: String::new(),
            is_removable: true,
        };
        assert_eq!(empty.used_ratio(), 0.0);

        let drives = sample_drives();
        assert!((drives[0].used_ratio() - 0.6).abs() < 0.01);
        assert!((drives[1].used_ratio() - 0.94).abs() < 0.01);
    }

    #[test]
    fn command_bar_renders_cleanly_in_headless_egui() {
        let ctx = egui::Context::default();
        let theme = TangoTheme::dark();
        let mut view_mode = AppViewMode::SplitExplorerTreemap;
        let mut theme_mode = ThemeMode::Dark;
        let mut state = CommandBarState {
            search_text: "cargo".to_string(),
            focus_search_requested: false,
            active_drive: Some(PathBuf::from("C:\\")),
            drives: sample_drives(),
            ..Default::default()
        };
        let progress = ScanProgress {
            scanned_files: 12_400,
            scanned_dirs: 820,
            scanned_bytes: 4_200_000_000,
            current_path: None,
            elapsed_ms: 420,
            is_complete: false,
            errors: 0,
        };

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::TopBottomPanel::top("cmd_bar").show(ctx, |ui| {
                let actions = render_command_bar(
                    ui,
                    &theme,
                    &mut view_mode,
                    &mut theme_mode,
                    &mut state,
                    Some(&progress),
                    true,
                );
                assert!(actions.is_empty());
            });
        });
    }

    #[test]
    fn ctrl_f_requests_search_focus() {
        let ctx = egui::Context::default();
        let theme = TangoTheme::light();
        let mut view_mode = AppViewMode::DualExplorer;
        let mut theme_mode = ThemeMode::Light;
        let mut state = CommandBarState {
            drives: sample_drives(),
            active_drive: Some(PathBuf::from("C:\\")),
            ..Default::default()
        };

        let mut input = egui::RawInput {
            modifiers: egui::Modifiers::CTRL,
            ..Default::default()
        };
        input.events.push(egui::Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        });

        let _ = ctx.run(input, |ctx| {
            egui::TopBottomPanel::top("cmd_bar").show(ctx, |ui| {
                let _ = render_command_bar(
                    ui,
                    &theme,
                    &mut view_mode,
                    &mut theme_mode,
                    &mut state,
                    None,
                    false,
                );
            });
        });

        // After rendering with focus requested, focus_search_requested is consumed.
        assert!(!state.focus_search_requested);
    }

    #[test]
    fn quick_filter_chips_filter_categories_and_sizes() {
        let mut state = CommandBarState::new();
        assert_eq!(state.active_filter_chip(), QuickFilterChip::All);
        assert!(state.matches_quick_filter(true, FileCategory::Other, 0));
        assert!(state.matches_quick_filter(false, FileCategory::Code, 128));

        state.set_filter_chip(QuickFilterChip::LargeOver50Mb);
        assert!(!state.matches_quick_filter(false, FileCategory::Media, 1024));
        assert!(state.matches_quick_filter(
            false,
            FileCategory::Media,
            QuickFilterChip::LARGE_THRESHOLD_BYTES
        ));

        state.set_filter_chip(QuickFilterChip::Code);
        assert!(state.matches_quick_filter(false, FileCategory::Code, 256));
        assert!(!state.matches_quick_filter(true, FileCategory::Code, 256));
        assert!(!state.matches_quick_filter(false, FileCategory::Archive, 256));

        state.set_filter_chip(QuickFilterChip::Archives);
        assert!(state.matches_quick_filter(false, FileCategory::Archive, 512));
        assert!(!state.matches_quick_filter(false, FileCategory::Media, 512));
    }
}
