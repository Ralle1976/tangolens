//! Squarified treemap layout engine producing [`crate::types::TreemapRect`] slices.
//!
//! Implements the Bruls-Huizing-van Wijk (2000) squarified treemap algorithm with
//! `f64`-precision row optimization, strict `f32` edge snapping for exact area
//! conservation without floating-point overlap, category palette helpers,
//! drill-down breadcrumbs, and `O(n)` point hit-testing.

use crate::types::{DiskTree, FileCategory, NodeId, TreemapRect};
use egui::Color32;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Axis-aligned bounding rectangle in logical pixels used by the treemap engine.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct RectBounds {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectBounds {
    /// Construct a bounding box, clamping non-positive dimensions to `0.0`.
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: if w.is_finite() { w.max(0.0) } else { 0.0 },
            h: if h.is_finite() { h.max(0.0) } else { 0.0 },
        }
    }

    /// Total pixel area covered by this bounding box.
    pub fn area(self) -> f32 {
        self.w * self.h
    }

    /// Returns `true` if coordinates are finite and both dimensions are strictly positive.
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.w > 0.0
            && self.h > 0.0
    }

    /// Returns `true` if `(px, py)` lies within the half-open box `[x, x + w) x [y, y + h)`.
    pub fn contains_point(self, px: f32, py: f32) -> bool {
        px.is_finite()
            && py.is_finite()
            && self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px < self.x + self.w
            && py >= self.y
            && py < self.y + self.h
    }
}

/// Height in logical pixels reserved for a nested folder container header strip.
pub const FOLDER_HEADER_HEIGHT: f32 = 16.0;
/// Minimum container width required before rendering a nested folder header strip.
pub const FOLDER_HEADER_MIN_W: f32 = 70.0;
/// Minimum container height required before rendering a nested folder header strip.
pub const FOLDER_HEADER_MIN_H: f32 = 36.0;
/// Maximum number of individual tiles laid out inside a single parent folder before grouping the tail.
pub const MAX_MICRO_CHILDREN: usize = 40;
/// Default readable minimum tile side length used to eliminate 1-pixel spiral confetti.
pub const MIN_READABLE_TILE_PX: f32 = 14.0;

/// Metadata for a subdivided directory container rendered with a subtle border and header strip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderContainer {
    pub node_id: NodeId,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub label: String,
    pub size_bytes: u64,
    pub depth: u16,
    pub category: FileCategory,
}

/// Sentinel ID used internally while squarifying a grouped tail tile (`"+N smaller"`).
const SYNTHETIC_GROUP_NODE: NodeId = NodeId(usize::MAX);

/// Single segment in a treemap drill-down breadcrumb trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breadcrumb {
    pub node_id: NodeId,
    pub label: String,
}

/// Return the canonical RGBA color `[r, g, b, a]` assigned to a [`FileCategory`].
/// Each of the 10 categories occupies a distinct hue slot (sole red reserved for `Executable`,
/// warm yellow for `ConfigData`, lime for `Model3D`, cool light-gray for `Other`).
pub fn category_color(category: FileCategory) -> [u8; 4] {
    match category {
        FileCategory::Code => [37, 99, 235, 255], // Cobalt Blue (.rs, .ts, .py)
        FileCategory::Script => [34, 211, 238, 255], // Bright Aqua Cyan (.ps1, .bat, .sh)
        FileCategory::ConfigData => [234, 179, 8, 255], // Warm Gold (.json, .toml, .yaml, .sql)
        FileCategory::Model3D => [132, 204, 22, 255], // Lime Chartreuse (.glb, .obj, .stl)
        FileCategory::Media => [124, 58, 237, 255], // Deep Violet (images, audio, video)
        FileCategory::Archive => [251, 146, 60, 255], // Tangerine Orange (.zip, .7z, .iso)
        FileCategory::Document => [4, 120, 87, 255], // Deep Emerald (.pdf, .md, .docx)
        FileCategory::Executable => [214, 48, 49, 255], // Crimson Red (.exe, .dll, .msi)
        FileCategory::System => [71, 85, 105, 255], // Dark Slate (.sys, .tmp, .log, .gguf)
        FileCategory::Other => [176, 182, 192, 255], // Light Cool Gray
    }
}

/// Return a subtle depth-shaded RGBA color for visual hierarchy across nested levels.
pub fn category_color_shaded(category: FileCategory, depth: u16) -> [u8; 4] {
    let [r, g, b, a] = category_color(category);
    let steps = depth.min(6) as f32;
    let factor = 1.0 - steps * 0.055;
    let scale =
        |channel: u8| -> u8 { ((channel as f32) * factor).round().clamp(16.0, 255.0) as u8 };
    [scale(r), scale(g), scale(b), a]
}

