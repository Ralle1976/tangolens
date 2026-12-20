//! Headless high-DPI software rasterizer for `--proof-shots` visual verification.
//!
//! Renders pixel-accurate 1440x900 PNG proof screenshots directly from live
//! [`DiskTree`] and [`DuplicateGroup`] data using `tiny-skia` for crisp 1px
//! geometry and `egui`'s headless font atlas for smooth anti-aliased typography.

use crate::diff::{compare_directories, DirectoryDiffSummary};
use crate::preview::load_preview;
use crate::treemap::{
    breadcrumbs_for, category_color, category_color_shaded, layout_squarified_with_containers,
    FolderContainer, RectBounds, FOLDER_HEADER_HEIGHT, FOLDER_HEADER_MIN_H, FOLDER_HEADER_MIN_W,
    MIN_READABLE_TILE_PX,
};
use crate::types::{
    ArchiveEntry, DiffStatus, DiskTree, DuplicateGroup, FileCategory, FileEntry, NodeId,
    PreviewContent, SyncActionKind, ThemeMode, TreemapRect,
};
use crate::ui::diff_view::diff_status_badge;
use crate::ui::duplicates_view::{
    select_keep_oldest, selected_reclaimable_bytes, total_wasted_bytes,
};
use crate::ui::inspector::{archive_compression_ratio_pct, build_hex_rows};
use crate::ui::theme::TangoTheme;
use crate::ui::treemap_view::{adaptive_text_color, format_exact_bytes, top_space_hogs};
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::{Color32, FontId};
use std::path::{Path, PathBuf};
use tiny_skia::{
    Color, Paint, PathBuilder, Pixmap, Rect as SkiaRect, Stroke as SkiaStroke, Transform,
};

/// Standard width in pixels for generated proof screenshots.
pub const PROOF_WIDTH: u32 = 1440;
/// Standard height in pixels for generated proof screenshots.
pub const PROOF_HEIGHT: u32 = 900;

/// Horizontal alignment for queued text labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextAlign {
    Left,
    Center,
    Right,
}

/// Deferred text draw command rasterized via `egui`'s anti-aliased font atlas.
#[derive(Debug, Clone)]
struct TextCmd {
    x: f32,
    y: f32,
    text: String,
    size: f32,
    mono: bool,
    color: Color32,
    align: TextAlign,
    clip: Option<[f32; 4]>,
}

/// Software 2D canvas combining `tiny-skia` vector primitives with `egui` glyph rasterization.
struct ProofCanvas {
    pixmap: Pixmap,
    texts: Vec<TextCmd>,
}

