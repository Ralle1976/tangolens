//! Side/bottom file and folder inspector rendering text previews,
//! 16-byte hex dumps, image metadata, binary warnings, and folder breakdowns.

use crate::treemap::category_color32;
use crate::types::{ArchiveEntry, FileEntry, PreviewContent};
use crate::ui::theme::TangoTheme;
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::{
    Align, Align2, Color32, FontId, Frame, Margin, Pos2, Rounding, ScrollArea, Sense, Stroke, Ui,
    Vec2,
};
use std::path::PathBuf;

/// User interaction emitted by [`render_inspector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorAction {
    /// No action triggered this frame.
    None,
    /// Open the inspected file using the OS default handler.
    OpenFile(PathBuf),
    /// Reveal the inspected item in Windows Explorer.
    RevealInExplorer(PathBuf),
    /// Copy the full path of the inspected entry to clipboard.
    CopyPath(PathBuf),
    /// Toggle between text/default preview and raw hex inspection.
    ToggleHexMode,
    /// User clicked a child entry inside a folder breakdown summary.
    SelectChildName(String),
    /// User confirmed moving the inspected item to the OS Recycle Bin.
    RecyclePath(PathBuf),
}

/// Persistent UI state for the inspector panel.
#[derive(Debug, Clone, Default)]
pub struct InspectorState {
    pub force_hex: bool,
    pub show_line_numbers: bool,
    pub copied_notice: Option<String>,
    pub confirm_recycle_path: Option<PathBuf>,
}

impl InspectorState {
    /// Create a default inspector state with line numbers enabled.
    pub fn new() -> Self {
        Self {
            force_hex: false,
            show_line_numbers: true,
            copied_notice: None,
            confirm_recycle_path: None,
        }
    }
}

/// One 16-byte aligned row of a formatted hex dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexRow {
    pub offset: usize,
    pub hex_left: String,
    pub hex_right: String,
    pub ascii: String,
}

/// Compute compression savings percentage `(1 - compressed / uncompressed) * 100`.
/// Returns `None` when `uncompressed == 0`.
pub fn archive_compression_ratio_pct(uncompressed: u64, compressed: u64) -> Option<f32> {
    if uncompressed == 0 {
        return None;
    }
    let ratio = (1.0 - (compressed as f64 / uncompressed as f64)) * 100.0;
    Some(ratio.clamp(-999.0, 100.0) as f32)
}

#[derive(Debug, Clone, Copy)]
struct ArchiveTableColumns {
    kind_w: f32,
    path_w: f32,
    size_w: f32,
    packed_w: f32,
    ratio_w: f32,
}

fn compute_archive_table_columns(avail_width: f32) -> ArchiveTableColumns {
    let kind_w = 38.0;
    let size_w = 68.0;
    let packed_w = 68.0;
    let ratio_w = 46.0;
    let reserved = kind_w + size_w + packed_w + ratio_w + 20.0;
    let path_w = (avail_width - reserved).max(80.0);
    ArchiveTableColumns {
        kind_w,
        path_w,
        size_w,
        packed_w,
        ratio_w,
    }
}