/// Return the [`egui::Color32`] corresponding to a [`FileCategory`].
pub fn category_color32(category: FileCategory) -> Color32 {
    let [r, g, b, a] = category_color(category);
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// Return the depth-shaded [`egui::Color32`] for a laid-out [`TreemapRect`].
pub fn rect_color32(rect: &TreemapRect) -> Color32 {
    let [r, g, b, a] = category_color_shaded(rect.category, rect.depth);
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// Maximum size for which unrolled manually-constructed trees fall back to full recursive rollup.
const LEGACY_ROLLUP_NODE_LIMIT: usize = 2_000;

/// Compute the Bruls-Huizing-van Wijk squarified treemap layout inside `bounds`.
///
/// Subdivides directories recursively up to `max_depth` as long as the allocated
/// rectangle meets `min_px` on both axes. Emits disjoint tiles whose areas sum
/// cleanly to `bounds.area()`, lying strictly inside `bounds` with zero overlap
/// and non-negative dimensions.
pub fn layout_squarified(
    tree: &DiskTree,
    root: NodeId,
    bounds: RectBounds,
    max_depth: usize,
    min_px: f32,
) -> Vec<TreemapRect> {
    if !bounds.is_valid() || tree.is_empty() || tree.get(root).is_none() {
        return Vec::new();
    }

    let min_dim = if min_px.is_finite() {
        min_px.max(0.0)
    } else {
        0.0
    };

    if tree.precomputed_rollups || tree.len() > LEGACY_ROLLUP_NODE_LIMIT {
        let total_size = tree.get(root).map(|e| e.size_bytes).unwrap_or(0);
        if total_size == 0 {
            return Vec::new();
        }
        let mut active_path = Vec::with_capacity(max_depth.saturating_add(1));
        let mut out = Vec::new();
        let mut containers = Vec::new();
        layout_node_fast(
            tree,
            root,
            bounds,
            0,
            max_depth,
            min_dim,
            total_size,
            false,
            &mut active_path,
            &mut out,
            &mut containers,
        );
        return out;
    }

    let mut sizes = HashMap::new();
    let mut dom_cats = HashMap::new();
    let mut visiting = HashSet::new();
    let total_size =
        compute_subtree_size_and_category(tree, root, &mut sizes, &mut dom_cats, &mut visiting).0;
    if total_size == 0 {
        return Vec::new();
    }

    let mut active_path = HashSet::new();
    let mut out = Vec::new();
    let mut containers = Vec::new();
    layout_node(
        tree,
        root,
        bounds,
        0,
        max_depth,
        min_dim,
        total_size,
        false,
        &sizes,
        &dom_cats,
        &mut active_path,
        &mut out,
        &mut containers,
    );
    out
}

/// Compute a readable squarified treemap layout along with nested [`FolderContainer`]
/// header bands for subdivided folders (`w >= 70 && h >= 36`).
///
/// Prevents 1-pixel spiral confetti inside deep folders by collapsing trailing tiny items
/// (estimated area below `max(min_px, 14)^2` or beyond [`MAX_MICRO_CHILDREN`] siblings) into
/// either the parent folder itself or a single `"+N smaller"` summary tile.
pub fn layout_squarified_with_containers(
    tree: &DiskTree,
    root: NodeId,
    bounds: RectBounds,
    max_depth: usize,
    min_px: f32,
) -> (Vec<TreemapRect>, Vec<FolderContainer>) {
    if !bounds.is_valid() || tree.is_empty() || tree.get(root).is_none() {
        return (Vec::new(), Vec::new());
    }

    let min_dim = if min_px.is_finite() {
        min_px.max(MIN_READABLE_TILE_PX)
    } else {
        MIN_READABLE_TILE_PX
    };

    if tree.precomputed_rollups || tree.len() > LEGACY_ROLLUP_NODE_LIMIT {
        let total_size = tree.get(root).map(|e| e.size_bytes).unwrap_or(0);
        if total_size == 0 {
            return (Vec::new(), Vec::new());
        }
        let mut active_path = Vec::with_capacity(max_depth.saturating_add(1));
        let mut out = Vec::new();
        let mut containers = Vec::new();
        layout_node_fast(
            tree,
            root,
            bounds,
            0,
            max_depth,
            min_dim,
            total_size,
            true,
            &mut active_path,
            &mut out,
            &mut containers,
        );
        return (out, containers);
    }

    let mut sizes = HashMap::new();
    let mut dom_cats = HashMap::new();
    let mut visiting = HashSet::new();
    let total_size =
        compute_subtree_size_and_category(tree, root, &mut sizes, &mut dom_cats, &mut visiting).0;
    if total_size == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut active_path = HashSet::new();
    let mut out = Vec::new();
    let mut containers = Vec::new();
    layout_node(
        tree,
        root,
        bounds,
        0,
        max_depth,
        min_dim,
        total_size,
        true,
        &sizes,
        &dom_cats,
        &mut active_path,
        &mut out,
        &mut containers,
    );
    (out, containers)
}

/// Hit-test leaf tiles first, falling back to the deepest matching [`FolderContainer`]
/// so clicking a nested folder's header strip drills directly into that folder.
pub fn hit_test_with_containers(
    rects: &[TreemapRect],
    containers: &[FolderContainer],
    x: f32,
    y: f32,
) -> Option<NodeId> {
    if let Some(hit) = hit_test(rects, x, y) {
        return Some(hit.node_id);
    }
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let mut best: Option<&FolderContainer> = None;
    for c in containers {
        if c.w <= 0.0 || c.h <= 0.0 {
            continue;
        }
        if x >= c.x && x < c.x + c.w && y >= c.y && y < c.y + c.h {
            match best {
                None => best = Some(c),
                Some(cur) => {
                    if c.depth > cur.depth
                        || (c.depth == cur.depth && (c.w * c.h) < (cur.w * cur.h))
                    {
                        best = Some(c);
                    }
                }
            }
        }
    }
    best.map(|c| c.node_id)
}

/// Build the drill-down breadcrumb trail from `tree.root` down to `node_id`.
///
/// Returns an empty vector if `node_id` is absent from `tree`. Guards against
/// malformed cyclic parent links so traversal always terminates.
pub fn breadcrumbs_for(tree: &DiskTree, node_id: NodeId) -> Vec<Breadcrumb> {
    if tree.get(node_id).is_none() {
        return Vec::new();
    }

    let mut trail = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(node_id);

    while let Some(id) = current {
        if !visited.insert(id) {
            break;
        }
        let Some(entry) = tree.get(id) else {
            break;
        };
        trail.push(Breadcrumb {
            node_id: id,
            label: entry.name.clone(),
        });
        if id == tree.root {
            break;
        }
        current = entry.parent;
    }

    trail.reverse();
    trail
}

/// Perform `O(n)` point hit-testing over `rects`, returning the deepest matching rect.
///
/// Containment uses half-open intervals `[rect.x, rect.x + rect.w)` and
/// `[rect.y, rect.y + rect.h)` so adjacent siblings sharing an edge resolve
/// unambiguously. When nested rectangles overlap, the highest `depth` (and
/// smallest area on equal depth) wins.
pub fn hit_test(rects: &[TreemapRect], x: f32, y: f32) -> Option<&TreemapRect> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }

    let mut best: Option<&TreemapRect> = None;
    for rect in rects {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            continue;
        }
        if x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h {
            match best {
                None => best = Some(rect),
                Some(current) => {
                    if rect.depth > current.depth
                        || (rect.depth == current.depth
                            && (rect.w * rect.h) < (current.w * current.h))
                    {
                        best = Some(rect);
                    }
                }
            }
        }
    }
    best
}

fn category_slot(cat: FileCategory) -> usize {
    cat.index()
}

fn slot_to_category(slot: usize) -> FileCategory {
    FileCategory::from_index(slot)
}

/// Compute top category byte proportions under `node_id` from direct/rolled children.
/// Returns pairs sorted descending by byte size so UI containers/tooltips can clearly
/// distinguish homogeneous folders from mixed-content directories.
pub fn node_category_breakdown(tree: &DiskTree, node_id: NodeId) -> Vec<(FileCategory, u64)> {
    let Some(entry) = tree.get(node_id) else {
        return Vec::new();
    };
    if !entry.is_dir || entry.children.is_empty() {
        return if entry.size_bytes > 0 {
            vec![(entry.category, entry.size_bytes)]
        } else {
            Vec::new()
        };
    }
    let mut totals = [0u64; FileCategory::COUNT];
    for &cid in &entry.children {
        if let Some(child) = tree.get(cid) {
            if child.size_bytes > 0 {
                totals[child.category.index()] =
                    totals[child.category.index()].saturating_add(child.size_bytes);
            }
        }
    }
    let mut pairs: Vec<(FileCategory, u64)> = totals
        .into_iter()
        .enumerate()
        .filter(|&(_, b)| b > 0)
        .map(|(idx, b)| (FileCategory::from_index(idx), b))
        .collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.label().cmp(b.0.label())));
    pairs
}

/// Resolve the dominant [`FileCategory`] by byte total across a node's subtree.
/// Returns `entry.category` in `O(1)` for precomputed/rolled-up trees.
pub fn dominant_category_for_node(tree: &DiskTree, node_id: NodeId) -> FileCategory {
    let Some(entry) = tree.get(node_id) else {
        return FileCategory::Other;
    };
    if tree.precomputed_rollups
        || tree.len() > LEGACY_ROLLUP_NODE_LIMIT
        || !entry.is_dir
        || entry.children.is_empty()
    {
        return entry.category;
    }
    let mut sizes = HashMap::new();
    let mut dom_cats = HashMap::new();
    let mut visiting = HashSet::new();
    compute_subtree_size_and_category(tree, node_id, &mut sizes, &mut dom_cats, &mut visiting).1
}

