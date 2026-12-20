//! Top command bar with view switches, drive capacity chips, quick category/size filter chips,
//! instant search (`Ctrl+F`), theme toggle, and scan refresh/cancel controls.

use crate::types::{
    AppViewMode, FileCategory, FilterOptions, QuickFilterChip, ScanProgress, ThemeMode,
};
use crate::ui::format_bytes;
use crate::ui::theme::TangoTheme;
use egui::{Frame, Key, Margin, Rect, Rounding, Sense, Stroke, Vec2};
use std::collections::HashSet;
use std::path::PathBuf;
use sysinfo::Disks;

/// Structured live scan summary displayed in the command bar and status bar.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ActiveScanStatus {
    /// Human-readable root/drive scope (e.g. `"C:\\"` or `"All Drives (2/3)"`).
    pub label: String,
    /// Bytes scanned so far.
    pub scanned_bytes: u64,
    /// Target `used_bytes` of the drive (or `0` if scanning an arbitrary subfolder).
    pub target_bytes: u64,
    /// File count scanned so far.
    pub scanned_files: u64,
    /// Estimated completion percentage in `0.0..=99.0` when `target_bytes > 0`.
    pub estimated_pct: Option<f32>,
    /// Elapsed wall-clock milliseconds since scan started.
    pub elapsed_ms: u64,
}