fn render_archive_summary_table(
    ui: &mut Ui,
    theme: &TangoTheme,
    entries: &[ArchiveEntry],
    total_entries: usize,
    total_uncompressed: u64,
    format: &str,
) {
    let sum_packed: u64 = entries
        .iter()
        .fold(0u64, |acc, e| acc.saturating_add(e.compressed_bytes));
    let sum_uncompressed: u64 = entries
        .iter()
        .fold(0u64, |acc, e| acc.saturating_add(e.uncompressed_bytes));

    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "{format} Archive  •  {total_entries} entries ({} uncompressed)",
                format_bytes(total_uncompressed)
            ))
            .small()
            .strong()
            .color(theme.text_secondary),
        );
        if let Some(saved_pct) = archive_compression_ratio_pct(sum_uncompressed, sum_packed) {
            if sum_packed > 0 {
                ui.label(
                    egui::RichText::new(format!(
                        "•  Packed {} ({saved_pct:.0}% saved)",
                        format_bytes(sum_packed)
                    ))
                    .small()
                    .color(theme.text_muted),
                );
            }
        }
        if total_entries > entries.len() {
            ui.label(
                egui::RichText::new(format!("(showing first {})", entries.len()))
                    .small()
                    .color(theme.space_warn),
            );
        }
    });
    ui.add_space(6.0);

    Frame::none()
        .fill(theme.bg_canvas)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::same(6.0))
        .show(ui, |ui| {
            if entries.is_empty() {
                ui.label(
                    egui::RichText::new("Empty archive")
                        .small()
                        .color(theme.text_muted),
                );
                return;
            }

            let cols = compute_archive_table_columns(ui.available_width());

            // Table Header Row
            Frame::none()
                .fill(theme.bg_elevated)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(3.0))
                .inner_margin(Margin::symmetric(4.0, 3.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        paint_archive_header_cell(ui, theme, "Type", cols.kind_w, Align::LEFT);
                        paint_archive_header_cell(
                            ui,
                            theme,
                            "Entry Path",
                            cols.path_w,
                            Align::LEFT,
                        );
                        paint_archive_header_cell(ui, theme, "Size", cols.size_w, Align::RIGHT);
                        paint_archive_header_cell(ui, theme, "Packed", cols.packed_w, Align::RIGHT);
                        paint_archive_header_cell(ui, theme, "Saved", cols.ratio_w, Align::RIGHT);
                    });
                });

            ui.add_space(2.0);

            let row_height = 22.0;
            ScrollArea::vertical()
                .id_salt("inspector_archive_scroll")
                .auto_shrink([false, false])
                .show_rows(ui, row_height, entries.len(), |ui, range| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for idx in range {
                        let item = &entries[idx];
                        let total_w = ui.available_width();
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(total_w, row_height), Sense::hover());

                        if ui.is_rect_visible(rect) {
                            let painter = ui.painter();
                            let bg = if resp.hovered() {
                                theme.bg_hover
                            } else if idx % 2 == 1 {
                                theme.bg_elevated.linear_multiply(0.55)
                            } else {
                                Color32::TRANSPARENT
                            };
                            if bg != Color32::TRANSPARENT {
                                painter.rect_filled(rect, Rounding::same(2.0), bg);
                            }

                            let mut x = rect.min.x + 4.0;
                            let cy = rect.center().y;

                            // Type badge
                            let (kind_lbl, kind_col) = if item.is_dir {
                                ("DIR", theme.folder_tint)
                            } else {
                                ("FILE", theme.text_muted)
                            };
                            painter.text(
                                Pos2::new(x + 2.0, cy),
                                Align2::LEFT_CENTER,
                                kind_lbl,
                                FontId::monospace(10.5),
                                kind_col,
                            );
                            x += cols.kind_w + 4.0;

                            // Entry path
                            let max_chars = ((cols.path_w / 6.8) as usize).max(10);
                            painter.text(
                                Pos2::new(x + 2.0, cy),
                                Align2::LEFT_CENTER,
                                truncate_middle(&item.path, max_chars),
                                FontId::monospace(11.0),
                                if item.is_dir {
                                    theme.folder_tint
                                } else {
                                    theme.text_primary
                                },
                            );
                            x += cols.path_w + 4.0;

                            // Uncompressed size
                            let size_txt = if item.is_dir {
                                "—".to_string()
                            } else {
                                format_bytes(item.uncompressed_bytes)
                            };
                            painter.text(
                                Pos2::new(x + cols.size_w - 2.0, cy),
                                Align2::RIGHT_CENTER,
                                size_txt,
                                FontId::monospace(10.5),
                                theme.text_secondary,
                            );
                            x += cols.size_w + 4.0;

                            // Compressed size
                            let packed_txt = if item.is_dir || item.compressed_bytes == 0 {
                                "—".to_string()
                            } else {
                                format_bytes(item.compressed_bytes)
                            };
                            painter.text(
                                Pos2::new(x + cols.packed_w - 2.0, cy),
                                Align2::RIGHT_CENTER,
                                packed_txt,
                                FontId::monospace(10.5),
                                theme.text_muted,
                            );
                            x += cols.packed_w + 4.0;

                            // Savings ratio
                            let ratio_txt = if item.is_dir || item.compressed_bytes == 0 {
                                "—".to_string()
                            } else {
                                match archive_compression_ratio_pct(
                                    item.uncompressed_bytes,
                                    item.compressed_bytes,
                                ) {
                                    Some(pct) => format!("{pct:.0}%"),
                                    None => "—".to_string(),
                                }
                            };
                            painter.text(
                                Pos2::new(x + cols.ratio_w - 2.0, cy),
                                Align2::RIGHT_CENTER,
                                ratio_txt,
                                FontId::monospace(10.5),
                                theme.text_secondary,
                            );
                        }

                        resp.on_hover_text(&item.path);
                    }
                });
        });
}