/// Zero-HashMap layout traversal reading `entry.size_bytes` and `entry.category` directly
/// from visible direct children (`depth <= max_depth`).
#[allow(clippy::too_many_arguments)]
fn layout_node_fast(
    tree: &DiskTree,
    node_id: NodeId,
    bounds: RectBounds,
    depth: usize,
    max_depth: usize,
    min_px: f32,
    total_root_size: u64,
    readable_mode: bool,
    active_path: &mut Vec<NodeId>,
    out: &mut Vec<TreemapRect>,
    containers: &mut Vec<FolderContainer>,
) {
    if !bounds.is_valid() || active_path.contains(&node_id) {
        return;
    }
    let Some(entry) = tree.get(node_id) else {
        return;
    };
    let node_size = entry.size_bytes;
    if node_size == 0 {
        return;
    }
    let node_cat = entry.category;
    active_path.push(node_id);

    let mut positive_children: Vec<(NodeId, u64)> = if entry.is_dir && depth < max_depth {
        entry
            .children
            .iter()
            .copied()
            .filter(|cid| !active_path.contains(cid))
            .filter_map(|cid| {
                let child = tree.get(cid)?;
                (child.size_bytes > 0).then_some((cid, child.size_bytes))
            })
            .collect()
    } else {
        Vec::new()
    };

    let can_subdivide = !positive_children.is_empty() && bounds.w >= min_px && bounds.h >= min_px;
    if !can_subdivide {
        let share_pct = ((node_size as f64 / total_root_size as f64) * 100.0) as f32;
        out.push(TreemapRect {
            node_id,
            x: bounds.x,
            y: bounds.y,
            w: bounds.w,
            h: bounds.h,
            label: entry.name.clone(),
            size_bytes: node_size,
            depth: depth.min(u16::MAX as usize) as u16,
            category: node_cat,
            share_pct,
        });
        active_path.pop();
        return;
    }

    let mut child_bounds = bounds;
    let mut pushed_container = false;
    if readable_mode
        && depth >= 1
        && bounds.w >= FOLDER_HEADER_MIN_W
        && bounds.h >= FOLDER_HEADER_MIN_H
    {
        let inset = RectBounds::new(
            bounds.x + 1.0,
            bounds.y + FOLDER_HEADER_HEIGHT,
            (bounds.w - 2.0).max(0.0),
            (bounds.h - FOLDER_HEADER_HEIGHT - 1.0).max(0.0),
        );
        if inset.w >= min_px && inset.h >= min_px {
            child_bounds = inset;
            containers.push(FolderContainer {
                node_id,
                x: bounds.x,
                y: bounds.y,
                w: bounds.w,
                h: bounds.h,
                label: entry.name.clone(),
                size_bytes: node_size,
                depth: depth.min(u16::MAX as usize) as u16,
                category: node_cat,
            });
            pushed_container = true;
        }
    }

    positive_children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut grouped_tail: Option<(u64, usize, FileCategory)> = None;
    let items_to_layout: Vec<(NodeId, u64)> = if readable_mode && positive_children.len() > 1 {
        let total_weight: f64 = positive_children.iter().map(|&(_, w)| w as f64).sum();
        let parent_area = (child_bounds.w as f64) * (child_bounds.h as f64);
        let min_tile_area = (min_px.max(MIN_READABLE_TILE_PX) as f64).powi(2);

        let mut split_idx = positive_children.len();
        for (idx, &(_, w)) in positive_children.iter().enumerate() {
            if idx >= MAX_MICRO_CHILDREN - 1 {
                split_idx = idx;
                break;
            }
            let est_area = if total_weight > 0.0 {
                (w as f64 / total_weight) * parent_area
            } else {
                0.0
            };
            if est_area < min_tile_area {
                split_idx = idx;
                break;
            }
        }

        let tail_len = positive_children.len().saturating_sub(split_idx);
        if split_idx == 0 && tail_len >= 2 {
            if pushed_container {
                containers.pop();
            }
            let share_pct = ((node_size as f64 / total_root_size as f64) * 100.0) as f32;
            out.push(TreemapRect {
                node_id,
                x: bounds.x,
                y: bounds.y,
                w: bounds.w,
                h: bounds.h,
                label: entry.name.clone(),
                size_bytes: node_size,
                depth: depth.min(u16::MAX as usize) as u16,
                category: node_cat,
                share_pct,
            });
            active_path.pop();
            return;
        } else if tail_len >= 2 {
            let mut tail_weight = 0u64;
            let mut tail_cats = [0u64; FileCategory::COUNT];
            for &(cid, w) in &positive_children[split_idx..] {
                tail_weight = tail_weight.saturating_add(w);
                let ccat = tree
                    .get(cid)
                    .map(|e| e.category)
                    .unwrap_or(FileCategory::Other);
                let slot = category_slot(ccat);
                tail_cats[slot] = tail_cats[slot].saturating_add(w);
            }
            let tail_dom_cat = tail_cats
                .iter()
                .enumerate()
                .max_by_key(|&(_, bytes)| *bytes)
                .filter(|&(_, bytes)| *bytes > 0)
                .map(|(slot, _)| slot_to_category(slot))
                .unwrap_or(node_cat);
            grouped_tail = Some((tail_weight, tail_len, tail_dom_cat));

            let mut head = positive_children[..split_idx].to_vec();
            head.push((SYNTHETIC_GROUP_NODE, tail_weight));
            head.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            head
        } else {
            positive_children
        }
    } else {
        positive_children
    };

    let laid_out = squarify_items(child_bounds, &items_to_layout);
    for (child_id, _, item_bounds) in laid_out {
        if item_bounds.w <= 0.0 || item_bounds.h <= 0.0 {
            continue;
        }
        if child_id == SYNTHETIC_GROUP_NODE {
            if let Some((tail_weight, tail_count, tail_cat)) = grouped_tail {
                let share_pct = ((tail_weight as f64 / total_root_size as f64) * 100.0) as f32;
                out.push(TreemapRect {
                    node_id,
                    x: item_bounds.x,
                    y: item_bounds.y,
                    w: item_bounds.w,
                    h: item_bounds.h,
                    label: format!("+{tail_count} smaller"),
                    size_bytes: tail_weight,
                    depth: (depth + 1).min(u16::MAX as usize) as u16,
                    category: tail_cat,
                    share_pct,
                });
            }
            continue;
        }
        layout_node_fast(
            tree,
            child_id,
            item_bounds,
            depth + 1,
            max_depth,
            min_px,
            total_root_size,
            readable_mode,
            active_path,
            out,
            containers,
        );
    }

    active_path.pop();
}

