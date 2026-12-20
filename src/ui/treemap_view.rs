//! Interactive GPU-drawn squarified treemap canvas with breadcrumbs,
//! Top-Space-Hogs bar, adaptive high-contrast labels, and rich hover tooltips.

use crate::treemap::{
    breadcrumbs_for, category_color32, category_color_shaded, dominant_category_for_node, hit_test,
    hit_test_with_containers, layout_squarified_with_containers, node_category_breakdown,
    rect_color32, FolderContainer, RectBounds, FOLDER_HEADER_HEIGHT, FOLDER_HEADER_MIN_H,
    FOLDER_HEADER_MIN_W, MIN_READABLE_TILE_PX,
};
use crate::types::{DiskTree, FileCategory, NodeId, TreemapRect};
use crate::ui::theme::{contrast_ratio, TangoTheme};
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::epaint::{Mesh, Vertex};
use egui::{
    Align, Align2, Color32, FontId, Frame, Margin, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2,
};

/// Maximum recursion depth exposed in the treemap toolbar.
const MAX_DEPTH_LIMIT: usize = 4;

/// Minimum pixel size passed to the squarified layout engine.
const DEFAULT_MIN_TILE_PX: f32 = MIN_READABLE_TILE_PX;

/// User interaction emitted by [`render_treemap_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreemapAction {
    /// No navigation or selection change occurred this frame.
    None,
    /// A leaf file or directory tile was selected for inspection.
    Select(NodeId),
    /// User drilled down into a directory (tile click, hog click, or breadcrumb).
    DrillDown(NodeId),
    /// User navigated up to the parent directory (right-click or Up button).
    NavigateUp(NodeId),
    /// User requested safely moving the selected node to the OS Recycle Bin.
    RecycleNode(NodeId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreemapLayoutCacheKey {
    tree_ptr: usize,
    tree_len: usize,
    current_root: NodeId,
    root_sig: (u64, u64, u64),
    max_depth: usize,
    min_tile_px_bits: u32,
    bounds_bits: [u32; 4],
}

type HogsCacheKey = (usize, usize, NodeId, (u64, u64, u64));

#[derive(Debug, Clone, Default)]
struct TreemapLayoutCache {
    layout_key: Option<TreemapLayoutCacheKey>,
    rects: Vec<TreemapRect>,
    containers: Vec<FolderContainer>,
    hogs_key: Option<HogsCacheKey>,
    top_hogs: Vec<SpaceHog>,
}

/// Persistent UI state for the interactive treemap canvas.
#[derive(Debug, Clone)]
pub struct TreemapViewState {
    pub current_root: NodeId,
    pub selected: Option<NodeId>,
    pub hovered: Option<NodeId>,
    pub max_depth: usize,
    pub min_tile_px: f32,
    pub show_top_hogs: bool,
    pub category_filter: Option<FileCategory>,
    pub confirm_recycle_node: Option<NodeId>,
    cache: TreemapLayoutCache,
}

impl TreemapViewState {
    /// Create a treemap state rooted at `root`.
    pub fn new(root: NodeId) -> Self {
        Self {
            current_root: root,
            selected: Some(root),
            hovered: None,
            max_depth: 3,
            min_tile_px: DEFAULT_MIN_TILE_PX,
            show_top_hogs: true,
            category_filter: None,
            confirm_recycle_node: None,
            cache: TreemapLayoutCache::default(),
        }
    }

    /// Clear cached treemap layout rectangles and top-space-hogs (call when swapping trees).
    pub fn invalidate_cache(&mut self) {
        self.cache.layout_key = None;
        self.cache.rects.clear();
        self.cache.containers.clear();
        self.cache.hogs_key = None;
        self.cache.top_hogs.clear();
    }

    /// Ensure `current_root` and `selected` remain valid inside `tree`.
    pub fn clamp_to_tree(&mut self, tree: &DiskTree) {
        if tree.get(self.current_root).is_none() {
            self.current_root = tree.root;
        }
        if let Some(sel) = self.selected {
            if tree.get(sel).is_none() {
                self.selected = Some(self.current_root);
            }
        }
    }

    /// Drill down into `node_id` if it is a valid directory in `tree`, else select it.
    pub fn activate_node(&mut self, tree: &DiskTree, node_id: NodeId) -> TreemapAction {
        let Some(entry) = tree.get(node_id) else {
            return TreemapAction::None;
        };
        self.selected = Some(node_id);
        self.confirm_recycle_node = None;
        if entry.is_dir && node_id != self.current_root && !entry.children.is_empty() {
            self.current_root = node_id;
            TreemapAction::DrillDown(node_id)
        } else {
            TreemapAction::Select(node_id)
        }
    }

    /// Navigate up to the parent of `current_root` if available.
    pub fn navigate_up(&mut self, tree: &DiskTree) -> TreemapAction {
        let Some(entry) = tree.get(self.current_root) else {
            return TreemapAction::None;
        };
        if let Some(parent_id) = entry.parent {
            if self.current_root != tree.root && tree.get(parent_id).is_some() {
                self.current_root = parent_id;
                self.selected = Some(parent_id);
                return TreemapAction::NavigateUp(parent_id);
            }
        }
        TreemapAction::None
    }
}

impl Default for TreemapViewState {
    fn default() -> Self {
        Self::new(NodeId(0))
    }
}

/// Summary of one of the largest children inside the current folder.
#[derive(Debug, Clone, PartialEq)]
pub struct SpaceHog {
    pub node_id: NodeId,
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub share_pct: f32,
    pub category: FileCategory,
}

/// Compute the top `limit` largest direct children under `root`, sorted descending by size.
pub fn top_space_hogs(tree: &DiskTree, root: NodeId, limit: usize) -> Vec<SpaceHog> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(root_entry) = tree.get(root) else {
        return Vec::new();
    };

    // Collect lightweight `(id, size)` tuples first so we never clone names for thousands of siblings.
    let mut ranked: Vec<(NodeId, u64)> = Vec::with_capacity(root_entry.children.len());
    let mut total: u64 = 0;
    for &cid in &root_entry.children {
        if let Some(child) = tree.get(cid) {
            if child.size_bytes > 0 {
                ranked.push((cid, child.size_bytes));
                total = total.saturating_add(child.size_bytes);
            }
        }
    }

    let denom = if total > 0 {
        total as f64
    } else {
        root_entry.size_bytes.max(1) as f64
    };

    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| {
            let na = tree.get(a.0).map(|e| e.name.as_str()).unwrap_or("");
            let nb = tree.get(b.0).map(|e| e.name.as_str()).unwrap_or("");
            na.cmp(nb)
        })
    });
    ranked.truncate(limit);

    let use_fast_cat = tree.precomputed_rollups || tree.len() > 2_000;
    ranked
        .into_iter()
        .filter_map(|(cid, size_bytes)| {
            let child = tree.get(cid)?;
            let category = if child.is_dir && !use_fast_cat {
                dominant_category_for_node(tree, cid)
            } else {
                child.category
            };
            Some(SpaceHog {
                node_id: cid,
                name: child.name.clone(),
                is_dir: child.is_dir,
                size_bytes,
                share_pct: ((size_bytes as f64 / denom) * 100.0) as f32,
                category,
            })
        })
        .collect()
}

