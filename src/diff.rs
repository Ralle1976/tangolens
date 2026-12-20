//! Pure-Rust dual-directory comparison engine and JSON-backed [`BookmarksStore`].

use crate::types::{
    BookmarkEntry, BookmarkKind, CompareSummary, DiffEntry, DiffSideMeta, DiffStatus, DiskTree,
    FolderSyncPlan, NodeId, SyncActionKind,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Classification of a relative entry across left and right directory trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiffClassification {
    OnlyLeft,
    OnlyRight,
    ModifiedLeftNewer,
    ModifiedRightNewer,
    SizeDiffers,
    Identical,
}

impl DiffClassification {
    /// Short human-readable label for diff tables and reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::OnlyLeft => "Only Left",
            Self::OnlyRight => "Only Right",
            Self::ModifiedLeftNewer => "Modified (Left Newer)",
            Self::ModifiedRightNewer => "Modified (Right Newer)",
            Self::SizeDiffers => "Size Differs",
            Self::Identical => "Identical",
        }
    }

    /// Convert to the shared UI [`DiffStatus`] enum.
    pub const fn to_diff_status(self) -> DiffStatus {
        match self {
            Self::OnlyLeft => DiffStatus::OnlyLeft,
            Self::OnlyRight => DiffStatus::OnlyRight,
            Self::ModifiedLeftNewer => DiffStatus::NewerLeft,
            Self::ModifiedRightNewer => DiffStatus::NewerRight,
            Self::SizeDiffers => DiffStatus::SizeMismatch,
            Self::Identical => DiffStatus::Identical,
        }
    }
}

impl From<DiffClassification> for DiffStatus {
    fn from(value: DiffClassification) -> Self {
        value.to_diff_status()
    }
}

/// Single compared relative path row produced by [`compare_directories`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffItem {
    pub relative_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub classification: DiffClassification,
    pub left: Option<DiffSideMeta>,
    pub right: Option<DiffSideMeta>,
    /// Signed size difference (`left_bytes - right_bytes`) for mirroring Left -> Right.
    pub left_to_right_delta_bytes: i64,
    /// Bytes transferred by a sync action for this entry (`0` when [`DiffClassification::Identical`]).
    pub sync_transfer_bytes: u64,
    pub planned_action: SyncActionKind,
}

impl DiffItem {
    /// Convert this diff row into the shared [`DiffEntry`] contract.
    pub fn to_diff_entry(&self) -> DiffEntry {
        DiffEntry {
            relative_path: self.relative_path.clone(),
            name: self.name.clone(),
            is_dir: self.is_dir,
            status: self.classification.to_diff_status(),
            left: self.left.clone(),
            right: self.right.clone(),
            planned_action: self.planned_action,
        }
    }
}

/// Aggregate result and net sync byte deltas returned by [`compare_directories`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DirectoryDiffSummary {
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub entries: Vec<DiffItem>,
    pub only_left_count: usize,
    pub only_right_count: usize,
    pub modified_left_newer_count: usize,
    pub modified_right_newer_count: usize,
    pub size_differs_count: usize,
    pub identical_count: usize,
    pub left_total_bytes: u64,
    pub right_total_bytes: u64,
    /// Bytes copied/overwritten from Left to Right (`OnlyLeft` + `ModifiedLeftNewer`).
    pub left_to_right_transfer_bytes: u64,
    /// Bytes copied/overwritten from Right to Left (`OnlyRight` + `ModifiedRightNewer`).
    pub right_to_left_transfer_bytes: u64,
    /// Max-side bytes involved in `SizeDiffers` conflicts (same timestamp, differing size).
    pub size_differs_bytes: u64,
    /// Total bytes transferred for a bidirectional newest-wins sync (`L->R + R->L`).
    pub total_sync_transfer_bytes: u64,
    /// Signed total difference (`left_total_bytes - right_total_bytes`).
    pub net_byte_delta: i64,
    /// Net byte change on the Right tree after bidirectional newest-wins sync.
    pub net_sync_right_delta_bytes: i64,
    /// Net byte change on the Left tree after bidirectional newest-wins sync.
    pub net_sync_left_delta_bytes: i64,
}

impl DirectoryDiffSummary {
    /// Total number of compared relative paths.
    pub fn total_entries(&self) -> usize {
        self.entries.len()
    }