fn compute_subtree_size_and_category(
    tree: &DiskTree,
    node_id: NodeId,
    sizes: &mut HashMap<NodeId, u64>,
    dom_cats: &mut HashMap<NodeId, FileCategory>,
    visiting: &mut HashSet<NodeId>,
) -> (u64, FileCategory) {
    if let (Some(&cached_sz), Some(&cached_cat)) = (sizes.get(&node_id), dom_cats.get(&node_id)) {
        return (cached_sz, cached_cat);
    }
    if !visiting.insert(node_id) {
        return (0, FileCategory::Other);
    }
    let Some(entry) = tree.get(node_id) else {
        visiting.remove(&node_id);
        return (0, FileCategory::Other);
    };

    let (size, cat) = if !entry.is_dir || entry.children.is_empty() {
        (entry.size_bytes, entry.category)
    } else {
        let mut sum: u64 = 0;
        let mut cat_bytes = [0u64; FileCategory::COUNT];
        for &child_id in &entry.children {
            let (child_sz, child_cat) =
                compute_subtree_size_and_category(tree, child_id, sizes, dom_cats, visiting);
            sum = sum.saturating_add(child_sz);
            let slot = category_slot(child_cat);
            cat_bytes[slot] = cat_bytes[slot].saturating_add(child_sz);
        }
        let dominant = cat_bytes
            .iter()
            .enumerate()
            .max_by_key(|&(_, bytes)| *bytes)
            .filter(|&(_, bytes)| *bytes > 0)
            .map(|(slot, _)| slot_to_category(slot))
            .unwrap_or(entry.category);
        let final_size = if sum > 0 { sum } else { entry.size_bytes };
        (final_size, dominant)
    };

    visiting.remove(&node_id);
    sizes.insert(node_id, size);
    dom_cats.insert(node_id, cat);
    (size, cat)
}