/// Pick white or dark slate text depending on which yields stronger WCAG contrast against `bg`.
pub fn adaptive_text_color(bg: Color32) -> Color32 {
    let dark_ink = Color32::from_rgb(0x0F, 0x17, 0x2A);
    let light_ink = Color32::WHITE;
    if contrast_ratio(light_ink, bg) >= contrast_ratio(dark_ink, bg) {
        light_ink
    } else {
        dark_ink
    }
}

/// Format an exact integer byte count with comma grouping (e.g. `1,048,576 B`).
pub fn format_exact_bytes(bytes: u64) -> String {
    let raw = bytes.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3 + 2);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    let grouped: String = out.chars().rev().collect();
    format!("{grouped} B")
}

/// Render the treemap breadcrumb bar, Top-Space-Hogs strip, category legend,
/// and interactive GPU-drawn squarified treemap canvas.
pub fn render_treemap_view(
    ui: &mut Ui,
    theme: &TangoTheme,
    tree: &DiskTree,
    state: &mut TreemapViewState,
) -> TreemapAction {
    state.clamp_to_tree(tree);
    let mut action = TreemapAction::None;

    if tree.is_empty() {
        Frame::none()
            .fill(theme.bg_panel)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(6.0))
            .inner_margin(Margin::same(16.0))
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new("Scan a folder or drive to render the disk treemap.")
                            .color(theme.text_secondary),
                    );
                });
            });
        return action;
    }

    // 1. Header bar: Up button, Breadcrumbs, Depth & Top-Hogs controls.
    let header_frame = Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(10.0, 6.0));

    header_frame.show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

            let can_up = state.current_root != tree.root
                && tree
                    .get(state.current_root)
                    .and_then(|e| e.parent)
                    .is_some();

            if ui
                .add_enabled(can_up, egui::Button::new("<- Back / Up"))
                .on_hover_text("Navigate to parent folder (or right-click canvas)")
                .clicked()
            {
                let up_act = state.navigate_up(tree);
                if up_act != TreemapAction::None {
                    action = up_act;
                }
            }

            let crumbs = breadcrumbs_for(tree, state.current_root);
            let total_crumbs = crumbs.len();
            for (idx, crumb) in crumbs.into_iter().enumerate() {
                if idx > 0 {
                    ui.label(egui::RichText::new("/").color(theme.text_muted));
                }
                let is_current = idx + 1 == total_crumbs;
                let caption = truncate_middle(&crumb.label, 24);
                let label = if is_current {
                    egui::RichText::new(caption)
                        .strong()
                        .color(theme.text_primary)
                } else {
                    egui::RichText::new(caption).color(theme.text_secondary)
                };
                if ui.selectable_label(is_current, label).clicked() && !is_current {
                    state.current_root = crumb.node_id;
                    state.selected = Some(crumb.node_id);
                    action = TreemapAction::DrillDown(crumb.node_id);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if let Some(sel_id) = state.selected {
                    if sel_id != tree.root {
                        if let Some(sel_entry) = tree.get(sel_id) {
                            let is_confirm = state.confirm_recycle_node == Some(sel_id);
                            if is_confirm {
                                if ui
                                    .button(
                                        egui::RichText::new("Confirm Recycle")
                                            .small()
                                            .strong()
                                            .color(theme.danger_text),
                                    )
                                    .on_hover_text(format!(
                                        "Send '{}' ({}) to Windows Recycle Bin",
                                        sel_entry.name,
                                        format_bytes(sel_entry.size_bytes)
                                    ))
                                    .clicked()
                                {
                                    state.confirm_recycle_node = None;
                                    action = TreemapAction::RecycleNode(sel_id);
                                }
                                if ui.button(egui::RichText::new("Cancel").small()).clicked() {
                                    state.confirm_recycle_node = None;
                                }
                            } else if ui
                                .button(
                                    egui::RichText::new("Recycle Selected")
                                        .small()
                                        .color(theme.danger_text),
                                )
                                .on_hover_text(format!(
                                    "Move '{}' ({}) to OS Recycle Bin",
                                    sel_entry.name,
                                    format_bytes(sel_entry.size_bytes)
                                ))
                                .clicked()
                            {
                                state.confirm_recycle_node = Some(sel_id);
                            }
                            ui.separator();
                        }
                    }
                }

                if ui
                    .selectable_label(state.show_top_hogs, "Top Hogs")
                    .on_hover_text("Toggle Top-Space-Hogs bar")
                    .clicked()
                {
                    state.show_top_hogs = !state.show_top_hogs;
                }

                ui.separator();

                for depth in (1..=MAX_DEPTH_LIMIT).rev() {
                    let selected = state.max_depth == depth;
                    if ui
                        .selectable_label(selected, format!("{depth}L"))
                        .on_hover_text(format!("Subdivide up to {depth} directory level(s)"))
                        .clicked()
                    {
                        state.max_depth = depth;
                    }
                }
                ui.label(
                    egui::RichText::new("Depth:")
                        .small()
                        .color(theme.text_secondary),
                );

                if let Some(root_entry) = tree.get(state.current_root) {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!(
                            "{}  ({} files, {} dirs)",
                            format_bytes(root_entry.size_bytes),
                            root_entry.file_count,
                            root_entry.dir_count
                        ))
                        .small()
                        .color(theme.text_secondary),
                    );
                }
            });
        });
    });

    ui.add_space(4.0);

    let tree_ptr = tree as *const DiskTree as usize;
    let tree_len = tree.len();
    let root_sig = tree
        .get(state.current_root)
        .map(|e| (e.size_bytes, e.file_count, e.dir_count))
        .unwrap_or((0, 0, 0));

    // 2. Top-Space-Hogs bar (cached per tree/root snapshot).
    let mut hog_hovered: Option<NodeId> = None;
    let mut clicked_hog: Option<NodeId> = None;
    if state.show_top_hogs {
        let hogs_key = (tree_ptr, tree_len, state.current_root, root_sig);
        if state.cache.hogs_key != Some(hogs_key) {
            state.cache.top_hogs = top_space_hogs(tree, state.current_root, 5);
            state.cache.hogs_key = Some(hogs_key);
        }
        let selected_node = state.selected;
        if !state.cache.top_hogs.is_empty() {
            Frame::none()
                .fill(theme.bg_panel)
                .stroke(Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(Rounding::same(6.0))
                .inner_margin(Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        ui.label(
                            egui::RichText::new("Top Hogs:")
                                .small()
                                .strong()
                                .color(theme.text_secondary),
                        );

                        for hog in &state.cache.top_hogs {
                            let cat_color = category_color32(hog.category);
                            let is_sel = selected_node == Some(hog.node_id);
                            let chip_fill = if is_sel {
                                theme.bg_selected
                            } else {
                                theme.bg_elevated
                            };
                            let chip_stroke = if is_sel {
                                Stroke::new(1.0_f32, theme.accent)
                            } else {
                                Stroke::new(1.0_f32, theme.border_subtle)
                            };

                            let display_name = truncate_middle(&hog.name, 18);
                            let suffix = if hog.is_dir { "/" } else { "" };
                            let text = format!(
                                "{}{}  {} ({:.1}%)",
                                display_name,
                                suffix,
                                format_bytes(hog.size_bytes),
                                hog.share_pct
                            );

                            let btn_resp = Frame::none()
                                .fill(chip_fill)
                                .stroke(chip_stroke)
                                .rounding(Rounding::same(4.0))
                                .inner_margin(Margin::symmetric(7.0, 3.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        let (dot_rect, _) = ui
                                            .allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                                        ui.painter().rect_filled(
                                            dot_rect,
                                            Rounding::same(2.0),
                                            cat_color,
                                        );
                                        ui.label(
                                            egui::RichText::new(&text)
                                                .small()
                                                .color(theme.text_primary),
                                        );
                                    });
                                })
                                .response
                                .interact(Sense::click());

                            if btn_resp.hovered() {
                                hog_hovered = Some(hog.node_id);
                            }
                            if btn_resp.clicked() {
                                clicked_hog = Some(hog.node_id);
                            }
                        }
                    });
                });
            ui.add_space(4.0);
        }
    }
    if let Some(hid) = clicked_hog {
        let act = state.activate_node(tree, hid);
        if act != TreemapAction::None {
            action = act;
        }
    }

    // 3. Category filter / legend strip.
    Frame::none()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::symmetric(10.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                ui.label(
                    egui::RichText::new("Categories:")
                        .small()
                        .color(theme.text_secondary),
                );
                let categories = FileCategory::ALL;
                for cat in categories {
                    let active = state.category_filter == Some(cat);
                    let color = category_color32(cat);
                    let label_resp = ui
                        .horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().rect_filled(dot, Rounding::same(2.0), color);
                            ui.selectable_label(active, egui::RichText::new(cat.label()).small())
                        })
                        .inner;
                    if label_resp.clicked() {
                        state.category_filter = if active { None } else { Some(cat) };
                    }
                }
            });
        });

    ui.add_space(4.0);

    // 4. GPU-drawn Squarified Treemap Canvas.
    let available = ui.available_size();
    let canvas_size = Vec2::new(available.x.max(120.0), available.y.max(160.0));
    let (canvas_rect, response) = ui.allocate_exact_size(canvas_size, Sense::click_and_drag());

    let painter = ui.painter_at(canvas_rect);
    painter.rect_filled(canvas_rect, Rounding::same(4.0), theme.bg_canvas);
    painter.rect_stroke(
        canvas_rect,
        Rounding::same(4.0),
        Stroke::new(1.0_f32, theme.border_subtle),
    );

    let inner_rect = canvas_rect.shrink(2.0);
    let bounds = RectBounds::new(
        inner_rect.min.x,
        inner_rect.min.y,
        inner_rect.width(),
        inner_rect.height(),
    );

    let layout_root_sig = tree
        .get(state.current_root)
        .map(|e| (e.size_bytes, e.file_count, e.dir_count))
        .unwrap_or((0, 0, 0));
    let layout_key = TreemapLayoutCacheKey {
        tree_ptr,
        tree_len,
        current_root: state.current_root,
        root_sig: layout_root_sig,
        max_depth: state.max_depth,
        min_tile_px_bits: state.min_tile_px.to_bits(),
        bounds_bits: [
            bounds.x.to_bits(),
            bounds.y.to_bits(),
            bounds.w.to_bits(),
            bounds.h.to_bits(),
        ],
    };
    if state.cache.layout_key.as_ref() != Some(&layout_key) {
        let (computed_rects, computed_containers) = layout_squarified_with_containers(
            tree,
            state.current_root,
            bounds,
            state.max_depth,
            state.min_tile_px,
        );
        state.cache.rects = computed_rects;
        state.cache.containers = computed_containers;
        state.cache.layout_key = Some(layout_key);
    }

    if state.cache.rects.is_empty() {
        painter.text(
            inner_rect.center(),
            Align2::CENTER_CENTER,
            "No sized files or subfolders in this directory.",
            FontId::proportional(13.0),
            theme.text_secondary,
        );
        if response.secondary_clicked() {
            let up_act = state.navigate_up(tree);
            if up_act != TreemapAction::None {
                action = up_act;
            }
        }
        return action;
    }

    let pointer_hit = response
        .hover_pos()
        .filter(|pos| inner_rect.contains(*pos))
        .and_then(|pos| {
            hit_test_with_containers(&state.cache.rects, &state.cache.containers, pos.x, pos.y)
        });

    state.hovered = hog_hovered.or(pointer_hit);

    let tile_border_color = theme.bg_canvas;

    // Paint nested folder containers & header strips underneath/around their child tiles.
    for c in &state.cache.containers {
        draw_folder_container(&painter, tree, c, state, tile_border_color);
    }

    for r in &state.cache.rects {
        let tile = Rect::from_min_size(Pos2::new(r.x, r.y), Vec2::new(r.w, r.h));
        let mut fill = rect_color32(r);

        if let Some(filter_cat) = state.category_filter {
            if r.category != filter_cat {
                fill = fill.linear_multiply(0.28);
            }
        }

        let is_hovered = state.hovered == Some(r.node_id);
        let is_selected = state.selected == Some(r.node_id);
        if is_hovered {
            fill = lighten_color(fill, 0.14);
        }

        paint_cushion_tile(&painter, tile, fill);
        // Crisp 1px border around legible tiles; skip borders on sub-6px slivers to avoid moiré static.
        if r.w >= 6.0 && r.h >= 6.0 {
            painter.rect_stroke(
                tile,
                Rounding::ZERO,
                Stroke::new(1.0_f32, tile_border_color),
            );
        }

        if is_selected {
            painter.rect_stroke(
                tile.shrink(1.0),
                Rounding::ZERO,
                Stroke::new(2.0_f32, theme.text_primary),
            );
        } else if is_hovered {
            painter.rect_stroke(
                tile.shrink(0.5),
                Rounding::ZERO,
                Stroke::new(1.5_f32, theme.accent),
            );
        }

        draw_tile_label(&painter, tile, r, fill, tree);
    }

    // Left-click: drill down into directory (or select leaf file, or header strip).
    let mut pending_activate: Option<NodeId> = None;
    if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            pending_activate = if let Some(hit) = hit_test(&state.cache.rects, pos.x, pos.y) {
                Some(resolve_click_target(tree, state.current_root, hit))
            } else {
                hit_test_with_containers(&state.cache.rects, &state.cache.containers, pos.x, pos.y)
            };
        }
    }

    // Right-click anywhere on canvas navigates up.
    let navigate_up_requested = response.secondary_clicked();

    // Rich hover tooltip (supports both leaf tiles and folder container header strips).
    if let Some(hover_id) = pointer_hit {
        let hover_rect = state
            .cache
            .rects
            .iter()
            .find(|r| r.node_id == hover_id)
            .cloned()
            .or_else(|| {
                state
                    .cache
                    .containers
                    .iter()
                    .find(|c| c.node_id == hover_id)
                    .map(|c| {
                        let total_sz = tree
                            .get(state.current_root)
                            .map(|e| e.size_bytes)
                            .unwrap_or(1)
                            .max(1);
                        TreemapRect {
                            node_id: c.node_id,
                            x: c.x,
                            y: c.y,
                            w: c.w,
                            h: c.h,
                            label: c.label.clone(),
                            size_bytes: c.size_bytes,
                            depth: c.depth,
                            category: c.category,
                            share_pct: ((c.size_bytes as f64 / total_sz as f64) * 100.0) as f32,
                        }
                    })
            });
        if let Some(hovered_rect) = hover_rect {
            let entry_opt = tree.get(hover_id);
            let mix = node_category_breakdown(tree, hover_id);
            response.on_hover_ui_at_pointer(|ui| {
                render_hover_tooltip(ui, theme, &hovered_rect, entry_opt, &mix);
            });
        }
    }

    if let Some(tid) = pending_activate {
        let act = state.activate_node(tree, tid);
        if act != TreemapAction::None {
            action = act;
        }
    } else if navigate_up_requested {
        let up_act = state.navigate_up(tree);
        if up_act != TreemapAction::None {
            action = up_act;
        }
    }

    action
}

