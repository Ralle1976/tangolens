//! Parallel disk scanner and drive discovery engine producing an arena-backed
//! [`crate::types::DiskTree`].

use crate::types::{DiskTree, FileCategory, FileEntry, NodeId, ScanProgress};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Instant, UNIX_EPOCH};
use sysinfo::Disks;

/// Cluster size assumption used when estimating on-disk allocated bytes.
const CLUSTER_BYTES: u64 = 4096;

/// Maximum number of detailed error records retained in [`ScanResult::errors`].
const MAX_STORED_ERRORS: usize = 512;

/// Default interval between streamed [`ScanProgress`] updates in milliseconds.
const DEFAULT_PROGRESS_INTERVAL_MS: u64 = 50;

/// Classify a file extension (with or without leading dot) into a [`FileCategory`].
pub fn classify_extension(ext: &str) -> FileCategory {
    FileCategory::from_extension(ext.trim().trim_start_matches('.'))
}

/// Metadata describing a mounted physical or logical drive discovered via [`sysinfo::Disks`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    /// Drive letter on Windows (for example `"C:"`), or mount path fallback on other platforms.
    pub drive_letter: String,
    /// Volume label reported by the operating system (may be empty if unnamed).
    pub label: String,
    /// Filesystem mount point (for example `C:\`).
    pub mount_point: PathBuf,
    /// Filesystem type name (for example `"NTFS"` or `"exFAT"`).
    pub file_system: String,
    /// Disk hardware kind string (`"SSD"`, `"HDD"`, or `"Unknown"`).
    pub kind: String,
    /// Total capacity in bytes.
    pub total_bytes: u64,
    /// Available/free space in bytes.
    pub free_bytes: u64,
    /// Used space in bytes (`total_bytes.saturating_sub(free_bytes)`).
    pub used_bytes: u64,
    /// Whether the volume is removable media.
    pub is_removable: bool,
    /// Whether the volume is mounted read-only.
    pub is_read_only: bool,
}

/// Discover all currently mounted drives using [`sysinfo::Disks`].
pub fn discover_drives() -> Vec<DriveInfo> {
    let disks = Disks::new_with_refreshed_list();
    let mut drives: Vec<DriveInfo> = disks
        .list()
        .iter()
        .map(|disk| {
            let mount_point = disk.mount_point().to_path_buf();
            let drive_letter = extract_drive_letter(&mount_point);
            let label = disk.name().to_string_lossy().into_owned();
            let file_system = disk.file_system().to_string_lossy().into_owned();
            let total_bytes = disk.total_space();
            let free_bytes = disk.available_space();
            let used_bytes = total_bytes.saturating_sub(free_bytes);

            DriveInfo {
                drive_letter,
                label,
                mount_point,
                file_system,
                kind: format!("{:?}", disk.kind()),
                total_bytes,
                free_bytes,
                used_bytes,
                is_removable: disk.is_removable(),
                is_read_only: disk.is_read_only(),
            }
        })
        .collect();

    drives.sort_by(|a, b| a.mount_point.cmp(&b.mount_point));
    drives
}

fn extract_drive_letter(mount_point: &Path) -> String {
    let raw = mount_point.to_string_lossy();
    let mut chars = raw.chars();
    if let (Some(letter), Some(':')) = (chars.next(), chars.next()) {
        if letter.is_ascii_alphabetic() {
            return format!("{}:", letter.to_ascii_uppercase());
        }
    }
    raw.into_owned()
}

/// Thread-safe cooperative cancellation token shared between UI and scanner workers.
#[derive(Debug, Clone, Default)]
pub struct ScanCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl ScanCancelToken {
    /// Create an active (non-cancelled) token.
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Signal any scan observing this token to stop at the earliest safe checkpoint.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Reset the cancellation flag back to `false` for reuse.
    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::Release);
    }

    /// Return `true` if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Configuration controlling directory traversal, symlink handling, and progress streaming.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Skip symbolic links and Windows NTFS directory junctions (enabled by default).
    pub skip_symlinks: bool,
    /// Optional maximum directory recursion depth relative to the scan root (`None` = unlimited).
    pub max_depth: Option<usize>,
    /// Include hidden files and directories (enabled by default).
    pub include_hidden: bool,
    /// Minimum milliseconds between emitted [`ScanProgress`] snapshots.
    pub progress_interval_ms: u64,
    /// Cooperative cancellation token checked across worker threads.
    pub cancel_token: ScanCancelToken,
    /// Optional channel receiving live [`ScanProgress`] snapshots.
    pub progress_tx: Option<mpsc::Sender<ScanProgress>>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            skip_symlinks: true,
            max_depth: None,
            include_hidden: true,
            progress_interval_ms: DEFAULT_PROGRESS_INTERVAL_MS,
            cancel_token: ScanCancelToken::new(),
            progress_tx: None,
        }
    }
}

impl ScanOptions {
    /// Set whether symlinks and NTFS junctions should be skipped.
    pub fn with_skip_symlinks(mut self, skip: bool) -> Self {
        self.skip_symlinks = skip;
        self
    }

    /// Attach a cooperative cancellation token.
    pub fn with_cancel_token(mut self, token: ScanCancelToken) -> Self {
        self.cancel_token = token;
        self
    }

    /// Attach a channel sender for live [`ScanProgress`] updates.
    pub fn with_progress_tx(mut self, tx: mpsc::Sender<ScanProgress>) -> Self {
        self.progress_tx = Some(tx);
        self
    }