#[allow(clippy::too_many_arguments)]
fn layout_node(
    tree: &DiskTree,
    node_id: NodeId,
    bounds: RectBounds,
    depth: usize,
    max_depth: usize,
    min_px: f32,
    total_root_size: u64,
    readable_mode: bool,
    sizes: &HashMap<NodeId, u64>,
    dom_cats: &HashMap<NodeId, FileCategory>,
    active_path: &mut HashSet<NodeId>,
    out: &mut Vec<TreemapRect>,
    containers: &mut Vec<FolderContainer>,
) {
    if !bounds.is_valid() || !active_path.insert(node_id) {
        return;
    }
    let Some(entry) = tree.get(node_id) else {
        active_path.remove(&node_id);
        return;
    };

    let node_size = sizes.get(&node_id).copied().unwrap_or(entry.size_bytes);
    if node_size == 0 {
        active_path.remove(&node_id);
        return;
    }
    let node_cat = dom_cats.get(&node_id).copied().unwrap_or(entry.category);

    let mut positive_children: Vec<(NodeId, u64)> = if entry.is_dir && depth < max_depth {
        entry
            .children
            .iter()
            .copied()
            .filter(|cid| !active_path.contains(cid))
            .filter_map(|cid| {
                let sz = sizes.get(&cid).copied().unwrap_or(0);
                if sz > 0 {
                    Some((cid, sz))
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let can_subdivide = !positive_children.is_empty() && bounds.w >= min_px && bounds.h >= min_px;

    if !can_subdivide {
        let share_pct = ((node_size as f64 / total_root_size as f64) * 100.0) as f32;
        out.push(TreemapRect {
            node_id,
            x: bounds.x,
            y: bounds.y,
            w: bounds.w,
            h: bounds.h,
            label: entry.name.clone(),
            size_bytes: node_size,
            depth: depth.min(u16::MAX as usize) as u16,
            category: node_cat,
            share_pct,
        });
        active_path.remove(&node_id);
        return;
    }

    // Reserve a crisp header band on subdivided nested folders when large enough.
    let mut child_bounds = bounds;
    let mut pushed_container = false;
    if readable_mode
        && depth >= 1
        && bounds.w >= FOLDER_HEADER_MIN_W
        && bounds.h >= FOLDER_HEADER_MIN_H
    {
        let inset = RectBounds::new(
            bounds.x + 1.0,
            bounds.y + FOLDER_HEADER_HEIGHT,
            (bounds.w - 2.0).max(0.0),
            (bounds.h - FOLDER_HEADER_HEIGHT - 1.0).max(0.0),
        );
        if inset.w >= min_px && inset.h >= min_px {
            child_bounds = inset;
            containers.push(FolderContainer {
                node_id,
                x: bounds.x,
                y: bounds.y,
                w: bounds.w,
                h: bounds.h,
                label: entry.name.clone(),
                size_bytes: node_size,
                depth: depth.min(u16::MAX as usize) as u16,
                category: node_cat,
            });
            pushed_container = true;
        }
    }

    // Bruls-Huizing-van Wijk requires descending weight order (tie-break by NodeId).
    positive_children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // In readable mode, collapse micro-children (< min_px^2 estimated area or > MAX_MICRO_CHILDREN)
    // so deep folders never dissolve into 1-pixel spiral confetti.
    let mut grouped_tail: Option<(u64, usize, FileCategory)> = None;
    let items_to_layout: Vec<(NodeId, u64)> = if readable_mode && positive_children.len() > 1 {
        let total_weight: f64 = positive_children.iter().map(|&(_, w)| w as f64).sum();
        let parent_area = (child_bounds.w as f64) * (child_bounds.h as f64);
        let min_tile_area = (min_px.max(MIN_READABLE_TILE_PX) as f64).powi(2);

        let mut split_idx = positive_children.len();
        for (idx, &(_, w)) in positive_children.iter().enumerate() {
            if idx >= MAX_MICRO_CHILDREN - 1 {
                split_idx = idx;
                break;
            }
            let est_area = if total_weight > 0.0 {
                (w as f64 / total_weight) * parent_area
            } else {
                0.0
            };
            if est_area < min_tile_area {
                split_idx = idx;
                break;
            }
        }

        let tail_len = positive_children.len().saturating_sub(split_idx);
        if split_idx == 0 && tail_len >= 2 {
            // Every child is tiny: render this folder cleanly as a single collapsed leaf tile.
            if pushed_container {
                containers.pop();
            }
            let share_pct = ((node_size as f64 / total_root_size as f64) * 100.0) as f32;
            out.push(TreemapRect {
                node_id,
                x: bounds.x,
                y: bounds.y,
                w: bounds.w,
                h: bounds.h,
                label: entry.name.clone(),
                size_bytes: node_size,
                depth: depth.min(u16::MAX as usize) as u16,
                category: node_cat,
                share_pct,
            });
            active_path.remove(&node_id);
            return;
        } else if tail_len >= 2 {
            let mut tail_weight = 0u64;
            let mut tail_cats = [0u64; FileCategory::COUNT];
            for &(cid, w) in &positive_children[split_idx..] {
                tail_weight = tail_weight.saturating_add(w);
                let ccat = dom_cats.get(&cid).copied().unwrap_or(FileCategory::Other);
                let slot = category_slot(ccat);
                tail_cats[slot] = tail_cats[slot].saturating_add(w);
            }
            let tail_dom_cat = tail_cats
                .iter()
                .enumerate()
                .max_by_key(|&(_, bytes)| *bytes)
                .filter(|&(_, bytes)| *bytes > 0)
                .map(|(slot, _)| slot_to_category(slot))
                .unwrap_or(node_cat);
            grouped_tail = Some((tail_weight, tail_len, tail_dom_cat));

            let mut head = positive_children[..split_idx].to_vec();
            head.push((SYNTHETIC_GROUP_NODE, tail_weight));
            // Re-sort descending in case the combined tail is larger than some head items.
            head.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            head
        } else {
            positive_children
        }
    } else {
        positive_children
    };

    let laid_out = squarify_items(child_bounds, &items_to_layout);
    for (child_id, _, item_bounds) in laid_out {
        if item_bounds.w <= 0.0 || item_bounds.h <= 0.0 {
            continue;
        }
        if child_id == SYNTHETIC_GROUP_NODE {
            if let Some((tail_weight, tail_count, tail_cat)) = grouped_tail {
                let share_pct = ((tail_weight as f64 / total_root_size as f64) * 100.0) as f32;
                out.push(TreemapRect {
                    node_id,
                    x: item_bounds.x,
                    y: item_bounds.y,
                    w: item_bounds.w,
                    h: item_bounds.h,
                    label: format!("+{tail_count} smaller"),
                    size_bytes: tail_weight,
                    depth: (depth + 1).min(u16::MAX as usize) as u16,
                    category: tail_cat,
                    share_pct,
                });
            }
            continue;
        }
        layout_node(
            tree,
            child_id,
            item_bounds,
            depth + 1,
            max_depth,
            min_px,
            total_root_size,
            readable_mode,
            sizes,
            dom_cats,
            active_path,
            out,
            containers,
        );
    }

    active_path.remove(&node_id);
}

/// Partition `bounds` among positive-weight items sorted descending using the
/// Bruls-Huizing-van Wijk squarified treemap algorithm.
fn squarify_items(bounds: RectBounds, items: &[(NodeId, u64)]) -> Vec<(NodeId, u64, RectBounds)> {
    let mut result = Vec::with_capacity(items.len());
    if items.is_empty() || !bounds.is_valid() {
        return result;
    }

    let bx0 = bounds.x;
    let by0 = bounds.y;
    let bx1 = bounds.x + bounds.w;
    let by1 = bounds.y + bounds.h;

    let mut cur_x = bx0;
    let mut cur_y = by0;
    let mut remaining_weight: f64 = items.iter().map(|&(_, w)| w as f64).sum();
    let mut idx = 0;

    while idx < items.len() {
        let x0 = cur_x as f64;
        let y0 = cur_y as f64;
        let x1 = bx1 as f64;
        let y1 = by1 as f64;
        let rw = (x1 - x0).max(0.0);
        let rh = (y1 - y0).max(0.0);
        let rem_area = rw * rh;

        if rem_area <= 0.0 || remaining_weight <= 0.0 {
            break;
        }

        let short_side = rw.min(rh);
        let scale = rem_area / remaining_weight;

        // Greedily build the current row while adding the next item does not
        // worsen the worst aspect ratio along `short_side`.
        let first_area = (items[idx].1 as f64) * scale;
        let mut row_end = idx + 1;
        let mut row_area = first_area;
        let row_max = first_area;
        let mut row_min = first_area;
        let mut cur_worst = worst_ratio(row_max, row_min, row_area, short_side);

        while row_end < items.len() {
            let next_area = (items[row_end].1 as f64) * scale;
            let cand_area = row_area + next_area;
            let cand_min = next_area.min(row_min);
            let cand_worst = worst_ratio(row_max, cand_min, cand_area, short_side);
            if cand_worst <= cur_worst {
                row_area = cand_area;
                row_min = cand_min;
                cur_worst = cand_worst;
                row_end += 1;
            } else {
                break;
            }
        }

        let is_last_row = row_end == items.len();
        let row_slice = &items[idx..row_end];
        let row_weight_sum: f64 = row_slice.iter().map(|&(_, w)| w as f64).sum();

        if rw <= rh {
            // Shorter side is horizontal (`rw`): lay out a horizontal strip across `[cur_x, bx1]`.
            let strip_y0 = cur_y;
            let strip_y1 = if is_last_row {
                by1
            } else {
                let strip_h = if rw > 0.0 { row_area / rw } else { 0.0 };
                ((y0 + strip_h).min(y1) as f32).clamp(strip_y0, by1)
            };
            let h = snap_span(strip_y0, strip_y1);

            let mut item_x0 = cur_x;
            let mut acc_weight = 0.0_f64;
            for (pos, &(item_id, item_w)) in row_slice.iter().enumerate() {
                let item_x1 = if pos + 1 == row_slice.len() {
                    bx1
                } else {
                    acc_weight += item_w as f64;
                    let frac = if row_weight_sum > 0.0 {
                        acc_weight / row_weight_sum
                    } else {
                        0.0
                    };
                    ((x0 + rw * frac).min(x1) as f32).clamp(item_x0, bx1)
                };
                let w = snap_span(item_x0, item_x1);
                result.push((
                    item_id,
                    item_w,
                    RectBounds {
                        x: item_x0,
                        y: strip_y0,
                        w,
                        h,
                    },
                ));
                item_x0 = item_x1;
            }

            cur_y = strip_y1;
        } else {
            // Shorter side is vertical (`rh`): lay out a vertical column along `[cur_y, by1]`.
            let strip_x0 = cur_x;
            let strip_x1 = if is_last_row {
                bx1
            } else {
                let strip_w = if rh > 0.0 { row_area / rh } else { 0.0 };
                ((x0 + strip_w).min(x1) as f32).clamp(strip_x0, bx1)
            };
            let w = snap_span(strip_x0, strip_x1);

            let mut item_y0 = cur_y;
            let mut acc_weight = 0.0_f64;
            for (pos, &(item_id, item_w)) in row_slice.iter().enumerate() {
                let item_y1 = if pos + 1 == row_slice.len() {
                    by1
                } else {
                    acc_weight += item_w as f64;
                    let frac = if row_weight_sum > 0.0 {
                        acc_weight / row_weight_sum
                    } else {
                        0.0
                    };
                    ((y0 + rh * frac).min(y1) as f32).clamp(item_y0, by1)
                };
                let h = snap_span(item_y0, item_y1);
                result.push((
                    item_id,
                    item_w,
                    RectBounds {
                        x: strip_x0,
                        y: item_y0,
                        w,
                        h,
                    },
                ));
                item_y0 = item_y1;
            }

            cur_x = strip_x1;
        }

        remaining_weight -= row_weight_sum;
        idx = row_end;
    }

    result
}

/// Bruls-Huizing-van Wijk worst aspect ratio metric for a row laid along `short_side`:
/// `max((w^2 * r_max) / s^2, s^2 / (w^2 * r_min))`.
#[inline]
fn worst_ratio(r_max: f64, r_min: f64, sum: f64, short_side: f64) -> f64 {
    if short_side <= 0.0 || sum <= 0.0 || r_min <= 0.0 {
        return f64::INFINITY;
    }
    let w2 = short_side * short_side;
    let s2 = sum * sum;
    (w2 * r_max / s2).max(s2 / (w2 * r_min))
}

/// Compute `end - start` in `f32` guaranteed not to overshoot `end` when added back to `start`.
#[inline]
fn snap_span(start: f32, end: f32) -> f32 {
    if end <= start {
        return 0.0;
    }
    let mut span = end - start;
    while span > 0.0 && start + span > end {
        span = f32::from_bits(span.to_bits() - 1);
    }
    span
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FileEntry;
    use std::path::{Path, PathBuf};

    fn make_entry(
        name: &str,
        parent: Option<NodeId>,
        parent_path: &Path,
        is_dir: bool,
        size_bytes: u64,
        ext: &str,
    ) -> FileEntry {
        FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path: parent_path.join(name),
            parent,
            is_dir,
            size_bytes,
            allocated_bytes: size_bytes,
            modified_unix: 1_700_000_000,
            extension: ext.to_string(),
            category: FileCategory::from_extension(ext),
            children: Vec::new(),
            file_count: if is_dir { 0 } else { 1 },
            dir_count: if is_dir { 1 } else { 0 },
        }
    }

    fn assert_strict_partition(rects: &[TreemapRect], bounds: RectBounds) {
        let mut total_area = 0.0_f64;
        for r in rects {
            assert!(r.w >= 0.0 && r.h >= 0.0, "negative dimension in {r:?}");
            assert!(
                r.x >= bounds.x && r.y >= bounds.y,
                "rect starts before bounds: {r:?} vs {bounds:?}"
            );
            assert!(
                r.x + r.w <= bounds.x + bounds.w && r.y + r.h <= bounds.y + bounds.h,
                "rect exceeds bounds: {r:?} vs {bounds:?}"
            );
            total_area += (r.w as f64) * (r.h as f64);
        }

        let expected = (bounds.w as f64) * (bounds.h as f64);
        assert!(
            (total_area - expected).abs() <= 1e-2 * expected.max(1.0) * 1e-3 + 1e-2,
            "area mismatch: got {total_area}, expected {expected}"
        );

        // Zero pairwise overlap across every emitted rectangle.
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let a = &rects[i];
                let b = &rects[j];
                let overlap_w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let overlap_h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(
                    overlap_w <= 0.0 || overlap_h <= 0.0,
                    "overlap detected between {a:?} and {b:?}: ({overlap_w} x {overlap_h})"
                );
            }
        }
    }

    #[test]
    fn empty_tree_and_invalid_bounds_return_empty() {
        let root_path = PathBuf::from("C:/empty");
        let empty_tree = DiskTree::new(root_path);
        let bounds = RectBounds::new(0.0, 0.0, 800.0, 600.0);

        assert!(layout_squarified(&empty_tree, empty_tree.root, bounds, 4, 2.0).is_empty());
        assert!(layout_squarified(&empty_tree, NodeId(999), bounds, 4, 2.0).is_empty());

        let zero_bounds = RectBounds::new(0.0, 0.0, 0.0, 600.0);
        assert!(layout_squarified(&empty_tree, empty_tree.root, zero_bounds, 4, 2.0).is_empty());
    }

    #[test]
    fn single_file_fills_entire_bounds() {
        let root_path = PathBuf::from("C:/single");
        let mut tree = DiskTree::new(root_path.clone());
        let file_id = tree.insert_node(make_entry(
            "movie.mp4",
            Some(tree.root),
            &root_path,
            false,
            1_048_576,
            "mp4",
        ));

        let bounds = RectBounds::new(10.0, 20.0, 640.0, 480.0);
        let rects = layout_squarified(&tree, tree.root, bounds, 3, 2.0);
        assert_eq!(rects.len(), 1);
        let r = &rects[0];
        assert_eq!(r.node_id, file_id);
        assert_eq!(r.x, 10.0);
        assert_eq!(r.y, 20.0);
        assert_eq!(r.w, 640.0);
        assert_eq!(r.h, 480.0);
        assert_eq!(r.category, FileCategory::Media);
        assert!((r.share_pct - 100.0).abs() < 1e-4);
        assert_strict_partition(&rects, bounds);
    }

    #[test]
    fn classic_bruls_huizing_van_wijk_layout_minimizes_aspect_ratios() {
        // Classic 6x4 paper example: weights [6, 6, 4, 3, 2, 2, 1] summing to 24.
        let root_path = PathBuf::from("C:/paper");
        let mut tree = DiskTree::new(root_path.clone());
        let weights = [6_u64, 6, 4, 3, 2, 2, 1];
        for (idx, &w) in weights.iter().enumerate() {
            tree.insert_node(make_entry(
                &format!("f{idx}.rs"),
                Some(tree.root),
                &root_path,
                false,
                w,
                "rs",
            ));
        }

        let bounds = RectBounds::new(0.0, 0.0, 600.0, 400.0);
        let rects = layout_squarified(&tree, tree.root, bounds, 2, 1.0);
        assert_eq!(rects.len(), 7);
        assert_strict_partition(&rects, bounds);

        // First two items (weight 6 each) must form two 300x200 rectangles on the left.
        assert!((rects[0].w - 300.0).abs() < 1e-2 && (rects[0].h - 200.0).abs() < 1e-2);
        assert!((rects[1].w - 300.0).abs() < 1e-2 && (rects[1].h - 200.0).abs() < 1e-2);

        // Every rect's aspect ratio must remain well below naive slice-and-dice (~24:1).
        for r in &rects {
            let aspect = (r.w / r.h).max(r.h / r.w);
            assert!(
                aspect <= 2.8,
                "unexpectedly poor aspect ratio {aspect} for {r:?}"
            );
        }
    }

    #[test]
    fn skewed_thousand_to_one_sizes_preserve_area_and_containment() {
        let root_path = PathBuf::from("C:/skew");
        let mut tree = DiskTree::new(root_path.clone());
        let big_id = tree.insert_node(make_entry(
            "archive.7z",
            Some(tree.root),
            &root_path,
            false,
            1_000_000,
            "7z",
        ));
        let tiny_a = tree.insert_node(make_entry(
            "tiny_a.txt",
            Some(tree.root),
            &root_path,
            false,
            1_000,
            "txt",
        ));
        let tiny_b = tree.insert_node(make_entry(
            "tiny_b.log",
            Some(tree.root),
            &root_path,
            false,
            1_000,
            "log",
        ));
        // Zero-byte file should not produce NaN/Inf or break layout.
        tree.insert_node(make_entry(
            "empty.tmp",
            Some(tree.root),
            &root_path,
            false,
            0,
            "tmp",
        ));

        let bounds = RectBounds::new(25.0, 40.0, 1000.0, 500.0);
        let rects = layout_squarified(&tree, tree.root, bounds, 3, 2.0);
        assert_eq!(rects.len(), 3);
        assert_strict_partition(&rects, bounds);

        let by_id: HashMap<NodeId, &TreemapRect> = rects.iter().map(|r| (r.node_id, r)).collect();
        let big = by_id[&big_id];
        let ta = by_id[&tiny_a];
        let tb = by_id[&tiny_b];

        let expected_big_area = (bounds.area() as f64) * (1_000_000.0 / 1_002_000.0);
        let got_big_area = (big.w as f64) * (big.h as f64);
        assert!((got_big_area - expected_big_area).abs() < 5.0);
        assert!(ta.w > 0.0 && ta.h > 0.0);
        assert!(tb.w > 0.0 && tb.h > 0.0);
    }

    #[test]
    fn nested_directories_respect_parent_bounds_and_min_px() {
        let root_path = PathBuf::from("C:/nested");
        let mut tree = DiskTree::new(root_path.clone());

        let dir_a = tree.insert_node(make_entry("src", Some(tree.root), &root_path, true, 0, ""));
        let dir_b = tree.insert_node(make_entry(
            "assets",
            Some(tree.root),
            &root_path,
            true,
            0,
            "",
        ));

        let src_path = root_path.join("src");
        let a1 = tree.insert_node(make_entry(
            "main.rs",
            Some(dir_a),
            &src_path,
            false,
            600,
            "rs",
        ));
        let a2 = tree.insert_node(make_entry(
            "lib.rs",
            Some(dir_a),
            &src_path,
            false,
            400,
            "rs",
        ));

        let assets_path = root_path.join("assets");
        let b1 = tree.insert_node(make_entry(
            "logo.png",
            Some(dir_b),
            &assets_path,
            false,
            500,
            "png",
        ));
        let b2 = tree.insert_node(make_entry(
            "app.exe",
            Some(dir_b),
            &assets_path,
            false,
            500,
            "exe",
        ));

        let bounds = RectBounds::new(0.0, 0.0, 800.0, 600.0);

        // Depth 1 yields the two directory regions.
        let depth1 = layout_squarified(&tree, tree.root, bounds, 1, 2.0);
        assert_eq!(depth1.len(), 2);
        assert_strict_partition(&depth1, bounds);
        let dir_a_rect = depth1
            .iter()
            .find(|r| r.node_id == dir_a)
            .copied_or_cloned_must_exist();
        let dir_b_rect = depth1
            .iter()
            .find(|r| r.node_id == dir_b)
            .copied_or_cloned_must_exist();

        // Depth 2 subdivides each directory strictly within its depth-1 bounds.
        let depth2 = layout_squarified(&tree, tree.root, bounds, 2, 2.0);
        assert_eq!(depth2.len(), 4);
        assert_strict_partition(&depth2, bounds);

        for r in &depth2 {
            let parent_rect = if r.node_id == a1 || r.node_id == a2 {
                &dir_a_rect
            } else {
                assert!(r.node_id == b1 || r.node_id == b2);
                &dir_b_rect
            };
            assert!(
                r.x >= parent_rect.x
                    && r.y >= parent_rect.y
                    && r.x + r.w <= parent_rect.x + parent_rect.w
                    && r.y + r.h <= parent_rect.y + parent_rect.h,
                "child {r:?} escaped parent {parent_rect:?}"
            );
            assert_eq!(r.depth, 2);
        }

        // `min_px = 500.0` allows subdividing `800x600` root into `400x600` dirs,
        // then stops subdividing those `400x600` dirs because `400 < 500`.
        let coarse = layout_squarified(&tree, tree.root, bounds, 4, 500.0);
        assert_eq!(coarse.len(), 2);
        assert_strict_partition(&coarse, bounds);

        // `min_px = 700.0` stops subdivision immediately at `800x600` root (`600 < 700`).
        let root_only = layout_squarified(&tree, tree.root, bounds, 4, 700.0);
        assert_eq!(root_only.len(), 1);
        assert_eq!(root_only[0].node_id, tree.root);
        assert_strict_partition(&root_only, bounds);
    }

    #[test]
    fn hit_test_and_breadcrumbs_and_colors_work() {
        let root_path = PathBuf::from("C:/project");
        let mut tree = DiskTree::new(root_path.clone());
        let src_id = tree.insert_node(make_entry("src", Some(tree.root), &root_path, true, 0, ""));
        let src_path = root_path.join("src");
        let file_id = tree.insert_node(make_entry(
            "treemap.rs",
            Some(src_id),
            &src_path,
            false,
            700,
            "rs",
        ));
        let doc_id = tree.insert_node(make_entry(
            "README.md",
            Some(tree.root),
            &root_path,
            false,
            300,
            "md",
        ));

        let crumbs = breadcrumbs_for(&tree, file_id);
        assert_eq!(
            crumbs,
            vec![
                Breadcrumb {
                    node_id: tree.root,
                    label: "project".to_string(),
                },
                Breadcrumb {
                    node_id: src_id,
                    label: "src".to_string(),
                },
                Breadcrumb {
                    node_id: file_id,
                    label: "treemap.rs".to_string(),
                },
            ]
        );
        assert!(breadcrumbs_for(&tree, NodeId(404)).is_empty());

        let bounds = RectBounds::new(0.0, 0.0, 1000.0, 500.0);
        let rects = layout_squarified(&tree, tree.root, bounds, 3, 2.0);
        assert_eq!(rects.len(), 2);

        for r in &rects {
            let cx = r.x + r.w * 0.5;
            let cy = r.y + r.h * 0.5;
            let hit = hit_test(&rects, cx, cy);
            assert_eq!(hit.map(|h| h.node_id), Some(r.node_id));
        }

        // Outside bounds returns None.
        assert!(hit_test(&rects, -1.0, 10.0).is_none());
        assert!(hit_test(&rects, 1000.0, 10.0).is_none());
        assert!(hit_test(&rects, 10.0, 500.0).is_none());
        assert!(hit_test(&rects, f32::NAN, 10.0).is_none());

        // When nested rects coexist in a slice, deepest depth wins.
        let nested_sample = vec![
            TreemapRect {
                node_id: src_id,
                x: 0.0,
                y: 0.0,
                w: 700.0,
                h: 500.0,
                label: "src".to_string(),
                size_bytes: 700,
                depth: 1,
                category: FileCategory::Other,
                share_pct: 70.0,
            },
            TreemapRect {
                node_id: file_id,
                x: 0.0,
                y: 0.0,
                w: 700.0,
                h: 500.0,
                label: "treemap.rs".to_string(),
                size_bytes: 700,
                depth: 2,
                category: FileCategory::Code,
                share_pct: 70.0,
            },
            TreemapRect {
                node_id: doc_id,
                x: 700.0,
                y: 0.0,
                w: 300.0,
                h: 500.0,
                label: "README.md".to_string(),
                size_bytes: 300,
                depth: 1,
                category: FileCategory::Document,
                share_pct: 30.0,
            },
        ];
        assert_eq!(
            hit_test(&nested_sample, 100.0, 100.0).map(|r| r.node_id),
            Some(file_id)
        );
        assert_eq!(
            hit_test(&nested_sample, 800.0, 100.0).map(|r| r.node_id),
            Some(doc_id)
        );

        // Distinct colors for every FileCategory.
        let categories = FileCategory::ALL;
        let mut unique_colors = HashSet::new();
        for cat in categories {
            let rgba = category_color(cat);
            assert_eq!(rgba[3], 255);
            assert!(unique_colors.insert(rgba));
            let shaded = category_color_shaded(cat, 3);
            assert_eq!(shaded[3], 255);
            assert_eq!(category_color32(cat).a(), 255);
        }
    }

    #[test]
    fn readable_layout_collapses_micro_confetti_and_emits_folder_headers() {
        let root_path = PathBuf::from("C:/media_root");
        let mut tree = DiskTree::new(root_path.clone());
        let videos_id = tree.insert_node(make_entry(
            "Videos",
            Some(tree.root),
            &root_path,
            true,
            0,
            "",
        ));
        let videos_path = root_path.join("Videos");

        // 3 large MP4s + 120 tiny thumbnails -> should group tail cleanly without 120 micro-tiles.
        for i in 0..3 {
            tree.insert_node(make_entry(
                &format!("clip_{i}.mp4"),
                Some(videos_id),
                &videos_path,
                false,
                50_000,
                "mp4",
            ));
        }
        for i in 0..120 {
            tree.insert_node(make_entry(
                &format!("thumb_{i:03}.jpg"),
                Some(videos_id),
                &videos_path,
                false,
                50,
                "jpg",
            ));
        }

        // Another sibling folder so Videos is a nested container inside root.
        let vm_id = tree.insert_node(make_entry("wsl", Some(tree.root), &root_path, true, 0, ""));
        tree.insert_node(make_entry(
            "ext4.vhdx",
            Some(vm_id),
            &root_path.join("wsl"),
            false,
            100_000,
            "vhdx",
        ));

        let bounds = RectBounds::new(0.0, 0.0, 900.0, 520.0);
        let (rects, containers) =
            layout_squarified_with_containers(&tree, tree.root, bounds, 3, 14.0);

        assert!(containers
            .iter()
            .any(|c| c.node_id == videos_id && c.category == FileCategory::Media));
        assert!(containers
            .iter()
            .any(|c| c.node_id == vm_id && c.category == FileCategory::Archive));
        assert!(
            rects.len() <= 10,
            "expected micro-tile collapse, got {} rects",
            rects.len()
        );
        assert!(
            rects.iter().any(|r| r.label.contains("smaller")),
            "expected grouped tail tile label"
        );

        // Clicking inside the Videos/ header strip resolves to Videos.
        let vc = containers.iter().find(|c| c.node_id == videos_id).unwrap();
        let hit = hit_test_with_containers(&rects, &containers, vc.x + 10.0, vc.y + 4.0);
        assert_eq!(hit, Some(videos_id));
    }

    #[test]
    fn treemap_layout_and_hogs_stay_sub_5ms_on_100k_tree() {
        let root_path = PathBuf::from("C:/huge");
        let mut tree = DiskTree::new(root_path.clone());
        let target_nodes = 100_000usize;
        tree.nodes.reserve(target_nodes);
        tree.path_to_id.reserve(target_nodes);

        // Build a balanced 100,000-node tree: 20 top dirs x 25 subdirs x ~199 files.
        let cats = [
            FileCategory::Code,
            FileCategory::Media,
            FileCategory::Archive,
            FileCategory::Document,
            FileCategory::Executable,
        ];
        let mut total_size = 0u64;
        let mut total_files = 0u64;
        let mut total_dirs = 0u64;

        for t in 0..20usize {
            let t_cat = cats[t % cats.len()];
            let t_path = root_path.join(format!("top_{t:02}"));
            let t_id = tree.insert_node(FileEntry {
                id: NodeId(0),
                name: format!("top_{t:02}"),
                path: t_path.clone(),
                parent: Some(tree.root),
                is_dir: true,
                size_bytes: 0,
                allocated_bytes: 0,
                modified_unix: 0,
                extension: String::new(),
                category: t_cat,
                children: Vec::new(),
                file_count: 0,
                dir_count: 0,
            });
            let mut t_size = 0u64;
            let mut t_files = 0u64;
            let mut t_dirs = 0u64;

            for s in 0..25usize {
                let s_path = t_path.join(format!("sub_{s:02}"));
                let s_id = tree.insert_node(FileEntry {
                    id: NodeId(0),
                    name: format!("sub_{s:02}"),
                    path: s_path.clone(),
                    parent: Some(t_id),
                    is_dir: true,
                    size_bytes: 0,
                    allocated_bytes: 0,
                    modified_unix: 0,
                    extension: String::new(),
                    category: t_cat,
                    children: Vec::new(),
                    file_count: 0,
                    dir_count: 0,
                });
                let mut s_size = 0u64;
                let mut s_files = 0u64;
                for f in 0..199usize {
                    let f_size = ((t + 1) * (s + 1) * (f + 1)) as u64 * 1024;
                    let f_id = NodeId(tree.nodes.len());
                    tree.nodes.push(FileEntry {
                        id: f_id,
                        name: format!("f_{f:03}.bin"),
                        path: PathBuf::new(),
                        parent: Some(s_id),
                        is_dir: false,
                        size_bytes: f_size,
                        allocated_bytes: f_size,
                        modified_unix: 0,
                        extension: "bin".to_string(),
                        category: t_cat,
                        children: Vec::new(),
                        file_count: 1,
                        dir_count: 0,
                    });
                    tree.nodes[s_id.0].children.push(f_id);
                    s_size += f_size;
                    s_files += 1;
                }
                let s_node = tree.get_mut(s_id).unwrap();
                s_node.size_bytes = s_size;
                s_node.allocated_bytes = s_size;
                s_node.file_count = s_files;
                t_size += s_size;
                t_files += s_files;
                t_dirs += 1;
            }
            let t_node = tree.get_mut(t_id).unwrap();
            t_node.size_bytes = t_size;
            t_node.allocated_bytes = t_size;
            t_node.file_count = t_files;
            t_node.dir_count = t_dirs;
            total_size += t_size;
            total_files += t_files;
            total_dirs += 1 + t_dirs;
        }
        let root_node = tree.get_mut(tree.root).unwrap();
        root_node.size_bytes = total_size;
        root_node.allocated_bytes = total_size;
        root_node.file_count = total_files;
        root_node.dir_count = total_dirs;
        root_node.category = FileCategory::Executable;
        tree.precomputed_rollups = true;

        assert!(tree.len() >= 100_000, "got {} nodes", tree.len());

        let bounds = RectBounds::new(0.0, 0.0, 1200.0, 700.0);
        let start = std::time::Instant::now();
        let (rects, containers) =
            layout_squarified_with_containers(&tree, tree.root, bounds, 3, MIN_READABLE_TILE_PX);
        let hogs = crate::ui::treemap_view::top_space_hogs(&tree, tree.root, 5);
        let elapsed = start.elapsed();

        assert!(!rects.is_empty());
        assert!(!containers.is_empty());
        assert_eq!(hogs.len(), 5);
        assert!(
            elapsed.as_millis() < 20,
            "100k-node treemap layout + top_space_hogs took {:?} (must be < 20 ms, target < 5 ms)",
            elapsed
        );
        eprintln!(
            "[bench] 100k-node ({} nodes) layout + top_space_hogs: {:.3} ms ({} rects, {} containers)",
            tree.len(),
            elapsed.as_secs_f64() * 1000.0,
            rects.len(),
            containers.len()
        );
    }

    trait MustExistExt<'a> {
        fn copied_or_cloned_must_exist(self) -> TreemapRect;
    }

    impl<'a> MustExistExt<'a> for Option<&'a TreemapRect> {
        fn copied_or_cloned_must_exist(self) -> TreemapRect {
            match self {
                Some(r) => r.clone(),
                None => panic!("expected TreemapRect to exist"),
            }
        }
    }
}