/// Resolve the best target when clicking a tile: if the clicked tile is a deep leaf
/// whose direct child ancestor under `current_root` is a directory, drill into that
/// direct child directory if `depth > 1`, or into the clicked directory itself.
fn resolve_click_target(tree: &DiskTree, current_root: NodeId, hit: &TreemapRect) -> NodeId {
    if let Some(entry) = tree.get(hit.node_id) {
        if entry.is_dir {
            return hit.node_id;
        }
        // If user clicked a nested file at depth >= 2, drill into its parent directory
        // when the parent isn't already `current_root`.
        if hit.depth >= 2 {
            if let Some(parent_id) = entry.parent {
                if parent_id != current_root {
                    return parent_id;
                }
            }
        }
    }
    hit.node_id
}

fn paint_cushion_tile(painter: &egui::Painter, tile: Rect, base: Color32) {
    if tile.width() >= 10.0 && tile.height() >= 10.0 {
        let top = lighten_color(base, 0.12);
        let bottom = darken_color(base, 0.14);
        let mut mesh = Mesh::default();
        let tl = mesh.vertices.len() as u32;
        mesh.vertices.push(Vertex {
            pos: tile.left_top(),
            uv: Pos2::ZERO,
            color: top,
        });
        mesh.vertices.push(Vertex {
            pos: tile.right_top(),
            uv: Pos2::ZERO,
            color: top,
        });
        mesh.vertices.push(Vertex {
            pos: tile.right_bottom(),
            uv: Pos2::ZERO,
            color: bottom,
        });
        mesh.vertices.push(Vertex {
            pos: tile.left_bottom(),
            uv: Pos2::ZERO,
            color: bottom,
        });
        mesh.indices
            .extend_from_slice(&[tl, tl + 1, tl + 2, tl, tl + 2, tl + 3]);
        painter.add(mesh);

        // Subtle 1px top specular bevel highlight.
        painter.line_segment(
            [
                Pos2::new(tile.min.x + 1.0, tile.min.y + 1.0),
                Pos2::new(tile.max.x - 1.0, tile.min.y + 1.0),
            ],
            Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
        );
    } else {
        painter.rect_filled(tile, Rounding::ZERO, base);
    }
}