    /// Limit maximum traversal depth relative to the root (`0` = root entries only).
    pub fn with_max_depth(mut self, max_depth: Option<usize>) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Configure the minimum interval in milliseconds between progress emissions.
    pub fn with_progress_interval_ms(mut self, interval_ms: u64) -> Self {
        self.progress_interval_ms = interval_ms;
        self
    }
}

/// Aggregated statistics for a single lowercased file extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionStats {
    /// Lowercased extension without leading dot (empty string for extensionless files).
    pub extension: String,
    /// Resolved [`FileCategory`] for this extension.
    pub category: FileCategory,
    /// Number of files with this extension.
    pub file_count: u64,
    /// Sum of logical byte sizes across files with this extension.
    pub total_bytes: u64,
}

/// Aggregated statistics for a [`FileCategory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryStats {
    /// File category.
    pub category: FileCategory,
    /// Number of files in this category.
    pub file_count: u64,
    /// Sum of logical byte sizes across files in this category.
    pub total_bytes: u64,
}

/// Extension and category histograms computed bottom-up during scanning or over any subtree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScanHistograms {
    /// Totals keyed by lowercased extension (`""` for files without an extension).
    pub by_extension: HashMap<String, ExtensionStats>,
    /// Totals keyed by [`FileCategory`].
    pub by_category: HashMap<FileCategory, CategoryStats>,
}

impl ScanHistograms {
    /// Record a single file into both extension and category histograms.
    pub fn record_file(&mut self, extension: &str, size_bytes: u64) {
        let norm_ext = extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        let category = classify_extension(&norm_ext);

        let ext_entry = self
            .by_extension
            .entry(norm_ext.clone())
            .or_insert_with(|| ExtensionStats {
                extension: norm_ext,
                category,
                file_count: 0,
                total_bytes: 0,
            });
        ext_entry.file_count = ext_entry.file_count.saturating_add(1);
        ext_entry.total_bytes = ext_entry.total_bytes.saturating_add(size_bytes);

        let cat_entry = self
            .by_category
            .entry(category)
            .or_insert_with(|| CategoryStats {
                category,
                file_count: 0,
                total_bytes: 0,
            });
        cat_entry.file_count = cat_entry.file_count.saturating_add(1);
        cat_entry.total_bytes = cat_entry.total_bytes.saturating_add(size_bytes);
    }

    /// Merge another [`ScanHistograms`] into `self`.
    pub fn merge_from(&mut self, other: &ScanHistograms) {
        for (ext, stats) in &other.by_extension {
            let entry = self
                .by_extension
                .entry(ext.clone())
                .or_insert_with(|| ExtensionStats {
                    extension: stats.extension.clone(),
                    category: stats.category,
                    file_count: 0,
                    total_bytes: 0,
                });
            entry.file_count = entry.file_count.saturating_add(stats.file_count);
            entry.total_bytes = entry.total_bytes.saturating_add(stats.total_bytes);
        }

        for (cat, stats) in &other.by_category {
            let entry = self
                .by_category
                .entry(*cat)
                .or_insert_with(|| CategoryStats {
                    category: *cat,
                    file_count: 0,
                    total_bytes: 0,
                });
            entry.file_count = entry.file_count.saturating_add(stats.file_count);
            entry.total_bytes = entry.total_bytes.saturating_add(stats.total_bytes);
        }
    }

    /// Return up to `limit` extensions sorted by `total_bytes` descending, then `file_count` descending.
    pub fn top_extensions(&self, limit: usize) -> Vec<ExtensionStats> {
        let mut items: Vec<ExtensionStats> = self.by_extension.values().cloned().collect();
        items.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.extension.cmp(&b.extension))
        });
        items.truncate(limit);
        items
    }

    /// Return all recorded categories sorted by `total_bytes` descending, then label ascending.
    pub fn categories_sorted(&self) -> Vec<CategoryStats> {
        let mut items: Vec<CategoryStats> = self.by_category.values().cloned().collect();
        items.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.category.label().cmp(b.category.label()))
        });
        items
    }
}

/// Non-fatal per-entry I/O error encountered while scanning a directory tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanError {
    /// Filesystem path where the error occurred.
    pub path: PathBuf,
    /// Human-readable error description.
    pub message: String,
}

/// Fatal error preventing a scan from starting or completing its thread join.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannerError {
    /// Target root path does not exist.
    RootNotFound(PathBuf),
    /// Target root path exists but is not a directory.
    NotADirectory(PathBuf),
    /// Underlying I/O or background thread failure.
    Io { path: PathBuf, message: String },
}

impl fmt::Display for ScannerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotFound(p) => write!(f, "scan root does not exist: {}", p.display()),
            Self::NotADirectory(p) => write!(f, "scan root is not a directory: {}", p.display()),
            Self::Io { path, message } => {
                write!(f, "scanner I/O error at {}: {}", path.display(), message)
            }
        }
    }
}

impl std::error::Error for ScannerError {}

