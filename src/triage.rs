//! Fast local "System-1" deterministic cleanup recommendation and OS protection classifier.
//!
//! # Safety Invariant
//! This module is strictly read-only and advisory. It **never** deletes, moves, renames,
//! or modifies any file on disk (zero filesystem I/O). Callers inspect the returned
//! [`TriageReport`] and require explicit user confirmation before performing any action.

use crate::types::{DiskTree, DuplicateGroup, FileEntry, NodeId};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Minimum size (5 MiB) before a `.log` file is flagged as safe temp/cache waste.
const LARGE_LOG_MIN_BYTES: u64 = 5 * 1024 * 1024;
/// Minimum size (10 MiB) for an installer file to be flagged as an old installer.
const OLD_INSTALLER_MIN_BYTES: u64 = 10 * 1024 * 1024;
/// Minimum age (30 days) for an installer file to be flagged as an old installer.
const OLD_INSTALLER_MIN_AGE_SECS: i64 = 30 * 86_400;
/// Minimum size (500 MiB) for a file to be flagged as a dormant large blob.
const DORMANT_BLOB_MIN_BYTES: u64 = 500 * 1024 * 1024;
/// Minimum age (180 days) for a file to be flagged as a dormant large blob.
const DORMANT_BLOB_MIN_AGE_SECS: i64 = 180 * 86_400;
/// Maximum number of cleanup items retained in [`TriageReport::items`] (totals reflect all matches).
const MAX_REPORT_ITEMS: usize = 500;

/// Root-anchored OS directories protected against cleanup suggestions (normalized lowercase `/`).
const ROOT_PROTECTED_PREFIXES: &[&str] = &[
    "windows/",
    "program files/",
    "program files (x86)/",
    "programdata/microsoft/",
    "recovery/",
    "boot/",
    "etc/",
];

/// Special volume-level segments protected anywhere in a path (normalized lowercase).
const PROTECTED_SEGMENTS_ANYWHERE: &[&str] = &["$recycle.bin", "system volume information"];

/// Critical OS/profile filenames protected regardless of parent directory (normalized lowercase).
const PROTECTED_LEAF_NAMES: &[&str] = &[
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "bootmgr",
    "ntuser.dat",
];

/// High-level cleanup or protection classification bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriageCategory {
    /// Regenerable temp folders, package/build/shader caches, `.tmp`/`.bak`/`.dmp`, and large `.log` files.
    SafeTempCache,
    /// Stale installers (`.msi`, `.msix`, `.exe`) larger than 10 MiB and older than 30 days.
    OldInstaller,
    /// Redundant duplicate file copies (excluding primary copy index 0).
    DuplicateWaste,
    /// Very large archives, VM disks, or model blobs (>= 500 MiB) untouched for > 180 days.
    DormantLargeBlob,
    /// Protected Windows/POSIX system directory or critical OS file; never selectable for cleanup.
    SystemProtected,
}

impl TriageCategory {
    /// Concise human-readable badge label for this category.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::SafeTempCache => "Temp & Cache",
            Self::OldInstaller => "Old Installer",
            Self::DuplicateWaste => "Duplicate Waste",
            Self::DormantLargeBlob => "Dormant Blob",
            Self::SystemProtected => "System Protected",
        }
    }

    /// Returns `true` for advisory cleanup buckets and `false` only for [`Self::SystemProtected`].
    pub const fn is_selectable_for_cleanup(&self) -> bool {
        !matches!(self, Self::SystemProtected)
    }
}

/// Deterministic classification result for a single filesystem path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageClassification {
    pub category: TriageCategory,
    /// Heuristic confidence score in `0..=100`.
    pub confidence: u8,
    /// Plain-language rationale explaining which deterministic rule matched.
    pub reason: String,
}

/// Single advisory cleanup recommendation entry inside [`TriageReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageItem {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_unix: i64,
    pub category: TriageCategory,
    pub confidence: u8,
    pub reason: String,
}