fn paint_archive_header_cell(
    ui: &mut Ui,
    theme: &TangoTheme,
    label: &str,
    width: f32,
    align: Align,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 15.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let (anchor, pos) = match align {
        Align::RIGHT => (
            Align2::RIGHT_CENTER,
            Pos2::new(rect.max.x - 2.0, rect.center().y),
        ),
        _ => (
            Align2::LEFT_CENTER,
            Pos2::new(rect.min.x + 2.0, rect.center().y),
        ),
    };
    ui.painter().text(
        pos,
        anchor,
        label,
        FontId::proportional(11.0),
        theme.text_secondary,
    );
}

/// Format raw bytes into fixed-width 16-byte [`HexRow`] entries without allocations in loops beyond row strings.
pub fn build_hex_rows(bytes: &[u8], bytes_per_row: usize) -> Vec<HexRow> {
    let width = bytes_per_row.clamp(8, 32);
    let half = width / 2;
    let mut rows = Vec::with_capacity(bytes.len().div_ceil(width));

    for (chunk_idx, chunk) in bytes.chunks(width).enumerate() {
        let offset = chunk_idx * width;
        let mut hex_left = String::with_capacity(half * 3);
        let mut hex_right = String::with_capacity((width - half) * 3);
        let mut ascii = String::with_capacity(width);

        for idx in 0..width {
            let target = if idx < half {
                &mut hex_left
            } else {
                &mut hex_right
            };
            if idx > 0 && idx != half {
                target.push(' ');
            }
            if let Some(&b) = chunk.get(idx) {
                use std::fmt::Write;
                let _ = write!(target, "{b:02X}");
                let ch = if (0x20..=0x7E).contains(&b) {
                    b as char
                } else {
                    '.'
                };
                ascii.push(ch);
            } else {
                target.push_str("  ");
                ascii.push(' ');
            }
        }

        rows.push(HexRow {
            offset,
            hex_left,
            hex_right,
            ascii,
        });
    }

    rows
}