/// Complete output produced by [`scan_directory_sync`] or [`ScanHandle::join`].
#[derive(Debug, Clone)]
pub struct ScanResult {
    /// Arena-backed filesystem tree with bottom-up rolled-up totals on every node.
    pub tree: DiskTree,
    /// Extension and category histograms aggregated across all scanned files.
    pub histograms: ScanHistograms,
    /// Final progress snapshot at completion or cancellation.
    pub progress: ScanProgress,
    /// `true` if the scan was halted early via [`ScanCancelToken`].
    pub cancelled: bool,
    /// Count of symlinks and junctions skipped during traversal.
    pub skipped_symlinks: u64,
    /// Sample of non-fatal I/O errors encountered (capped at [`MAX_STORED_ERRORS`]).
    pub errors: Vec<ScanError>,
}

/// Handle to a background directory scan spawned by [`spawn_scan`].
pub struct ScanHandle {
    /// Receiver streaming live [`ScanProgress`] snapshots from the background scan.
    pub progress_rx: mpsc::Receiver<ScanProgress>,
    /// Cancellation token bound to the running background scan.
    pub cancel_token: ScanCancelToken,
    join_handle: Option<JoinHandle<Result<ScanResult, ScannerError>>>,
    root_path: PathBuf,
}

impl ScanHandle {
    /// Request cooperative cancellation of the background scan.
    pub fn cancel(&self) {
        self.cancel_token.cancel();
    }

    /// Return `true` if the background scanner thread has finished.
    pub fn is_finished(&self) -> bool {
        self.join_handle
            .as_ref()
            .is_none_or(|handle| handle.is_finished())
    }

    /// Non-blockingly receive the next queued [`ScanProgress`] update, if available.
    pub fn try_recv_progress(&self) -> Option<ScanProgress> {
        self.progress_rx.try_recv().ok()
    }

    /// Drain all currently queued [`ScanProgress`] updates and return the latest snapshot.
    pub fn drain_latest_progress(&self) -> Option<ScanProgress> {
        let mut latest = None;
        while let Ok(snapshot) = self.progress_rx.try_recv() {
            latest = Some(snapshot);
        }
        latest
    }

    /// Wait for the background scan to finish and return its [`ScanResult`].
    pub fn join(mut self) -> Result<ScanResult, ScannerError> {
        let Some(handle) = self.join_handle.take() else {
            return Err(ScannerError::Io {
                path: self.root_path.clone(),
                message: "scanner handle already joined".to_string(),
            });
        };

        handle.join().map_err(|_| ScannerError::Io {
            path: self.root_path.clone(),
            message: "background scanner thread panicked".to_string(),
        })?
    }
}

impl Drop for ScanHandle {
    fn drop(&mut self) {
        if self.join_handle.is_some() {
            self.cancel_token.cancel();
        }
    }
}

/// Shared atomic progress/error state accessed concurrently by `rayon` workers.
struct SharedScanState {
    started_at: Instant,
    progress_interval_ms: u64,
    scanned_files: AtomicU64,
    scanned_dirs: AtomicU64,
    scanned_bytes: AtomicU64,
    skipped_symlinks: AtomicU64,
    error_count: AtomicU64,
    last_emit_ms: AtomicU64,
    current_path: Mutex<Option<PathBuf>>,
    errors: Mutex<Vec<ScanError>>,
    visited_dirs: Option<Mutex<HashSet<PathBuf>>>,
    primary_tx: Option<mpsc::Sender<ScanProgress>>,
    secondary_tx: Option<mpsc::Sender<ScanProgress>>,
}

impl SharedScanState {
    fn new(
        opts: &ScanOptions,
        secondary_tx: Option<mpsc::Sender<ScanProgress>>,
        root_canonical: Option<PathBuf>,
    ) -> Self {
        let visited_dirs = if opts.skip_symlinks {
            None
        } else {
            let mut set = HashSet::new();
            if let Some(canon) = root_canonical {
                set.insert(canon);
            }
            Some(Mutex::new(set))
        };

        Self {
            started_at: Instant::now(),
            progress_interval_ms: opts.progress_interval_ms,
            scanned_files: AtomicU64::new(0),
            scanned_dirs: AtomicU64::new(0),
            scanned_bytes: AtomicU64::new(0),
            skipped_symlinks: AtomicU64::new(0),
            error_count: AtomicU64::new(0),
            last_emit_ms: AtomicU64::new(0),
            current_path: Mutex::new(None),
            errors: Mutex::new(Vec::new()),
            visited_dirs,
            primary_tx: opts.progress_tx.clone(),
            secondary_tx,
        }
    }

    fn has_channel(&self) -> bool {
        self.primary_tx.is_some() || self.secondary_tx.is_some()
    }

    fn record_error(&self, path: PathBuf, message: String) {
        self.error_count.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.errors.lock() {
            if guard.len() < MAX_STORED_ERRORS {
                guard.push(ScanError { path, message });
            }
        }
    }

    fn maybe_emit_progress(&self, path: &Path) {
        if !self.has_channel() {
            return;
        }

        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let prev = self.last_emit_ms.load(Ordering::Relaxed);
        if elapsed_ms.saturating_sub(prev) < self.progress_interval_ms {
            return;
        }

        if self
            .last_emit_ms
            .compare_exchange(prev, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }

        if let Ok(mut current) = self.current_path.lock() {
            *current = Some(path.to_path_buf());
        }

        let snapshot = self.snapshot(Some(path.to_path_buf()), false);
        self.send_snapshot(snapshot);
    }