    /// Number of entries that are not [`DiffClassification::Identical`].
    pub fn difference_count(&self) -> usize {
        self.entries.len().saturating_sub(self.identical_count)
    }

    /// Convert aggregate metrics into the shared [`CompareSummary`] contract.
    pub fn to_compare_summary(&self) -> CompareSummary {
        CompareSummary {
            only_left: self.only_left_count,
            only_right: self.only_right_count,
            newer_left: self.modified_left_newer_count,
            newer_right: self.modified_right_newer_count,
            size_mismatch: self.size_differs_count,
            identical: self.identical_count,
            total_transfer_bytes: self.total_sync_transfer_bytes,
        }
    }

    /// Materialize a [`FolderSyncPlan`] from this comparison summary.
    pub fn to_sync_plan(&self, dry_run: bool) -> FolderSyncPlan {
        FolderSyncPlan {
            left_root: self.left_root.clone(),
            right_root: self.right_root.clone(),
            entries: self.entries.iter().map(DiffItem::to_diff_entry).collect(),
            summary: self.to_compare_summary(),
            dry_run,
        }
    }
}

#[derive(Debug, Clone)]
struct CollectedEntry {
    relative_path: PathBuf,
    name: String,
    meta: DiffSideMeta,
}

/// Recursively compare two directory subtrees inside `left_tree` and `right_tree`.
///
/// Every relative file path beneath `left_root` and `right_root` is classified into one of:
/// `OnlyLeft`, `OnlyRight`, `ModifiedLeftNewer`, `ModifiedRightNewer`, `SizeDiffers`, or `Identical`,
/// with deterministic ordering and exact net sync byte deltas.
pub fn compare_directories(
    left_tree: &DiskTree,
    left_root: &Path,
    right_tree: &DiskTree,
    right_root: &Path,
) -> DirectoryDiffSummary {
    compare_directories_inner(left_tree, left_root, right_tree, right_root, true)
}

/// Non-recursive top-level comparison of direct file children under `left_root` and `right_root`.
pub fn compare_directories_top_level(
    left_tree: &DiskTree,
    left_root: &Path,
    right_tree: &DiskTree,
    right_root: &Path,
) -> DirectoryDiffSummary {
    compare_directories_inner(left_tree, left_root, right_tree, right_root, false)
}