fn draw_folder_container(
    painter: &egui::Painter,
    tree: &DiskTree,
    container: &FolderContainer,
    state: &TreemapViewState,
    border_color: Color32,
) {
    let outer = Rect::from_min_size(
        Pos2::new(container.x, container.y),
        Vec2::new(container.w, container.h),
    );
    let [r, g, b, a] = category_color_shaded(container.category, container.depth);
    let mut base = Color32::from_rgba_unmultiplied(r, g, b, a);
    if let Some(filter_cat) = state.category_filter {
        if container.category != filter_cat {
            base = base.linear_multiply(0.28);
        }
    }
    let is_hovered = state.hovered == Some(container.node_id);
    if is_hovered {
        base = lighten_color(base, 0.10);
    }

    let mix = node_category_breakdown(tree, container.node_id);
    let total_mix: u64 = mix.iter().map(|(_, b)| *b).sum();
    let is_mixed = mix.len() >= 2 && total_mix > 0 && (mix[0].1 as f64 / total_mix as f64) < 0.80;

    let header_bg = darken_color(base, 0.28);
    let header_rect = Rect::from_min_size(
        outer.min,
        Vec2::new(outer.width(), FOLDER_HEADER_HEIGHT.min(outer.height())),
    );
    painter.rect_filled(outer, Rounding::ZERO, darken_color(base, 0.42));
    painter.rect_filled(header_rect, Rounding::ZERO, header_bg);
    painter.line_segment(
        [
            Pos2::new(header_rect.min.x + 1.0, header_rect.min.y + 1.0),
            Pos2::new(header_rect.max.x - 1.0, header_rect.min.y + 1.0),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(30)),
    );
    // Draw a subtle multi-color category mix bar along the bottom of the folder header when mixed.
    if is_mixed && header_rect.width() >= 24.0 && header_rect.height() >= 8.0 {
        let mut cur_x = header_rect.min.x + 1.0;
        let bar_w = (header_rect.width() - 2.0).max(1.0);
        let bar_y = header_rect.max.y - 2.5;
        for (idx, (cat, bytes)) in mix.iter().take(4).enumerate() {
            let seg_w = if idx + 1 == mix.len().min(4) {
                (header_rect.max.x - 1.0 - cur_x).max(1.0)
            } else {
                (((*bytes as f64 / total_mix as f64) as f32) * bar_w).max(2.0)
            };
            let seg_rect = Rect::from_min_size(Pos2::new(cur_x, bar_y), Vec2::new(seg_w, 2.0));
            painter.rect_filled(seg_rect, Rounding::ZERO, category_color32(*cat));
            cur_x += seg_w;
            if cur_x >= header_rect.max.x - 1.0 {
                break;
            }
        }
    }
    painter.rect_stroke(outer, Rounding::ZERO, Stroke::new(1.0_f32, border_color));

    if outer.width() >= FOLDER_HEADER_MIN_W && outer.height() >= FOLDER_HEADER_MIN_H {
        let ink = adaptive_text_color(header_bg);
        let clip_painter = painter.with_clip_rect(header_rect.shrink2(Vec2::new(4.0, 1.0)));
        let size_str = format_bytes(container.size_bytes);
        let show_size = outer.width() >= 120.0;
        let avail_name_w = if show_size {
            (outer.width() - 68.0).max(28.0)
        } else {
            (outer.width() - 10.0).max(24.0)
        };
        let max_chars = (avail_name_w / 6.0).floor().max(4.0) as usize;
        let raw_title = if is_mixed && outer.width() >= 165.0 {
            format!("{}/ · Mixed", container.label)
        } else {
            format!("{}/", container.label)
        };
        let label = truncate_middle(&raw_title, max_chars);

        clip_painter.text(
            Pos2::new(header_rect.min.x + 5.0, header_rect.center().y - 1.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(10.5),
            ink,
        );
        if show_size {
            clip_painter.text(
                Pos2::new(header_rect.max.x - 5.0, header_rect.center().y - 1.0),
                Align2::RIGHT_CENTER,
                size_str,
                FontId::proportional(9.5),
                Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 210),
            );
        }
    }
}