/// Render the clean side/bottom inspector panel for `selected_entry` and its `preview`.
pub fn render_inspector(
    ui: &mut Ui,
    theme: &TangoTheme,
    selected_entry: Option<&FileEntry>,
    preview: Option<&PreviewContent>,
    state: &mut InspectorState,
) -> InspectorAction {
    let mut action = InspectorAction::None;

    let panel_frame = Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::same(10.0));

    panel_frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Inspector")
                    .strong()
                    .size(14.0)
                    .color(theme.text_primary),
            );

            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if let Some(entry) = selected_entry {
                    let protected = crate::triage::is_protected_system_path(&entry.path);
                    if protected {
                        ui.add_enabled(
                            false,
                            egui::Button::new(
                                egui::RichText::new("Protected").color(theme.text_muted),
                            ),
                        )
                        .on_hover_text(
                            "Protected OS/system path — Recycle Bin disabled for safety",
                        );
                    } else {
                        let is_confirm = state.confirm_recycle_path.as_ref() == Some(&entry.path);
                        if is_confirm {
                            if ui
                                .button(
                                    egui::RichText::new("Confirm Recycle")
                                        .strong()
                                        .color(theme.danger_text),
                                )
                                .on_hover_text("Send this item to the Windows Recycle Bin")
                                .clicked()
                            {
                                state.confirm_recycle_path = None;
                                action = InspectorAction::RecyclePath(entry.path.clone());
                            }
                            if ui.button("Cancel").clicked() {
                                state.confirm_recycle_path = None;
                            }
                        } else if ui
                            .button(egui::RichText::new("Recycle").color(theme.danger_text))
                            .on_hover_text("Move inspected file or folder to the OS Recycle Bin")
                            .clicked()
                        {
                            state.confirm_recycle_path = Some(entry.path.clone());
                        }
                    }

                    if !entry.is_dir {
                        if ui
                            .selectable_label(state.force_hex, "Hex")
                            .on_hover_text("Toggle raw hexadecimal byte preview")
                            .clicked()
                        {
                            state.force_hex = !state.force_hex;
                            action = InspectorAction::ToggleHexMode;
                        }
                        if ui
                            .button("Open")
                            .on_hover_text("Open with default application")
                            .clicked()
                        {
                            action = InspectorAction::OpenFile(entry.path.clone());
                        }
                    }
                    if ui
                        .button("Reveal")
                        .on_hover_text("Reveal item in Windows Explorer")
                        .clicked()
                    {
                        action = InspectorAction::RevealInExplorer(entry.path.clone());
                    }
                    if ui
                        .button("Copy Path")
                        .on_hover_text("Copy full path to clipboard")
                        .clicked()
                    {
                        ui.ctx()
                            .copy_text(entry.path.to_string_lossy().into_owned());
                        state.copied_notice = Some("Copied".to_string());
                        action = InspectorAction::CopyPath(entry.path.clone());
                    }
                }
            });
        });

        ui.separator();

        let Some(entry) = selected_entry else {
            if let Some(p) = preview {
                let act = render_preview_payload(ui, theme, p, state);
                if act != InspectorAction::None {
                    action = act;
                }
            } else {
                ui.add_space(12.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(
                            "Select a file, treemap tile, or duplicate row to inspect.",
                        )
                        .color(theme.text_secondary),
                    );
                });
            }
            return;
        };

        // Metadata header card
        Frame::none()
            .fill(theme.bg_elevated)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(5.0))
            .inner_margin(Margin::same(8.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                    let badge_color = if entry.is_dir {
                        theme.folder_tint
                    } else {
                        category_color32(entry.category)
                    };
                    ui.painter()
                        .rect_filled(dot, Rounding::same(2.0), badge_color);

                    ui.label(
                        egui::RichText::new(truncate_middle(&entry.name, 42))
                            .strong()
                            .color(theme.text_primary),
                    );
                });

                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(entry.path.to_string_lossy().as_ref())
                        .small()
                        .monospace()
                        .color(theme.text_secondary),
                );

                ui.add_space(6.0);
                egui::Grid::new("inspector_meta_grid")
                    .num_columns(2)
                    .spacing([12.0, 3.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Type").small().color(theme.text_muted));
                        let type_label = if entry.is_dir {
                            "Directory".to_string()
                        } else if entry.extension.is_empty() {
                            entry.category.label().to_string()
                        } else {
                            format!("{} (.{})", entry.category.label(), entry.extension)
                        };
                        ui.label(
                            egui::RichText::new(type_label)
                                .small()
                                .color(theme.text_primary),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("Size").small().color(theme.text_muted));
                        ui.label(
                            egui::RichText::new(format!(
                                "{} (on disk: {})",
                                format_bytes(entry.size_bytes),
                                format_bytes(entry.allocated_bytes)
                            ))
                            .small()
                            .color(theme.text_primary),
                        );
                        ui.end_row();

                        ui.label(
                            egui::RichText::new("Modified")
                                .small()
                                .color(theme.text_muted),
                        );
                        ui.label(
                            egui::RichText::new(format_unix_timestamp(entry.modified_unix))
                                .small()
                                .color(theme.text_secondary),
                        );
                        ui.end_row();

                        if entry.is_dir {
                            ui.label(
                                egui::RichText::new("Contents")
                                    .small()
                                    .color(theme.text_muted),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} files, {} folders",
                                    entry.file_count, entry.dir_count
                                ))
                                .small()
                                .color(theme.text_primary),
                            );
                            ui.end_row();
                        }

                        let now_unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        if let Some(triage) = crate::triage::classify_path(
                            &entry.path,
                            entry.is_dir,
                            entry.size_bytes,
                            entry.modified_unix,
                            now_unix,
                        ) {
                            ui.label(
                                egui::RichText::new("Assessment")
                                    .small()
                                    .color(theme.text_muted),
                            );
                            let tag_color = match triage.category {
                                crate::triage::TriageCategory::SafeTempCache => theme.space_warn,
                                crate::triage::TriageCategory::SystemProtected => theme.space_ok,
                                _ => theme.accent,
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} ({}%) — {}",
                                    triage.category.label(),
                                    triage.confidence,
                                    triage.reason
                                ))
                                .small()
                                .color(tag_color),
                            );
                            ui.end_row();
                        }
                    });
            });

        ui.add_space(8.0);

        if let Some(payload) = preview {
            let act = render_preview_payload(ui, theme, payload, state);
            if act != InspectorAction::None {
                action = act;
            }
        } else {
            ui.label(
                egui::RichText::new("Preview not loaded yet.")
                    .small()
                    .color(theme.text_muted),
            );
        }
    });

    action
}