fn compare_directories_inner(
    left_tree: &DiskTree,
    left_root: &Path,
    right_tree: &DiskTree,
    right_root: &Path,
    recursive: bool,
) -> DirectoryDiffSummary {
    let left_map = collect_entries(left_tree, left_root, recursive);
    let right_map = collect_entries(right_tree, right_root, recursive);

    let mut all_keys: BTreeMap<String, ()> = BTreeMap::new();
    for key in left_map.keys() {
        all_keys.insert(key.clone(), ());
    }
    for key in right_map.keys() {
        all_keys.insert(key.clone(), ());
    }

    let mut summary = DirectoryDiffSummary {
        left_root: left_root.to_path_buf(),
        right_root: right_root.to_path_buf(),
        entries: Vec::with_capacity(all_keys.len()),
        ..Default::default()
    };

    for key in all_keys.keys() {
        let left_opt = left_map.get(key);
        let right_opt = right_map.get(key);

        let item = match (left_opt, right_opt) {
            (Some(l), None) => {
                summary.only_left_count += 1;
                summary.left_total_bytes =
                    summary.left_total_bytes.saturating_add(l.meta.size_bytes);
                summary.left_to_right_transfer_bytes = summary
                    .left_to_right_transfer_bytes
                    .saturating_add(l.meta.size_bytes);
                let delta = u64_to_i64_sat(l.meta.size_bytes);
                summary.net_sync_right_delta_bytes =
                    summary.net_sync_right_delta_bytes.saturating_add(delta);

                DiffItem {
                    relative_path: l.relative_path.clone(),
                    name: l.name.clone(),
                    is_dir: l.meta.is_dir,
                    classification: DiffClassification::OnlyLeft,
                    left: Some(l.meta.clone()),
                    right: None,
                    left_to_right_delta_bytes: delta,
                    sync_transfer_bytes: l.meta.size_bytes,
                    planned_action: SyncActionKind::CopyLeftToRight,
                }
            }
            (None, Some(r)) => {
                summary.only_right_count += 1;
                summary.right_total_bytes =
                    summary.right_total_bytes.saturating_add(r.meta.size_bytes);
                summary.right_to_left_transfer_bytes = summary
                    .right_to_left_transfer_bytes
                    .saturating_add(r.meta.size_bytes);
                let r_pos = u64_to_i64_sat(r.meta.size_bytes);
                summary.net_sync_left_delta_bytes =
                    summary.net_sync_left_delta_bytes.saturating_add(r_pos);

                DiffItem {
                    relative_path: r.relative_path.clone(),
                    name: r.name.clone(),
                    is_dir: r.meta.is_dir,
                    classification: DiffClassification::OnlyRight,
                    left: None,
                    right: Some(r.meta.clone()),
                    left_to_right_delta_bytes: signed_diff(0, r.meta.size_bytes),
                    sync_transfer_bytes: r.meta.size_bytes,
                    planned_action: SyncActionKind::CopyRightToLeft,
                }
            }
            (Some(l), Some(r)) => {
                summary.left_total_bytes =
                    summary.left_total_bytes.saturating_add(l.meta.size_bytes);
                summary.right_total_bytes =
                    summary.right_total_bytes.saturating_add(r.meta.size_bytes);

                let l_to_r_delta = signed_diff(l.meta.size_bytes, r.meta.size_bytes);
                let (classification, transfer_bytes, planned_action) =
                    classify_pair(&l.meta, &r.meta);

                match classification {
                    DiffClassification::ModifiedLeftNewer => {
                        summary.modified_left_newer_count += 1;
                        summary.left_to_right_transfer_bytes = summary
                            .left_to_right_transfer_bytes
                            .saturating_add(l.meta.size_bytes);
                        summary.net_sync_right_delta_bytes = summary
                            .net_sync_right_delta_bytes
                            .saturating_add(l_to_r_delta);
                    }
                    DiffClassification::ModifiedRightNewer => {
                        summary.modified_right_newer_count += 1;
                        summary.right_to_left_transfer_bytes = summary
                            .right_to_left_transfer_bytes
                            .saturating_add(r.meta.size_bytes);
                        let r_to_l_delta = signed_diff(r.meta.size_bytes, l.meta.size_bytes);
                        summary.net_sync_left_delta_bytes = summary
                            .net_sync_left_delta_bytes
                            .saturating_add(r_to_l_delta);
                    }
                    DiffClassification::SizeDiffers => {
                        summary.size_differs_count += 1;
                        summary.size_differs_bytes = summary
                            .size_differs_bytes
                            .saturating_add(l.meta.size_bytes.max(r.meta.size_bytes));
                    }
                    DiffClassification::Identical => {
                        summary.identical_count += 1;
                    }
                    DiffClassification::OnlyLeft | DiffClassification::OnlyRight => {}
                }

                DiffItem {
                    relative_path: l.relative_path.clone(),
                    name: l.name.clone(),
                    is_dir: l.meta.is_dir && r.meta.is_dir,
                    classification,
                    left: Some(l.meta.clone()),
                    right: Some(r.meta.clone()),
                    left_to_right_delta_bytes: l_to_r_delta,
                    sync_transfer_bytes: transfer_bytes,
                    planned_action,
                }
            }
            (None, None) => continue,
        };

        summary.entries.push(item);
    }

    summary.total_sync_transfer_bytes = summary
        .left_to_right_transfer_bytes
        .saturating_add(summary.right_to_left_transfer_bytes);
    summary.net_byte_delta = signed_diff(summary.left_total_bytes, summary.right_total_bytes);

    summary
}

fn classify_pair(
    left: &DiffSideMeta,
    right: &DiffSideMeta,
) -> (DiffClassification, u64, SyncActionKind) {
    if left.modified_unix > right.modified_unix {
        (
            DiffClassification::ModifiedLeftNewer,
            left.size_bytes,
            SyncActionKind::OverwriteRight,
        )
    } else if right.modified_unix > left.modified_unix {
        (
            DiffClassification::ModifiedRightNewer,
            right.size_bytes,
            SyncActionKind::OverwriteLeft,
        )
    } else if left.size_bytes != right.size_bytes || left.is_dir != right.is_dir {
        (
            DiffClassification::SizeDiffers,
            left.size_bytes.max(right.size_bytes),
            SyncActionKind::Skip,
        )
    } else {
        (DiffClassification::Identical, 0, SyncActionKind::Skip)
    }
}