    fn snapshot(&self, current_path_override: Option<PathBuf>, is_complete: bool) -> ScanProgress {
        let current_path = current_path_override.or_else(|| {
            self.current_path
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
        });

        ScanProgress {
            scanned_files: self.scanned_files.load(Ordering::Relaxed),
            scanned_dirs: self.scanned_dirs.load(Ordering::Relaxed),
            scanned_bytes: self.scanned_bytes.load(Ordering::Relaxed),
            current_path,
            elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            is_complete,
            errors: self.error_count.load(Ordering::Relaxed),
        }
    }

    fn send_snapshot(&self, snapshot: ScanProgress) {
        if let Some(tx) = &self.primary_tx {
            let _ = tx.send(snapshot.clone());
        }
        if let Some(tx) = &self.secondary_tx {
            let _ = tx.send(snapshot);
        }
    }

    fn mark_visited_dir(&self, path: &Path) -> bool {
        let Some(visited_mutex) = &self.visited_dirs else {
            return true;
        };

        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };

        match visited_mutex.lock() {
            Ok(mut set) => set.insert(canonical),
            Err(_) => false,
        }
    }
}

/// Intermediate lightweight representation of a scanned file before arena flattening.
struct ScannedFile {
    name: String,
    path: PathBuf,
    size_bytes: u64,
    allocated_bytes: u64,
    modified_unix: i64,
    extension: String,
    category: FileCategory,
}

/// Intermediate subtree holding incremental bottom-up rollup metrics.
struct ScannedSubtree {
    name: String,
    path: PathBuf,
    modified_unix: i64,
    size_bytes: u64,
    allocated_bytes: u64,
    file_count: u64,
    dir_count: u64,
    files: Vec<ScannedFile>,
    subdirs: Vec<ScannedSubtree>,
    histograms: ScanHistograms,
}

/// Synchronously scan `root` in parallel using `rayon` and return a rolled-up [`ScanResult`].
pub fn scan_directory_sync(
    root: impl AsRef<Path>,
    opts: ScanOptions,
) -> Result<ScanResult, ScannerError> {
    scan_directory_internal(root.as_ref(), &opts, None)
}

/// Spawn a background thread that runs [`scan_directory_sync`] in parallel and streams [`ScanProgress`].
pub fn spawn_scan(root: impl AsRef<Path>, opts: ScanOptions) -> ScanHandle {
    let root_path = root.as_ref().to_path_buf();
    let cancel_token = opts.cancel_token.clone();
    let (progress_tx, progress_rx) = mpsc::channel();

    let spawn_root = root_path.clone();
    let builder = std::thread::Builder::new().name("tangolens-scanner".to_string());
    let join_result =
        builder.spawn(move || scan_directory_internal(&spawn_root, &opts, Some(progress_tx)));

    let join_handle = match join_result {
        Ok(handle) => Some(handle),
        Err(err) => {
            let msg = format!("failed to spawn scanner thread: {err}");
            let fallback_path = root_path.clone();
            // Fall back to returning the error cleanly on join without panicking.
            std::thread::Builder::new()
                .spawn(move || {
                    Err(ScannerError::Io {
                        path: fallback_path,
                        message: msg,
                    })
                })
                .ok()
        }
    };

    ScanHandle {
        progress_rx,
        cancel_token,
        join_handle,
        root_path,
    }
}

fn scan_directory_internal(
    root: &Path,
    opts: &ScanOptions,
    secondary_tx: Option<mpsc::Sender<ScanProgress>>,
) -> Result<ScanResult, ScannerError> {
    let root_meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ScannerError::RootNotFound(root.to_path_buf()));
        }
        Err(err) => {
            return Err(ScannerError::Io {
                path: root.to_path_buf(),
                message: err.to_string(),
            });
        }
    };

    if root_meta.file_type().is_symlink() {
        if opts.skip_symlinks {
            return Err(ScannerError::NotADirectory(root.to_path_buf()));
        }
        let target_meta = fs::metadata(root).map_err(|err| ScannerError::Io {
            path: root.to_path_buf(),
            message: err.to_string(),
        })?;
        if !target_meta.is_dir() {
            return Err(ScannerError::NotADirectory(root.to_path_buf()));
        }
    } else if !root_meta.is_dir() {
        return Err(ScannerError::NotADirectory(root.to_path_buf()));
    }

    let root_canonical = if opts.skip_symlinks {
        None
    } else {
        fs::canonicalize(root).ok()
    };

    let state = SharedScanState::new(opts, secondary_tx, root_canonical);
    let root_modified = metadata_modified_unix(&root_meta);

    let root_subtree = scan_dir_node(root, root_modified, 0, opts, &state);
    let cancelled = opts.cancel_token.is_cancelled();

    let mut tree = DiskTree::new(root.to_path_buf());
    if let Some(root_node) = tree.get_mut(tree.root) {
        root_node.modified_unix = root_subtree.modified_unix;
        root_node.size_bytes = root_subtree.size_bytes;
        root_node.allocated_bytes = root_subtree.allocated_bytes;
        root_node.file_count = root_subtree.file_count;
        root_node.dir_count = root_subtree.dir_count;
    }

    let root_id = tree.root;
    flatten_subtree_into_tree(&mut tree, root_id, &root_subtree);

    let final_progress = state.snapshot(Some(root.to_path_buf()), !cancelled);
    state.send_snapshot(final_progress.clone());

    let errors = state
        .errors
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();

    Ok(ScanResult {
        tree,
        histograms: root_subtree.histograms,
        progress: final_progress,
        cancelled,
        skipped_symlinks: state.skipped_symlinks.load(Ordering::Relaxed),
        errors,
    })
}