fn draw_tile_label(
    painter: &egui::Painter,
    tile: Rect,
    rect: &TreemapRect,
    fill: Color32,
    tree: &DiskTree,
) {
    if tile.width() < 54.0 || tile.height() < 22.0 {
        return;
    }

    let is_grouped_tail = rect.label.starts_with('+') && rect.label.ends_with(" smaller");
    let is_dir = !is_grouped_tail && tree.get(rect.node_id).map(|e| e.is_dir).unwrap_or(false);

    // Collapsed folder tiles large enough get a crisp header strip matching subdivided containers.
    if is_dir && tile.width() >= FOLDER_HEADER_MIN_W && tile.height() >= FOLDER_HEADER_MIN_H {
        let header_bg = darken_color(fill, 0.28);
        let header_rect =
            Rect::from_min_size(tile.min, Vec2::new(tile.width(), FOLDER_HEADER_HEIGHT));
        painter.rect_filled(header_rect, Rounding::ZERO, header_bg);
        painter.line_segment(
            [
                Pos2::new(header_rect.min.x + 1.0, header_rect.max.y),
                Pos2::new(header_rect.max.x - 1.0, header_rect.max.y),
            ],
            Stroke::new(1.0_f32, Color32::from_black_alpha(64)),
        );

        let header_ink = adaptive_text_color(header_bg);
        let max_chars = ((tile.width() - 10.0) / 6.0).floor().max(4.0) as usize;
        let header_name = truncate_middle(&format!("{}/", rect.label), max_chars);
        let header_painter = painter.with_clip_rect(header_rect.shrink2(Vec2::new(3.0, 0.0)));
        header_painter.text(
            Pos2::new(header_rect.min.x + 5.0, header_rect.center().y),
            Align2::LEFT_CENTER,
            header_name,
            FontId::proportional(10.5),
            header_ink,
        );

        let body_ink = adaptive_text_color(fill);
        let body_top = header_rect.max.y + 4.0;
        let body_painter = painter.with_clip_rect(tile.shrink(2.0));
        let sub_text = if tile.width() >= 120.0 {
            format!("{} ({:.1}%)", format_bytes(rect.size_bytes), rect.share_pct)
        } else {
            format_bytes(rect.size_bytes)
        };
        body_painter.text(
            Pos2::new(tile.min.x + 5.0, body_top),
            Align2::LEFT_TOP,
            sub_text,
            FontId::proportional(10.5),
            Color32::from_rgba_unmultiplied(body_ink.r(), body_ink.g(), body_ink.b(), 230),
        );
        if tile.height() >= 58.0 && tile.width() >= 96.0 {
            if let Some(entry) = tree.get(rect.node_id) {
                body_painter.text(
                    Pos2::new(tile.min.x + 5.0, body_top + 14.0),
                    Align2::LEFT_TOP,
                    format!("{} files", entry.file_count),
                    FontId::proportional(9.5),
                    Color32::from_rgba_unmultiplied(body_ink.r(), body_ink.g(), body_ink.b(), 190),
                );
            }
        }
        return;
    }

    let ink = adaptive_text_color(fill);
    let suffix = if is_dir { "/" } else { "" };
    let raw_name = format!("{}{}", rect.label, suffix);

    let font_size = if tile.width() >= 150.0 && tile.height() >= 58.0 {
        12.5
    } else {
        11.0
    };
    let approx_char_w = font_size * 0.56;
    let max_chars = ((tile.width() - 10.0) / approx_char_w).floor().max(4.0) as usize;
    let clipped_name = truncate_middle(&raw_name, max_chars);

    let pad = 5.0;
    let tile_painter = painter.with_clip_rect(tile.shrink(2.0));

    tile_painter.text(
        Pos2::new(tile.min.x + pad, tile.min.y + pad),
        Align2::LEFT_TOP,
        clipped_name,
        FontId::proportional(font_size),
        ink,
    );

    if tile.width() >= 76.0 && tile.height() >= 38.0 {
        let sub_text = if tile.width() >= 120.0 {
            format!("{} ({:.1}%)", format_bytes(rect.size_bytes), rect.share_pct)
        } else {
            format_bytes(rect.size_bytes)
        };
        let sub_ink = Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 215);
        tile_painter.text(
            Pos2::new(tile.min.x + pad, tile.min.y + pad + font_size + 3.0),
            Align2::LEFT_TOP,
            sub_text,
            FontId::proportional((font_size - 1.5).max(9.5)),
            sub_ink,
        );
    }
}