fn collect_entries(
    tree: &DiskTree,
    root_path: &Path,
    recursive: bool,
) -> BTreeMap<String, CollectedEntry> {
    let mut result = BTreeMap::new();
    let Some(root_id) = resolve_tree_path(tree, root_path) else {
        return result;
    };
    let Some(root_entry) = tree.get(root_id) else {
        return result;
    };
    if !root_entry.is_dir {
        return result;
    }

    let mut visited = HashSet::new();
    visited.insert(root_id.0);

    // Stack stores (node_id, relative_segments).
    let mut stack: Vec<(NodeId, Vec<String>)> = root_entry
        .children
        .iter()
        .rev()
        .map(|&child_id| (child_id, Vec::new()))
        .collect();

    while let Some((node_id, parent_segments)) = stack.pop() {
        if !visited.insert(node_id.0) {
            continue;
        }
        let Some(entry) = tree.get(node_id) else {
            continue;
        };

        let mut segments = parent_segments;
        segments.push(entry.name.clone());

        if entry.is_dir {
            if recursive {
                for &child_id in entry.children.iter().rev() {
                    stack.push((child_id, segments.clone()));
                }
            }
            continue;
        }

        let key = segments.join("/");
        let mut relative_path = PathBuf::new();
        for seg in &segments {
            relative_path.push(seg);
        }

        result.insert(
            key,
            CollectedEntry {
                relative_path,
                name: entry.name.clone(),
                meta: DiffSideMeta {
                    full_path: entry.path.clone(),
                    size_bytes: entry.size_bytes,
                    modified_unix: entry.modified_unix,
                    is_dir: false,
                },
            },
        );
    }

    result
}

fn resolve_tree_path(tree: &DiskTree, dir_path: &Path) -> Option<NodeId> {
    if let Some(id) = tree.find_by_path(dir_path) {
        return Some(id);
    }
    let raw = dir_path.to_string_lossy();
    if raw.ends_with('\\') || raw.ends_with('/') {
        let trimmed = raw.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() {
            if let Some(id) = tree.find_by_path(Path::new(trimmed)) {
                return Some(id);
            }
        }
    } else if raw.ends_with(':') {
        if let Some(id) = tree.find_by_path(Path::new(&format!("{raw}\\"))) {
            return Some(id);
        }
    }

    let normalized_target = normalize_path_slashes(&raw);
    tree.nodes
        .iter()
        .find(|node| normalize_path_slashes(&node.path.to_string_lossy()) == normalized_target)
        .map(|node| node.id)
}