fn scan_dir_node(
    dir_path: &Path,
    modified_unix: i64,
    depth: usize,
    opts: &ScanOptions,
    state: &SharedScanState,
) -> ScannedSubtree {
    let dir_name = path_display_name(dir_path);
    let mut subtree = ScannedSubtree {
        name: dir_name,
        path: dir_path.to_path_buf(),
        modified_unix,
        size_bytes: 0,
        allocated_bytes: 0,
        file_count: 0,
        dir_count: 0,
        files: Vec::new(),
        subdirs: Vec::new(),
        histograms: ScanHistograms::default(),
    };

    state.scanned_dirs.fetch_add(1, Ordering::Relaxed);
    state.maybe_emit_progress(dir_path);

    if opts.cancel_token.is_cancelled() {
        return subtree;
    }

    if let Some(max_depth) = opts.max_depth {
        if depth > max_depth {
            return subtree;
        }
    }

    let read_dir = match fs::read_dir(dir_path) {
        Ok(rd) => rd,
        Err(err) => {
            state.record_error(dir_path.to_path_buf(), err.to_string());
            return subtree;
        }
    };

    let mut pending_subdirs: Vec<(PathBuf, i64)> = Vec::new();
    let mut batch_files: u64 = 0;
    let mut batch_bytes: u64 = 0;

    for entry_res in read_dir {
        if opts.cancel_token.is_cancelled() {
            break;
        }

        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                state.record_error(dir_path.to_path_buf(), err.to_string());
                continue;
            }
        };

        let entry_path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                state.record_error(entry_path, err.to_string());
                continue;
            }
        };

        let is_symlink = file_type.is_symlink();
        if is_symlink && opts.skip_symlinks {
            state.skipped_symlinks.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        // Use symlink_metadata when skipping symlinks so we never traverse reparse targets;
        // otherwise follow metadata to classify the target file/dir while guarding cycles below.
        let meta = if opts.skip_symlinks {
            match fs::symlink_metadata(&entry_path) {
                Ok(m) => m,
                Err(err) => {
                    state.record_error(entry_path, err.to_string());
                    continue;
                }
            }
        } else {
            match fs::metadata(&entry_path) {
                Ok(m) => m,
                Err(err) => {
                    state.record_error(entry_path, err.to_string());
                    continue;
                }
            }
        };

        if opts.skip_symlinks && is_reparse_link(&meta) {
            state.skipped_symlinks.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        if !opts.include_hidden && is_hidden_entry(&entry_path, &meta) {
            continue;
        }

        let entry_modified = metadata_modified_unix(&meta);

        if meta.is_dir() {
            let can_descend = opts.max_depth.is_none_or(|max_depth| depth < max_depth);

            if can_descend {
                if !opts.skip_symlinks && !state.mark_visited_dir(&entry_path) {
                    state.skipped_symlinks.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                pending_subdirs.push((entry_path, entry_modified));
            } else {
                // Depth limit reached: record the directory shell without recursing further.
                subtree.subdirs.push(ScannedSubtree {
                    name: path_display_name(&entry_path),
                    path: entry_path,
                    modified_unix: entry_modified,
                    size_bytes: 0,
                    allocated_bytes: 0,
                    file_count: 0,
                    dir_count: 0,
                    files: Vec::new(),
                    subdirs: Vec::new(),
                    histograms: ScanHistograms::default(),
                });
            }
        } else if meta.is_file() {
            let size_bytes = meta.len();
            let allocated_bytes = estimate_allocated_bytes(size_bytes);
            let name = path_display_name(&entry_path);
            let extension = entry_path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let category = classify_extension(&extension);

            subtree.histograms.record_file(&extension, size_bytes);
            subtree.size_bytes = subtree.size_bytes.saturating_add(size_bytes);
            subtree.allocated_bytes = subtree.allocated_bytes.saturating_add(allocated_bytes);
            subtree.file_count = subtree.file_count.saturating_add(1);

            batch_files = batch_files.saturating_add(1);
            batch_bytes = batch_bytes.saturating_add(size_bytes);

            subtree.files.push(ScannedFile {
                name,
                path: entry_path,
                size_bytes,
                allocated_bytes,
                modified_unix: entry_modified,
                extension,
                category,
            });
        }
    }

    if batch_files > 0 {
        state
            .scanned_files
            .fetch_add(batch_files, Ordering::Relaxed);
        state
            .scanned_bytes
            .fetch_add(batch_bytes, Ordering::Relaxed);
        state.maybe_emit_progress(dir_path);
    }

    if !opts.cancel_token.is_cancelled() && !pending_subdirs.is_empty() {
        let scanned_children: Vec<ScannedSubtree> = if pending_subdirs.len() > 1 {
            pending_subdirs
                .into_par_iter()
                .map(|(sub_path, sub_mod)| {
                    scan_dir_node(&sub_path, sub_mod, depth + 1, opts, state)
                })
                .collect()
        } else {
            pending_subdirs
                .into_iter()
                .map(|(sub_path, sub_mod)| {
                    scan_dir_node(&sub_path, sub_mod, depth + 1, opts, state)
                })
                .collect()
        };

        subtree.subdirs.extend(scanned_children);
    }

    // Bottom-up rollup from direct subdirectories into this directory node.
    for child in &subtree.subdirs {
        subtree.size_bytes = subtree.size_bytes.saturating_add(child.size_bytes);
        subtree.allocated_bytes = subtree
            .allocated_bytes
            .saturating_add(child.allocated_bytes);
        subtree.file_count = subtree.file_count.saturating_add(child.file_count);
        subtree.dir_count = subtree
            .dir_count
            .saturating_add(1)
            .saturating_add(child.dir_count);
        subtree.histograms.merge_from(&child.histograms);
    }

    subtree.files.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    subtree.subdirs.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });

    subtree
}