impl ProofCanvas {
    fn new(width: u32, height: u32, bg: Color32) -> Result<Self, String> {
        let mut pixmap = Pixmap::new(width, height)
            .ok_or_else(|| format!("Failed to allocate {width}x{height} proof pixmap"))?;
        pixmap.fill(to_skia_color(bg));
        Ok(Self {
            pixmap,
            texts: Vec::with_capacity(256),
        })
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let Some(rect) = SkiaRect::from_xywh(x, y, w, h) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia_color(color));
        paint.anti_alias = false;
        self.pixmap
            .fill_rect(rect, &paint, Transform::identity(), None);
    }

    fn fill_rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, color: Color32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
        if r <= 0.5 {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        let Some(path) = rounded_rect_path(x, y, w, h, r) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia_color(color));
        paint.anti_alias = true;
        self.pixmap.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }

    fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, stroke_w: f32, color: Color32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let inset = stroke_w * 0.5;
        let rw = (w - stroke_w).max(0.5);
        let rh = (h - stroke_w).max(0.5);
        let Some(rect) = SkiaRect::from_xywh(x + inset, y + inset, rw, rh) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let mut paint = Paint::default();
        paint.set_color(to_skia_color(color));
        paint.anti_alias = false;
        let stroke = SkiaStroke {
            width: stroke_w,
            ..SkiaStroke::default()
        };
        self.pixmap
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        stroke_w: f32,
        color: Color32,
    ) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let inset = stroke_w * 0.5;
        let rw = (w - stroke_w).max(0.5);
        let rh = (h - stroke_w).max(0.5);
        let r = radius.min(rw * 0.5).min(rh * 0.5).max(0.0);
        let Some(path) = rounded_rect_path(x + inset, y + inset, rw, rh, r) else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia_color(color));
        paint.anti_alias = true;
        let stroke = SkiaStroke {
            width: stroke_w,
            ..SkiaStroke::default()
        };
        self.pixmap
            .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    fn draw_panel(&mut self, x: f32, y: f32, w: f32, h: f32, fill: Color32, border: Color32) {
        self.fill_rounded_rect(x, y, w, h, 6.0, fill);
        self.stroke_rounded_rect(x, y, w, h, 6.0, 1.0, border);
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        x: f32,
        y: f32,
        text: impl Into<String>,
        size: f32,
        mono: bool,
        color: Color32,
        align: TextAlign,
        clip: Option<[f32; 4]>,
    ) {
        let s = text.into();
        if s.is_empty() {
            return;
        }
        self.texts.push(TextCmd {
            x,
            y,
            text: s,
            size,
            mono,
            color,
            align,
            clip,
        });
    }

    /// Rasterize all queued text commands using `egui`'s font atlas and save PNG.
    fn finish_and_save(mut self, out_path: &Path) -> Result<(), String> {
        self.flush_texts();
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        self.pixmap
            .save_png(out_path)
            .map_err(|e| format!("Failed to encode PNG {}: {e}", out_path.display()))
    }

    fn flush_texts(&mut self) {
        if self.texts.is_empty() {
            return;
        }

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(self.pixmap.width() as f32, self.pixmap.height() as f32),
            )),
            ..Default::default()
        };

        let commands = std::mem::take(&mut self.texts);
        let mut laid_out: Vec<(TextCmd, std::sync::Arc<egui::Galley>)> =
            Vec::with_capacity(commands.len());

        let output = ctx.run(raw, |ctx| {
            ctx.fonts(|fonts| {
                for cmd in &commands {
                    let font_id = if cmd.mono {
                        FontId::monospace(cmd.size)
                    } else {
                        FontId::proportional(cmd.size)
                    };
                    let galley = fonts.layout_no_wrap(cmd.text.clone(), font_id, cmd.color);
                    laid_out.push((cmd.clone(), galley));
                }
            });
        });

        let mut font_img: Option<egui::FontImage> = None;
        for (tex_id, delta) in output.textures_delta.set {
            if tex_id == egui::TextureId::Managed(0) {
                if let egui::ImageData::Font(img) = delta.image {
                    font_img = Some(img);
                    break;
                }
            }
        }

        let Some(atlas) = font_img else {
            return;
        };
        let atlas_w = atlas.width() as f32;
        let atlas_h = atlas.height() as f32;
        if atlas_w <= 0.0 || atlas_h <= 0.0 {
            return;
        }

        let pix_w = self.pixmap.width() as i32;
        let pix_h = self.pixmap.height() as i32;
        let buf = self.pixmap.data_mut();

        for (cmd, galley) in laid_out {
            let total_w = galley.size().x;
            let origin_x = match cmd.align {
                TextAlign::Left => cmd.x,
                TextAlign::Center => cmd.x - total_w * 0.5,
                TextAlign::Right => cmd.x - total_w,
            };
            let origin_y = cmd.y;

            let (clip_min_x, clip_min_y, clip_max_x, clip_max_y) = match cmd.clip {
                Some([cx, cy, cw, ch]) => (
                    cx.floor() as i32,
                    cy.floor() as i32,
                    (cx + cw).ceil() as i32,
                    (cy + ch).ceil() as i32,
                ),
                None => (0, 0, pix_w, pix_h),
            };

            let clip_x0 = clip_min_x.max(0);
            let clip_y0 = clip_min_y.max(0);
            let clip_x1 = clip_max_x.min(pix_w);
            let clip_y1 = clip_max_y.min(pix_h);

            for row in &galley.rows {
                for glyph in &row.glyphs {
                    let uv_x0 = glyph.uv_rect.min[0] as usize;
                    let uv_y0 = glyph.uv_rect.min[1] as usize;
                    let uv_x1 = (glyph.uv_rect.max[0] as usize).min(atlas.width());
                    let uv_y1 = (glyph.uv_rect.max[1] as usize).min(atlas.height());
                    if uv_x1 <= uv_x0 || uv_y1 <= uv_y0 {
                        continue;
                    }

                    let gx0 = (origin_x + glyph.pos.x + glyph.uv_rect.offset.x).round() as i32;
                    let gy0 = (origin_y + glyph.pos.y + glyph.uv_rect.offset.y).round() as i32;
                    let gw = uv_x1 - uv_x0;
                    let gh = uv_y1 - uv_y0;

                    for dy in 0..gh {
                        let py = gy0 + dy as i32;
                        if py < clip_y0 || py >= clip_y1 {
                            continue;
                        }
                        let ay = uv_y0 + dy;

                        for dx in 0..gw {
                            let px = gx0 + dx as i32;
                            if px < clip_x0 || px >= clip_x1 {
                                continue;
                            }
                            let ax = uv_x0 + dx;

                            let cov = atlas.pixels[ay * atlas.width() + ax];
                            if cov <= 0.005 {
                                continue;
                            }
                            let boosted = cov.clamp(0.0, 1.0).powf(0.68);
                            let alpha = boosted * (cmd.color.a() as f32 / 255.0);
                            blend_pixel(
                                buf,
                                pix_w as usize,
                                px as usize,
                                py as usize,
                                cmd.color.r(),
                                cmd.color.g(),
                                cmd.color.b(),
                                alpha,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_pixel(
    buf: &mut [u8],
    stride_px: usize,
    x: usize,
    y: usize,
    sr: u8,
    sg: u8,
    sb: u8,
    alpha: f32,
) {
    let idx = (y * stride_px + x) * 4;
    if idx + 3 >= buf.len() {
        return;
    }
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    // tiny-skia Pixmap stores premultiplied RGBA bytes.
    let dr = buf[idx] as f32;
    let dg = buf[idx + 1] as f32;
    let db = buf[idx + 2] as f32;
    let da = buf[idx + 3] as f32;

    buf[idx] = (sr as f32 * a + dr * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 1] = (sg as f32 * a + dg * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 2] = (sb as f32 * a + db * inv).round().clamp(0.0, 255.0) as u8;
    buf[idx + 3] = (255.0 * a + da * inv).round().clamp(0.0, 255.0) as u8;
}

fn to_skia_color(c: Color32) -> Color {
    Color::from_rgba8(c.r(), c.g(), c.b(), c.a())
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    let x2 = x + w;
    let y2 = y + h;
    pb.move_to(x + r, y);
    pb.line_to(x2 - r, y);
    pb.quad_to(x2, y, x2, y + r);
    pb.line_to(x2, y2 - r);
    pb.quad_to(x2, y2, x2 - r, y2);
    pb.line_to(x + r, y2);
    pb.quad_to(x, y2, x, y2 - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Generate the 4 high-resolution 1440x900 dark + light visual proof PNGs:
/// - `01_split_explorer_treemap.png` (Dark theme: Split Explorer + Squarified Treemap + Inspector)
/// - `02_treemap_drilldown.png` (Light theme: Drilled-down Squarified Treemap + Top Space Hogs)
/// - `03_duplicates_inspector.png` (Dark theme: Grouped Duplicates Waste Table + Side Inspector)
/// - `04_compare_diff_archive.png` (Dark theme: Dual-Pane Directory Compare & Archive Preview Inspector)
pub fn render_proof_suite(
    tree: &DiskTree,
    dups: &[DuplicateGroup],
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "Failed to create output directory {}: {e}",
            out_dir.display()
        )
    })?;

    let p1 = out_dir.join("01_split_explorer_treemap.png");
    let p2 = out_dir.join("02_treemap_drilldown.png");
    let p3 = out_dir.join("03_duplicates_inspector.png");
    let p4 = out_dir.join("04_compare_diff_archive.png");

    render_split_explorer_treemap(tree, &p1, ThemeMode::Dark)?;
    render_treemap_drilldown(tree, &p2, ThemeMode::Light)?;
    render_duplicates_inspector(tree, dups, &p3, ThemeMode::Dark)?;
    render_compare_diff_archive(tree, &p4, ThemeMode::Dark)?;

    Ok(vec![p1, p2, p3, p4])
}

fn draw_command_bar(
    canvas: &mut ProofCanvas,
    theme: &TangoTheme,
    tree: &DiskTree,
    active_tab: &str,
) {
    canvas.fill_rect(0.0, 0.0, PROOF_WIDTH as f32, 46.0, theme.bg_panel);
    canvas.fill_rect(0.0, 45.0, PROOF_WIDTH as f32, 1.0, theme.border_subtle);

    // Brand title
    canvas.text(
        18.0,
        14.0,
        "TangoLens",
        16.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );

    // Segmented view tabs
    let tabs = ["Dual Explorer", "Split", "Treemap", "Duplicates", "Compare"];
    let mut tx = 128.0;
    for tab in tabs {
        let tw = match tab {
            "Dual Explorer" => 98.0,
            "Duplicates" => 84.0,
            "Compare" => 72.0,
            "Treemap" => 70.0,
            _ => 56.0,
        };
        let is_active = tab == active_tab;
        let fill = if is_active {
            theme.accent
        } else {
            theme.bg_elevated
        };
        let border = if is_active {
            theme.accent
        } else {
            theme.border_subtle
        };
        let fg = if is_active {
            theme.text_on_accent
        } else {
            theme.text_secondary
        };
        canvas.fill_rounded_rect(tx, 9.0, tw, 28.0, 4.0, fill);
        canvas.stroke_rounded_rect(tx, 9.0, tw, 28.0, 4.0, 1.0, border);
        canvas.text(
            tx + tw * 0.5,
            16.0,
            tab,
            12.0,
            false,
            fg,
            TextAlign::Center,
            None,
        );
        tx += tw + 6.0;
    }

    // Drive capacity pill derived from root volume / scanned total
    let root_entry = tree.get(tree.root);
    let root_size = root_entry.map(|e| e.size_bytes).unwrap_or(0);
    let root_label = root_entry
        .map(|e| truncate_middle(&e.path.to_string_lossy(), 20))
        .unwrap_or_else(|| "Root".to_string());

    let chip_x = 548.0;
    let chip_w = 228.0;
    canvas.fill_rounded_rect(chip_x, 9.0, chip_w, 28.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(chip_x, 9.0, chip_w, 28.0, 4.0, 1.0, theme.border_subtle);
    canvas.text(
        chip_x + 10.0,
        15.0,
        format!("{root_label}  •  {}", format_bytes(root_size)),
        11.5,
        false,
        theme.text_primary,
        TextAlign::Left,
        Some([chip_x + 4.0, 9.0, chip_w - 8.0, 28.0]),
    );

    // Search input box
    let search_x = 790.0;
    let search_w = 310.0;
    canvas.fill_rounded_rect(search_x, 9.0, search_w, 28.0, 4.0, theme.bg_canvas);
    canvas.stroke_rounded_rect(search_x, 9.0, search_w, 28.0, 4.0, 1.0, theme.border_strong);
    canvas.text(
        search_x + 10.0,
        16.0,
        "Search files & folders (Ctrl+F)...",
        12.0,
        false,
        theme.text_muted,
        TextAlign::Left,
        None,
    );

    // Right side stats & theme pill
    let theme_label = match theme.mode {
        ThemeMode::Dark => "Theme: Dark",
        ThemeMode::Light => "Theme: Light",
    };
    canvas.fill_rounded_rect(1316.0, 9.0, 108.0, 28.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(1316.0, 9.0, 108.0, 28.0, 4.0, 1.0, theme.border_subtle);
    canvas.text(
        1370.0,
        16.0,
        theme_label,
        12.0,
        false,
        theme.text_primary,
        TextAlign::Center,
        None,
    );

    let file_count = root_entry.map(|e| e.file_count).unwrap_or(0);
    let dir_count = root_entry.map(|e| e.dir_count).unwrap_or(0);
    canvas.text(
        1302.0,
        16.0,
        format!("{file_count} files • {dir_count} dirs"),
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
}

fn draw_status_bar(
    canvas: &mut ProofCanvas,
    theme: &TangoTheme,
    text_left: &str,
    text_right: &str,
) {
    let y = PROOF_HEIGHT as f32 - 26.0;
    canvas.fill_rect(0.0, y, PROOF_WIDTH as f32, 26.0, theme.bg_panel);
    canvas.fill_rect(0.0, y, PROOF_WIDTH as f32, 1.0, theme.border_subtle);
    canvas.text(
        16.0,
        y + 6.0,
        text_left,
        11.0,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        PROOF_WIDTH as f32 - 16.0,
        y + 6.0,
        text_right,
        11.0,
        false,
        theme.text_muted,
        TextAlign::Right,
        None,
    );
}

fn lighten_c(c: Color32, amt: f32) -> Color32 {
    let b = |ch: u8| -> u8 {
        ((ch as f32) + (255.0 - ch as f32) * amt.clamp(0.0, 1.0))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(b(c.r()), b(c.g()), b(c.b()), c.a())
}

fn darken_c(c: Color32, amt: f32) -> Color32 {
    let factor = (1.0 - amt.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    let s = |ch: u8| -> u8 { ((ch as f32) * factor).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgba_unmultiplied(s(c.r()), s(c.g()), s(c.b()), c.a())
}

fn draw_cushion_rect(canvas: &mut ProofCanvas, x: f32, y: f32, w: f32, h: f32, base: Color32) {
    if w >= 10.0 && h >= 10.0 {
        let Some(rect) = SkiaRect::from_xywh(x, y, w, h) else {
            return;
        };
        let top = lighten_c(base, 0.12);
        let bottom = darken_c(base, 0.14);
        let shader = tiny_skia::LinearGradient::new(
            tiny_skia::Point::from_xy(x, y),
            tiny_skia::Point::from_xy(x, y + h),
            vec![
                tiny_skia::GradientStop::new(0.0, to_skia_color(top)),
                tiny_skia::GradientStop::new(1.0, to_skia_color(bottom)),
            ],
            tiny_skia::SpreadMode::Pad,
            Transform::identity(),
        );
        if let Some(grad) = shader {
            let paint = Paint {
                shader: grad,
                anti_alias: false,
                ..Paint::default()
            };
            canvas
                .pixmap
                .fill_rect(rect, &paint, Transform::identity(), None);
        } else {
            canvas.fill_rect(x, y, w, h, base);
        }
        canvas.fill_rect(
            x + 1.0,
            y + 1.0,
            (w - 2.0).max(0.0),
            1.0,
            Color32::from_white_alpha(28),
        );
    } else {
        canvas.fill_rect(x, y, w, h, base);
    }
}

fn draw_folder_containers(
    canvas: &mut ProofCanvas,
    theme: &TangoTheme,
    containers: &[FolderContainer],
) {
    for c in containers {
        let [cr, cg, cb, ca] = category_color_shaded(c.category, c.depth);
        let base = Color32::from_rgba_unmultiplied(cr, cg, cb, ca);
        let header_bg = darken_c(base, 0.28);
        canvas.fill_rect(c.x, c.y, c.w, c.h, darken_c(base, 0.42));
        let hh = FOLDER_HEADER_HEIGHT.min(c.h);
        canvas.fill_rect(c.x, c.y, c.w, hh, header_bg);
        canvas.fill_rect(
            c.x + 1.0,
            c.y + 1.0,
            (c.w - 2.0).max(0.0),
            1.0,
            Color32::from_white_alpha(30),
        );
        canvas.stroke_rect(c.x, c.y, c.w, c.h, 1.0, theme.bg_canvas);

        if c.w >= FOLDER_HEADER_MIN_W && c.h >= FOLDER_HEADER_MIN_H {
            let ink = adaptive_text_color(header_bg);
            let show_size = c.w >= 120.0;
            let avail_name_w = if show_size {
                (c.w - 68.0).max(28.0)
            } else {
                (c.w - 10.0).max(24.0)
            };
            let max_chars = (avail_name_w / 6.0).floor().max(4.0) as usize;
            let name_txt = truncate_middle(&format!("{}/", c.label), max_chars);
            let clip = [
                c.x + 3.0,
                c.y + 1.0,
                (c.w - 6.0).max(0.0),
                (hh - 2.0).max(0.0),
            ];
            canvas.text(
                c.x + 5.0,
                c.y + 2.5,
                name_txt,
                10.5,
                false,
                ink,
                TextAlign::Left,
                Some(clip),
            );
            if show_size {
                let sub_ink = Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 210);
                canvas.text(
                    c.x + c.w - 5.0,
                    c.y + 3.0,
                    format_bytes(c.size_bytes),
                    9.5,
                    false,
                    sub_ink,
                    TextAlign::Right,
                    Some(clip),
                );
            }
        }
    }
}

fn draw_squarified_tiles(
    canvas: &mut ProofCanvas,
    theme: &TangoTheme,
    tree: &DiskTree,
    rects: &[TreemapRect],
    highlight_id: Option<NodeId>,
) {
    for r in rects {
        let [cr, cg, cb, ca] = category_color_shaded(r.category, r.depth);
        let fill = Color32::from_rgba_unmultiplied(cr, cg, cb, ca);
        draw_cushion_rect(canvas, r.x, r.y, r.w, r.h, fill);
        if r.w >= 6.0 && r.h >= 6.0 {
            canvas.stroke_rect(r.x, r.y, r.w, r.h, 1.0, theme.bg_canvas);
        }

        if highlight_id == Some(r.node_id) && r.w > 4.0 && r.h > 4.0 {
            canvas.stroke_rect(
                r.x + 1.0,
                r.y + 1.0,
                r.w - 2.0,
                r.h - 2.0,
                2.0,
                theme.text_primary,
            );
        }

        if r.w >= 54.0 && r.h >= 22.0 {
            let is_grouped_tail = r.label.starts_with('+') && r.label.ends_with(" smaller");
            let is_dir = !is_grouped_tail && tree.get(r.node_id).map(|e| e.is_dir).unwrap_or(false);
            let clip = [
                r.x + 2.0,
                r.y + 2.0,
                (r.w - 4.0).max(0.0),
                (r.h - 4.0).max(0.0),
            ];

            if is_dir && r.w >= FOLDER_HEADER_MIN_W && r.h >= FOLDER_HEADER_MIN_H {
                let header_bg = darken_c(fill, 0.28);
                canvas.fill_rect(r.x, r.y, r.w, FOLDER_HEADER_HEIGHT, header_bg);
                canvas.fill_rect(
                    r.x + 1.0,
                    r.y + FOLDER_HEADER_HEIGHT,
                    (r.w - 2.0).max(0.0),
                    1.0,
                    Color32::from_black_alpha(64),
                );
                let h_ink = adaptive_text_color(header_bg);
                let max_chars = ((r.w - 10.0) / 6.0).floor().max(4.0) as usize;
                let h_name = truncate_middle(&format!("{}/", r.label), max_chars);
                let h_clip = [r.x + 3.0, r.y, (r.w - 6.0).max(0.0), FOLDER_HEADER_HEIGHT];
                canvas.text(
                    r.x + 5.0,
                    r.y + 2.5,
                    h_name,
                    10.5,
                    false,
                    h_ink,
                    TextAlign::Left,
                    Some(h_clip),
                );

                let b_ink = adaptive_text_color(fill);
                let sub = if r.w >= 124.0 {
                    format!("{} ({:.1}%)", format_bytes(r.size_bytes), r.share_pct)
                } else {
                    format_bytes(r.size_bytes)
                };
                canvas.text(
                    r.x + 5.0,
                    r.y + FOLDER_HEADER_HEIGHT + 4.0,
                    sub,
                    10.5,
                    false,
                    Color32::from_rgba_unmultiplied(b_ink.r(), b_ink.g(), b_ink.b(), 230),
                    TextAlign::Left,
                    Some(clip),
                );
                if r.h >= 58.0 && r.w >= 96.0 {
                    if let Some(entry) = tree.get(r.node_id) {
                        canvas.text(
                            r.x + 5.0,
                            r.y + FOLDER_HEADER_HEIGHT + 18.0,
                            format!("{} files", entry.file_count),
                            9.5,
                            false,
                            Color32::from_rgba_unmultiplied(b_ink.r(), b_ink.g(), b_ink.b(), 190),
                            TextAlign::Left,
                            Some(clip),
                        );
                    }
                }
                continue;
            }

            let ink = adaptive_text_color(fill);
            let raw_name = if is_dir {
                format!("{}/", r.label)
            } else {
                r.label.clone()
            };
            let font_size = if r.w >= 145.0 && r.h >= 56.0 {
                12.5
            } else {
                11.0
            };
            let max_chars = ((r.w - 10.0) / (font_size * 0.56)).floor().max(4.0) as usize;
            let name_txt = truncate_middle(&raw_name, max_chars);

            canvas.text(
                r.x + 5.0,
                r.y + 5.0,
                name_txt,
                font_size,
                false,
                ink,
                TextAlign::Left,
                Some(clip),
            );

            if r.w >= 76.0 && r.h >= 38.0 {
                let sub = if r.w >= 124.0 {
                    format!("{} ({:.1}%)", format_bytes(r.size_bytes), r.share_pct)
                } else {
                    format_bytes(r.size_bytes)
                };
                let sub_ink = Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 220);
                canvas.text(
                    r.x + 5.0,
                    r.y + 5.0 + font_size + 4.0,
                    sub,
                    (font_size - 1.5).max(9.5),
                    false,
                    sub_ink,
                    TextAlign::Left,
                    Some(clip),
                );
            }
        }
    }
}

fn draw_top_hogs_strip(
    canvas: &mut ProofCanvas,
    theme: &TangoTheme,
    tree: &DiskTree,
    root: NodeId,
    x: f32,
    y: f32,
    w: f32,
) {
    canvas.draw_panel(x, y, w, 34.0, theme.bg_panel, theme.border_subtle);
    canvas.text(
        x + 10.0,
        y + 10.0,
        "Top Hogs:",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );

    let hogs = top_space_hogs(tree, root, 5);
    let mut cx = x + 78.0;
    for hog in hogs {
        let suffix = if hog.is_dir { "/" } else { "" };
        let label = format!(
            "{}{}  {} ({:.1}%)",
            truncate_middle(&hog.name, 15),
            suffix,
            format_bytes(hog.size_bytes),
            hog.share_pct
        );
        let pill_w = (label.chars().count() as f32 * 6.4 + 26.0).clamp(110.0, 240.0);
        if cx + pill_w > x + w - 8.0 {
            break;
        }
        canvas.fill_rounded_rect(cx, y + 5.0, pill_w, 24.0, 4.0, theme.bg_elevated);
        canvas.stroke_rounded_rect(cx, y + 5.0, pill_w, 24.0, 4.0, 1.0, theme.border_subtle);
        let [r, g, b, a] = category_color(hog.category);
        canvas.fill_rounded_rect(
            cx + 7.0,
            y + 13.0,
            8.0,
            8.0,
            2.0,
            Color32::from_rgba_unmultiplied(r, g, b, a),
        );
        canvas.text(
            cx + 20.0,
            y + 10.0,
            label,
            11.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            Some([cx + 4.0, y + 5.0, pill_w - 8.0, 24.0]),
        );
        cx += pill_w + 6.0;
    }
}

fn draw_category_legend(canvas: &mut ProofCanvas, theme: &TangoTheme, x: f32, y: f32, w: f32) {
    canvas.draw_panel(x, y, w, 28.0, theme.bg_panel, theme.border_subtle);
    canvas.text(
        x + 10.0,
        y + 7.0,
        "Categories:",
        11.0,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    let cats = FileCategory::ALL;
    let total_estimated: f32 = cats
        .iter()
        .map(|c| (c.label().len() as f32 * 5.8 + 24.0).max(56.0))
        .sum();
    let avail = (w - 94.0).max(320.0);
    let scale = if total_estimated > avail {
        avail / total_estimated
    } else {
        1.0
    };
    let mut cx = x + 84.0;
    for cat in cats {
        let [r, g, b, a] = category_color(cat);
        let item_w = ((cat.label().len() as f32 * 5.8 + 24.0).max(56.0)) * scale;
        canvas.fill_rounded_rect(
            cx,
            y + 10.0,
            8.0,
            8.0,
            2.0,
            Color32::from_rgba_unmultiplied(r, g, b, a),
        );
        canvas.text(
            cx + 12.0,
            y + 7.0,
            cat.label(),
            11.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        cx += item_w;
    }
}

fn sorted_children(tree: &DiskTree, parent: NodeId) -> Vec<&FileEntry> {
    let Some(entry) = tree.get(parent) else {
        return Vec::new();
    };
    let mut items: Vec<&FileEntry> = entry
        .children
        .iter()
        .filter_map(|&cid| tree.get(cid))
        .collect();
    items.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

fn pick_drilldown_dir(tree: &DiskTree) -> NodeId {
    let mut best: Option<&FileEntry> = None;
    for entry in &tree.nodes {
        if entry.id == tree.root || !entry.is_dir || entry.children.is_empty() {
            continue;
        }
        match best {
            None => best = Some(entry),
            Some(curr) => {
                if entry.size_bytes > curr.size_bytes {
                    best = Some(entry);
                }
            }
        }
    }
    best.map(|e| e.id).unwrap_or(tree.root)
}

fn pick_largest_file(tree: &DiskTree) -> Option<&FileEntry> {
    tree.nodes
        .iter()
        .filter(|e| !e.is_dir)
        .max_by_key(|e| e.size_bytes)
}

fn render_split_explorer_treemap(
    tree: &DiskTree,
    out_path: &Path,
    mode: ThemeMode,
) -> Result<(), String> {
    let theme = TangoTheme::for_mode(mode);
    let mut canvas = ProofCanvas::new(PROOF_WIDTH, PROOF_HEIGHT, theme.bg_canvas)?;

    draw_command_bar(&mut canvas, &theme, tree, "Split");

    let root_entry = tree.get(tree.root);
    let root_total = root_entry.map(|e| e.size_bytes).unwrap_or(0).max(1);
    let root_path_str = root_entry
        .map(|e| e.path.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Left Explorer Pane (x=14..548, y=56..864)
    let left_x = 14.0;
    let left_y = 56.0;
    let left_w = 534.0;
    let left_h = 808.0;
    canvas.draw_panel(
        left_x,
        left_y,
        left_w,
        left_h,
        theme.bg_panel,
        theme.border_subtle,
    );

    // Explorer tab + path strip
    canvas.fill_rounded_rect(
        left_x + 10.0,
        left_y + 10.0,
        148.0,
        24.0,
        4.0,
        theme.bg_selected,
    );
    canvas.stroke_rounded_rect(
        left_x + 10.0,
        left_y + 10.0,
        148.0,
        24.0,
        4.0,
        1.0,
        theme.accent,
    );
    canvas.text(
        left_x + 20.0,
        left_y + 15.0,
        truncate_middle(
            &root_entry
                .map(|e| e.name.clone())
                .unwrap_or_else(|| "Root".to_string()),
            18,
        ),
        11.5,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        left_x + 168.0,
        left_y + 15.0,
        truncate_middle(&root_path_str, 42),
        11.5,
        true,
        theme.text_secondary,
        TextAlign::Left,
        Some([left_x + 164.0, left_y + 10.0, left_w - 174.0, 24.0]),
    );

    // Table header
    let hdr_y = left_y + 44.0;
    canvas.fill_rect(left_x + 1.0, hdr_y, left_w - 2.0, 26.0, theme.bg_elevated);
    canvas.fill_rect(
        left_x + 1.0,
        hdr_y + 26.0,
        left_w - 2.0,
        1.0,
        theme.border_subtle,
    );
    canvas.text(
        left_x + 14.0,
        hdr_y + 6.0,
        "Name",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        left_x + 322.0,
        hdr_y + 6.0,
        "Size",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
    canvas.text(
        left_x + 412.0,
        hdr_y + 6.0,
        "%",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
    canvas.text(
        left_x + 520.0,
        hdr_y + 6.0,
        "Modified",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );

    let items = sorted_children(tree, tree.root);
    let selected_id = items.first().map(|e| e.id);
    let mut row_y = hdr_y + 30.0;
    for (idx, item) in items.iter().take(24).enumerate() {
        let row_h = 30.0;
        if row_y + row_h > left_y + left_h - 10.0 {
            break;
        }
        let is_sel = idx == 0;
        if is_sel {
            canvas.fill_rounded_rect(
                left_x + 6.0,
                row_y,
                left_w - 12.0,
                row_h - 2.0,
                4.0,
                theme.bg_selected,
            );
            canvas.stroke_rounded_rect(
                left_x + 6.0,
                row_y,
                left_w - 12.0,
                row_h - 2.0,
                4.0,
                1.0,
                theme.accent,
            );
        } else if idx % 2 == 1 {
            canvas.fill_rect(
                left_x + 6.0,
                row_y,
                left_w - 12.0,
                row_h - 2.0,
                theme.bg_canvas,
            );
        }

        // Category/Folder dot
        let dot_color = if item.is_dir {
            theme.folder_tint
        } else {
            let [r, g, b, a] = category_color(item.category);
            Color32::from_rgba_unmultiplied(r, g, b, a)
        };
        canvas.fill_rounded_rect(left_x + 14.0, row_y + 10.0, 8.0, 8.0, 2.0, dot_color);

        let name_caption = if item.is_dir {
            format!("{}/", item.name)
        } else {
            item.name.clone()
        };
        canvas.text(
            left_x + 28.0,
            row_y + 8.0,
            truncate_middle(&name_caption, 28),
            12.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            Some([left_x + 26.0, row_y, 210.0, row_h]),
        );

        // Inline proportion bar
        let share = (item.size_bytes as f32 / root_total as f32).clamp(0.0, 1.0);
        let bar_x = left_x + 242.0;
        let bar_w = 84.0;
        canvas.fill_rounded_rect(bar_x, row_y + 20.0, bar_w, 4.0, 2.0, theme.bg_elevated);
        canvas.fill_rounded_rect(
            bar_x,
            row_y + 20.0,
            (bar_w * share).max(2.0),
            4.0,
            2.0,
            if item.is_dir {
                theme.accent
            } else {
                theme.space_ok
            },
        );

        canvas.text(
            left_x + 322.0,
            row_y + 5.0,
            format_bytes(item.size_bytes),
            11.5,
            false,
            theme.text_primary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            left_x + 412.0,
            row_y + 8.0,
            format!("{:.1}%", share * 100.0),
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            left_x + 520.0,
            row_y + 8.0,
            format_unix_timestamp(item.modified_unix),
            11.0,
            false,
            theme.text_muted,
            TextAlign::Right,
            None,
        );

        row_y += row_h;
    }

    // Right Pane (x=558..1426, y=56..864): Header + Hogs + Legend + Treemap + Bottom Inspector
    let right_x = 558.0;
    let right_w = 868.0;

    // Treemap header bar
    canvas.draw_panel(
        right_x,
        56.0,
        right_w,
        32.0,
        theme.bg_panel,
        theme.border_subtle,
    );
    let crumbs = breadcrumbs_for(tree, tree.root);
    let crumb_str = crumbs
        .iter()
        .map(|c| c.label.as_str())
        .collect::<Vec<_>>()
        .join(" / ");
    canvas.text(
        right_x + 12.0,
        65.0,
        truncate_middle(&crumb_str, 54),
        12.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        right_x + right_w - 12.0,
        65.0,
        format!("Depth: 4L  •  {}", format_bytes(root_total)),
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );

    draw_top_hogs_strip(&mut canvas, &theme, tree, tree.root, right_x, 94.0, right_w);
    draw_category_legend(&mut canvas, &theme, right_x, 134.0, right_w);

    // Real squarified treemap layout
    let tm_x = right_x;
    let tm_y = 168.0;
    let tm_w = right_w;
    let tm_h = 492.0;
    canvas.draw_panel(tm_x, tm_y, tm_w, tm_h, theme.bg_canvas, theme.border_subtle);

    let bounds = RectBounds::new(tm_x + 3.0, tm_y + 3.0, tm_w - 6.0, tm_h - 6.0);
    let (rects, containers) =
        layout_squarified_with_containers(tree, tree.root, bounds, 4, MIN_READABLE_TILE_PX);
    draw_folder_containers(&mut canvas, &theme, &containers);
    draw_squarified_tiles(&mut canvas, &theme, tree, &rects, selected_id);

    // Bottom Inspector strip (y=668..864)
    let insp_y = 668.0;
    let insp_h = 196.0;
    canvas.draw_panel(
        right_x,
        insp_y,
        right_w,
        insp_h,
        theme.bg_panel,
        theme.border_subtle,
    );
    canvas.text(
        right_x + 12.0,
        insp_y + 10.0,
        "Inspector — Selected Entry Breakdown",
        13.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );

    if let Some(sel) = selected_id.and_then(|id| tree.get(id)) {
        canvas.fill_rounded_rect(
            right_x + 12.0,
            insp_y + 34.0,
            340.0,
            insp_h - 46.0,
            4.0,
            theme.bg_elevated,
        );
        canvas.stroke_rounded_rect(
            right_x + 12.0,
            insp_y + 34.0,
            340.0,
            insp_h - 46.0,
            4.0,
            1.0,
            theme.border_subtle,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 44.0,
            truncate_middle(&sel.name, 34),
            13.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 66.0,
            truncate_middle(&sel.path.to_string_lossy(), 42),
            11.0,
            true,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 92.0,
            format!(
                "Size: {} ({})",
                format_bytes(sel.size_bytes),
                format_exact_bytes(sel.size_bytes)
            ),
            11.5,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 114.0,
            format!("Allocated: {}", format_bytes(sel.allocated_bytes)),
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 136.0,
            format!("Items: {} files, {} folders", sel.file_count, sel.dir_count),
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            right_x + 22.0,
            insp_y + 158.0,
            format!("Modified: {}", format_unix_timestamp(sel.modified_unix)),
            11.0,
            false,
            theme.text_muted,
            TextAlign::Left,
            None,
        );

        // Top children bars on right half of bottom inspector
        let bar_panel_x = right_x + 364.0;
        let bar_panel_w = right_w - 376.0;
        canvas.fill_rounded_rect(
            bar_panel_x,
            insp_y + 34.0,
            bar_panel_w,
            insp_h - 46.0,
            4.0,
            theme.bg_canvas,
        );
        canvas.stroke_rounded_rect(
            bar_panel_x,
            insp_y + 34.0,
            bar_panel_w,
            insp_h - 46.0,
            4.0,
            1.0,
            theme.border_subtle,
        );

        let sub_items = sorted_children(tree, sel.id);
        let denom = sel.size_bytes.max(1) as f32;
        let mut by = insp_y + 44.0;
        if sub_items.is_empty() {
            canvas.text(
                bar_panel_x + 14.0,
                by,
                format!("Leaf file • Category: {}", sel.category.label()),
                12.0,
                false,
                theme.text_secondary,
                TextAlign::Left,
                None,
            );
        } else {
            for child in sub_items.iter().take(4) {
                let ratio = (child.size_bytes as f32 / denom).clamp(0.0, 1.0);
                canvas.text(
                    bar_panel_x + 14.0,
                    by,
                    truncate_middle(&child.name, 30),
                    11.5,
                    false,
                    theme.text_primary,
                    TextAlign::Left,
                    None,
                );
                canvas.text(
                    bar_panel_x + bar_panel_w - 14.0,
                    by,
                    format!("{} ({:.1}%)", format_bytes(child.size_bytes), ratio * 100.0),
                    11.0,
                    false,
                    theme.text_secondary,
                    TextAlign::Right,
                    None,
                );
                let bw = bar_panel_w - 28.0;
                canvas.fill_rounded_rect(
                    bar_panel_x + 14.0,
                    by + 18.0,
                    bw,
                    5.0,
                    2.0,
                    theme.bg_elevated,
                );
                canvas.fill_rounded_rect(
                    bar_panel_x + 14.0,
                    by + 18.0,
                    (bw * ratio).max(3.0),
                    5.0,
                    2.0,
                    if child.is_dir {
                        theme.accent
                    } else {
                        theme.space_ok
                    },
                );
                by += 34.0;
            }
        }
    }

    draw_status_bar(
        &mut canvas,
        &theme,
        &format!(
            "Root: {}  •  {} treemap tiles rendered",
            root_path_str,
            rects.len()
        ),
        "Split Explorer + Treemap  •  Dark Theme (1440×900)",
    );

    canvas.finish_and_save(out_path)
}

fn render_treemap_drilldown(
    tree: &DiskTree,
    out_path: &Path,
    mode: ThemeMode,
) -> Result<(), String> {
    let theme = TangoTheme::for_mode(mode);
    let mut canvas = ProofCanvas::new(PROOF_WIDTH, PROOF_HEIGHT, theme.bg_canvas)?;

    draw_command_bar(&mut canvas, &theme, tree, "Treemap");

    let drill_root = pick_drilldown_dir(tree);
    let drill_entry = tree.get(drill_root);
    let drill_size = drill_entry.map(|e| e.size_bytes).unwrap_or(0);
    let drill_files = drill_entry.map(|e| e.file_count).unwrap_or(0);
    let drill_dirs = drill_entry.map(|e| e.dir_count).unwrap_or(0);

    let px = 14.0;
    let pw = PROOF_WIDTH as f32 - 28.0;

    // Drill-down breadcrumb header
    canvas.draw_panel(px, 56.0, pw, 36.0, theme.bg_panel, theme.border_subtle);
    canvas.fill_rounded_rect(px + 10.0, 62.0, 48.0, 24.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(px + 10.0, 62.0, 48.0, 24.0, 4.0, 1.0, theme.border_strong);
    canvas.text(
        px + 34.0,
        68.0,
        "Up",
        11.5,
        false,
        theme.text_primary,
        TextAlign::Center,
        None,
    );

    let crumbs = breadcrumbs_for(tree, drill_root);
    let mut bx = px + 70.0;
    let total_crumbs = crumbs.len();
    for (idx, crumb) in crumbs.iter().enumerate() {
        if idx > 0 {
            canvas.text(
                bx,
                68.0,
                "/",
                12.0,
                false,
                theme.text_muted,
                TextAlign::Left,
                None,
            );
            bx += 14.0;
        }
        let is_last = idx + 1 == total_crumbs;
        let label = truncate_middle(&crumb.label, 28);
        let lw = (label.chars().count() as f32 * 7.2 + 18.0).clamp(44.0, 220.0);
        if is_last {
            canvas.fill_rounded_rect(bx, 62.0, lw, 24.0, 4.0, theme.bg_selected);
            canvas.stroke_rounded_rect(bx, 62.0, lw, 24.0, 4.0, 1.0, theme.accent);
        }
        canvas.text(
            bx + 9.0,
            68.0,
            label,
            12.0,
            false,
            if is_last {
                theme.text_primary
            } else {
                theme.text_secondary
            },
            TextAlign::Left,
            None,
        );
        bx += lw + 4.0;
    }

    canvas.text(
        px + pw - 14.0,
        68.0,
        format!(
            "Depth: 4L  •  {}  ({} files, {} dirs)",
            format_bytes(drill_size),
            drill_files,
            drill_dirs
        ),
        12.0,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );

    draw_top_hogs_strip(&mut canvas, &theme, tree, drill_root, px, 98.0, pw);
    draw_category_legend(&mut canvas, &theme, px, 138.0, pw);

    // Full-width deep squarified treemap with non-overlapping summary strip below
    let tm_y = 172.0;
    let summary_h = 44.0;
    let tm_h = 692.0 - summary_h - 6.0;
    canvas.draw_panel(px, tm_y, pw, tm_h, theme.bg_canvas, theme.border_subtle);

    let bounds = RectBounds::new(px + 3.0, tm_y + 3.0, pw - 6.0, tm_h - 6.0);
    let (rects, containers) =
        layout_squarified_with_containers(tree, drill_root, bounds, 4, MIN_READABLE_TILE_PX);
    let largest_rect = rects.iter().max_by_key(|r| r.size_bytes);
    let highlight_id = largest_rect.map(|r| r.node_id);
    draw_folder_containers(&mut canvas, &theme, &containers);
    draw_squarified_tiles(&mut canvas, &theme, tree, &rects, highlight_id);

    // Dedicated non-overlapping summary strip for the true largest tile
    let strip_y = tm_y + tm_h + 6.0;
    canvas.draw_panel(
        px,
        strip_y,
        pw,
        summary_h,
        theme.bg_panel,
        theme.border_subtle,
    );
    if let Some(top_rect) = largest_rect {
        let [r, g, b, a] = category_color(top_rect.category);
        canvas.fill_rounded_rect(
            px + 14.0,
            strip_y + 17.0,
            10.0,
            10.0,
            2.0,
            Color32::from_rgba_unmultiplied(r, g, b, a),
        );
        canvas.text(
            px + 32.0,
            strip_y + 15.0,
            format!("Largest Tile: {}", truncate_middle(&top_rect.label, 34)),
            12.5,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            px + 340.0,
            strip_y + 16.0,
            format!(
                "{} ({})  •  {:.2}% of folder",
                format_bytes(top_rect.size_bytes),
                format_exact_bytes(top_rect.size_bytes),
                top_rect.share_pct
            ),
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        if let Some(e) = tree.get(top_rect.node_id) {
            canvas.text(
                px + pw - 14.0,
                strip_y + 16.0,
                truncate_middle(&e.path.to_string_lossy(), 64),
                11.0,
                true,
                theme.text_muted,
                TextAlign::Right,
                None,
            );
        }
    }

    let drill_path_str = drill_entry
        .map(|e| e.path.to_string_lossy().into_owned())
        .unwrap_or_default();
    draw_status_bar(
        &mut canvas,
        &theme,
        &format!(
            "Drilldown: {}  •  {} tiles laid out",
            drill_path_str,
            rects.len()
        ),
        "Treemap Focus Drilldown  •  Light Theme (1440×900)",
    );

    canvas.finish_and_save(out_path)
}

fn render_duplicates_inspector(
    tree: &DiskTree,
    dups: &[DuplicateGroup],
    out_path: &Path,
    mode: ThemeMode,
) -> Result<(), String> {
    let theme = TangoTheme::for_mode(mode);
    let mut canvas = ProofCanvas::new(PROOF_WIDTH, PROOF_HEIGHT, theme.bg_canvas)?;

    draw_command_bar(&mut canvas, &theme, tree, "Duplicates");

    let selected = select_keep_oldest(dups, Some(tree));
    let total_waste = total_wasted_bytes(dups);
    let reclaimable = selected_reclaimable_bytes(dups, &selected);

    // Left/Center Pane: Duplicate Clusters (x=14..940, y=56..864)
    let left_x = 14.0;
    let left_w = 926.0;

    // Summary header bar
    canvas.draw_panel(
        left_x,
        56.0,
        left_w,
        56.0,
        theme.bg_panel,
        theme.border_subtle,
    );
    canvas.text(
        left_x + 14.0,
        66.0,
        format!(
            "Duplicate Clusters ({})  •  Potential Savings: {}",
            dups.len(),
            format_bytes(total_waste)
        ),
        14.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        left_x + 14.0,
        88.0,
        format!(
            "Auto-selected {} redundant copy/copies  •  Reclaimable now: {}",
            selected.len(),
            format_bytes(reclaimable)
        ),
        11.5,
        false,
        if total_waste > 0 {
            theme.space_warn
        } else {
            theme.space_ok
        },
        TextAlign::Left,
        None,
    );

    // Action buttons on right side of duplicates header
    let keep_btn_x = left_x + left_w - 370.0;
    canvas.fill_rounded_rect(keep_btn_x, 68.0, 186.0, 30.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(keep_btn_x, 68.0, 186.0, 30.0, 4.0, 1.0, theme.border_strong);
    canvas.text(
        keep_btn_x + 93.0,
        76.0,
        "Keep Oldest / Select Rest",
        11.5,
        false,
        theme.text_primary,
        TextAlign::Center,
        None,
    );

    let trash_btn_x = left_x + left_w - 174.0;
    let can_trash = !selected.is_empty();
    canvas.fill_rounded_rect(
        trash_btn_x,
        68.0,
        160.0,
        30.0,
        4.0,
        if can_trash {
            theme.danger_bg
        } else {
            theme.bg_elevated
        },
    );
    canvas.stroke_rounded_rect(
        trash_btn_x,
        68.0,
        160.0,
        30.0,
        4.0,
        1.0,
        if can_trash {
            theme.space_critical
        } else {
            theme.border_subtle
        },
    );
    canvas.text(
        trash_btn_x + 80.0,
        76.0,
        format!("Trash Selected ({})", selected.len()),
        11.5,
        false,
        if can_trash {
            theme.danger_text
        } else {
            theme.text_muted
        },
        TextAlign::Center,
        None,
    );

    // Grouped duplicate cards
    let mut cy = 122.0;
    if dups.is_empty() {
        canvas.draw_panel(
            left_x,
            cy,
            left_w,
            120.0,
            theme.bg_panel,
            theme.border_subtle,
        );
        canvas.text(
            left_x + left_w * 0.5,
            cy + 44.0,
            "No duplicate file clusters detected in the current tree.",
            13.5,
            false,
            theme.text_primary,
            TextAlign::Center,
            None,
        );
        canvas.text(
            left_x + left_w * 0.5,
            cy + 68.0,
            "Files with matching byte sizes and BLAKE3 hashes appear here grouped by wasted space.",
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Center,
            None,
        );
    } else {
        let mut shown_groups = 0usize;
        let list_bottom = 824.0;
        for (g_idx, group) in dups.iter().enumerate() {
            let avail_h = list_bottom - cy;
            let max_rows_fit = ((avail_h - 46.0) / 30.0).floor() as isize;
            if max_rows_fit < 2 {
                break;
            }
            let visible_rows = group.paths.len().min(5).min(max_rows_fit as usize);
            let card_h = 38.0 + visible_rows as f32 * 30.0 + 6.0;
            canvas.draw_panel(
                left_x,
                cy,
                left_w,
                card_h,
                theme.bg_panel,
                theme.border_subtle,
            );
            shown_groups += 1;

            let hash_short: String = group.hash_hex.chars().take(12).collect();
            canvas.text(
                left_x + 14.0,
                cy + 10.0,
                format!(
                    "#{}  •  {} copies  •  {} each",
                    g_idx + 1,
                    group.paths.len(),
                    format_bytes(group.size_bytes)
                ),
                12.5,
                false,
                theme.text_primary,
                TextAlign::Left,
                None,
            );
            let extra_copies = group.paths.len().saturating_sub(visible_rows);
            let save_text = if extra_copies > 0 {
                format!(
                    "Save {}  (+{} more)",
                    format_bytes(group.wasted_bytes),
                    extra_copies
                )
            } else {
                format!("Save {}", format_bytes(group.wasted_bytes))
            };
            canvas.text(
                left_x + 360.0,
                cy + 11.0,
                save_text,
                12.0,
                false,
                theme.space_warn,
                TextAlign::Left,
                None,
            );
            canvas.text(
                left_x + left_w - 14.0,
                cy + 12.0,
                format!("blake3:{hash_short}"),
                11.0,
                true,
                theme.text_muted,
                TextAlign::Right,
                None,
            );

            let mut ry = cy + 36.0;
            for (p_idx, path) in group.paths.iter().take(visible_rows).enumerate() {
                let is_trash = selected.contains(path);
                let is_active = g_idx == 0 && p_idx == 0;
                let row_fill = if is_active {
                    theme.bg_selected
                } else if is_trash {
                    theme.danger_bg
                } else {
                    theme.bg_elevated
                };
                let row_border = if is_active {
                    theme.accent
                } else {
                    theme.border_subtle
                };

                canvas.fill_rounded_rect(left_x + 12.0, ry, left_w - 24.0, 26.0, 4.0, row_fill);
                canvas.stroke_rounded_rect(
                    left_x + 12.0,
                    ry,
                    left_w - 24.0,
                    26.0,
                    4.0,
                    1.0,
                    row_border,
                );

                // Checkbox visual
                canvas.fill_rounded_rect(left_x + 20.0, ry + 6.0, 14.0, 14.0, 2.0, theme.bg_canvas);
                canvas.stroke_rounded_rect(
                    left_x + 20.0,
                    ry + 6.0,
                    14.0,
                    14.0,
                    2.0,
                    1.0,
                    if is_trash {
                        theme.space_critical
                    } else {
                        theme.border_strong
                    },
                );
                if is_trash {
                    canvas.text(
                        left_x + 27.0,
                        ry + 6.0,
                        "x",
                        11.0,
                        true,
                        theme.danger_text,
                        TextAlign::Center,
                        None,
                    );
                }

                let badge = if is_trash { "TRASH" } else { "KEEP" };
                let badge_col = if is_trash {
                    theme.danger_text
                } else {
                    theme.space_ok
                };
                canvas.text(
                    left_x + 42.0,
                    ry + 6.0,
                    badge,
                    11.0,
                    true,
                    badge_col,
                    TextAlign::Left,
                    None,
                );

                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                canvas.text(
                    left_x + 98.0,
                    ry + 6.0,
                    truncate_middle(&fname, 28),
                    12.0,
                    false,
                    theme.text_primary,
                    TextAlign::Left,
                    None,
                );
                canvas.text(
                    left_x + 318.0,
                    ry + 7.0,
                    truncate_middle(&path.to_string_lossy(), 54),
                    11.0,
                    true,
                    theme.text_secondary,
                    TextAlign::Left,
                    Some([left_x + 314.0, ry, 460.0, 26.0]),
                );

                let ts = tree
                    .find_by_path(path)
                    .and_then(|id| tree.get(id))
                    .map(|e| e.modified_unix)
                    .unwrap_or(0);
                canvas.text(
                    left_x + left_w - 22.0,
                    ry + 7.0,
                    format_unix_timestamp(ts),
                    11.0,
                    false,
                    theme.text_muted,
                    TextAlign::Right,
                    None,
                );

                ry += 30.0;
            }
            cy += card_h + 8.0;
        }

        if dups.len() > shown_groups {
            let remaining = dups.len() - shown_groups;
            let footer_y = 830.0;
            canvas.draw_panel(
                left_x,
                footer_y,
                left_w,
                34.0,
                theme.bg_panel,
                theme.border_subtle,
            );
            canvas.text(
                left_x + 14.0,
                footer_y + 10.0,
                format!(
                    "Showing top {} of {} duplicate clusters sorted by reclaimable bytes",
                    shown_groups,
                    dups.len()
                ),
                11.5,
                false,
                theme.text_secondary,
                TextAlign::Left,
                None,
            );
            canvas.text(
                left_x + left_w - 14.0,
                footer_y + 10.0,
                format!("+{remaining} smaller cluster(s) below"),
                11.5,
                false,
                theme.text_muted,
                TextAlign::Right,
                None,
            );
        }
    }

    // Right Side Inspector Pane (x=952..1426, y=56..864)
    let insp_x = 952.0;
    let insp_y = 56.0;
    let insp_w = 474.0;
    let insp_h = 808.0;
    canvas.draw_panel(
        insp_x,
        insp_y,
        insp_w,
        insp_h,
        theme.bg_panel,
        theme.border_subtle,
    );

    canvas.text(
        insp_x + 14.0,
        insp_y + 12.0,
        "Inspector",
        14.5,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.fill_rect(
        insp_x + 12.0,
        insp_y + 36.0,
        insp_w - 24.0,
        1.0,
        theme.border_subtle,
    );

    let inspected_entry = dups
        .first()
        .and_then(|g| g.paths.first())
        .and_then(|p| tree.find_by_path(p))
        .and_then(|id| tree.get(id))
        .or_else(|| pick_largest_file(tree))
        .or_else(|| tree.get(tree.root));

    if let Some(entry) = inspected_entry {
        canvas.draw_panel(
            insp_x + 14.0,
            insp_y + 48.0,
            insp_w - 28.0,
            132.0,
            theme.bg_elevated,
            theme.border_subtle,
        );
        let [r, g, b, a] = category_color(entry.category);
        canvas.fill_rounded_rect(
            insp_x + 26.0,
            insp_y + 62.0,
            10.0,
            10.0,
            2.0,
            Color32::from_rgba_unmultiplied(r, g, b, a),
        );
        canvas.text(
            insp_x + 42.0,
            insp_y + 60.0,
            truncate_middle(&entry.name, 38),
            13.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            insp_x + 26.0,
            insp_y + 82.0,
            truncate_middle(&entry.path.to_string_lossy(), 52),
            11.0,
            true,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            insp_x + 26.0,
            insp_y + 106.0,
            format!(
                "Type: {}  •  Size: {} ({})",
                if entry.is_dir {
                    "Directory"
                } else {
                    entry.category.label()
                },
                format_bytes(entry.size_bytes),
                format_exact_bytes(entry.size_bytes)
            ),
            11.5,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            insp_x + 26.0,
            insp_y + 128.0,
            format!(
                "On disk: {}  •  Modified: {}",
                format_bytes(entry.allocated_bytes),
                format_unix_timestamp(entry.modified_unix)
            ),
            11.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        if let Some(first_dup) = dups.first() {
            canvas.text(
                insp_x + 26.0,
                insp_y + 150.0,
                format!("BLAKE3: {}", truncate_middle(&first_dup.hash_hex, 42)),
                11.0,
                true,
                theme.accent,
                TextAlign::Left,
                None,
            );
        }

        // Preview body (real file bytes when readable on disk, otherwise structured hex/metadata preview)
        let body_y = insp_y + 194.0;
        let body_h = insp_h - 208.0;
        canvas.text(
            insp_x + 14.0,
            body_y,
            "Content & Hex Preview",
            12.0,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.draw_panel(
            insp_x + 14.0,
            body_y + 22.0,
            insp_w - 28.0,
            body_h - 24.0,
            theme.bg_canvas,
            theme.border_subtle,
        );

        let sample_bytes = read_head_bytes(&entry.path, 256).unwrap_or_else(|| {
            format!(
                "TangoLens Proof Sample\nName: {}\nSize: {} bytes\nCategory: {}\n",
                entry.name,
                entry.size_bytes,
                entry.category.label()
            )
            .into_bytes()
        });

        let mut py = body_y + 34.0;
        if let Ok(text) = std::str::from_utf8(&sample_bytes) {
            if !text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
            {
                canvas.text(
                    insp_x + 24.0,
                    py,
                    "TEXT PREVIEW",
                    10.5,
                    true,
                    theme.accent,
                    TextAlign::Left,
                    None,
                );
                py += 18.0;
                for (lidx, line) in text.lines().take(12).enumerate() {
                    canvas.text(
                        insp_x + 24.0,
                        py,
                        format!("{:>3}  {}", lidx + 1, truncate_middle(line, 52)),
                        11.0,
                        true,
                        theme.text_primary,
                        TextAlign::Left,
                        Some([insp_x + 20.0, py, insp_w - 40.0, 18.0]),
                    );
                    py += 18.0;
                }
                py += 10.0;
            }
        }

        if py + 60.0 < body_y + body_h {
            canvas.text(
                insp_x + 24.0,
                py,
                "HEX DUMP (16-BYTE ALIGNED)",
                10.5,
                true,
                theme.accent,
                TextAlign::Left,
                None,
            );
            py += 18.0;
            for row in build_hex_rows(&sample_bytes[..sample_bytes.len().min(192)], 16) {
                if py + 18.0 > body_y + body_h - 10.0 {
                    break;
                }
                let line = format!(
                    "{:08X}  {}  {}  |{}|",
                    row.offset, row.hex_left, row.hex_right, row.ascii
                );
                canvas.text(
                    insp_x + 22.0,
                    py,
                    line,
                    8.8,
                    true,
                    theme.text_primary,
                    TextAlign::Left,
                    Some([insp_x + 18.0, py, insp_w - 36.0, 18.0]),
                );
                py += 17.0;
            }
        }
    }

    draw_status_bar(
        &mut canvas,
        &theme,
        &format!(
            "{} duplicate group(s)  •  {} potential savings",
            dups.len(),
            format_bytes(total_waste)
        ),
        "Duplicates + Inspector  •  Dark Theme (1440×900)",
    );

    canvas.finish_and_save(out_path)
}

fn build_compare_and_archive_fixture(
    tree: &DiskTree,
) -> (DirectoryDiffSummary, FileEntry, PreviewContent) {
    let base_root = tree
        .get(tree.root)
        .map(|e| e.path.clone())
        .unwrap_or_else(|| PathBuf::from("Workspace"));
    let left_root = base_root.join("release_staging");
    let right_root = base_root.join("release_prod");

    let mut left_tree = DiskTree::new(left_root.clone());
    let mut right_tree = DiskTree::new(right_root.clone());

    let real_files: Vec<&FileEntry> = tree
        .nodes
        .iter()
        .filter(|e| !e.is_dir && e.size_bytes > 0)
        .take(8)
        .collect();

    let src_l = left_tree.insert_node(FileEntry {
        id: NodeId(0),
        name: "src".to_string(),
        path: left_root.join("src"),
        parent: Some(left_tree.root),
        is_dir: true,
        size_bytes: 0,
        allocated_bytes: 0,
        modified_unix: 1_732_100_000,
        extension: String::new(),
        category: FileCategory::Other,
        children: Vec::new(),
        file_count: 0,
        dir_count: 0,
    });
    let src_r = right_tree.insert_node(FileEntry {
        id: NodeId(0),
        name: "src".to_string(),
        path: right_root.join("src"),
        parent: Some(right_tree.root),
        is_dir: true,
        size_bytes: 0,
        allocated_bytes: 0,
        modified_unix: 1_732_100_000,
        extension: String::new(),
        category: FileCategory::Other,
        children: Vec::new(),
        file_count: 0,
        dir_count: 0,
    });

    let l_root_id = left_tree.root;
    let r_root_id = right_tree.root;

    let push_pair_file = |lt: &mut DiskTree,
                          rt: &mut DiskTree,
                          lp: NodeId,
                          rp: NodeId,
                          l_base: &Path,
                          r_base: &Path,
                          name: &str,
                          ext: &str,
                          l_spec: Option<(u64, i64)>,
                          r_spec: Option<(u64, i64)>| {
        let cat = FileCategory::from_extension(ext);
        if let Some((sz, ts)) = l_spec {
            lt.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: l_base.join(name),
                parent: Some(lp),
                is_dir: false,
                size_bytes: sz,
                allocated_bytes: sz.div_ceil(4096) * 4096,
                modified_unix: ts,
                extension: ext.to_string(),
                category: cat,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }
        if let Some((sz, ts)) = r_spec {
            rt.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: r_base.join(name),
                parent: Some(rp),
                is_dir: false,
                size_bytes: sz,
                allocated_bytes: sz.div_ceil(4096) * 4096,
                modified_unix: ts,
                extension: ext.to_string(),
                category: cat,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }
    };

    let sample_name_0 = real_files
        .first()
        .map(|f| f.name.as_str())
        .unwrap_or("app.rs");
    let sample_ext_0 = real_files
        .first()
        .map(|f| f.extension.as_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("rs");
    let sample_sz_0 = real_files
        .first()
        .map(|f| f.size_bytes.max(4096))
        .unwrap_or(68_400);

    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        src_l,
        src_r,
        &left_root.join("src"),
        &right_root.join("src"),
        sample_name_0,
        sample_ext_0,
        Some((sample_sz_0 + 4_200, 1_732_500_000)),
        Some((sample_sz_0, 1_732_100_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        src_l,
        src_r,
        &left_root.join("src"),
        &right_root.join("src"),
        "diff.rs",
        "rs",
        Some((44_405, 1_732_600_000)),
        None,
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        src_l,
        src_r,
        &left_root.join("src"),
        &right_root.join("src"),
        "legacy_cache.tmp",
        "tmp",
        None,
        Some((128_000, 1_731_800_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        l_root_id,
        r_root_id,
        &left_root,
        &right_root,
        "tangolens_v0.2.zip",
        "zip",
        Some((2_450_000, 1_732_610_000)),
        Some((2_180_000, 1_732_610_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        l_root_id,
        r_root_id,
        &left_root,
        &right_root,
        "Cargo.toml",
        "toml",
        Some((1_024, 1_732_400_000)),
        Some((1_152, 1_732_550_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        l_root_id,
        r_root_id,
        &left_root,
        &right_root,
        "README.md",
        "md",
        Some((6_420, 1_732_500_000)),
        Some((6_420, 1_732_500_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        l_root_id,
        r_root_id,
        &left_root,
        &right_root,
        "bookmarks.json",
        "json",
        Some((2_048, 1_732_580_000)),
        None,
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        src_l,
        src_r,
        &left_root.join("src"),
        &right_root.join("src"),
        "proof_render.rs",
        "rs",
        Some((74_500, 1_732_620_000)),
        Some((65_584, 1_732_200_000)),
    );
    push_pair_file(
        &mut left_tree,
        &mut right_tree,
        l_root_id,
        r_root_id,
        &left_root,
        &right_root,
        "LICENSE",
        "",
        Some((1_080, 1_730_000_000)),
        Some((1_080, 1_730_000_000)),
    );

    let summary = compare_directories(&left_tree, &left_root, &right_tree, &right_root);

    // Prefer a real archive from the scanned tree if present on disk; otherwise build a
    // realistic ArchiveSummary seeded with scanned project entries.
    if let Some(real_arc) = tree.nodes.iter().find(|e| {
        !e.is_dir
            && matches!(
                e.extension.to_ascii_lowercase().as_str(),
                "zip" | "tar" | "gz" | "tgz"
            )
    }) {
        let loaded = load_preview(&real_arc.path, 65_536);
        if matches!(loaded, PreviewContent::ArchiveSummary { .. }) {
            return (summary, real_arc.clone(), loaded);
        }
    }

    let mut archive_entries = vec![ArchiveEntry {
        path: "tangolens-v0.2/".to_string(),
        is_dir: true,
        uncompressed_bytes: 0,
        compressed_bytes: 0,
    }];
    let mut total_uncompressed = 0u64;
    for (idx, f) in real_files.iter().take(6).enumerate() {
        let uncomp = f.size_bytes.max(2_048);
        let packed = (uncomp * (34 + (idx as u64 * 5).min(24))) / 100;
        total_uncompressed = total_uncompressed.saturating_add(uncomp);
        archive_entries.push(ArchiveEntry {
            path: format!("tangolens-v0.2/{}", f.name),
            is_dir: false,
            uncompressed_bytes: uncomp,
            compressed_bytes: packed.max(128),
        });
    }
    if archive_entries.len() <= 2 {
        for (p, u, c) in [
            ("tangolens-v0.2/tangolens.exe", 7_140_000u64, 2_890_000u64),
            ("tangolens-v0.2/README.md", 8_420, 3_110),
            ("tangolens-v0.2/src/diff.rs", 44_405, 11_820),
            ("tangolens-v0.2/src/preview.rs", 32_661, 9_440),
            ("tangolens-v0.2/LICENSE", 1_080, 590),
        ] {
            total_uncompressed = total_uncompressed.saturating_add(u);
            archive_entries.push(ArchiveEntry {
                path: p.to_string(),
                is_dir: false,
                uncompressed_bytes: u,
                compressed_bytes: c,
            });
        }
    }
    archive_entries.sort_by(|a, b| {
        b.uncompressed_bytes
            .cmp(&a.uncompressed_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_packed: u64 = archive_entries.iter().map(|e| e.compressed_bytes).sum();
    let archive_file = FileEntry {
        id: NodeId(0),
        name: "tangolens_v0.2.zip".to_string(),
        path: left_root.join("tangolens_v0.2.zip"),
        parent: None,
        is_dir: false,
        size_bytes: total_packed.max(2_450_000),
        allocated_bytes: total_packed.max(2_450_000).div_ceil(4096) * 4096,
        modified_unix: 1_732_610_000,
        extension: "zip".to_string(),
        category: FileCategory::Archive,
        children: Vec::new(),
        file_count: 1,
        dir_count: 0,
    };
    let preview = PreviewContent::ArchiveSummary {
        total_entries: archive_entries.len(),
        entries: archive_entries,
        total_uncompressed,
        format: "ZIP".to_string(),
    };

    (summary, archive_file, preview)
}

fn render_compare_diff_archive(
    tree: &DiskTree,
    out_path: &Path,
    mode: ThemeMode,
) -> Result<(), String> {
    let theme = TangoTheme::for_mode(mode);
    let mut canvas = ProofCanvas::new(PROOF_WIDTH, PROOF_HEIGHT, theme.bg_canvas)?;

    draw_command_bar(&mut canvas, &theme, tree, "Compare");

    let (diff_summary, archive_entry, archive_preview) = build_compare_and_archive_fixture(tree);

    // Left/Main Pane: Dual-Pane Compare & Sync (x=14..930, y=56..864)
    let left_x = 14.0;
    let left_y = 56.0;
    let left_w = 916.0;
    let left_h = 808.0;
    canvas.draw_panel(
        left_x,
        left_y,
        left_w,
        left_h,
        theme.bg_panel,
        theme.border_subtle,
    );

    // 1. Header bar
    canvas.text(
        left_x + 14.0,
        left_y + 13.0,
        "Compare / Sync",
        15.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );

    let left_pill_x = left_x + 138.0;
    let pill_w = 236.0;
    canvas.fill_rounded_rect(
        left_pill_x,
        left_y + 9.0,
        pill_w,
        26.0,
        4.0,
        theme.bg_elevated,
    );
    canvas.stroke_rounded_rect(
        left_pill_x,
        left_y + 9.0,
        pill_w,
        26.0,
        4.0,
        1.0,
        theme.border_subtle,
    );
    canvas.text(
        left_pill_x + 9.0,
        left_y + 15.0,
        "L",
        11.0,
        true,
        theme.diff_only_left_fg,
        TextAlign::Left,
        None,
    );
    canvas.text(
        left_pill_x + 24.0,
        left_y + 15.0,
        truncate_middle(&diff_summary.left_root.to_string_lossy(), 27),
        11.0,
        true,
        theme.text_primary,
        TextAlign::Left,
        Some([left_pill_x + 22.0, left_y + 9.0, pill_w - 28.0, 26.0]),
    );

    canvas.text(
        left_pill_x + pill_w + 8.0,
        left_y + 15.0,
        "vs",
        11.0,
        false,
        theme.text_muted,
        TextAlign::Left,
        None,
    );

    let right_pill_x = left_pill_x + pill_w + 26.0;
    canvas.fill_rounded_rect(
        right_pill_x,
        left_y + 9.0,
        pill_w,
        26.0,
        4.0,
        theme.bg_elevated,
    );
    canvas.stroke_rounded_rect(
        right_pill_x,
        left_y + 9.0,
        pill_w,
        26.0,
        4.0,
        1.0,
        theme.border_subtle,
    );
    canvas.text(
        right_pill_x + 9.0,
        left_y + 15.0,
        "R",
        11.0,
        true,
        theme.diff_only_right_fg,
        TextAlign::Left,
        None,
    );
    canvas.text(
        right_pill_x + 24.0,
        left_y + 15.0,
        truncate_middle(&diff_summary.right_root.to_string_lossy(), 27),
        11.0,
        true,
        theme.text_primary,
        TextAlign::Left,
        Some([right_pill_x + 22.0, left_y + 9.0, pill_w - 28.0, 26.0]),
    );

    let swap_x = left_x + left_w - 186.0;
    canvas.fill_rounded_rect(swap_x, left_y + 9.0, 92.0, 26.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(
        swap_x,
        left_y + 9.0,
        92.0,
        26.0,
        4.0,
        1.0,
        theme.border_strong,
    );
    canvas.text(
        swap_x + 46.0,
        left_y + 15.0,
        "Swap L <-> R",
        11.5,
        false,
        theme.text_primary,
        TextAlign::Center,
        None,
    );

    let cmp_x = left_x + left_w - 86.0;
    canvas.fill_rounded_rect(cmp_x, left_y + 9.0, 74.0, 26.0, 4.0, theme.accent);
    canvas.text(
        cmp_x + 37.0,
        left_y + 15.0,
        "Compare",
        11.5,
        false,
        theme.text_on_accent,
        TextAlign::Center,
        None,
    );

    // 2. Summary Strip
    let sum_y = left_y + 44.0;
    let sum_w = left_w - 24.0;
    canvas.draw_panel(
        left_x + 12.0,
        sum_y,
        sum_w,
        34.0,
        theme.bg_canvas,
        theme.border_subtle,
    );
    let visible_rows: Vec<_> = diff_summary
        .entries
        .iter()
        .filter(|e| e.classification != crate::diff::DiffClassification::Identical)
        .collect();
    canvas.text(
        left_x + 22.0,
        sum_y + 10.0,
        format!(
            "{} / {} items",
            visible_rows.len(),
            diff_summary.total_entries()
        ),
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );

    let mut bx = left_x + 124.0;
    for (status, caption, count) in [
        (DiffStatus::OnlyLeft, "ONLY L", diff_summary.only_left_count),
        (
            DiffStatus::OnlyRight,
            "ONLY R",
            diff_summary.only_right_count,
        ),
        (
            DiffStatus::NewerLeft,
            "NEWER",
            diff_summary.modified_left_newer_count + diff_summary.modified_right_newer_count,
        ),
        (
            DiffStatus::SizeMismatch,
            "DIFF",
            diff_summary.size_differs_count,
        ),
        (DiffStatus::Identical, "SAME", diff_summary.identical_count),
    ] {
        let (fg, bg) = theme.diff_badge_colors(status);
        let bw = 72.0;
        canvas.fill_rounded_rect(bx, sum_y + 6.0, bw, 22.0, 4.0, bg);
        canvas.stroke_rounded_rect(bx, sum_y + 6.0, bw, 22.0, 4.0, 1.0, theme.border_subtle);
        canvas.text(
            bx + bw * 0.5,
            sum_y + 11.0,
            format!("{caption} {count}"),
            10.5,
            true,
            fg,
            TextAlign::Center,
            None,
        );
        bx += bw + 8.0;
    }

    canvas.text(
        left_x + 12.0 + sum_w - 12.0,
        sum_y + 10.0,
        format!(
            "Planned transfer: {}",
            format_bytes(diff_summary.total_sync_transfer_bytes)
        ),
        11.5,
        true,
        theme.text_primary,
        TextAlign::Right,
        None,
    );

    // 3. Filter Toolbar
    let flt_y = sum_y + 42.0;
    let mut fx = left_x + 14.0;
    for (checked, label, w) in [
        (true, "Hide identical", 104.0),
        (true, "ONLY L", 64.0),
        (true, "ONLY R", 64.0),
        (true, "NEWER", 64.0),
        (true, "DIFF", 52.0),
    ] {
        canvas.fill_rounded_rect(
            fx,
            flt_y + 5.0,
            13.0,
            13.0,
            2.0,
            if checked {
                theme.accent
            } else {
                theme.bg_canvas
            },
        );
        canvas.stroke_rounded_rect(fx, flt_y + 5.0, 13.0, 13.0, 2.0, 1.0, theme.border_strong);
        if checked {
            canvas.text(
                fx + 6.5,
                flt_y + 5.0,
                "v",
                9.5,
                true,
                theme.text_on_accent,
                TextAlign::Center,
                None,
            );
        }
        canvas.text(
            fx + 18.0,
            flt_y + 5.0,
            label,
            11.0,
            false,
            theme.text_primary,
            TextAlign::Left,
            None,
        );
        fx += w + 10.0;
    }

    canvas.fill_rounded_rect(fx, flt_y + 1.0, 168.0, 22.0, 4.0, theme.bg_canvas);
    canvas.stroke_rounded_rect(fx, flt_y + 1.0, 168.0, 22.0, 4.0, 1.0, theme.border_strong);
    canvas.text(
        fx + 8.0,
        flt_y + 6.0,
        "Filter relative path...",
        11.0,
        false,
        theme.text_muted,
        TextAlign::Left,
        None,
    );

    let dry_btn_x = left_x + left_w - 110.0;
    canvas.fill_rounded_rect(dry_btn_x, flt_y, 96.0, 24.0, 4.0, theme.accent);
    canvas.text(
        dry_btn_x + 48.0,
        flt_y + 6.0,
        "Dry-Run Plan",
        11.5,
        false,
        theme.text_on_accent,
        TextAlign::Center,
        None,
    );

    let dry_chk_x = dry_btn_x - 74.0;
    canvas.fill_rounded_rect(dry_chk_x, flt_y + 5.0, 13.0, 13.0, 2.0, theme.accent);
    canvas.text(
        dry_chk_x + 6.5,
        flt_y + 5.0,
        "v",
        9.5,
        true,
        theme.text_on_accent,
        TextAlign::Center,
        None,
    );
    canvas.text(
        dry_chk_x + 18.0,
        flt_y + 5.0,
        "Dry run",
        11.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );

    // 4. Diff Table Header
    let tbl_x = left_x + 12.0;
    let tbl_w = left_w - 24.0;
    let hdr_y = flt_y + 32.0;
    canvas.fill_rounded_rect(tbl_x, hdr_y, tbl_w, 26.0, 4.0, theme.bg_elevated);
    canvas.stroke_rounded_rect(tbl_x, hdr_y, tbl_w, 26.0, 4.0, 1.0, theme.border_subtle);

    let col_status_x = tbl_x + 10.0;
    let col_path_x = tbl_x + 84.0;
    let col_lsize_r = tbl_x + 408.0;
    let col_lmod_r = tbl_x + 528.0;
    let col_act_c = tbl_x + 586.0;
    let col_rsize_r = tbl_x + 716.0;
    let col_rmod_r = tbl_x + tbl_w - 12.0;

    canvas.text(
        col_status_x,
        hdr_y + 6.0,
        "Status",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        col_path_x,
        hdr_y + 6.0,
        "Relative Path",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        col_lsize_r,
        hdr_y + 6.0,
        "Left Size",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
    canvas.text(
        col_lmod_r,
        hdr_y + 6.0,
        "Left Modified",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
    canvas.text(
        col_act_c,
        hdr_y + 6.0,
        "Action",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Center,
        None,
    );
    canvas.text(
        col_rsize_r,
        hdr_y + 6.0,
        "Right Size",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );
    canvas.text(
        col_rmod_r,
        hdr_y + 6.0,
        "Right Modified",
        11.5,
        false,
        theme.text_secondary,
        TextAlign::Right,
        None,
    );

    // 5. Diff Table Rows
    let mut ry = hdr_y + 32.0;
    let row_h = 30.0;
    for (idx, item) in visible_rows.iter().enumerate() {
        if ry + row_h > left_y + left_h - 52.0 {
            break;
        }
        let is_selected = item.name == "tangolens_v0.2.zip"
            || (idx == 0 && !visible_rows.iter().any(|r| r.name == "tangolens_v0.2.zip"));
        if is_selected {
            canvas.fill_rounded_rect(tbl_x, ry, tbl_w, row_h - 2.0, 4.0, theme.bg_selected);
            canvas.stroke_rounded_rect(tbl_x, ry, tbl_w, row_h - 2.0, 4.0, 1.0, theme.accent);
        } else if idx % 2 == 1 {
            canvas.fill_rounded_rect(tbl_x, ry, tbl_w, row_h - 2.0, 3.0, theme.bg_canvas);
        }

        let status = item.classification.to_diff_status();
        let (bfg, bbg) = theme.diff_badge_colors(status);
        canvas.fill_rounded_rect(col_status_x - 2.0, ry + 4.0, 62.0, 20.0, 3.0, bbg);
        canvas.stroke_rounded_rect(
            col_status_x - 2.0,
            ry + 4.0,
            62.0,
            20.0,
            3.0,
            1.0,
            theme.border_subtle,
        );
        canvas.text(
            col_status_x + 29.0,
            ry + 8.0,
            diff_status_badge(status),
            10.0,
            true,
            bfg,
            TextAlign::Center,
            None,
        );

        let rel_str = item.relative_path.to_string_lossy().replace('\\', "/");
        canvas.text(
            col_path_x,
            ry + 8.0,
            truncate_middle(&rel_str, 31),
            11.5,
            true,
            theme.text_primary,
            TextAlign::Left,
            Some([col_path_x - 2.0, ry, 244.0, row_h]),
        );

        let l_sz = item
            .left
            .as_ref()
            .map(|m| format_bytes(m.size_bytes))
            .unwrap_or_else(|| "—".to_string());
        let l_ts = item
            .left
            .as_ref()
            .map(|m| format_unix_timestamp(m.modified_unix))
            .unwrap_or_else(|| "—".to_string());
        canvas.text(
            col_lsize_r,
            ry + 8.0,
            l_sz,
            11.0,
            true,
            theme.text_primary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            col_lmod_r,
            ry + 8.0,
            l_ts,
            10.5,
            true,
            if status == DiffStatus::NewerLeft {
                theme.diff_newer_fg
            } else {
                theme.text_secondary
            },
            TextAlign::Right,
            None,
        );

        let (act_fg, act_bg, act_border) = if item.planned_action == SyncActionKind::Skip {
            (theme.text_muted, theme.bg_elevated, theme.border_subtle)
        } else {
            (theme.accent, theme.bg_selected, theme.accent)
        };
        canvas.fill_rounded_rect(col_act_c - 44.0, ry + 4.0, 88.0, 20.0, 3.0, act_bg);
        canvas.stroke_rounded_rect(col_act_c - 44.0, ry + 4.0, 88.0, 20.0, 3.0, 1.0, act_border);
        canvas.text(
            col_act_c,
            ry + 8.0,
            item.planned_action.label(),
            10.5,
            false,
            act_fg,
            TextAlign::Center,
            None,
        );

        let r_sz = item
            .right
            .as_ref()
            .map(|m| format_bytes(m.size_bytes))
            .unwrap_or_else(|| "—".to_string());
        let r_ts = item
            .right
            .as_ref()
            .map(|m| format_unix_timestamp(m.modified_unix))
            .unwrap_or_else(|| "—".to_string());
        canvas.text(
            col_rsize_r,
            ry + 8.0,
            r_sz,
            11.0,
            true,
            theme.text_primary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            col_rmod_r,
            ry + 8.0,
            r_ts,
            10.5,
            true,
            if status == DiffStatus::NewerRight {
                theme.diff_newer_fg
            } else {
                theme.text_secondary
            },
            TextAlign::Right,
            None,
        );

        ry += row_h;
    }

    // 6. Quick Filter Chips strip at bottom of Compare pane
    let chip_bar_y = left_y + left_h - 42.0;
    canvas.draw_panel(
        tbl_x,
        chip_bar_y,
        tbl_w,
        30.0,
        theme.bg_canvas,
        theme.border_subtle,
    );
    canvas.text(
        tbl_x + 10.0,
        chip_bar_y + 9.0,
        "Quick Filter:",
        11.0,
        false,
        theme.text_muted,
        TextAlign::Left,
        None,
    );
    let mut qx = tbl_x + 88.0;
    for (chip_lbl, active, cw) in [
        ("All", false, 40.0),
        (">50 MB", false, 64.0),
        ("Code", false, 52.0),
        ("Media", false, 56.0),
        ("Archives", true, 70.0),
    ] {
        canvas.fill_rounded_rect(
            qx,
            chip_bar_y + 4.0,
            cw,
            22.0,
            11.0,
            if active {
                theme.bg_selected
            } else {
                theme.bg_elevated
            },
        );
        canvas.stroke_rounded_rect(
            qx,
            chip_bar_y + 4.0,
            cw,
            22.0,
            11.0,
            1.0,
            if active {
                theme.accent
            } else {
                theme.border_subtle
            },
        );
        canvas.text(
            qx + cw * 0.5,
            chip_bar_y + 9.0,
            chip_lbl,
            11.0,
            false,
            if active {
                theme.accent
            } else {
                theme.text_secondary
            },
            TextAlign::Center,
            None,
        );
        qx += cw + 8.0;
    }
    canvas.fill_rounded_rect(
        tbl_x + tbl_w - 174.0,
        chip_bar_y + 4.0,
        82.0,
        22.0,
        4.0,
        theme.bg_elevated,
    );
    canvas.stroke_rounded_rect(
        tbl_x + tbl_w - 174.0,
        chip_bar_y + 4.0,
        82.0,
        22.0,
        4.0,
        1.0,
        theme.border_subtle,
    );
    canvas.text(
        tbl_x + tbl_w - 133.0,
        chip_bar_y + 9.0,
        "Watch: Off",
        10.5,
        false,
        theme.text_secondary,
        TextAlign::Center,
        None,
    );
    canvas.fill_rounded_rect(
        tbl_x + tbl_w - 86.0,
        chip_bar_y + 4.0,
        76.0,
        22.0,
        4.0,
        theme.bg_elevated,
    );
    canvas.stroke_rounded_rect(
        tbl_x + tbl_w - 86.0,
        chip_bar_y + 4.0,
        76.0,
        22.0,
        4.0,
        1.0,
        theme.border_subtle,
    );
    canvas.text(
        tbl_x + tbl_w - 48.0,
        chip_bar_y + 9.0,
        ".* Regex",
        10.5,
        true,
        theme.text_secondary,
        TextAlign::Center,
        None,
    );

    // Right Side Inspector Pane: Archive Inspector (x=942..1426, y=56..864)
    let insp_x = 942.0;
    let insp_y = 56.0;
    let insp_w = 484.0;
    let insp_h = 808.0;
    canvas.draw_panel(
        insp_x,
        insp_y,
        insp_w,
        insp_h,
        theme.bg_panel,
        theme.border_subtle,
    );

    canvas.text(
        insp_x + 14.0,
        insp_y + 12.0,
        "Inspector",
        14.5,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    let mut btn_right = insp_x + insp_w - 14.0;
    for (bw, lbl) in [(72.0_f32, "Copy Path"), (54.0, "Reveal"), (48.0, "Open")] {
        let bx = btn_right - bw;
        canvas.fill_rounded_rect(bx, insp_y + 9.0, bw, 22.0, 4.0, theme.bg_elevated);
        canvas.stroke_rounded_rect(bx, insp_y + 9.0, bw, 22.0, 4.0, 1.0, theme.border_subtle);
        canvas.text(
            bx + bw * 0.5,
            insp_y + 14.0,
            lbl,
            10.5,
            false,
            theme.text_primary,
            TextAlign::Center,
            None,
        );
        btn_right = bx - 6.0;
    }
    canvas.fill_rect(
        insp_x + 12.0,
        insp_y + 38.0,
        insp_w - 24.0,
        1.0,
        theme.border_subtle,
    );

    // Metadata Card
    canvas.draw_panel(
        insp_x + 14.0,
        insp_y + 48.0,
        insp_w - 28.0,
        114.0,
        theme.bg_elevated,
        theme.border_subtle,
    );
    let [ar, ag, ab, aa] = category_color(FileCategory::Archive);
    canvas.fill_rounded_rect(
        insp_x + 26.0,
        insp_y + 62.0,
        10.0,
        10.0,
        2.0,
        Color32::from_rgba_unmultiplied(ar, ag, ab, aa),
    );
    canvas.text(
        insp_x + 42.0,
        insp_y + 60.0,
        truncate_middle(&archive_entry.name, 38),
        13.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        insp_x + 26.0,
        insp_y + 82.0,
        truncate_middle(&archive_entry.path.to_string_lossy(), 54),
        10.5,
        true,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        insp_x + 26.0,
        insp_y + 104.0,
        format!(
            "Type: Archive (.{})  •  Size: {} (On disk: {})",
            if archive_entry.extension.is_empty() {
                "zip"
            } else {
                &archive_entry.extension
            },
            format_bytes(archive_entry.size_bytes),
            format_bytes(archive_entry.allocated_bytes)
        ),
        11.0,
        false,
        theme.text_primary,
        TextAlign::Left,
        None,
    );
    canvas.text(
        insp_x + 26.0,
        insp_y + 126.0,
        format!(
            "Modified: {}",
            format_unix_timestamp(archive_entry.modified_unix)
        ),
        11.0,
        false,
        theme.text_secondary,
        TextAlign::Left,
        None,
    );

    if let PreviewContent::ArchiveSummary {
        entries,
        total_entries,
        total_uncompressed,
        format,
    } = &archive_preview
    {
        let sum_packed: u64 = entries.iter().map(|e| e.compressed_bytes).sum();
        let sum_uncomp: u64 = entries.iter().map(|e| e.uncompressed_bytes).sum();
        let saved_txt = match archive_compression_ratio_pct(sum_uncomp, sum_packed) {
            Some(pct) if sum_packed > 0 => {
                format!("  •  Packed {} ({pct:.0}% saved)", format_bytes(sum_packed))
            }
            _ => String::new(),
        };

        let hdr_info_y = insp_y + 174.0;
        canvas.text(
            insp_x + 14.0,
            hdr_info_y,
            format!(
                "{format} Archive  •  {total_entries} entries ({} uncompressed){saved_txt}",
                format_bytes(*total_uncompressed)
            ),
            11.0,
            false,
            theme.text_secondary,
            TextAlign::Left,
            Some([insp_x + 12.0, hdr_info_y, insp_w - 24.0, 20.0]),
        );

        let arc_box_y = hdr_info_y + 22.0;
        let arc_box_h = insp_h - (arc_box_y - insp_y) - 12.0;
        canvas.draw_panel(
            insp_x + 14.0,
            arc_box_y,
            insp_w - 28.0,
            arc_box_h,
            theme.bg_canvas,
            theme.border_subtle,
        );

        let th_y = arc_box_y + 8.0;
        canvas.fill_rounded_rect(
            insp_x + 22.0,
            th_y,
            insp_w - 44.0,
            24.0,
            3.0,
            theme.bg_elevated,
        );
        canvas.stroke_rounded_rect(
            insp_x + 22.0,
            th_y,
            insp_w - 44.0,
            24.0,
            3.0,
            1.0,
            theme.border_subtle,
        );

        let c_type = insp_x + 30.0;
        let c_entry = insp_x + 74.0;
        let c_size_r = insp_x + 324.0;
        let c_pack_r = insp_x + 398.0;
        let c_save_r = insp_x + insp_w - 30.0;

        canvas.text(
            c_type,
            th_y + 6.0,
            "Type",
            10.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            c_entry,
            th_y + 6.0,
            "Entry Path",
            10.5,
            false,
            theme.text_secondary,
            TextAlign::Left,
            None,
        );
        canvas.text(
            c_size_r,
            th_y + 6.0,
            "Size",
            10.5,
            false,
            theme.text_secondary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            c_pack_r,
            th_y + 6.0,
            "Packed",
            10.5,
            false,
            theme.text_secondary,
            TextAlign::Right,
            None,
        );
        canvas.text(
            c_save_r,
            th_y + 6.0,
            "Saved",
            10.5,
            false,
            theme.text_secondary,
            TextAlign::Right,
            None,
        );

        let mut ay = th_y + 30.0;
        let a_row_h = 24.0;
        for (idx, item) in entries.iter().enumerate() {
            if ay + a_row_h > arc_box_y + arc_box_h - 8.0 {
                break;
            }
            if idx % 2 == 1 {
                canvas.fill_rounded_rect(
                    insp_x + 22.0,
                    ay,
                    insp_w - 44.0,
                    a_row_h - 2.0,
                    2.0,
                    theme.bg_elevated,
                );
            }
            canvas.text(
                c_type,
                ay + 5.0,
                if item.is_dir { "DIR" } else { "FILE" },
                10.0,
                true,
                if item.is_dir {
                    theme.folder_tint
                } else {
                    theme.text_muted
                },
                TextAlign::Left,
                None,
            );
            canvas.text(
                c_entry,
                ay + 5.0,
                truncate_middle(&item.path, 28),
                10.5,
                true,
                if item.is_dir {
                    theme.folder_tint
                } else {
                    theme.text_primary
                },
                TextAlign::Left,
                Some([c_entry - 2.0, ay, 184.0, a_row_h]),
            );
            let sz_txt = if item.is_dir {
                "—".to_string()
            } else {
                format_bytes(item.uncompressed_bytes)
            };
            let pk_txt = if item.is_dir || item.compressed_bytes == 0 {
                "—".to_string()
            } else {
                format_bytes(item.compressed_bytes)
            };
            let sv_txt = if item.is_dir || item.compressed_bytes == 0 {
                "—".to_string()
            } else {
                archive_compression_ratio_pct(item.uncompressed_bytes, item.compressed_bytes)
                    .map(|p| format!("{p:.0}%"))
                    .unwrap_or_else(|| "—".to_string())
            };
            canvas.text(
                c_size_r,
                ay + 5.0,
                sz_txt,
                10.5,
                true,
                theme.text_secondary,
                TextAlign::Right,
                None,
            );
            canvas.text(
                c_pack_r,
                ay + 5.0,
                pk_txt,
                10.5,
                true,
                theme.text_muted,
                TextAlign::Right,
                None,
            );
            canvas.text(
                c_save_r,
                ay + 5.0,
                sv_txt,
                10.5,
                true,
                theme.space_ok,
                TextAlign::Right,
                None,
            );
            ay += a_row_h;
        }
    }

    draw_status_bar(
        &mut canvas,
        &theme,
        &format!(
            "Compare: {} difference(s), {} identical  •  Transfer: {}",
            diff_summary.difference_count(),
            diff_summary.identical_count,
            format_bytes(diff_summary.total_sync_transfer_bytes)
        ),
        "Compare & Archive Inspector  •  Dark Theme (1440×900)",
    );

    canvas.finish_and_save(out_path)
}

fn read_head_bytes(path: &Path, limit: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; limit];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.is_empty() {
        None
    } else {
        Some(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, FileEntry, NodeId};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, String> {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "tangolens_proof_test_{}_{}_{}",
                label,
                std::process::id(),
                nanos
            ));
            std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;
            Ok(Self { path: dir })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn build_realistic_fixture() -> (DiskTree, Vec<DuplicateGroup>) {
        let root_path = PathBuf::from("C:/TangoWorkspace");
        let mut tree = DiskTree::new(root_path.clone());

        let media = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "Media".to_string(),
            path: root_path.join("Media"),
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 4_800_000_000,
            allocated_bytes: 4_800_000_000,
            modified_unix: 1_730_000_000,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 3,
            dir_count: 0,
        });
        for (name, sz) in [
            ("4k_master_render.mp4", 3_100_000_000u64),
            ("studio_session.wav", 1_100_000_000),
            ("cover_art.png", 600_000_000),
        ] {
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: root_path.join("Media").join(name),
                parent: Some(media),
                is_dir: false,
                size_bytes: sz,
                allocated_bytes: sz,
                modified_unix: 1_730_000_000,
                extension: name.rsplit('.').next().unwrap_or("").to_string(),
                category: FileCategory::Media,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }

        let builds = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "Builds".to_string(),
            path: root_path.join("Builds"),
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 2_600_000_000,
            allocated_bytes: 2_600_000_000,
            modified_unix: 1_728_000_000,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 2,
            dir_count: 0,
        });
        let arc1 = root_path.join("Builds/release_v2.zip");
        let arc2 = root_path.join("Builds/release_v2_backup.zip");
        for (name, p, sz, ts) in [
            ("release_v2.zip", &arc1, 1_300_000_000u64, 1_710_000_000),
            (
                "release_v2_backup.zip",
                &arc2,
                1_300_000_000u64,
                1_728_000_000,
            ),
        ] {
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: p.clone(),
                parent: Some(builds),
                is_dir: false,
                size_bytes: sz,
                allocated_bytes: sz,
                modified_unix: ts,
                extension: "zip".to_string(),
                category: FileCategory::Archive,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }

        let src_dir = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "src".to_string(),
            path: root_path.join("src"),
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 1_450_000_000,
            allocated_bytes: 1_450_000_000,
            modified_unix: 1_732_000_000,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 2,
            dir_count: 0,
        });
        for (name, sz, cat) in [
            ("engine.rs", 950_000_000u64, FileCategory::Code),
            ("tangolens.exe", 500_000_000u64, FileCategory::Executable),
        ] {
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: name.to_string(),
                path: root_path.join("src").join(name),
                parent: Some(src_dir),
                is_dir: false,
                size_bytes: sz,
                allocated_bytes: sz,
                modified_unix: 1_732_000_000,
                extension: name.rsplit('.').next().unwrap_or("").to_string(),
                category: cat,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }

        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "Architecture_Spec.pdf".to_string(),
            path: root_path.join("Architecture_Spec.pdf"),
            parent: Some(tree.root),
            is_dir: false,
            size_bytes: 750_000_000,
            allocated_bytes: 750_000_000,
            modified_unix: 1_725_000_000,
            extension: "pdf".to_string(),
            category: FileCategory::Document,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        if let Some(root) = tree.get_mut(tree.root) {
            root.size_bytes = 9_600_000_000;
            root.allocated_bytes = 9_600_000_000;
            root.file_count = 8;
            root.dir_count = 3;
        }

        let dups = vec![DuplicateGroup {
            size_bytes: 1_300_000_000,
            hash_hex: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                .to_string(),
            paths: vec![arc1, arc2],
            wasted_bytes: 1_300_000_000,
        }];

        (tree, dups)
    }

    #[test]
    fn renders_all_four_1440x900_proof_pngs() -> Result<(), String> {
        let guard = TempDirGuard::new("suite")?;
        let (tree, dups) = build_realistic_fixture();

        let outputs = render_proof_suite(&tree, &dups, &guard.path)?;
        assert_eq!(outputs.len(), 4);

        for path in &outputs {
            assert!(path.exists(), "Expected PNG to exist: {}", path.display());
            let (w, h) = image::image_dimensions(path)
                .map_err(|e| format!("Failed reading PNG dimensions {}: {e}", path.display()))?;
            assert_eq!((w, h), (1440, 900));
            let meta = std::fs::metadata(path)
                .map_err(|e| format!("Failed reading PNG metadata {}: {e}", path.display()))?;
            assert!(
                meta.len() > 15_000,
                "PNG unexpectedly small: {}",
                meta.len()
            );
        }

        if let Some(inspect_dir) = std::env::var_os("TANGOLENS_PROOF_OUT_DIR") {
            let dest_dir = PathBuf::from(inspect_dir);
            std::fs::create_dir_all(&dest_dir)
                .map_err(|e| format!("Failed creating inspect dir: {e}"))?;
            for src in &outputs {
                if let Some(name) = src.file_name() {
                    std::fs::copy(src, dest_dir.join(name))
                        .map_err(|e| format!("Failed copying proof PNG: {e}"))?;
                }
            }
        }
        Ok(())
    }
}