fn normalize_path_slashes(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    if trimmed.ends_with(':') {
        format!("{trimmed}/")
    } else if trimmed.is_empty() && unified.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

#[inline]
fn u64_to_i64_sat(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[inline]
fn signed_diff(left: u64, right: u64) -> i64 {
    let diff = i128::from(left) - i128::from(right);
    diff.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Persistent collection of pinned drives, quick-access folders, and custom bookmarks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarksStore {
    pub entries: Vec<BookmarkEntry>,
    pub next_id: u64,
}

impl Default for BookmarksStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BookmarksStore {
    /// Create an empty [`BookmarksStore`] starting IDs at `1`.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_id: 1,
        }
    }

    /// Construct a store from pre-existing entries, advancing `next_id` past the highest ID.
    pub fn with_entries(entries: Vec<BookmarkEntry>) -> Self {
        let max_id = entries.iter().map(|e| e.id).max().unwrap_or(0);
        Self {
            entries,
            next_id: max_id.saturating_add(1).max(1),
        }
    }

    /// Slice view of all stored bookmarks.
    pub fn entries(&self) -> &[BookmarkEntry] {
        &self.entries
    }

    /// Add a new bookmark (allocating a monotonic `id`) and return its assigned ID.
    pub fn add(
        &mut self,
        label: impl Into<String>,
        path: PathBuf,
        kind: BookmarkKind,
        pinned: bool,
    ) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        self.entries.push(BookmarkEntry {
            id,
            label: label.into(),
            path,
            kind,
            pinned,
        });
        id
    }

    /// Remove the bookmark matching `id`, returning `true` if an entry was removed.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        self.entries.len() != before
    }

    /// Toggle `pinned` for bookmark `id`, returning the new state if found.
    pub fn toggle_pin(&mut self, id: u64) -> Option<bool> {
        let entry = self.entries.iter_mut().find(|entry| entry.id == id)?;
        entry.pinned = !entry.pinned;
        Some(entry.pinned)
    }

    /// Look up the first bookmark matching `path`.
    pub fn find_by_path(&self, path: &Path) -> Option<&BookmarkEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }

    /// Serialize this store to deterministic, pretty-printed JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n  \"version\": 1,\n");
        out.push_str(&format!("  \"next_id\": {},\n", self.next_id));
        out.push_str("  \"entries\": [");

        if self.entries.is_empty() {
            out.push_str("]\n}\n");
            return out;
        }

        out.push('\n');
        for (idx, entry) in self.entries.iter().enumerate() {
            out.push_str("    {\n");
            out.push_str(&format!("      \"id\": {},\n", entry.id));
            out.push_str(&format!(
                "      \"label\": \"{}\",\n",
                escape_json_str(&entry.label)
            ));
            out.push_str(&format!(
                "      \"path\": \"{}\",\n",
                escape_json_str(&entry.path.to_string_lossy())
            ));
            out.push_str(&format!(
                "      \"kind\": \"{}\",\n",
                bookmark_kind_as_str(entry.kind)
            ));
            out.push_str(&format!("      \"pinned\": {}\n", entry.pinned));
            if idx + 1 < self.entries.len() {
                out.push_str("    },\n");
            } else {
                out.push_str("    }\n");
            }
        }
        out.push_str("  ]\n}\n");
        out
    }

    /// Deserialize a [`BookmarksStore`] from JSON (accepting either `{"entries": [...]}` or `[...]`).
    pub fn from_json(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("Bookmarks JSON input is empty".to_string());
        }

        let value = JsonParser::new(trimmed).parse()?;
        let (entries_val, explicit_next_id) = match value {
            JsonValue::Object(mut map) => {
                let next_id = match map.remove("next_id") {
                    Some(v) => Some(v.as_u64("next_id")?),
                    None => None,
                };
                let entries = map
                    .remove("entries")
                    .ok_or_else(|| "Missing 'entries' array in bookmarks JSON".to_string())?;
                (entries, next_id)
            }
            JsonValue::Array(_) => (value, None),
            _ => {
                return Err(
                    "Expected JSON object with 'entries' or top-level JSON array".to_string(),
                )
            }
        };

        let raw_entries = match entries_val {
            JsonValue::Array(arr) => arr,
            _ => return Err("'entries' must be a JSON array".to_string()),
        };

        let mut entries = Vec::with_capacity(raw_entries.len());
        for (idx, item) in raw_entries.into_iter().enumerate() {
            let mut obj = match item {
                JsonValue::Object(m) => m,
                _ => {
                    return Err(format!(
                        "Bookmark entry at index {idx} must be a JSON object"
                    ))
                }
            };

            let id = obj
                .remove("id")
                .ok_or_else(|| format!("Bookmark entry {idx} missing 'id'"))?
                .as_u64("id")?;
            let label = obj
                .remove("label")
                .ok_or_else(|| format!("Bookmark entry {idx} missing 'label'"))?
                .as_string("label")?;
            let path_str = obj
                .remove("path")
                .ok_or_else(|| format!("Bookmark entry {idx} missing 'path'"))?
                .as_string("path")?;
            let kind_str = obj
                .remove("kind")
                .ok_or_else(|| format!("Bookmark entry {idx} missing 'kind'"))?
                .as_string("kind")?;
            let kind = bookmark_kind_from_str(&kind_str)?;
            let pinned = obj
                .remove("pinned")
                .ok_or_else(|| format!("Bookmark entry {idx} missing 'pinned'"))?
                .as_bool("pinned")?;

            entries.push(BookmarkEntry {
                id,
                label,
                path: PathBuf::from(path_str),
                kind,
                pinned,
            });
        }

        let mut store = Self::with_entries(entries);
        if let Some(next_id) = explicit_next_id {
            store.next_id = store.next_id.max(next_id);
        }
        Ok(store)
    }

    /// Persist this store as JSON to `path`, creating parent directories when needed.
    pub fn save_to_file(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(path, self.to_json().as_bytes())
    }

    /// Load a [`BookmarksStore`] from a JSON file at `path`.
    pub fn load_from_file(path: &Path) -> io::Result<Self> {
        let raw = fs::read_to_string(path)?;
        Self::from_json(&raw).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
    }

    /// Load from `path`, returning an empty [`BookmarksStore`] when the file does not exist yet.
    pub fn load_or_default(path: &Path) -> io::Result<Self> {
        match Self::load_from_file(path) {
            Ok(store) => Ok(store),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::new()),
            Err(err) => Err(err),
        }
    }
}