fn flatten_subtree_into_tree(tree: &mut DiskTree, parent_id: NodeId, subtree: &ScannedSubtree) {
    // Iterative DFS using an explicit stack to avoid call-stack overflow on deep trees.
    let mut stack: Vec<(NodeId, &ScannedSubtree)> = vec![(parent_id, subtree)];

    while let Some((curr_parent_id, node)) = stack.pop() {
        for sub in &node.subdirs {
            let sub_id = tree.insert_node(FileEntry {
                id: NodeId(0),
                name: sub.name.clone(),
                path: sub.path.clone(),
                parent: Some(curr_parent_id),
                is_dir: true,
                size_bytes: sub.size_bytes,
                allocated_bytes: sub.allocated_bytes,
                modified_unix: sub.modified_unix,
                extension: String::new(),
                category: FileCategory::Other,
                children: Vec::new(),
                file_count: sub.file_count,
                dir_count: sub.dir_count,
            });
            stack.push((sub_id, sub));
        }

        for file in &node.files {
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: file.name.clone(),
                path: file.path.clone(),
                parent: Some(curr_parent_id),
                is_dir: false,
                size_bytes: file.size_bytes,
                allocated_bytes: file.allocated_bytes,
                modified_unix: file.modified_unix,
                extension: file.extension.clone(),
                category: file.category,
                children: Vec::new(),
                file_count: 1,
                dir_count: 0,
            });
        }
    }
}

/// Recompute `size_bytes`, `allocated_bytes`, `file_count`, and `dir_count` bottom-up across an
/// entire [`DiskTree`] (for example after external insertions or deletions).
pub fn rollup_tree_stats(tree: &mut DiskTree) {
    if tree.is_empty() {
        return;
    }

    let mut stack: Vec<(NodeId, bool)> = vec![(tree.root, false)];
    while let Some((node_id, visited)) = stack.pop() {
        let Some(is_dir) = tree.get(node_id).map(|n| n.is_dir) else {
            continue;
        };

        if !is_dir {
            if let Some(file_node) = tree.get_mut(node_id) {
                file_node.file_count = 1;
                file_node.dir_count = 0;
            }
            continue;
        }

        if visited {
            let children = match tree.get(node_id) {
                Some(node) => node.children.clone(),
                None => continue,
            };

            let mut total_size = 0_u64;
            let mut total_alloc = 0_u64;
            let mut total_files = 0_u64;
            let mut total_dirs = 0_u64;

            for child_id in children {
                if let Some(child) = tree.get(child_id) {
                    total_size = total_size.saturating_add(child.size_bytes);
                    total_alloc = total_alloc.saturating_add(child.allocated_bytes);
                    total_files = total_files.saturating_add(child.file_count);
                    if child.is_dir {
                        total_dirs = total_dirs.saturating_add(1).saturating_add(child.dir_count);
                    }
                }
            }

            if let Some(dir_node) = tree.get_mut(node_id) {
                dir_node.size_bytes = total_size;
                dir_node.allocated_bytes = total_alloc;
                dir_node.file_count = total_files;
                dir_node.dir_count = total_dirs;
            }
        } else {
            stack.push((node_id, true));
            if let Some(node) = tree.get(node_id) {
                for &child_id in &node.children {
                    stack.push((child_id, false));
                }
            }
        }
    }
}

/// Compute extension and category histograms over `tree` starting at `scope` (or `tree.root`).
pub fn compute_histograms(tree: &DiskTree, scope: Option<NodeId>) -> ScanHistograms {
    let mut histograms = ScanHistograms::default();
    let start_id = scope.unwrap_or(tree.root);
    let mut stack = vec![start_id];

    while let Some(node_id) = stack.pop() {
        let Some(node) = tree.get(node_id) else {
            continue;
        };

        if node.is_dir {
            for &child_id in &node.children {
                stack.push(child_id);
            }
        } else {
            histograms.record_file(&node.extension, node.size_bytes);
        }
    }

    histograms
}

fn path_display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn estimate_allocated_bytes(size_bytes: u64) -> u64 {
    if size_bytes == 0 {
        0
    } else {
        size_bytes
            .div_ceil(CLUSTER_BYTES)
            .saturating_mul(CLUSTER_BYTES)
    }
}