fn render_hover_tooltip(
    ui: &mut Ui,
    theme: &TangoTheme,
    rect: &TreemapRect,
    entry: Option<&crate::types::FileEntry>,
    mix: &[(FileCategory, u64)],
) {
    ui.set_max_width(420.0);
    let is_dir = entry.map(|e| e.is_dir).unwrap_or(false);
    let total_mix: u64 = mix.iter().map(|(_, b)| *b).sum();
    let is_mixed =
        is_dir && mix.len() >= 2 && total_mix > 0 && (mix[0].1 as f64 / total_mix as f64) < 0.80;
    let kind_label = if is_mixed {
        format!("Mixed Folder · Top: {}", rect.category.label())
    } else if is_dir {
        format!("Folder · {}", rect.category.label())
    } else {
        format!("{} File", rect.category.label())
    };

    ui.horizontal(|ui| {
        let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter()
            .rect_filled(dot, Rounding::same(2.0), category_color32(rect.category));
        ui.label(
            egui::RichText::new(&rect.label)
                .strong()
                .color(theme.text_primary),
        );
        ui.label(
            egui::RichText::new(format!("[{kind_label}]"))
                .small()
                .color(theme.text_secondary),
        );
    });

    if let Some(e) = entry {
        ui.label(
            egui::RichText::new(e.path.to_string_lossy().as_ref())
                .small()
                .monospace()
                .color(theme.text_secondary),
        );
    }

    ui.separator();

    egui::Grid::new("treemap_hover_grid")
        .num_columns(2)
        .spacing([12.0, 3.0])
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("Exact Size:")
                    .small()
                    .color(theme.text_muted),
            );
            ui.label(
                egui::RichText::new(format!(
                    "{} ({})",
                    format_bytes(rect.size_bytes),
                    format_exact_bytes(rect.size_bytes)
                ))
                .small()
                .strong()
                .color(theme.text_primary),
            );
            ui.end_row();

            ui.label(
                egui::RichText::new("Folder Share:")
                    .small()
                    .color(theme.text_muted),
            );
            ui.label(
                egui::RichText::new(format!("{:.2}%", rect.share_pct))
                    .small()
                    .color(theme.text_primary),
            );
            ui.end_row();

            if let Some(e) = entry {
                ui.label(
                    egui::RichText::new("Items:")
                        .small()
                        .color(theme.text_muted),
                );
                let items_text = if e.is_dir {
                    format!("{} file(s), {} subfolder(s)", e.file_count, e.dir_count)
                } else {
                    "1 file".to_string()
                };
                ui.label(
                    egui::RichText::new(items_text)
                        .small()
                        .color(theme.text_primary),
                );
                ui.end_row();

                ui.label(
                    egui::RichText::new("Modified:")
                        .small()
                        .color(theme.text_muted),
                );
                ui.label(
                    egui::RichText::new(format_unix_timestamp(e.modified_unix))
                        .small()
                        .color(theme.text_secondary),
                );
                ui.end_row();

                if e.is_dir && total_mix > 0 && mix.len() >= 2 {
                    let breakdown_str: Vec<String> = mix
                        .iter()
                        .take(3)
                        .map(|(cat, bytes)| {
                            let pct = ((*bytes as f64 / total_mix as f64) * 100.0).round() as u32;
                            format!("{} {}%", cat.label(), pct)
                        })
                        .collect();
                    ui.label(
                        egui::RichText::new("Content Mix:")
                            .small()
                            .color(theme.text_muted),
                    );
                    ui.label(
                        egui::RichText::new(breakdown_str.join(" · "))
                            .small()
                            .color(theme.text_primary),
                    );
                    ui.end_row();
                }
            }
        });

    ui.add_space(2.0);
    let hint = if is_dir {
        "Left-click: drill down  |  Right-click: up"
    } else {
        "Left-click: inspect  |  Right-click: up"
    };
    ui.label(egui::RichText::new(hint).small().color(theme.text_muted));
}