fn render_preview_payload(
    ui: &mut Ui,
    theme: &TangoTheme,
    payload: &PreviewContent,
    state: &mut InspectorState,
) -> InspectorAction {
    match payload {
        PreviewContent::Text {
            content,
            truncated,
            line_count,
        } => {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("Text Preview  •  {line_count} lines"))
                        .small()
                        .strong()
                        .color(theme.text_secondary),
                );
                if *truncated {
                    ui.label(
                        egui::RichText::new("(truncated)")
                            .small()
                            .color(theme.space_warn),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.checkbox(&mut state.show_line_numbers, "Lines");
                });
            });
            ui.add_space(4.0);

            Frame::none()
                .fill(theme.bg_canvas)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(8.0))
                .show(ui, |ui| {
                    ScrollArea::both()
                        .id_salt("inspector_text_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if state.show_line_numbers {
                                for (idx, line) in content.lines().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        ui.label(
                                            egui::RichText::new(format!("{:>4}", idx + 1))
                                                .monospace()
                                                .small()
                                                .color(theme.text_muted),
                                        );
                                        ui.label(
                                            egui::RichText::new(line)
                                                .monospace()
                                                .small()
                                                .color(theme.text_primary),
                                        );
                                    });
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new(content)
                                        .monospace()
                                        .small()
                                        .color(theme.text_primary),
                                );
                            }
                        });
                });
            InspectorAction::None
        }
        PreviewContent::Hex { bytes, total_size } => {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "Hex Dump  •  {} / {} bytes",
                        bytes.len(),
                        format_bytes(*total_size)
                    ))
                    .small()
                    .strong()
                    .color(theme.text_secondary),
                );
            });
            ui.add_space(4.0);

            let rows = build_hex_rows(bytes, 16);
            Frame::none()
                .fill(theme.bg_canvas)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(8.0))
                .show(ui, |ui| {
                    ScrollArea::both()
                        .id_salt("inspector_hex_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for row in rows {
                                let line = format!(
                                    "{:08X}  {}  {}  |{}|",
                                    row.offset, row.hex_left, row.hex_right, row.ascii
                                );
                                ui.label(
                                    egui::RichText::new(line)
                                        .monospace()
                                        .small()
                                        .color(theme.text_primary),
                                );
                            }
                        });
                });
            InspectorAction::None
        }
        PreviewContent::ImageMeta {
            width,
            height,
            format,
            size_bytes,
        } => {
            ui.label(
                egui::RichText::new("Image Metadata")
                    .small()
                    .strong()
                    .color(theme.text_secondary),
            );
            ui.add_space(4.0);

            Frame::none()
                .fill(theme.bg_canvas)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    let megapixels = (*width as f64 * *height as f64) / 1_000_000.0;
                    egui::Grid::new("inspector_img_meta_grid")
                        .num_columns(2)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("Format")
                                    .small()
                                    .color(theme.text_muted),
                            );
                            ui.label(
                                egui::RichText::new(format.to_uppercase())
                                    .small()
                                    .strong()
                                    .color(theme.text_primary),
                            );
                            ui.end_row();

                            ui.label(
                                egui::RichText::new("Dimensions")
                                    .small()
                                    .color(theme.text_muted),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{width} × {height} px ({megapixels:.2} MP)"
                                ))
                                .small()
                                .color(theme.text_primary),
                            );
                            ui.end_row();

                            ui.label(
                                egui::RichText::new("File Size")
                                    .small()
                                    .color(theme.text_muted),
                            );
                            ui.label(
                                egui::RichText::new(format_bytes(*size_bytes))
                                    .small()
                                    .color(theme.text_primary),
                            );
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    // Draw a proportional frame diagram illustrating the image aspect ratio.
                    let max_w = ui.available_width().clamp(60.0, 220.0);
                    let max_h = 110.0_f32;
                    let w_f = (*width).max(1) as f32;
                    let h_f = (*height).max(1) as f32;
                    let scale = (max_w / w_f).min(max_h / h_f);
                    let box_size = Vec2::new((w_f * scale).max(24.0), (h_f * scale).max(24.0));
                    let (aspect_rect, _) = ui.allocate_exact_size(box_size, Sense::hover());
                    ui.painter().rect_filled(
                        aspect_rect,
                        Rounding::same(3.0),
                        theme.bg_elevated,
                    );
                    ui.painter().rect_stroke(
                        aspect_rect,
                        Rounding::same(3.0),
                        Stroke::new(1.0_f32, theme.accent),
                    );
                    ui.painter().text(
                        aspect_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{width}×{height}"),
                        egui::FontId::proportional(11.0),
                        theme.text_secondary,
                    );
                });
            InspectorAction::None
        }
        PreviewContent::DirectorySummary {
            total_bytes,
            allocated_bytes,
            file_count,
            dir_count,
            top_children,
        } => {
            ui.label(
                egui::RichText::new(format!(
                    "Folder Breakdown  •  {} ({} files, {} folders)",
                    format_bytes(*total_bytes),
                    file_count,
                    dir_count
                ))
                .small()
                .strong()
                .color(theme.text_secondary),
            );
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(format!("Allocated on disk: {}", format_bytes(*allocated_bytes)))
                    .small()
                    .color(theme.text_muted),
            );
            ui.add_space(6.0);

            let mut clicked_child: Option<String> = None;
            let denom = (*total_bytes).max(1) as f32;

            Frame::none()
                .fill(theme.bg_canvas)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(8.0))
                .show(ui, |ui| {
                    ScrollArea::vertical()
                        .id_salt("inspector_dir_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if top_children.is_empty() {
                                ui.label(
                                    egui::RichText::new("Empty folder")
                                        .small()
                                        .color(theme.text_muted),
                                );
                                return;
                            }
                            for (name, child_bytes, is_dir) in top_children {
                                let ratio = (*child_bytes as f32 / denom).clamp(0.0, 1.0);
                                let row_resp = ui
                                    .vertical(|ui| {
                                        ui.horizontal(|ui| {
                                            let prefix = if *is_dir { "[DIR]" } else { "     " };
                                            ui.label(
                                                egui::RichText::new(prefix)
                                                    .monospace()
                                                    .small()
                                                    .color(if *is_dir {
                                                        theme.folder_tint
                                                    } else {
                                                        theme.text_muted
                                                    }),
                                            );
                                            if ui
                                                .selectable_label(
                                                    false,
                                                    egui::RichText::new(truncate_middle(name, 24))
                                                        .small()
                                                        .color(theme.text_primary),
                                                )
                                                .clicked()
                                            {
                                                clicked_child = Some(name.clone());
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "{} ({:.1}%)",
                                                            format_bytes(*child_bytes),
                                                            ratio * 100.0
                                                        ))
                                                        .small()
                                                        .color(theme.text_secondary),
                                                    );
                                                },
                                            );
                                        });

                                        let bar_w = ui.available_width().max(20.0);
                                        let (bar_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(bar_w, 4.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            bar_rect,
                                            Rounding::same(2.0),
                                            theme.bg_elevated,
                                        );
                                        let mut fill_rect = bar_rect;
                                        fill_rect.set_width((bar_w * ratio).max(2.0));
                                        ui.painter().rect_filled(
                                            fill_rect,
                                            Rounding::same(2.0),
                                            if *is_dir {
                                                theme.accent
                                            } else {
                                                theme.space_ok
                                            },
                                        );
                                        ui.add_space(4.0);
                                    })
                                    .response;
                                let _ = row_resp;
                            }
                        });
                });

            if let Some(child_name) = clicked_child {
                InspectorAction::SelectChildName(child_name)
            } else {
                InspectorAction::None
            }
        }
        PreviewContent::ArchiveSummary {
            entries,
            total_entries,
            total_uncompressed,
            format,
        } => {
            render_archive_summary_table(
                ui,
                theme,
                entries,
                *total_entries,
                *total_uncompressed,
                format,
            );
            InspectorAction::None
        }
        PreviewContent::BinaryWarning {
            extension,
            size_bytes,
        } => {
            Frame::none()
                .fill(theme.bg_elevated)
                .stroke(Stroke::new(1.0_f32, theme.border_strong))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Binary file (.{}) — {}",
                            if extension.is_empty() {
                                "bin"
                            } else {
                                extension
                            },
                            format_bytes(*size_bytes)
                        ))
                        .strong()
                        .color(theme.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "Text preview skipped for binary content. Switch to Hex mode to inspect raw bytes.",
                        )
                        .small()
                        .color(theme.text_secondary),
                    );
                    ui.add_space(6.0);
                    if ui.button("View Hex Dump").clicked() {
                        state.force_hex = true;
                        return InspectorAction::ToggleHexMode;
                    }
                    InspectorAction::None
                })
                .inner
        }
        PreviewContent::Error(err_msg) => {
            Frame::none()
                .fill(theme.danger_bg)
                .stroke(Stroke::new(1.0_f32, theme.space_critical))
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Preview Unavailable")
                            .strong()
                            .color(theme.danger_text),
                    );
                    ui.label(
                        egui::RichText::new(err_msg)
                            .small()
                            .color(theme.danger_text),
                    );
                });
            InspectorAction::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, NodeId, ThemeMode};

    fn sample_file_entry() -> FileEntry {
        FileEntry {
            id: NodeId(1),
            name: "sample.rs".to_string(),
            path: PathBuf::from("C:/workspace/sample.rs"),
            parent: Some(NodeId(0)),
            is_dir: false,
            size_bytes: 128,
            allocated_bytes: 4096,
            modified_unix: 1_700_000_000,
            extension: "rs".to_string(),
            category: FileCategory::Code,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        }
    }

    #[test]
    fn hex_dump_formats_offsets_and_ascii_cleanly() {
        let data = b"Hello TangoLens!\x00\xFF";
        let rows = build_hex_rows(data, 16);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].offset, 0);
        assert_eq!(rows[0].ascii, "Hello TangoLens!");
        assert!(rows[0].hex_left.starts_with("48 65 6C 6C"));
        assert_eq!(rows[1].offset, 16);
        assert!(rows[1].hex_left.starts_with("00 FF"));
        assert_eq!(rows[1].ascii.trim_end(), "..");
    }

    #[test]
    fn headless_render_covers_all_preview_variants() {
        let entry = sample_file_entry();
        let previews = vec![
            PreviewContent::Text {
                content: "fn main() {\n    println!(\"ok\");\n}".to_string(),
                truncated: false,
                line_count: 3,
            },
            PreviewContent::Hex {
                bytes: vec![0xDE, 0xAD, 0xBE, 0xEF, 0x41, 0x42],
                total_size: 6,
            },
            PreviewContent::ImageMeta {
                width: 1920,
                height: 1080,
                format: "png".to_string(),
                size_bytes: 204_800,
            },
            PreviewContent::DirectorySummary {
                total_bytes: 10_000,
                allocated_bytes: 12_288,
                file_count: 12,
                dir_count: 2,
                top_children: vec![
                    ("videos".to_string(), 7_000, true),
                    ("notes.txt".to_string(), 3_000, false),
                ],
            },
            PreviewContent::ArchiveSummary {
                entries: vec![
                    ArchiveEntry {
                        path: "src/".to_string(),
                        is_dir: true,
                        uncompressed_bytes: 0,
                        compressed_bytes: 0,
                    },
                    ArchiveEntry {
                        path: "src/main.rs".to_string(),
                        is_dir: false,
                        uncompressed_bytes: 1024,
                        compressed_bytes: 512,
                    },
                ],
                total_entries: 12,
                total_uncompressed: 4096,
                format: "ZIP".to_string(),
            },
            PreviewContent::ArchiveSummary {
                entries: Vec::new(),
                total_entries: 0,
                total_uncompressed: 0,
                format: "TAR.GZ".to_string(),
            },
            PreviewContent::BinaryWarning {
                extension: "exe".to_string(),
                size_bytes: 1_048_576,
            },
            PreviewContent::Error("Permission denied".to_string()),
        ];

        let ctx = egui::Context::default();
        let theme = TangoTheme::for_mode(ThemeMode::Dark);
        for preview in &previews {
            let mut state = InspectorState::new();
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_inspector(ui, &theme, Some(&entry), Some(preview), &mut state);
                    assert_eq!(act, InspectorAction::None);
                });
            });
        }
    }

    #[test]
    fn archive_compression_ratio_computes_cleanly() {
        assert_eq!(archive_compression_ratio_pct(0, 0), None);
        let half = archive_compression_ratio_pct(1000, 500).unwrap();
        assert!((half - 50.0).abs() < 0.01);
        let zero_saved = archive_compression_ratio_pct(1024, 1024).unwrap();
        assert!((zero_saved - 0.0).abs() < 0.01);
    }
}