fn bookmark_kind_as_str(kind: BookmarkKind) -> &'static str {
    match kind {
        BookmarkKind::Drive => "Drive",
        BookmarkKind::QuickAccess => "QuickAccess",
        BookmarkKind::Custom => "Custom",
    }
}

fn bookmark_kind_from_str(raw: &str) -> Result<BookmarkKind, String> {
    match raw {
        "Drive" | "drive" => Ok(BookmarkKind::Drive),
        "QuickAccess" | "quick_access" | "quickaccess" => Ok(BookmarkKind::QuickAccess),
        "Custom" | "custom" => Ok(BookmarkKind::Custom),
        other => Err(format!("Unknown BookmarkKind '{other}'")),
    }
}

fn escape_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

#[allow(clippy::wrong_self_convention)]
impl JsonValue {
    fn as_u64(self, field: &str) -> Result<u64, String> {
        match self {
            JsonValue::Number(raw) => raw
                .parse::<u64>()
                .map_err(|_| format!("Field '{field}' must be an unsigned integer, got '{raw}'")),
            _ => Err(format!("Field '{field}' must be a number")),
        }
    }

    fn as_string(self, field: &str) -> Result<String, String> {
        match self {
            JsonValue::String(s) => Ok(s),
            _ => Err(format!("Field '{field}' must be a string")),
        }
    }