fn lighten_color(color: Color32, amount: f32) -> Color32 {
    let blend = |c: u8| -> u8 {
        let f = c as f32 + (255.0 - c as f32) * amount.clamp(0.0, 1.0);
        f.round().clamp(0.0, 255.0) as u8
    };
    Color32::from_rgba_unmultiplied(
        blend(color.r()),
        blend(color.g()),
        blend(color.b()),
        color.a(),
    )
}

fn darken_color(color: Color32, amount: f32) -> Color32 {
    let factor = (1.0 - amount.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    let scale = |c: u8| -> u8 { ((c as f32) * factor).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgba_unmultiplied(
        scale(color.r()),
        scale(color.g()),
        scale(color.b()),
        color.a(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileEntry, ThemeMode};
    use std::path::PathBuf;

    fn sample_tree() -> DiskTree {
        let root_path = PathBuf::from("C:/root");
        let mut tree = DiskTree::new(root_path.clone());

        let media_dir = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "Media".to_string(),
            path: root_path.join("Media"),
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 7_000,
            allocated_bytes: 8_192,
            modified_unix: 1_700_000_000,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 2,
            dir_count: 0,
        });

        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "movie.mp4".to_string(),
            path: root_path.join("Media/movie.mp4"),
            parent: Some(media_dir),
            is_dir: false,
            size_bytes: 5_000,
            allocated_bytes: 8_192,
            modified_unix: 1_700_000_000,
            extension: "mp4".to_string(),
            category: FileCategory::Media,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "clip.mp4".to_string(),
            path: root_path.join("Media/clip.mp4"),
            parent: Some(media_dir),
            is_dir: false,
            size_bytes: 2_000,
            allocated_bytes: 4_096,
            modified_unix: 1_700_000_000,
            extension: "mp4".to_string(),
            category: FileCategory::Media,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "main.rs".to_string(),
            path: root_path.join("main.rs"),
            parent: Some(tree.root),
            is_dir: false,
            size_bytes: 3_000,
            allocated_bytes: 4_096,
            modified_unix: 1_700_000_000,
            extension: "rs".to_string(),
            category: FileCategory::Code,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        if let Some(root) = tree.get_mut(tree.root) {
            root.size_bytes = 10_000;
            root.file_count = 3;
            root.dir_count = 1;
        }
        tree
    }

    #[test]
    fn top_space_hogs_sorts_descending_and_sums_shares() {
        let tree = sample_tree();
        let hogs = top_space_hogs(&tree, tree.root, 5);
        assert_eq!(hogs.len(), 2);
        assert_eq!(hogs[0].name, "Media");
        assert_eq!(hogs[0].size_bytes, 7_000);
        assert!((hogs[0].share_pct - 70.0).abs() < 0.01);
        assert_eq!(hogs[1].name, "main.rs");
        assert!((hogs[1].share_pct - 30.0).abs() < 0.01);
    }

    #[test]
    fn adaptive_text_color_meets_wcag_aa_on_all_category_colors() {
        let categories = FileCategory::ALL;
        for cat in categories {
            for depth in 0..=4 {
                let r = TreemapRect {
                    node_id: NodeId(0),
                    x: 0.0,
                    y: 0.0,
                    w: 100.0,
                    h: 100.0,
                    label: "tile".to_string(),
                    size_bytes: 100,
                    depth,
                    category: cat,
                    share_pct: 100.0,
                };
                let bg = rect_color32(&r);
                let fg = adaptive_text_color(bg);
                assert!(
                    contrast_ratio(fg, bg) >= 4.5,
                    "Contrast too low for {cat:?} at depth {depth}: {}",
                    contrast_ratio(fg, bg)
                );
            }
        }
    }

    #[test]
    fn state_drilldown_and_navigate_up_work_cleanly() {
        let tree = sample_tree();
        let media_id = tree.find_by_path(&PathBuf::from("C:/root/Media")).unwrap();
        let mut state = TreemapViewState::new(tree.root);

        let act = state.activate_node(&tree, media_id);
        assert_eq!(act, TreemapAction::DrillDown(media_id));
        assert_eq!(state.current_root, media_id);

        let up = state.navigate_up(&tree);
        assert_eq!(up, TreemapAction::NavigateUp(tree.root));
        assert_eq!(state.current_root, tree.root);
    }

    #[test]
    fn headless_render_smoke_test_dark_and_light() {
        let tree = sample_tree();
        let ctx = egui::Context::default();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let theme = TangoTheme::for_mode(mode);
            let mut state = TreemapViewState::new(tree.root);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_treemap_view(ui, &theme, &tree, &mut state);
                    assert_eq!(act, TreemapAction::None);
                });
            });
        }
    }
}