/// Aggregate byte totals across all evaluated cleanup candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriageSummary {
    pub safe_cache_bytes: u64,
    pub old_installer_bytes: u64,
    pub duplicate_waste_bytes: u64,
    pub dormant_blob_bytes: u64,
    /// Sum of `safe_cache_bytes + old_installer_bytes + duplicate_waste_bytes`.
    /// Dormant blobs are intentionally excluded because they require explicit user review.
    pub total_reclaimable_bytes: u64,
}

impl TriageSummary {
    fn add_category_bytes(&mut self, category: TriageCategory, bytes: u64) {
        match category {
            TriageCategory::SafeTempCache => {
                self.safe_cache_bytes = self.safe_cache_bytes.saturating_add(bytes);
            }
            TriageCategory::OldInstaller => {
                self.old_installer_bytes = self.old_installer_bytes.saturating_add(bytes);
            }
            TriageCategory::DuplicateWaste => {
                self.duplicate_waste_bytes = self.duplicate_waste_bytes.saturating_add(bytes);
            }
            TriageCategory::DormantLargeBlob => {
                self.dormant_blob_bytes = self.dormant_blob_bytes.saturating_add(bytes);
            }
            TriageCategory::SystemProtected => {}
        }
        self.total_reclaimable_bytes = self
            .safe_cache_bytes
            .saturating_add(self.old_installer_bytes)
            .saturating_add(self.duplicate_waste_bytes);
    }
}

/// Complete output of [`analyze_tree`].
#[derive(Debug, Clone, Default)]
pub struct TriageReport {
    pub items: Vec<TriageItem>,
    pub summary: TriageSummary,
    pub evaluated_nodes: usize,
}

/// Normalize a path to lowercase ASCII with forward slashes and no redundant trailing slashes.
fn normalize_path_str(path: &Path) -> String {
    let replaced = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let trimmed = replaced.trim_end_matches('/');
    if trimmed.is_empty() && replaced.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Strip a local drive prefix (`c:/`) or single leading `/` so root-anchored OS directory checks
/// cannot false-positive on user subfolders such as `...\Temp\windows\...` or `...\Cache\etc\...`.
fn strip_local_root_prefix(norm: &str) -> Option<&str> {
    let bytes = norm.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return Some(&norm[3..]);
    }
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some("");
    }
    if let Some(rest) = norm.strip_prefix('/') {
        if !rest.starts_with('/') {
            return Some(rest);
        }
    }
    None
}

/// Hard guard returning `true` for critical Windows/POSIX OS directories and system files.
///
/// Matches case-insensitively across backslashes and forward slashes without falsely flagging
/// subdirectories nested inside user folders (e.g. `...\Temp\windows\scratch.tmp`).
pub fn is_protected_system_path(path: &Path) -> bool {
    let norm = normalize_path_str(path);
    if norm.is_empty() {
        return false;
    }

    let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if let Some(&leaf) = segments.last() {
        if PROTECTED_LEAF_NAMES.contains(&leaf) {
            return true;
        }
    }

    if segments
        .iter()
        .any(|seg| PROTECTED_SEGMENTS_ANYWHERE.contains(seg))
    {
        return true;
    }

    if let Some(after_root) = strip_local_root_prefix(&norm) {
        let padded = format!("{after_root}/");
        if ROOT_PROTECTED_PREFIXES
            .iter()
            .any(|prefix| padded.starts_with(prefix))
        {
            return true;
        }
    }

    false
}

/// Extract lowercase ASCII extension (without leading dot) from a normalized leaf filename.
fn leaf_extension(leaf: &str) -> &str {
    match leaf.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext,
        _ => "",
    }
}