    fn as_bool(self, field: &str) -> Result<bool, String> {
        match self {
            JsonValue::Bool(b) => Ok(b),
            _ => Err(format!("Field '{field}' must be a boolean")),
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn parse(mut self) -> Result<JsonValue, String> {
        let value = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("Trailing characters at byte offset {}", self.pos));
        }
        Ok(value)
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b) if b == b'-' || b.is_ascii_digit() => self.parse_number(),
            Some(b) => Err(format!(
                "Unexpected byte '{}' at offset {}",
                b as char, self.pos
            )),
            None => Err("Unexpected end of JSON input".to_string()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("Invalid JSON literal at offset {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }

        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(format!("Expected object key string at offset {}", self.pos));
            }
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("Expected ':' after key at offset {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);

            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(format!("Expected ',' or '}}' at offset {}", self.pos)),
            }
        }
        Ok(JsonValue::Object(map))
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }

        loop {
            let val = self.parse_value()?;
            items.push(val);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(format!("Expected ',' or ']' at offset {}", self.pos)),
            }
        }
        Ok(JsonValue::Array(items))
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return Err(format!("Invalid number at offset {start}"));
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "Invalid UTF-8 in JSON number".to_string())?;
        Ok(JsonValue::Number(raw.to_string()))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self
                    .bytes
                    .get(self.pos)
                    .copied()
                    .ok_or_else(|| "Unterminated string escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(
                                    "Unpaired UTF-16 high surrogate in JSON string".to_string()
                                );
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(
                                    "Invalid UTF-16 low surrogate in JSON string".to_string()
                                );
                            }
                            let combined = 0x10000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00));
                            let ch = char::from_u32(combined).ok_or_else(|| {
                                "Invalid Unicode scalar in JSON string".to_string()
                            })?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                "Invalid Unicode scalar in JSON string".to_string()
                            })?;
                            out.push(ch);
                        }
                    }
                    other => {
                        return Err(format!(
                            "Unsupported escape '\\{}' in JSON string",
                            other as char
                        ));
                    }
                }
            } else if b < 0x20 {
                return Err(format!("Unescaped control byte 0x{b:02x} in JSON string"));
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "Invalid UTF-8 in JSON string".to_string())?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or_else(|| "Unexpected EOF".to_string())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("Unterminated JSON string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "Truncated \\uXXXX escape in JSON string".to_string())?;
        let hex = std::str::from_utf8(slice)
            .map_err(|_| "Invalid UTF-8 in \\uXXXX escape".to_string())?;
        let val = u16::from_str_radix(hex, 16)
            .map_err(|_| format!("Invalid hex digits '{hex}' in \\uXXXX escape"))?;
        self.pos += 4;
        Ok(val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, FileEntry};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn add_dir(tree: &mut DiskTree, parent: NodeId, name: &str) -> NodeId {
        let parent_path = tree.get(parent).unwrap().path.clone();
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path: parent_path.join(name),
            parent: Some(parent),
            is_dir: true,
            size_bytes: 0,
            allocated_bytes: 0,
            modified_unix: 0,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 0,
            dir_count: 0,
        })
    }

    fn add_file(
        tree: &mut DiskTree,
        parent: NodeId,
        name: &str,
        size_bytes: u64,
        modified_unix: i64,
    ) -> NodeId {
        let parent_path = tree.get(parent).unwrap().path.clone();
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path: parent_path.join(name),
            parent: Some(parent),
            is_dir: false,
            size_bytes,
            allocated_bytes: size_bytes,
            modified_unix,
            category: FileCategory::from_extension(&ext),
            extension: ext,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        })
    }

    #[test]
    fn compare_directories_classifies_nested_matching_mismatching_and_missing_files() {
        let left_root = PathBuf::from("C:\\sync\\left");
        let right_root = PathBuf::from("C:\\sync\\right");

        let mut left = DiskTree::new(left_root.clone());
        let mut right = DiskTree::new(right_root.clone());

        let l_root = left.root;
        let r_root = right.root;

        // Top-level files
        add_file(&mut left, l_root, "identical.txt", 100, 1_700_000_000);
        add_file(&mut right, r_root, "identical.txt", 100, 1_700_000_000);

        add_file(&mut left, l_root, "only_left.bin", 250, 1_700_000_010);
        add_file(&mut right, r_root, "only_right.bin", 400, 1_700_000_020);

        // Nested subdirectories
        let l_sub = add_dir(&mut left, l_root, "src");
        let r_sub = add_dir(&mut right, r_root, "src");

        // ModifiedLeftNewer: L=500 @ 200, R=300 @ 100
        add_file(&mut left, l_sub, "newer_left.rs", 500, 200);
        add_file(&mut right, r_sub, "newer_left.rs", 300, 100);

        // ModifiedRightNewer: L=150 @ 100, R=350 @ 200
        add_file(&mut left, l_sub, "newer_right.rs", 150, 100);
        add_file(&mut right, r_sub, "newer_right.rs", 350, 200);

        // Deeply nested SizeDiffers (same mtime, different size) + missing nested file
        let l_deep = add_dir(&mut left, l_sub, "nested");
        let r_deep = add_dir(&mut right, r_sub, "nested");

        add_file(&mut left, l_deep, "config.json", 600, 500);
        add_file(&mut right, r_deep, "config.json", 550, 500);

        let l_only_dir = add_dir(&mut left, l_deep, "extra");
        add_file(&mut left, l_only_dir, "notes.md", 120, 600);

        let summary = compare_directories(&left, &left_root, &right, &right_root);

        assert_eq!(summary.total_entries(), 7);
        assert_eq!(summary.identical_count, 1);
        assert_eq!(summary.only_left_count, 2);
        assert_eq!(summary.only_right_count, 1);
        assert_eq!(summary.modified_left_newer_count, 1);
        assert_eq!(summary.modified_right_newer_count, 1);
        assert_eq!(summary.size_differs_count, 1);
        assert_eq!(summary.difference_count(), 6);

        // Left total: 100 + 250 + 500 + 150 + 600 + 120 = 1720
        // Right total: 100 + 400 + 300 + 350 + 550 = 1700
        assert_eq!(summary.left_total_bytes, 1720);
        assert_eq!(summary.right_total_bytes, 1700);
        assert_eq!(summary.net_byte_delta, 20);

        // L -> R transfers: only_left.bin (250) + newer_left.rs (500) + extra/notes.md (120) = 870
        assert_eq!(summary.left_to_right_transfer_bytes, 870);
        // R -> L transfers: only_right.bin (400) + newer_right.rs (350) = 750
        assert_eq!(summary.right_to_left_transfer_bytes, 750);
        assert_eq!(summary.size_differs_bytes, 600);
        assert_eq!(summary.total_sync_transfer_bytes, 1620);

        // Right net sync delta: +250 + (500 - 300) + 120 = +570
        assert_eq!(summary.net_sync_right_delta_bytes, 570);
        // Left net sync delta: +400 + (350 - 150) = +600
        assert_eq!(summary.net_sync_left_delta_bytes, 600);

        let by_rel = |rel: &str| {
            summary
                .entries
                .iter()
                .find(|item| item.relative_path == Path::new(rel))
                .unwrap_or_else(|| panic!("missing diff row for {rel}"))
        };

        assert_eq!(
            by_rel("identical.txt").classification,
            DiffClassification::Identical
        );
        assert_eq!(
            by_rel("only_left.bin").classification,
            DiffClassification::OnlyLeft
        );
        assert_eq!(
            by_rel("only_right.bin").classification,
            DiffClassification::OnlyRight
        );
        assert_eq!(
            by_rel("src/newer_left.rs").classification,
            DiffClassification::ModifiedLeftNewer
        );
        assert_eq!(
            by_rel("src/newer_right.rs").classification,
            DiffClassification::ModifiedRightNewer
        );
        assert_eq!(
            by_rel("src/nested/config.json").classification,
            DiffClassification::SizeDiffers
        );
        assert_eq!(
            by_rel("src/nested/extra/notes.md").classification,
            DiffClassification::OnlyLeft
        );

        let plan = summary.to_sync_plan(true);
        assert!(plan.dry_run);
        assert_eq!(plan.summary.only_left, 2);
        assert_eq!(plan.summary.size_mismatch, 1);
        assert_eq!(plan.summary.total_transfer_bytes, 1620);
    }

    #[test]
    fn compare_directories_handles_subroot_slash_variants_and_missing_roots() {
        let workspace = PathBuf::from("C:\\workspace");
        let mut left = DiskTree::new(workspace.clone());
        let l_root = left.root;
        let sub_a = add_dir(&mut left, l_root, "alpha");
        add_file(&mut left, sub_a, "report.pdf", 2048, 42);

        let right = DiskTree::new(PathBuf::from("D:\\backup"));

        // Slash variant on left_root and missing subroot on right_tree.
        let summary = compare_directories(
            &left,
            Path::new("C:/workspace/alpha/"),
            &right,
            Path::new("D:\\backup\\alpha"),
        );

        assert_eq!(summary.only_left_count, 1);
        assert_eq!(summary.left_total_bytes, 2048);
        assert_eq!(summary.right_total_bytes, 0);
        assert_eq!(summary.net_byte_delta, 2048);
        assert_eq!(
            summary.entries[0].relative_path,
            PathBuf::from("report.pdf")
        );

        // Top-level comparison omits nested directory contents.
        let top = compare_directories_top_level(&left, &workspace, &right, Path::new("D:\\backup"));
        assert_eq!(top.total_entries(), 0);
    }

    #[test]
    fn bookmarks_store_json_roundtrip_and_file_persistence() {
        let mut store = BookmarksStore::new();
        let id1 = store.add(
            "System \"C:\\\"",
            PathBuf::from("C:\\"),
            BookmarkKind::Drive,
            true,
        );
        let id2 = store.add(
            "Projekte\nÜbersicht 🚀",
            PathBuf::from("G:\\Workspace\\Projekte"),
            BookmarkKind::QuickAccess,
            false,
        );
        let id3 = store.add(
            "Temp",
            PathBuf::from("C:\\Temp"),
            BookmarkKind::Custom,
            false,
        );
        assert_eq!(store.toggle_pin(id2), Some(true));
        assert!(store.remove(id3));
        assert!(!store.remove(999));
        assert_eq!(store.entries().len(), 2);
        assert_eq!(
            store.find_by_path(Path::new("C:\\")).map(|b| b.id),
            Some(id1)
        );

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tangolens_bookmarks_{nonce}"));
        let json_path = temp_dir.join("nested").join("bookmarks.json");

        // Missing file returns default store without error.
        let initial = BookmarksStore::load_or_default(&json_path).unwrap();
        assert!(initial.entries().is_empty());

        store.save_to_file(&json_path).unwrap();
        let loaded = BookmarksStore::load_from_file(&json_path).unwrap();
        assert_eq!(loaded, store);

        // Also supports bare array JSON and rejects malformed JSON cleanly.
        let array_only =
            r#"[{"id":7,"label":"Root","path":"D:\\Data","kind":"Custom","pinned":true}]"#;
        let parsed_array = BookmarksStore::from_json(array_only).unwrap();
        assert_eq!(parsed_array.entries().len(), 1);
        assert_eq!(parsed_array.next_id, 8);
        assert!(BookmarksStore::from_json("{bad json").is_err());

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