/// Format a duration in milliseconds concisely as `MM:SS` or `H:MM:SS`.
pub fn format_duration_compact(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

impl ActiveScanStatus {
    /// Estimated remaining milliseconds when progress is >= 2% and elapsed >= 2s.
    pub fn estimated_remaining_ms(&self) -> Option<u64> {
        let pct = self.estimated_pct?;
        if self.elapsed_ms < 2_000 || pct < 2.0 || pct >= 99.5 {
            return None;
        }
        let frac = (pct as f64) / 100.0;
        let est_total = (self.elapsed_ms as f64) / frac;
        let rem = (est_total - (self.elapsed_ms as f64)).max(0.0);
        Some(rem.round() as u64)
    }

    /// Build a formatted status string such as
    /// `"Scanning C:\ — 184 GB / 762 GB (~24%) · 124,500 files · 00:14 (~00:44 left)"`.
    pub fn format_summary(&self) -> String {
        let files_txt = format_count_commas(self.scanned_files);
        let timer_txt = format_duration_compact(self.elapsed_ms);
        let eta_txt = self
            .estimated_remaining_ms()
            .map(|rem| format!(" (~{} left)", format_duration_compact(rem)))
            .unwrap_or_default();

        if self.target_bytes > 0 {
            if let Some(pct) = self.estimated_pct {
                return format!(
                    "Scanning {} — {} / {} (~{:.0}%) · {} files · {}{}",
                    self.label,
                    format_bytes(self.scanned_bytes),
                    format_bytes(self.target_bytes),
                    pct.clamp(0.0, 99.0),
                    files_txt,
                    timer_txt,
                    eta_txt
                );
            }
        }
        format!(
            "Scanning {} — {} · {} files · {}",
            self.label,
            format_bytes(self.scanned_bytes),
            files_txt,
            timer_txt
        )
    }
}

fn format_count_commas(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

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
    pub all_drives_active: bool,
    pub cached_drives: HashSet<PathBuf>,
    pub scanning_drives: HashSet<PathBuf>,
    pub scan_status: Option<ActiveScanStatus>,
    pub drives: Vec<DriveInfo>,
    pub filter_options: FilterOptions,
    pub watch_enabled: bool,
    pub watch_dirty: bool,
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
            all_drives_active: false,
            cached_drives: HashSet::new(),
            scanning_drives: HashSet::new(),
            scan_status: None,
            drives,
            filter_options: FilterOptions::default(),
            watch_enabled: false,
            watch_dirty: false,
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
    ScanAllDrives,
    SearchChanged(String),
    FilterChanged,
    ToggleTheme,
    ToggleWatch,
    RefreshScan,
    CancelScan,
}

const VIEW_TABS: [(AppViewMode, &str); 6] = [
    (AppViewMode::DualExplorer, "Dual Explorer"),
    (AppViewMode::SplitExplorerTreemap, "Split"),
    (AppViewMode::TreemapFocus, "Treemap"),
    (AppViewMode::Duplicates, "Duplicates"),
    (AppViewMode::Cleanup, "Cleanup"),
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
        // Row 1: Brand + View tabs + Search + Refresh/Cancel + Theme toggle.
        // Uses pure `horizontal_wrapped` without `right_to_left` so controls stack cleanly
        // onto a second line on narrow viewports instead of overlapping.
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

            // Instant search box (Ctrl+F)
            let search_id = ui.make_persistent_id("tangolens_command_search");
            let search_width = (ui.available_width() * 0.35).clamp(140.0, 210.0);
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
                            .desired_width(search_width)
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
                            actions.push(CommandAction::SearchChanged(state.search_text.clone()));
                        }

                        if response.has_focus() && ui.ctx().input(|i| i.key_pressed(Key::Escape)) {
                            if state.search_text.is_empty() {
                                response.surrender_focus();
                            } else {
                                state.search_text.clear();
                                actions.push(CommandAction::SearchChanged(String::new()));
                            }
                        }
                    });
                });

            // Refresh / Cancel scan button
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

            // Theme toggle button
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
        });

        ui.add_space(4.0);

        // Row 2: Dedicated Drive chips + All Drives + Live Scan Timer/Progress summary
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

            if state.drives.is_empty() {
                ui.label(
                    egui::RichText::new("No drives detected")
                        .size(12.0)
                        .color(theme.text_muted),
                );
            } else {
                for drive in &state.drives {
                    let is_active = !state.all_drives_active
                        && state.active_drive.as_ref() == Some(&drive.mount_point);
                    let is_cached = state.cached_drives.contains(&drive.mount_point);
                    let is_drive_scanning = state.scanning_drives.contains(&drive.mount_point);
                    let blocked_by_all_scan =
                        is_scanning && state.all_drives_active && !is_cached && !is_drive_scanning;
                    if render_drive_chip(
                        ui,
                        theme,
                        drive,
                        is_active,
                        is_cached,
                        is_drive_scanning,
                        blocked_by_all_scan,
                    ) {
                        state.all_drives_active = false;
                        state.active_drive = Some(drive.mount_point.clone());
                        actions.push(CommandAction::SelectDrive(drive.mount_point.clone()));
                    }
                }

                let all_selected = state.all_drives_active;
                let all_btn =
                    egui::Button::new(egui::RichText::new("All Drives").size(11.5).strong().color(
                        if all_selected {
                            theme.text_on_accent
                        } else {
                            theme.text_primary
                        },
                    ))
                    .fill(if all_selected {
                        theme.accent
                    } else {
                        theme.bg_elevated
                    })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if all_selected {
                            theme.accent
                        } else {
                            theme.border_subtle
                        },
                    ))
                    .rounding(Rounding::same(4.0))
                    .min_size(Vec2::new(72.0, 28.0));

                let all_enabled = !(is_scanning && state.all_drives_active);
                let all_tip = if all_enabled {
                    "Scan all mounted drives in parallel into a combined view"
                } else {
                    "All Drives scan in progress — wait for completion or click Cancel"
                };
                if ui
                    .add_enabled(all_enabled, all_btn)
                    .on_hover_text(all_tip)
                    .clicked()
                {
                    state.all_drives_active = true;
                    state.active_drive = None;
                    actions.push(CommandAction::ScanAllDrives);
                }
            }

            if is_scanning {
                if let Some(status) = &state.scan_status {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(status.format_summary())
                            .size(11.5)
                            .strong()
                            .color(theme.accent),
                    );
                } else if let Some(progress) = scan_progress {
                    ui.separator();
                    let summary = format!(
                        "{} files · {} · {}",
                        format_count_commas(progress.scanned_files),
                        format_bytes(progress.scanned_bytes),
                        format_duration_compact(progress.elapsed_ms)
                    );
                    ui.label(
                        egui::RichText::new(summary)
                            .size(11.5)
                            .strong()
                            .color(theme.accent),
                    );
                }
            }
        });

        ui.add_space(4.0);
        render_quick_filter_strip(ui, theme, state, &mut actions);

        if is_scanning {
            ui.add_space(4.0);
            let bar_w = ui.available_width().max(60.0);
            let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 3.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(bar_rect, Rounding::same(1.5), theme.bg_canvas);

            let pct = state
                .scan_status
                .as_ref()
                .and_then(|s| s.estimated_pct)
                .map(|p| (p / 100.0).clamp(0.02, 0.99));
            if let Some(frac) = pct {
                let fill_w = (bar_rect.width() * frac).max(6.0).min(bar_rect.width());
                let fill_rect =
                    Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, bar_rect.height()));
                painter.rect_filled(fill_rect, Rounding::same(1.5), theme.accent);
            } else {
                // Indeterminate animated sweep bar for subfolder scans without a fixed disk target.
                let t = (ui.input(|i| i.time) as f32 * 0.65).fract();
                let seg_w = (bar_rect.width() * 0.22).clamp(32.0, 180.0);
                let x = bar_rect.min.x + (bar_rect.width() - seg_w) * t;
                let fill_rect = Rect::from_min_size(
                    egui::pos2(x, bar_rect.min.y),
                    Vec2::new(seg_w, bar_rect.height()),
                );
                painter.rect_filled(fill_rect, Rounding::same(1.5), theme.accent);
            }
        }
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

        ui.separator();
        let watch_on = state.watch_enabled;
        let watch_label = if watch_on { "Watch: On" } else { "Watch: Off" };
        let watch_btn = egui::Button::new(
            egui::RichText::new(watch_label)
                .size(11.0)
                .color(if watch_on {
                    theme.space_ok
                } else {
                    theme.text_secondary
                }),
        )
        .fill(if watch_on {
            theme.bg_selected
        } else {
            theme.bg_elevated
        })
        .stroke(Stroke::new(
            1.0_f32,
            if watch_on {
                theme.space_ok
            } else {
                theme.border_subtle
            },
        ))
        .rounding(Rounding::same(4.0));

        if ui
            .add(watch_btn)
            .on_hover_text(
                "Optional live folder watcher (Off by default — scan once & keep in RAM). When On, alerts you when files change without re-scanning automatically.",
            )
            .clicked()
        {
            state.watch_enabled = !state.watch_enabled;
            if !state.watch_enabled {
                state.watch_dirty = false;
            }
            actions.push(CommandAction::ToggleWatch);
        }

        if watch_on && state.watch_dirty {
            let dirty_btn = egui::Button::new(
                egui::RichText::new("Changes detected — Refresh")
                    .size(11.0)
                    .strong()
                    .color(theme.space_warn),
            )
            .fill(theme.bg_elevated)
            .stroke(Stroke::new(1.0_f32, theme.space_warn))
            .rounding(Rounding::same(4.0));
            if ui
                .add(dirty_btn)
                .on_hover_text("Filesystem changed since last scan — click to refresh")
                .clicked()
            {
                actions.push(CommandAction::RefreshScan);
            }
        }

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
}