/// Display name derived purely from `path` (fallback to full string for root paths).
fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Check whether `segments` contains a matching cache/temp rule.
/// Returns `(confidence, reason)` if matched.
fn match_cache_dir_segments(segments: &[&str]) -> Option<(u8, &'static str)> {
    // High-confidence package/build/shader/browser caches (consecutive multi-segment rules first).
    for window in segments.windows(3) {
        if matches!(
            window,
            ["cargo", "registry", "cache"] | [".cargo", "registry", "cache"]
        ) {
            return Some((95, "Cargo registry download cache"));
        }
    }
    for window in segments.windows(2) {
        match window {
            ["pip", "cache"] => return Some((95, "Python pip wheel/download cache")),
            ["node_modules", ".cache"] => return Some((94, "Node.js build/tooling cache")),
            [".vs", "ipch"] => return Some((94, "Visual Studio precompiled header cache")),
            _ => {}
        }
    }
    for &seg in segments {
        match seg {
            "crashdumps" => return Some((95, "Application crash dump directory")),
            "inetcache" => return Some((95, "Windows/browser INetCache directory")),
            "npm-cache" => return Some((95, "npm package cache directory")),
            "_cacache" => return Some((95, "npm content-addressable cache")),
            "__pycache__" => return Some((94, "Python bytecode cache directory")),
            "shadercache" => return Some((93, "GPU shader cache directory")),
            "dxcache" => return Some((93, "DirectX shader cache directory")),
            "temp" | "tmp" => return Some((90, "Temporary files directory")),
            _ => {}
        }
    }
    None
}

/// Deterministically classify a single path using pure in-memory heuristics.
pub fn classify_path(
    path: &Path,
    is_dir: bool,
    size_bytes: u64,
    modified_unix: i64,
    now_unix: i64,
) -> Option<TriageClassification> {
    if is_protected_system_path(path) {
        return Some(TriageClassification {
            category: TriageCategory::SystemProtected,
            confidence: 100,
            reason: "Protected OS/system path — never eligible for cleanup".to_string(),
        });
    }

    let norm = normalize_path_str(path);
    let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }

    if is_dir {
        let (confidence, label) = match_cache_dir_segments(&segments)?;
        return Some(TriageClassification {
            category: TriageCategory::SafeTempCache,
            confidence,
            reason: label.to_string(),
        });
    }

    let leaf = segments[segments.len() - 1];
    let parent_segments = &segments[..segments.len() - 1];
    let ext = leaf_extension(leaf);
    let age_secs = if modified_unix > 0 {
        now_unix.saturating_sub(modified_unix)
    } else {
        -1
    };

    // Check stale installers before generic temp-dir fallback so standalone temp installers
    // report the most specific rationale.
    if size_bytes >= OLD_INSTALLER_MIN_BYTES
        && age_secs > OLD_INSTALLER_MIN_AGE_SECS
        && matches!(ext, "msi" | "msix" | "exe")
    {
        let in_downloads_or_temp = parent_segments
            .iter()
            .any(|seg| matches!(*seg, "downloads" | "temp" | "tmp"));
        let installer_name =
            leaf.contains("setup") || leaf.contains("installer") || leaf.contains("redist");
        if in_downloads_or_temp || installer_name {
            let days = age_secs / 86_400;
            let confidence =
                if matches!(ext, "msi" | "msix") || (in_downloads_or_temp && installer_name) {
                    85
                } else {
                    80
                };
            let location_hint = if in_downloads_or_temp {
                "in Downloads/Temp"
            } else {
                "matching installer filename"
            };
            return Some(TriageClassification {
                category: TriageCategory::OldInstaller,
                confidence,
                reason: format!(
                    "Old .{ext} installer ({days} days old, {location_hint}) — removable if already installed"
                ),
            });
        }
    }

    // Regenerable cache / temp files.
    if let Some((confidence, label)) = match_cache_dir_segments(parent_segments) {
        return Some(TriageClassification {
            category: TriageCategory::SafeTempCache,
            confidence,
            reason: format!("Inside {label}"),
        });
    }

    match ext {
        "tmp" => {
            return Some(TriageClassification {
                category: TriageCategory::SafeTempCache,
                confidence: 92,
                reason: "Temporary .tmp file".to_string(),
            });
        }
        "dmp" => {
            return Some(TriageClassification {
                category: TriageCategory::SafeTempCache,
                confidence: 92,
                reason: "Crash memory dump (.dmp) file".to_string(),
            });
        }
        "bak" => {
            return Some(TriageClassification {
                category: TriageCategory::SafeTempCache,
                confidence: 88,
                reason: "Backup copy (.bak) file".to_string(),
            });
        }
        "log" if size_bytes >= LARGE_LOG_MIN_BYTES => {
            return Some(TriageClassification {
                category: TriageCategory::SafeTempCache,
                confidence: 88,
                reason: "Large log file (>= 5 MiB)".to_string(),
            });
        }
        _ => {}
    }

    // Dormant large blobs require explicit review before cleanup.
    if size_bytes >= DORMANT_BLOB_MIN_BYTES
        && age_secs > DORMANT_BLOB_MIN_AGE_SECS
        && matches!(
            ext,
            "iso"
                | "vhdx"
                | "vhd"
                | "vdi"
                | "vmdk"
                | "zip"
                | "7z"
                | "rar"
                | "gguf"
                | "safetensors"
                | "bin"
        )
    {
        let days = age_secs / 86_400;
        return Some(TriageClassification {
            category: TriageCategory::DormantLargeBlob,
            confidence: 65,
            reason: format!("Large .{ext} file untouched for {days} days — review before removing"),
        });
    }

    None
}