fn metadata_modified_unix(meta: &Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|dur| i64::try_from(dur.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(windows)]
fn is_reparse_link(meta: &Metadata) -> bool {
    // `file_type().is_symlink()` on Windows already covers both SYMLINK and MOUNT_POINT (junctions).
    meta.file_type().is_symlink()
}

#[cfg(not(windows))]
fn is_reparse_link(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(windows)]
fn is_hidden_entry(path: &Path, meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    if (meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0 {
        return true;
    }
    path.file_name()
        .map(|n| n.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn is_hidden_entry(path: &Path, _meta: &Metadata) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tid = format!("{:?}", std::thread::current().id());
            let clean_tid: String = tid.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            let path =
                std::env::temp_dir().join(format!("tangolens_{prefix}_{unique}_{clean_tid}"));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = fs::File::create(path)?;
        f.write_all(bytes)?;
        Ok(())
    }

    #[test]
    fn classify_extension_handles_dots_case_and_categories() {
        assert_eq!(classify_extension("rs"), FileCategory::Code);
        assert_eq!(classify_extension(".RS"), FileCategory::Code);
        assert_eq!(classify_extension("png"), FileCategory::Media);
        assert_eq!(classify_extension(".zip"), FileCategory::Archive);
        assert_eq!(classify_extension("md"), FileCategory::Document);
        assert_eq!(classify_extension("exe"), FileCategory::Executable);
        assert_eq!(classify_extension("ini"), FileCategory::System);
        assert_eq!(classify_extension("weirdext"), FileCategory::Other);
        assert_eq!(classify_extension(""), FileCategory::Other);
    }

    #[test]
    fn discover_drives_returns_populated_list_on_host() {
        let drives = discover_drives();
        assert!(!drives.is_empty(), "expected at least one mounted drive");
        for drive in &drives {
            assert!(!drive.drive_letter.is_empty());
            assert!(drive.free_bytes <= drive.total_bytes || drive.total_bytes == 0);
            assert_eq!(
                drive.used_bytes,
                drive.total_bytes.saturating_sub(drive.free_bytes)
            );
        }
    }

    #[test]
    fn sync_scan_rolls_up_nested_dirs_empty_files_and_histograms(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("nested_rollup")?;
        let root = tmp.path();

        write_bytes(&root.join("main.rs"), &[b'a'; 120])?;
        write_bytes(&root.join("empty.txt"), &[])?;
        write_bytes(&root.join("README"), &[b'x'; 10])?;
        write_bytes(&root.join("assets").join("logo.PNG"), &[1_u8; 500])?;
        write_bytes(
            &root.join("assets").join("nested").join("bundle.zip"),
            &[2_u8; 300],
        )?;
        fs::create_dir_all(root.join("empty_dir"))?;

        let (tx, rx) = mpsc::channel();
        let opts = ScanOptions::default()
            .with_progress_tx(tx)
            .with_progress_interval_ms(0);

        let result = scan_directory_sync(root, opts)?;
        assert!(!result.cancelled);
        assert!(result.errors.is_empty());

        let root_node = result
            .tree
            .get(result.tree.root)
            .ok_or("missing root node")?;
        assert_eq!(root_node.size_bytes, 120 + 10 + 500 + 300);
        assert_eq!(root_node.file_count, 5);
        assert_eq!(root_node.dir_count, 3); // assets, assets/nested, empty_dir

        let assets_id = result
            .tree
            .find_by_path(&root.join("assets"))
            .ok_or("missing assets dir")?;
        let assets_node = result.tree.get(assets_id).ok_or("missing assets entry")?;
        assert_eq!(assets_node.size_bytes, 800);
        assert_eq!(assets_node.file_count, 2);
        assert_eq!(assets_node.dir_count, 1);

        let empty_file_id = result
            .tree
            .find_by_path(&root.join("empty.txt"))
            .ok_or("missing empty.txt")?;
        let empty_file = result
            .tree
            .get(empty_file_id)
            .ok_or("missing empty.txt entry")?;
        assert_eq!(empty_file.size_bytes, 0);
        assert_eq!(empty_file.allocated_bytes, 0);
        assert_eq!(empty_file.file_count, 1);
        assert_eq!(empty_file.category, FileCategory::Document);

        let empty_dir_id = result
            .tree
            .find_by_path(&root.join("empty_dir"))
            .ok_or("missing empty_dir")?;
        let empty_dir = result
            .tree
            .get(empty_dir_id)
            .ok_or("missing empty_dir entry")?;
        assert_eq!(empty_dir.size_bytes, 0);
        assert_eq!(empty_dir.file_count, 0);
        assert_eq!(empty_dir.dir_count, 0);

        // Verify histograms (both scan-time and recomputed over subtree).
        assert_eq!(
            result
                .histograms
                .by_extension
                .get("rs")
                .map(|s| (s.file_count, s.total_bytes)),
            Some((1, 120))
        );
        assert_eq!(
            result
                .histograms
                .by_extension
                .get("txt")
                .map(|s| (s.file_count, s.total_bytes)),
            Some((1, 0))
        );
        assert_eq!(
            result
                .histograms
                .by_extension
                .get("png")
                .map(|s| (s.file_count, s.total_bytes)),
            Some((1, 500))
        );
        assert_eq!(
            result
                .histograms
                .by_extension
                .get("")
                .map(|s| (s.file_count, s.total_bytes)),
            Some((1, 10))
        );
        assert_eq!(
            result
                .histograms
                .by_category
                .get(&FileCategory::Media)
                .map(|s| s.total_bytes),
            Some(500)
        );

        let assets_hist = compute_histograms(&result.tree, Some(assets_id));
        assert_eq!(assets_hist.by_extension.len(), 2);
        assert_eq!(
            assets_hist
                .by_category
                .get(&FileCategory::Archive)
                .map(|s| s.total_bytes),
            Some(300)
        );

        // Verify streamed progress ended with is_complete = true.
        let updates: Vec<ScanProgress> = rx.try_iter().collect();
        assert!(!updates.is_empty());
        let last = updates.last().ok_or("expected progress updates")?;
        assert!(last.is_complete);
        assert_eq!(last.scanned_files, 5);
        assert_eq!(last.scanned_bytes, 930);

        Ok(())
    }

    #[test]
    fn rollup_tree_stats_recomputes_manually_modified_tree(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("manual_rollup")?;
        let root = tmp.path();
        write_bytes(&root.join("a").join("one.bin"), &[9_u8; 64])?;

        let mut result = scan_directory_sync(root, ScanOptions::default())?;
        let dir_a = result
            .tree
            .find_by_path(&root.join("a"))
            .ok_or("missing dir a")?;

        result.tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "two.bin".to_string(),
            path: root.join("a").join("two.bin"),
            parent: Some(dir_a),
            is_dir: false,
            size_bytes: 36,
            allocated_bytes: 4096,
            modified_unix: 0,
            extension: "bin".to_string(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        rollup_tree_stats(&mut result.tree);

        let root_node = result.tree.get(result.tree.root).ok_or("missing root")?;
        assert_eq!(root_node.size_bytes, 100);
        assert_eq!(root_node.file_count, 2);
        assert_eq!(root_node.dir_count, 1);
        Ok(())
    }

    #[test]
    fn cancel_token_stops_sync_and_background_scans() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("cancel_test")?;
        let root = tmp.path();

        for i in 0..24 {
            write_bytes(
                &root.join(format!("dir_{i:02}")).join("file.dat"),
                &[1_u8; 32],
            )?;
        }

        // Pre-cancelled synchronous scan halts immediately.
        let token = ScanCancelToken::new();
        token.cancel();
        let sync_res = scan_directory_sync(
            root,
            ScanOptions::default().with_cancel_token(token.clone()),
        )?;
        assert!(sync_res.cancelled);
        assert!(!sync_res.progress.is_complete);
        let root_node = sync_res
            .tree
            .get(sync_res.tree.root)
            .ok_or("missing root")?;
        assert_eq!(root_node.file_count, 0);

        // Background scan via spawn_scan with pre-armed cancel and progress receiver.
        let bg_token = ScanCancelToken::new();
        bg_token.cancel();
        let handle = spawn_scan(root, ScanOptions::default().with_cancel_token(bg_token));
        let bg_res = handle.join()?;
        assert!(bg_res.cancelled);

        Ok(())
    }

    #[test]
    fn spawn_scan_streams_progress_and_completes_tree() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("spawn_ok")?;
        let root = tmp.path();

        for d in 0..6 {
            for f in 0..4 {
                write_bytes(
                    &root
                        .join(format!("folder_{d}"))
                        .join(format!("item_{f}.rs")),
                    &[b'r'; 64],
                )?;
            }
        }

        let handle = spawn_scan(root, ScanOptions::default().with_progress_interval_ms(0));

        let mut received = Vec::new();
        while !handle.is_finished() {
            if let Some(p) = handle.try_recv_progress() {
                received.push(p);
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        if let Some(last) = handle.drain_latest_progress() {
            received.push(last);
        }

        let res = handle.join()?;
        assert!(!res.cancelled);
        assert!(res.progress.is_complete);
        assert_eq!(res.progress.scanned_files, 24);
        assert_eq!(res.progress.scanned_bytes, 24 * 64);

        let root_node = res.tree.get(res.tree.root).ok_or("missing root")?;
        assert_eq!(root_node.file_count, 24);
        assert_eq!(root_node.dir_count, 6);
        assert!(!received.is_empty());

        Ok(())
    }

    #[test]
    fn missing_and_non_dir_roots_return_typed_errors() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("error_roots")?;
        let missing = tmp.path().join("does_not_exist");
        let err = scan_directory_sync(&missing, ScanOptions::default())
            .err()
            .ok_or("expected RootNotFound")?;
        assert_eq!(err, ScannerError::RootNotFound(missing));

        let file_path = tmp.path().join("plain.txt");
        write_bytes(&file_path, b"hello")?;
        let err2 = scan_directory_sync(&file_path, ScanOptions::default())
            .err()
            .ok_or("expected NotADirectory")?;
        assert_eq!(err2, ScannerError::NotADirectory(file_path));

        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_junction_cycle_is_skipped_and_never_loops() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = TempDirGuard::new("junction_cycle")?;
        let root = tmp.path();
        let sub = root.join("sub");
        write_bytes(&sub.join("data.log"), &[7_u8; 100])?;

        let junction = sub.join("loop_to_root");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &root.to_string_lossy(),
            ])
            .output();

        let created = status.map(|o| o.status.success()).unwrap_or(false);

        if created {
            // Default: skip_symlinks = true skips the junction completely.
            let skipped = scan_directory_sync(root, ScanOptions::default())?;
            assert_eq!(skipped.skipped_symlinks, 1);
            let root_node = skipped.tree.get(skipped.tree.root).ok_or("missing root")?;
            assert_eq!(root_node.file_count, 1);
            assert_eq!(root_node.size_bytes, 100);

            // Even with skip_symlinks = false, cycle protection prevents infinite loops.
            let followed =
                scan_directory_sync(root, ScanOptions::default().with_skip_symlinks(false))?;
            assert!(!followed.cancelled);
            assert!(followed.skipped_symlinks >= 1);
        }

        Ok(())
    }
}