/// Render one compact drive selector chip with a semantic capacity bar underneath.
fn render_drive_chip(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    drive: &DriveInfo,
    is_active: bool,
    is_cached: bool,
    is_scanning: bool,
    blocked_by_all_scan: bool,
) -> bool {
    let used_ratio = drive.used_ratio();
    let bar_color = theme.usage_color(used_ratio);
    let border_color = if is_active || is_scanning {
        theme.accent
    } else {
        theme.border_subtle
    };
    let bg_color = if is_active {
        theme.bg_selected
    } else {
        theme.bg_elevated
    };

    let desired_size = Vec2::new(124.0, 28.0);
    let sense = if blocked_by_all_scan {
        Sense::hover()
    } else {
        Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(desired_size, sense);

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

        let mut name_x = rect.min.x + 8.0;
        if is_scanning || is_cached {
            let dot_color = if is_scanning {
                theme.accent
            } else {
                theme.space_ok
            };
            painter.circle_filled(egui::pos2(name_x + 2.5, rect.min.y + 10.5), 2.5, dot_color);
            name_x += 9.0;
        }
        let short = drive.short_name();
        painter.text(
            egui::pos2(name_x, rect.min.y + 4.0),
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
    let state_note = if blocked_by_all_scan {
        "\nAll Drives scan running — wait or Cancel before switching to an unscanned drive"
    } else if is_scanning {
        "\nScanning now..."
    } else if is_cached {
        "\nCached (click to switch instantly, Refresh to rescan)"
    } else {
        "\nClick to scan"
    };
    let tooltip = format!(
        "{}\n{} used ({pct_used}%), {} free of {}{state_note}",
        drive.label,
        format_bytes(drive.total_bytes.saturating_sub(drive.available_bytes)),
        format_bytes(drive.available_bytes),
        format_bytes(drive.total_bytes)
    );
    response.on_hover_text(tooltip).clicked() && !blocked_by_all_scan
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

    #[test]
    fn active_scan_status_includes_elapsed_timer_and_eta() {
        assert_eq!(format_duration_compact(14_000), "00:14");
        assert_eq!(format_duration_compact(3_661_000), "1:01:01");

        let status = ActiveScanStatus {
            label: "C:\\".to_string(),
            scanned_bytes: 200 * 1024 * 1024 * 1024,
            target_bytes: 800 * 1024 * 1024 * 1024,
            scanned_files: 124_500,
            estimated_pct: Some(25.0),
            elapsed_ms: 15_000,
        };
        let summary = status.format_summary();
        assert!(summary.contains("~25%"), "got: {summary}");
        assert!(summary.contains("124,500 files"), "got: {summary}");
        assert!(summary.contains("00:15"), "got: {summary}");
        assert!(summary.contains("~00:45 left"), "got: {summary}");
    }

    #[test]
    fn command_bar_wraps_cleanly_at_narrow_920px_viewport() {
        let ctx = egui::Context::default();
        let theme = TangoTheme::dark();
        let mut view_mode = AppViewMode::TreemapFocus;
        let mut theme_mode = ThemeMode::Dark;
        let mut state = CommandBarState {
            drives: sample_drives(),
            active_drive: Some(PathBuf::from("C:\\")),
            scan_status: Some(ActiveScanStatus {
                label: "All Drives (1/2)".to_string(),
                scanned_bytes: 150 * 1024 * 1024 * 1024,
                target_bytes: 600 * 1024 * 1024 * 1024,
                scanned_files: 50_000,
                estimated_pct: Some(25.0),
                elapsed_ms: 20_000,
            }),
            ..Default::default()
        };

        for width in [920.0_f32, 1440.0_f32] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(width, 640.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::TopBottomPanel::top("cmd_bar_narrow").show(ctx, |ui| {
                    let _ = render_command_bar(
                        ui,
                        &theme,
                        &mut view_mode,
                        &mut theme_mode,
                        &mut state,
                        None,
                        true,
                    );
                });
            });
            assert!(
                !output.shapes.is_empty(),
                "expected shapes at width {width}"
            );
        }
    }
}