/// Convenience wrapper around [`classify_path`] for a [`DiskTree`] [`FileEntry`].
pub fn classify_entry(entry: &FileEntry, now_unix: i64) -> Option<TriageClassification> {
    classify_path(
        &entry.path,
        entry.is_dir,
        entry.size_bytes,
        entry.modified_unix,
        now_unix,
    )
}

/// Compute a directory's byte size, falling back to summing descendants when the directory
/// has `size_bytes == 0` in an un-rolled tree.
fn resolve_node_size(tree: &DiskTree, id: NodeId) -> u64 {
    let Some(entry) = tree.get(id) else {
        return 0;
    };
    if !entry.is_dir || entry.size_bytes > 0 || entry.children.is_empty() {
        return entry.size_bytes;
    }

    let mut total = 0u64;
    let mut stack = entry.children.clone();
    let mut visited = HashSet::new();
    visited.insert(id);
    while let Some(child_id) = stack.pop() {
        if !visited.insert(child_id) {
            continue;
        }
        if let Some(child) = tree.get(child_id) {
            if child.is_dir {
                if child.size_bytes > 0 {
                    total = total.saturating_add(child.size_bytes);
                } else {
                    stack.extend_from_slice(&child.children);
                }
            } else {
                total = total.saturating_add(child.size_bytes);
            }
        }
    }
    total
}

/// Check whether any strict ancestor of `id` is contained in `cache_dirs` (cycle-safe).
fn has_ancestor_in(tree: &DiskTree, id: NodeId, cache_dirs: &HashSet<NodeId>) -> bool {
    let mut current = tree.get(id).and_then(|e| e.parent);
    let mut remaining = tree.nodes.len();
    while let Some(parent_id) = current {
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        if cache_dirs.contains(&parent_id) {
            return true;
        }
        current = tree.get(parent_id).and_then(|e| e.parent);
    }
    false
}

/// Check whether `norm_path` matches or lies beneath any normalized cache directory prefix.
fn is_covered_by_cache_dir(norm_path: &str, cache_prefixes: &[String]) -> bool {
    cache_prefixes.iter().any(|prefix| {
        let dir_only = prefix.trim_end_matches('/');
        norm_path == dir_only || norm_path.starts_with(prefix)
    })
}

/// Analyze an in-memory [`DiskTree`] and optional duplicate clusters into a deduplicated,
/// non-destructive [`TriageReport`] sorted by cleanup priority and byte size.
pub fn analyze_tree(tree: &DiskTree, duplicates: &[DuplicateGroup], now_unix: i64) -> TriageReport {
    let evaluated_nodes = tree.nodes.len();
    let mut summary = TriageSummary::default();
    let mut items = Vec::new();
    let mut emitted_paths = HashSet::<String>::new();

    // Pass 1: identify all non-root cache/temp directories so nested children are never
    // double-counted regardless of arena insertion order.
    let mut matched_cache_dirs = HashSet::<NodeId>::new();
    for entry in &tree.nodes {
        if entry.is_dir && entry.id != tree.root && !is_protected_system_path(&entry.path) {
            let norm = normalize_path_str(&entry.path);
            let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
            if match_cache_dir_segments(&segments).is_some() {
                matched_cache_dirs.insert(entry.id);
            }
        }
    }

    // Retain only top-most cache directory roots (skip nested cache directories).
    let mut top_cache_dirs = HashSet::<NodeId>::new();
    let mut covered_cache_prefixes = Vec::<String>::new();
    for &dir_id in &matched_cache_dirs {
        if !has_ancestor_in(tree, dir_id, &matched_cache_dirs) {
            top_cache_dirs.insert(dir_id);
            if let Some(entry) = tree.get(dir_id) {
                let norm = normalize_path_str(&entry.path);
                if !norm.is_empty() {
                    covered_cache_prefixes.push(format!("{norm}/"));
                }
            }
        }
    }

    // Pass 2: classify top-most cache roots and standalone entries outside them.
    for entry in &tree.nodes {
        if entry.id == tree.root {
            continue;
        }
        if has_ancestor_in(tree, entry.id, &top_cache_dirs) {
            continue;
        }
        if entry.is_dir && !top_cache_dirs.contains(&entry.id) {
            continue;
        }

        let effective_size = resolve_node_size(tree, entry.id);
        if effective_size == 0 {
            continue;
        }

        let Some(classification) = classify_path(
            &entry.path,
            entry.is_dir,
            effective_size,
            entry.modified_unix,
            now_unix,
        ) else {
            continue;
        };

        // Never surface protected OS entries inside bulk cleanup suggestions.
        if classification.category == TriageCategory::SystemProtected {
            continue;
        }

        let norm = normalize_path_str(&entry.path);
        if !emitted_paths.insert(norm) {
            continue;
        }

        summary.add_category_bytes(classification.category, effective_size);
        items.push(TriageItem {
            path: entry.path.clone(),
            name: entry.name.clone(),
            is_dir: entry.is_dir,
            size_bytes: effective_size,
            modified_unix: entry.modified_unix,
            category: classification.category,
            confidence: classification.confidence,
            reason: classification.reason,
        });
    }

    // Pass 3: add redundant duplicate copies (skipping primary copy index 0, protected paths,
    // and copies already counted inside a cache root or another triage item).
    for group in duplicates {
        if group.size_bytes == 0 || group.paths.len() < 2 {
            continue;
        }
        let short_hash: String = group.hash_hex.chars().take(10).collect();
        for dup_path in group.paths.iter().skip(1) {
            if is_protected_system_path(dup_path) {
                continue;
            }
            let norm = normalize_path_str(dup_path);
            if is_covered_by_cache_dir(&norm, &covered_cache_prefixes) {
                continue;
            }
            if !emitted_paths.insert(norm) {
                continue;
            }

            let modified_unix = tree
                .find_by_path(dup_path)
                .and_then(|id| tree.get(id))
                .map(|e| e.modified_unix)
                .unwrap_or(0);

            let reason = if short_hash.is_empty() {
                "Redundant duplicate copy (primary copy preserved)".to_string()
            } else {
                format!("Redundant duplicate copy (blake3:{short_hash}…, primary copy preserved)")
            };

            summary.add_category_bytes(TriageCategory::DuplicateWaste, group.size_bytes);
            items.push(TriageItem {
                path: dup_path.clone(),
                name: display_name(dup_path),
                is_dir: false,
                size_bytes: group.size_bytes,
                modified_unix,
                category: TriageCategory::DuplicateWaste,
                confidence: 95,
                reason,
            });
        }
    }

    // Sort selectable cleanup candidates first, descending by size and confidence.
    items.sort_by(|a, b| {
        let a_sel = a.category != TriageCategory::SystemProtected;
        let b_sel = b.category != TriageCategory::SystemProtected;
        b_sel
            .cmp(&a_sel)
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
            .then_with(|| b.confidence.cmp(&a.confidence))
            .then_with(|| a.path.cmp(&b.path))
    });
    items.truncate(MAX_REPORT_ITEMS);

    TriageReport {
        items,
        summary,
        evaluated_nodes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FileCategory;

    const NOW: i64 = 1_760_000_000;
    const DAY: i64 = 86_400;

    fn make_entry(
        parent: Option<NodeId>,
        path: &str,
        is_dir: bool,
        size_bytes: u64,
        modified_unix: i64,
    ) -> FileEntry {
        let pb = PathBuf::from(path);
        let name = display_name(&pb);
        let ext = pb
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        FileEntry {
            id: NodeId(0),
            name,
            path: pb,
            parent,
            is_dir,
            size_bytes,
            allocated_bytes: size_bytes,
            modified_unix,
            extension: ext.clone(),
            category: FileCategory::from_extension(&ext),
            children: Vec::new(),
            file_count: u64::from(!is_dir),
            dir_count: u64::from(is_dir),
        }
    }

    #[test]
    fn category_selectability_blocks_only_system_protected() {
        assert!(TriageCategory::SafeTempCache.is_selectable_for_cleanup());
        assert!(TriageCategory::OldInstaller.is_selectable_for_cleanup());
        assert!(TriageCategory::DuplicateWaste.is_selectable_for_cleanup());
        assert!(TriageCategory::DormantLargeBlob.is_selectable_for_cleanup());
        assert!(!TriageCategory::SystemProtected.is_selectable_for_cleanup());
    }

    fn win_join(drive: char, parts: &[&str]) -> String {
        format!("{drive}:\\{}", parts.join("\\"))
    }

    #[test]
    fn protected_system_paths_guard_windows_and_posix() {
        let protected = [
            win_join('C', &["Windows", "System32", "kernel32.dll"]),
            format!("{}:/{}", 'c', "windows/winsxs/manifest.xml"),
            r"\windows\system32\cmd.exe".to_string(),
            win_join('C', &["Program Files", "App", "app.exe"]),
            win_join('D', &["Program Files (x86)", "Legacy", "tool.dll"]),
            win_join('C', &["ProgramData", "Microsoft", "Defender", "db.bin"]),
            win_join('C', &["$Recycle.Bin", "S-1-5-21", "file.tmp"]),
            win_join('E', &["System Volume Information", "tracking.log"]),
            win_join('C', &["Recovery", "WinRE", "winre.wim"]),
            r"C:\pagefile.sys".to_string(),
            r"C:\hiberfil.sys".to_string(),
            r"C:\swapfile.sys".to_string(),
            r"C:\bootmgr".to_string(),
            win_join('C', &["Users", "sample", "NTUSER.DAT"]),
            "/windows/system32/ntdll.dll".to_string(),
            "/boot/vmlinuz".to_string(),
            "/etc/hosts".to_string(),
        ];
        for p in &protected {
            assert!(
                is_protected_system_path(Path::new(p)),
                "expected protected: {p}"
            );
            let cls = classify_path(Path::new(p), false, 1024, NOW - 400 * DAY, NOW)
                .expect("protected path should classify");
            assert_eq!(cls.category, TriageCategory::SystemProtected);
            assert_eq!(cls.confidence, 100);
        }

        // User Temp/Cache subdirs whose names resemble OS dirs must not false-positive.
        let allowed = [
            win_join(
                'C',
                &[
                    "Users",
                    "sample",
                    "AppData",
                    "Local",
                    "Temp",
                    "windows",
                    "scratch.tmp",
                ],
            ),
            win_join(
                'C',
                &[
                    "Users",
                    "sample",
                    "AppData",
                    "Local",
                    "Temp",
                    "etc",
                    "cache.dat",
                ],
            ),
            win_join('C', &["Users", "sample", "Downloads", "windows_notes.txt"]),
            win_join(
                'C',
                &["Users", "sample", "Projects", "recovery", "backup.zip"],
            ),
            r"C:\WindowsTools\helper.exe".to_string(),
        ];
        for p in &allowed {
            assert!(
                !is_protected_system_path(Path::new(p)),
                "unexpected false positive: {p}"
            );
        }
    }

    #[test]
    fn temp_and_cache_folder_deduplicates_without_double_counting() {
        let user_root = win_join('C', &["Users", "sample"]);
        let temp_dir = win_join('C', &["Users", "sample", "AppData", "Local", "Temp"]);
        let pycache_dir = win_join(
            'C',
            &["Users", "sample", "AppData", "Local", "Temp", "__pycache__"],
        );
        let pyc_file = win_join(
            'C',
            &[
                "Users",
                "sample",
                "AppData",
                "Local",
                "Temp",
                "__pycache__",
                "mod.cpython-312.pyc",
            ],
        );
        let junk_file = win_join(
            'C',
            &["Users", "sample", "AppData", "Local", "Temp", "junk.tmp"],
        );
        let mut tree = DiskTree::new(PathBuf::from(&user_root));
        let root = tree.root;

        let temp_id = tree.insert_node(make_entry(
            Some(root),
            &temp_dir,
            true,
            100 * 1024 * 1024,
            NOW - 10 * DAY,
        ));
        let nested_cache = tree.insert_node(make_entry(
            Some(temp_id),
            &pycache_dir,
            true,
            40 * 1024 * 1024,
            NOW - 5 * DAY,
        ));
        tree.insert_node(make_entry(
            Some(nested_cache),
            &pyc_file,
            false,
            40 * 1024 * 1024,
            NOW - 5 * DAY,
        ));
        tree.insert_node(make_entry(
            Some(temp_id),
            &junk_file,
            false,
            60 * 1024 * 1024,
            NOW - 2 * DAY,
        ));

        // Standalone .log >= 5 MiB and .bak outside Temp.
        tree.insert_node(make_entry(
            Some(root),
            &format!("{user_root}\\app.log"),
            false,
            6 * 1024 * 1024,
            NOW - DAY,
        ));
        tree.insert_node(make_entry(
            Some(root),
            &format!("{user_root}\\small.log"),
            false,
            1024,
            NOW - DAY,
        ));
        tree.insert_node(make_entry(
            Some(root),
            &format!("{user_root}\\config.bak"),
            false,
            2 * 1024 * 1024,
            NOW - DAY,
        ));

        let report = analyze_tree(&tree, &[], NOW);
        let expected_cache = (100 + 6 + 2) * 1024 * 1024;
        assert_eq!(report.summary.safe_cache_bytes, expected_cache);
        assert_eq!(report.summary.total_reclaimable_bytes, expected_cache);
        assert_eq!(report.items.len(), 3);
        assert!(report.items.iter().any(|i| i.path == Path::new(&temp_dir)));
        assert!(!report
            .items
            .iter()
            .any(|i| i.path.to_string_lossy().contains("junk.tmp")));
    }

    #[test]
    fn old_installer_vs_fresh_installer_age_gate() {
        let old_str = win_join('C', &["Users", "sample", "Downloads", "ToolSetup.exe"]);
        let fresh_str = win_join('C', &["Users", "sample", "Downloads", "NewToolSetup.exe"]);
        let tiny_str = win_join('C', &["Users", "sample", "Downloads", "SmallSetup.exe"]);
        let old_path = Path::new(&old_str);
        let fresh_path = Path::new(&fresh_str);
        let tiny_path = Path::new(&tiny_str);
        let msi_elsewhere = Path::new(r"D:\Archive\vc_redist_x64.msi");

        let old_cls = classify_path(old_path, false, 25 * 1024 * 1024, NOW - 45 * DAY, NOW)
            .expect("old installer should match");
        assert_eq!(old_cls.category, TriageCategory::OldInstaller);

        assert!(classify_path(fresh_path, false, 25 * 1024 * 1024, NOW - 4 * DAY, NOW).is_none());
        assert!(classify_path(tiny_path, false, 2 * 1024 * 1024, NOW - 90 * DAY, NOW).is_none());

        let msi_cls = classify_path(msi_elsewhere, false, 15 * 1024 * 1024, NOW - 31 * DAY, NOW)
            .expect("redist msi > 30d should match");
        assert_eq!(msi_cls.category, TriageCategory::OldInstaller);
    }

    #[test]
    fn dormant_large_blob_excluded_from_auto_reclaimable_total() {
        let mut tree = DiskTree::new(PathBuf::from(r"D:\Data"));
        let root = tree.root;

        let blob_size = 600 * 1024 * 1024;
        tree.insert_node(make_entry(
            Some(root),
            r"D:\Data\ubuntu-vm.vhdx",
            false,
            blob_size,
            NOW - 210 * DAY,
        ));
        // Only 100 days old — must NOT match DormantLargeBlob.
        tree.insert_node(make_entry(
            Some(root),
            r"D:\Data\recent-model.gguf",
            false,
            blob_size,
            NOW - 100 * DAY,
        ));

        let report = analyze_tree(&tree, &[], NOW);
        assert_eq!(report.summary.dormant_blob_bytes, blob_size);
        assert_eq!(report.summary.total_reclaimable_bytes, 0);
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].category, TriageCategory::DormantLargeBlob);
        assert_eq!(report.items[0].confidence, 65);
    }

    #[test]
    fn duplicate_waste_skips_primary_copy_and_protected_paths() {
        let user_root = win_join('C', &["Users", "sample"]);
        let sys_dll = win_join('C', &["Windows", "System32", "kernel32.dll"]);
        let mut tree = DiskTree::new(PathBuf::from(&user_root));
        let root = tree.root;
        tree.insert_node(make_entry(
            Some(root),
            &sys_dll,
            false,
            5_000_000,
            NOW - 500 * DAY,
        ));

        let primary = PathBuf::from(win_join('C', &["Users", "sample", "Docs", "report.zip"]));
        let dup_one = PathBuf::from(win_join(
            'C',
            &["Users", "sample", "Downloads", "report_copy.zip"],
        ));
        let dup_protected = PathBuf::from(win_join('C', &["Windows", "System32", "dup.zip"]));
        let groups = vec![DuplicateGroup {
            size_bytes: 12 * 1024 * 1024,
            hash_hex: "0123456789abcdef".to_string(),
            paths: vec![primary.clone(), dup_one.clone(), dup_protected],
            wasted_bytes: 24 * 1024 * 1024,
        }];

        let report = analyze_tree(&tree, &groups, NOW);
        assert_eq!(report.summary.duplicate_waste_bytes, 12 * 1024 * 1024);
        assert_eq!(report.summary.total_reclaimable_bytes, 12 * 1024 * 1024);
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].path, dup_one);
        assert_eq!(report.items[0].category, TriageCategory::DuplicateWaste);
        assert!(!report.items.iter().any(|i| i.path == primary));
    }

    #[test]
    fn unrolled_cache_dir_computes_subtree_size_and_skips_children() {
        let mut tree = DiskTree::new(PathBuf::from(r"C:\Work"));
        let root = tree.root;
        let cache = tree.insert_node(make_entry(
            Some(root),
            r"C:\Work\node_modules\.cache",
            true,
            0,
            NOW - 3 * DAY,
        ));
        tree.insert_node(make_entry(
            Some(cache),
            r"C:\Work\node_modules\.cache\vite.bin",
            false,
            18 * 1024 * 1024,
            NOW - 3 * DAY,
        ));

        let report = analyze_tree(&tree, &[], NOW);
        assert_eq!(report.summary.safe_cache_bytes, 18 * 1024 * 1024);
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].size_bytes, 18 * 1024 * 1024);
    }

    #[test]
    fn classify_entry_delegates_to_classify_path() {
        let crash = win_join('C', &["Users", "sample", "crash.dmp"]);
        let entry = make_entry(None, &crash, false, 4096, NOW - DAY);
        let cls = classify_entry(&entry, NOW).expect("dmp should classify");
        assert_eq!(cls.category, TriageCategory::SafeTempCache);
        assert_eq!(cls.confidence, 92);
    }
}
