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

/// Windows file attribute indicating a sparse file whose physical size may be far smaller than `meta.len()`.
pub const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0000_0200;
/// Windows file attribute indicating NTFS-compressed storage.
pub const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x0000_0800;
/// Windows file attribute indicating offline / cloud-only storage.
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
/// Windows file attribute indicating content is fetched remotely when opened (Files On-Demand).
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// Windows file attribute indicating content is fetched remotely on read (OneDrive Files On-Demand).
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

const CLOUD_PLACEHOLDER_MASK: u32 =
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_OFFLINE;
const SPARSE_OR_COMPRESSED_MASK: u32 = FILE_ATTRIBUTE_SPARSE_FILE | FILE_ATTRIBUTE_COMPRESSED;

/// Return `true` when Windows file attributes identify a cloud-only / offline placeholder.
#[inline]
pub const fn is_cloud_placeholder_attributes(attrs: u32) -> bool {
    (attrs & CLOUD_PLACEHOLDER_MASK) != 0
}

/// Return `true` when Windows file attributes indicate sparse or NTFS-compressed allocation.
#[inline]
pub const fn is_sparse_or_compressed_attributes(attrs: u32) -> bool {
    (attrs & SPARSE_OR_COMPRESSED_MASK) != 0
}

/// Physical on-disk byte sizing resolved for a single file entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileDiskSize {
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub is_cloud_placeholder: bool,
}

/// Windows file attribute indicating a hidden entry.
#[cfg(windows)]
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
/// Windows file attribute indicating a directory.
#[cfg(windows)]
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Windows file attribute indicating a reparse point (symlink, junction, or cloud tag).
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
#[cfg(windows)]
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
#[cfg(windows)]
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// Raw entry retrieved from a single batched OS directory enumeration syscall.
#[cfg(windows)]
#[derive(Debug, Clone)]
pub(crate) struct RawDirEntry {
    pub name: String,
    pub path: PathBuf,
    pub attrs: u32,
    pub reparse_tag: u32,
    pub size_bytes: u64,
    pub modified_unix: i64,
}

#[cfg(windows)]
impl RawDirEntry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
    }

    #[inline]
    pub fn is_symlink_or_junction(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            && (self.reparse_tag == IO_REPARSE_TAG_SYMLINK
                || self.reparse_tag == IO_REPARSE_TAG_MOUNT_POINT)
    }

    #[inline]
    pub fn is_hidden(&self) -> bool {
        (self.attrs & FILE_ATTRIBUTE_HIDDEN) != 0 || self.name.starts_with('.')
    }
}

#[cfg(windows)]
fn to_extended_search_pattern(dir_path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw = dir_path.to_string_lossy().replace('/', "\\");
    let trimmed = raw.trim_end_matches('\\');
    let pattern = if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
        format!(r"{trimmed}\*")
    } else if let Some(unc_rest) = trimmed.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc_rest}\*")
    } else if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        format!(r"\\?\{trimmed}\*")
    } else {
        format!(r"{trimmed}\*")
    };
    let mut wide: Vec<u16> = std::ffi::OsStr::new(&pattern).encode_wide().collect();
    wide.push(0);
    wide
}

#[cfg(windows)]
fn filetime_to_unix_secs(low: u32, high: u32) -> i64 {
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ticks = ((high as u64) << 32) | (low as u64);
    if ticks >= WINDOWS_EPOCH_DIFF_100NS {
        i64::try_from((ticks - WINDOWS_EPOCH_DIFF_100NS) / 10_000_000).unwrap_or(i64::MAX)
    } else {
        0
    }
}

/// Fast batched Windows directory enumeration using `FindFirstFileExW` with
/// `FindExInfoBasic` (skipping 8.3 short names) and `FIND_FIRST_EX_LARGE_FETCH`.
#[cfg(windows)]
pub(crate) fn enumerate_dir_win32(dir_path: &Path) -> Result<Vec<RawDirEntry>, std::io::Error> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    const FIND_EX_INFO_BASIC: u32 = 1;
    const FIND_EX_SEARCH_NAME_MATCH: u32 = 0;
    const FIND_FIRST_EX_LARGE_FETCH: u32 = 2;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_NO_MORE_FILES: u32 = 18;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct Win32FindDataW {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        n_file_size_high: u32,
        n_file_size_low: u32,
        dw_reserved0: u32,
        dw_reserved1: u32,
        c_file_name: [u16; 260],
        c_alternate_file_name: [u16; 14],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn FindFirstFileExW(
            lp_file_name: *const u16,
            f_info_level_id: u32,
            lp_find_file_data: *mut Win32FindDataW,
            f_search_op: u32,
            lp_search_filter: *mut c_void,
            dw_additional_flags: u32,
        ) -> *mut c_void;
        fn FindNextFileW(h_find_file: *mut c_void, lp_find_file_data: *mut Win32FindDataW) -> i32;
        fn FindClose(h_find_file: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    struct FindHandle(*mut c_void);
    impl Drop for FindHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 as isize != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = FindClose(self.0);
                }
            }
        }
    }

    let pattern = to_extended_search_pattern(dir_path);
    let mut data = std::mem::MaybeUninit::<Win32FindDataW>::zeroed();
    let raw_handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FIND_EX_INFO_BASIC,
            data.as_mut_ptr(),
            FIND_EX_SEARCH_NAME_MATCH,
            std::ptr::null_mut(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };

    if raw_handle.is_null() || raw_handle as isize == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new());
        }
        return Err(std::io::Error::from_raw_os_error(err as i32));
    }

    let _guard = FindHandle(raw_handle);
    let mut entries = Vec::new();

    loop {
        let fd = unsafe { data.assume_init_read() };
        let name_len = fd
            .c_file_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fd.c_file_name.len());
        let slice = &fd.c_file_name[..name_len];

        // Skip "." and ".." directory pseudo-entries.
        let is_dot = name_len == 1 && slice[0] == b'.' as u16;
        let is_dotdot = name_len == 2 && slice[0] == b'.' as u16 && slice[1] == b'.' as u16;
        if !is_dot && !is_dotdot && name_len > 0 {
            let os_name = std::ffi::OsString::from_wide(slice);
            let name = os_name.to_string_lossy().into_owned();
            let path = dir_path.join(&os_name);
            let size_bytes = ((fd.n_file_size_high as u64) << 32) | (fd.n_file_size_low as u64);
            let modified_unix = filetime_to_unix_secs(
                fd.ft_last_write_time.dw_low_date_time,
                fd.ft_last_write_time.dw_high_date_time,
            );
            entries.push(RawDirEntry {
                name,
                path,
                attrs: fd.dw_file_attributes,
                reparse_tag: fd.dw_reserved0,
                size_bytes,
                modified_unix,
            });
        }

        let ok = unsafe { FindNextFileW(raw_handle, data.as_mut_ptr()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_NO_MORE_FILES {
                return Err(std::io::Error::from_raw_os_error(err as i32));
            }
            break;
        }
    }

    Ok(entries)
}

#[cfg(windows)]
fn resolve_file_sizes_from_attrs(path: &Path, attrs: u32, logical: u64) -> FileDiskSize {
    if is_cloud_placeholder_attributes(attrs) {
        return FileDiskSize {
            size_bytes: 0,
            allocated_bytes: 0,
            is_cloud_placeholder: true,
        };
    }
    if is_sparse_or_compressed_attributes(attrs) {
        if let Some(physical) = query_compressed_file_size(path) {
            return FileDiskSize {
                size_bytes: physical,
                allocated_bytes: physical,
                is_cloud_placeholder: false,
            };
        }
    }
    FileDiskSize {
        size_bytes: logical,
        allocated_bytes: estimate_allocated_bytes(logical),
        is_cloud_placeholder: false,
    }
}

/// Resolve physical disk usage for `path` given its `meta`, accounting for Windows
/// cloud-only placeholders (0 bytes locally) and sparse/compressed files via `GetCompressedFileSizeW`.
pub fn resolve_file_sizes(path: &Path, meta: &Metadata) -> FileDiskSize {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let attrs = meta.file_attributes();
        if is_cloud_placeholder_attributes(attrs) {
            return FileDiskSize {
                size_bytes: 0,
                allocated_bytes: 0,
                is_cloud_placeholder: true,
            };
        }
        let logical = meta.len();
        if is_sparse_or_compressed_attributes(attrs) {
            if let Some(physical) = query_compressed_file_size(path) {
                return FileDiskSize {
                    size_bytes: physical,
                    allocated_bytes: physical,
                    is_cloud_placeholder: false,
                };
            }
        }
        FileDiskSize {
            size_bytes: logical,
            allocated_bytes: estimate_allocated_bytes(logical),
            is_cloud_placeholder: false,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        let logical = meta.len();
        FileDiskSize {
            size_bytes: logical,
            allocated_bytes: estimate_allocated_bytes(logical),
            is_cloud_placeholder: false,
        }
    }
}

/// Return `true` if `path` currently represents a Windows cloud-only / offline placeholder.
/// Uses `symlink_metadata` so no placeholder file content is opened or recalled.
pub fn is_cloud_placeholder_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        fs::symlink_metadata(path)
            .map(|m| is_cloud_placeholder_attributes(m.file_attributes()))
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Return `(volume_serial_number, file_index_64, link_count)` for an open file handle on Windows.
/// Used by duplicate detection to recognize NTFS hardlinks sharing the exact same physical blocks.
#[cfg(windows)]
pub fn file_physical_identity(file: &fs::File) -> Option<(u32, u64, u32)> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let file_index = ((info.n_file_index_high as u64) << 32) | (info.n_file_index_low as u64);
    Some((
        info.dw_volume_serial_number,
        file_index,
        info.n_number_of_links,
    ))
}

#[cfg(not(windows))]
pub fn file_physical_identity(_file: &fs::File) -> Option<(u32, u64, u32)> {
    None
}

#[cfg(windows)]
fn query_compressed_file_size(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    const INVALID_FILE_SIZE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCompressedFileSizeW(lp_file_name: *const u16, lp_file_size_high: *mut u32) -> u32;
        fn GetLastError() -> u32;
    }

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);

    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == INVALID_FILE_SIZE {
        let err = unsafe { GetLastError() };
        if err != 0 {
            return None;
        }
    }
    Some(((high as u64) << 32) | (low as u64))
}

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
    /// Count of Windows cloud-only / offline placeholder files treated as 0 local bytes.
    pub skipped_cloud_files: u64,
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
    skipped_cloud_files: AtomicU64,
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
            skipped_cloud_files: AtomicU64::new(0),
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

/// Compute the dominant [`FileCategory`] by byte total across `histograms`.
fn dominant_category_from_histograms(histograms: &ScanHistograms) -> FileCategory {
    histograms
        .by_category
        .iter()
        .max_by(|(cat_a, stat_a), (cat_b, stat_b)| {
            stat_a
                .total_bytes
                .cmp(&stat_b.total_bytes)
                .then_with(|| cat_a.label().cmp(cat_b.label()))
        })
        .filter(|(_, stats)| stats.total_bytes > 0)
        .map(|(&cat, _)| cat)
        .unwrap_or(FileCategory::Other)
}

fn dominant_category_from_children(
    items: impl Iterator<Item = (FileCategory, u64)>,
) -> FileCategory {
    let mut totals = [0u64; FileCategory::COUNT];
    for (cat, bytes) in items {
        let slot = cat.index();
        totals[slot] = totals[slot].saturating_add(bytes);
    }
    let best = totals
        .iter()
        .enumerate()
        .max_by_key(|&(_, bytes)| *bytes)
        .filter(|&(_, bytes)| *bytes > 0)
        .map(|(slot, _)| slot);
    match best {
        Some(slot) => FileCategory::from_index(slot),
        None => FileCategory::Other,
    }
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
    dominant_category: FileCategory,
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

/// Spawn concurrent background scans across multiple drive roots in parallel.
pub fn spawn_multi_scan(roots: Vec<PathBuf>, opts: ScanOptions) -> Vec<(PathBuf, ScanHandle)> {
    roots
        .into_iter()
        .map(|root| {
            let per_opts = opts.clone();
            let handle = spawn_scan(&root, per_opts);
            (root, handle)
        })
        .collect()
}

/// Merge multiple per-drive [`DiskTree`] instances under a virtual `"All Drives"` root node
/// while preserving exact rolled-up totals, dominant categories, and unique `path_to_id` lookups.
pub fn merge_drive_trees(trees: &[(PathBuf, Arc<DiskTree>)]) -> DiskTree {
    let mut merged = DiskTree::new(PathBuf::from("All Drives"));
    let total_nodes: usize = trees.iter().map(|(_, t)| t.nodes.len()).sum();
    merged.nodes.reserve(total_nodes);
    merged.path_to_id.reserve(total_nodes);
    merged.name_index.reserve(total_nodes / 2);
    let virtual_root = merged.root;

    let mut sorted_trees: Vec<&(PathBuf, Arc<DiskTree>)> = trees.iter().collect();
    sorted_trees.sort_by(|a, b| a.0.cmp(&b.0));

    let mut total_size = 0u64;
    let mut total_alloc = 0u64;
    let mut total_files = 0u64;
    let mut total_dirs = 0u64;
    let mut root_cat_inputs: Vec<(FileCategory, u64)> = Vec::with_capacity(sorted_trees.len());

    for (_drive_root, src_tree) in sorted_trees {
        let Some(src_root_entry) = src_tree.get(src_tree.root) else {
            continue;
        };
        // Iterative DFS cloning each node into the merged arena with remapped IDs.
        let mut stack: Vec<(NodeId, NodeId)> = Vec::new();
        let new_drive_id = merged.insert_node(FileEntry {
            id: NodeId(0),
            name: src_root_entry.name.clone(),
            path: src_root_entry.path.clone(),
            parent: Some(virtual_root),
            is_dir: src_root_entry.is_dir,
            size_bytes: src_root_entry.size_bytes,
            allocated_bytes: src_root_entry.allocated_bytes,
            modified_unix: src_root_entry.modified_unix,
            extension: src_root_entry.extension.clone(),
            category: src_root_entry.category,
            children: Vec::new(),
            file_count: src_root_entry.file_count,
            dir_count: src_root_entry.dir_count,
        });
        root_cat_inputs.push((src_root_entry.category, src_root_entry.size_bytes));
        total_size = total_size.saturating_add(src_root_entry.size_bytes);
        total_alloc = total_alloc.saturating_add(src_root_entry.allocated_bytes);
        total_files = total_files.saturating_add(src_root_entry.file_count);
        total_dirs = total_dirs
            .saturating_add(1)
            .saturating_add(src_root_entry.dir_count);

        stack.push((src_tree.root, new_drive_id));
        while let Some((src_parent_id, dst_parent_id)) = stack.pop() {
            let Some(src_parent) = src_tree.get(src_parent_id) else {
                continue;
            };
            for &src_child_id in &src_parent.children {
                let Some(src_child) = src_tree.get(src_child_id) else {
                    continue;
                };
                let dst_child_id = merged.insert_node(FileEntry {
                    id: NodeId(0),
                    name: src_child.name.clone(),
                    path: src_child.path.clone(),
                    parent: Some(dst_parent_id),
                    is_dir: src_child.is_dir,
                    size_bytes: src_child.size_bytes,
                    allocated_bytes: src_child.allocated_bytes,
                    modified_unix: src_child.modified_unix,
                    extension: src_child.extension.clone(),
                    category: src_child.category,
                    children: Vec::new(),
                    file_count: src_child.file_count,
                    dir_count: src_child.dir_count,
                });
                if src_child.is_dir && !src_child.children.is_empty() {
                    stack.push((src_child_id, dst_child_id));
                }
            }
        }
    }

    let root_dom_cat = dominant_category_from_children(root_cat_inputs.into_iter());
    if let Some(root_node) = merged.get_mut(virtual_root) {
        root_node.size_bytes = total_size;
        root_node.allocated_bytes = total_alloc;
        root_node.file_count = total_files;
        root_node.dir_count = total_dirs;
        root_node.category = root_dom_cat;
    }
    merged.precomputed_rollups = true;

    merged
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
        root_node.category = root_subtree.dominant_category;
    }
    tree.precomputed_rollups = true;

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
        skipped_cloud_files: state.skipped_cloud_files.load(Ordering::Relaxed),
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
        dominant_category: FileCategory::Other,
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

    let mut pending_subdirs: Vec<(PathBuf, i64)> = Vec::new();
    let mut batch_files: u64 = 0;
    let mut batch_bytes: u64 = 0;

    #[cfg(windows)]
    {
        let entries = match enumerate_dir_win32(dir_path) {
            Ok(list) => list,
            Err(err) => {
                state.record_error(dir_path.to_path_buf(), err.to_string());
                return subtree;
            }
        };

        for entry in entries {
            if opts.cancel_token.is_cancelled() {
                break;
            }

            let is_symlink = entry.is_symlink_or_junction();
            if is_symlink && opts.skip_symlinks {
                state.skipped_symlinks.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            if !opts.include_hidden && entry.is_hidden() {
                continue;
            }

            // Fast path: regular files and directories use buffered FindFirstFileExW data directly
            // (zero extra symlink_metadata syscall per entry!). Only follow target metadata when
            // explicitly following symlinks/junctions.
            let (is_dir, logical_size, entry_modified, attrs) = if is_symlink && !opts.skip_symlinks
            {
                match fs::metadata(&entry.path) {
                    Ok(meta) => {
                        use std::os::windows::fs::MetadataExt;
                        (
                            meta.is_dir(),
                            meta.len(),
                            metadata_modified_unix(&meta),
                            meta.file_attributes(),
                        )
                    }
                    Err(err) => {
                        state.record_error(entry.path, err.to_string());
                        continue;
                    }
                }
            } else {
                (
                    entry.is_dir(),
                    entry.size_bytes,
                    entry.modified_unix,
                    entry.attrs,
                )
            };

            if is_dir {
                let can_descend = opts.max_depth.is_none_or(|max_depth| depth < max_depth);

                if can_descend {
                    if !opts.skip_symlinks && !state.mark_visited_dir(&entry.path) {
                        state.skipped_symlinks.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    pending_subdirs.push((entry.path, entry_modified));
                } else {
                    subtree.subdirs.push(ScannedSubtree {
                        name: entry.name,
                        path: entry.path,
                        modified_unix: entry_modified,
                        size_bytes: 0,
                        allocated_bytes: 0,
                        file_count: 0,
                        dir_count: 0,
                        dominant_category: FileCategory::Other,
                        files: Vec::new(),
                        subdirs: Vec::new(),
                        histograms: ScanHistograms::default(),
                    });
                }
            } else {
                let disk_size = resolve_file_sizes_from_attrs(&entry.path, attrs, logical_size);
                if disk_size.is_cloud_placeholder {
                    state.skipped_cloud_files.fetch_add(1, Ordering::Relaxed);
                }
                let size_bytes = disk_size.size_bytes;
                let allocated_bytes = disk_size.allocated_bytes;
                let extension = entry
                    .path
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
                    name: entry.name,
                    path: entry.path,
                    size_bytes,
                    allocated_bytes,
                    modified_unix: entry_modified,
                    extension,
                    category,
                });
            }
        }
    }

    #[cfg(not(windows))]
    {
        let read_dir = match fs::read_dir(dir_path) {
            Ok(rd) => rd,
            Err(err) => {
                state.record_error(dir_path.to_path_buf(), err.to_string());
                return subtree;
            }
        };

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
                    subtree.subdirs.push(ScannedSubtree {
                        name: path_display_name(&entry_path),
                        path: entry_path,
                        modified_unix: entry_modified,
                        size_bytes: 0,
                        allocated_bytes: 0,
                        file_count: 0,
                        dir_count: 0,
                        dominant_category: FileCategory::Other,
                        files: Vec::new(),
                        subdirs: Vec::new(),
                        histograms: ScanHistograms::default(),
                    });
                }
            } else if meta.is_file() {
                let disk_size = resolve_file_sizes(&entry_path, &meta);
                if disk_size.is_cloud_placeholder {
                    state.skipped_cloud_files.fetch_add(1, Ordering::Relaxed);
                }
                let size_bytes = disk_size.size_bytes;
                let allocated_bytes = disk_size.allocated_bytes;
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
    subtree.dominant_category = dominant_category_from_histograms(&subtree.histograms);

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
                category: sub.dominant_category,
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
            let mut cat_inputs: Vec<(FileCategory, u64)> = Vec::with_capacity(children.len());

            for child_id in children {
                if let Some(child) = tree.get(child_id) {
                    total_size = total_size.saturating_add(child.size_bytes);
                    total_alloc = total_alloc.saturating_add(child.allocated_bytes);
                    total_files = total_files.saturating_add(child.file_count);
                    cat_inputs.push((child.category, child.size_bytes));
                    if child.is_dir {
                        total_dirs = total_dirs.saturating_add(1).saturating_add(child.dir_count);
                    }
                }
            }
            let dom_cat = dominant_category_from_children(cat_inputs.into_iter());

            if let Some(dir_node) = tree.get_mut(node_id) {
                dir_node.size_bytes = total_size;
                dir_node.allocated_bytes = total_alloc;
                dir_node.file_count = total_files;
                dir_node.dir_count = total_dirs;
                dir_node.category = dom_cat;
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
    tree.precomputed_rollups = true;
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

#[cfg(not(windows))]
fn is_reparse_link(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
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
        assert_eq!(classify_extension("ps1"), FileCategory::Script);
        assert_eq!(classify_extension("bat"), FileCategory::Script);
        assert_eq!(classify_extension("ini"), FileCategory::ConfigData);
        assert_eq!(classify_extension("json"), FileCategory::ConfigData);
        assert_eq!(classify_extension("glb"), FileCategory::Model3D);
        assert_eq!(classify_extension("obj"), FileCategory::Model3D);
        assert_eq!(classify_extension("png"), FileCategory::Media);
        assert_eq!(classify_extension(".zip"), FileCategory::Archive);
        assert_eq!(classify_extension("md"), FileCategory::Document);
        assert_eq!(classify_extension("exe"), FileCategory::Executable);
        assert_eq!(classify_extension("sys"), FileCategory::System);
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

    #[test]
    fn cloud_and_sparse_attribute_helpers_classify_accurately() {
        assert!(!is_cloud_placeholder_attributes(0));
        assert!(!is_cloud_placeholder_attributes(0x20)); // FILE_ATTRIBUTE_ARCHIVE
        assert!(is_cloud_placeholder_attributes(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(is_cloud_placeholder_attributes(
            FILE_ATTRIBUTE_RECALL_ON_OPEN
        ));
        assert!(is_cloud_placeholder_attributes(FILE_ATTRIBUTE_OFFLINE));
        assert!(is_cloud_placeholder_attributes(
            0x20 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));

        assert!(!is_sparse_or_compressed_attributes(0));
        assert!(is_sparse_or_compressed_attributes(
            FILE_ATTRIBUTE_SPARSE_FILE
        ));
        assert!(is_sparse_or_compressed_attributes(
            FILE_ATTRIBUTE_COMPRESSED
        ));
    }

    #[test]
    fn multi_drive_parallel_scan_and_merge_preserves_totals(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp_a = TempDirGuard::new("multi_a")?;
        let tmp_b = TempDirGuard::new("multi_b")?;
        write_bytes(&tmp_a.path().join("alpha.rs"), &[b'a'; 128])?;
        write_bytes(&tmp_b.path().join("sub").join("beta.vhdx"), &[b'b'; 256])?;

        let handles = spawn_multi_scan(
            vec![tmp_a.path().to_path_buf(), tmp_b.path().to_path_buf()],
            ScanOptions::default(),
        );
        assert_eq!(handles.len(), 2);

        let mut scanned = Vec::new();
        for (root, handle) in handles {
            let res = handle.join()?;
            scanned.push((root, Arc::new(res.tree)));
        }

        let merged = merge_drive_trees(&scanned);
        let root_node = merged.get(merged.root).ok_or("missing virtual root")?;
        assert_eq!(root_node.name, "All Drives");
        assert_eq!(root_node.size_bytes, 384);
        assert_eq!(root_node.file_count, 2);
        assert_eq!(root_node.dir_count, 3); // drive A, drive B, drive B/sub
        assert!(merged
            .find_by_path(&tmp_a.path().join("alpha.rs"))
            .is_some());
        assert!(merged
            .find_by_path(&tmp_b.path().join("sub").join("beta.vhdx"))
            .is_some());

        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_physical_identity_detects_hardlinks() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("hardlink_id")?;
        let a = tmp.path().join("orig.txt");
        let b = tmp.path().join("link.txt");
        write_bytes(&a, b"shared physical inode payload")?;
        fs::hard_link(&a, &b)?;

        let fa = fs::File::open(&a)?;
        let fb = fs::File::open(&b)?;
        let id_a = file_physical_identity(&fa).ok_or("missing identity for orig.txt")?;
        let id_b = file_physical_identity(&fb).ok_or("missing identity for link.txt")?;
        assert_eq!(id_a.0, id_b.0);
        assert_eq!(id_a.1, id_b.1);
        assert!(id_a.2 >= 2);
        assert!(id_b.2 >= 2);

        let reg_meta = fs::metadata(&a)?;
        let disk_size = resolve_file_sizes(&a, &reg_meta);
        assert!(!disk_size.is_cloud_placeholder);
        assert_eq!(disk_size.size_bytes, reg_meta.len());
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

    #[cfg(windows)]
    #[test]
    fn windows_find_first_file_ex_matches_stdlib_and_populates_dominant_category(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDirGuard::new("win32_parity")?;
        let root = tmp.path();

        write_bytes(&root.join("code_dir").join("app.rs"), &[b'x'; 400])?;
        write_bytes(&root.join("code_dir").join("note.txt"), &[b'y'; 50])?;
        write_bytes(&root.join("media_dir").join("clip.mp4"), &[1_u8; 900])?;
        write_bytes(&root.join(".dotfile.ini"), &[2_u8; 25])?;
        write_bytes(&root.join("empty.txt"), &[])?;
        write_bytes(&root.join("ümlaut_日本語.md"), &[3_u8; 77])?;
        fs::create_dir_all(root.join("empty_sub"))?;

        let raw = enumerate_dir_win32(root)?;
        let mut win32_names: Vec<String> = raw.iter().map(|e| e.name.clone()).collect();
        win32_names.sort();

        let mut std_names: Vec<String> = fs::read_dir(root)?
            .map(|r| r.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        std_names.sort();
        assert_eq!(win32_names, std_names);

        for entry in &raw {
            let meta = fs::symlink_metadata(&entry.path)?;
            assert_eq!(entry.is_dir(), meta.is_dir());
            if !entry.is_dir() {
                assert_eq!(entry.size_bytes, meta.len());
            }
        }

        let res = scan_directory_sync(root, ScanOptions::default())?;
        assert!(res.tree.precomputed_rollups);
        let root_node = res.tree.get(res.tree.root).ok_or("missing root")?;
        assert_eq!(root_node.category, FileCategory::Media);

        let code_id = res
            .tree
            .find_by_path(&root.join("code_dir"))
            .ok_or("missing code_dir")?;
        assert_eq!(res.tree.get(code_id).unwrap().category, FileCategory::Code);

        let media_id = res
            .tree
            .find_by_path(&root.join("media_dir"))
            .ok_or("missing media_dir")?;
        assert_eq!(
            res.tree.get(media_id).unwrap().category,
            FileCategory::Media
        );

        let without_hidden = scan_directory_sync(
            root,
            ScanOptions {
                include_hidden: false,
                ..Default::default()
            },
        )?;
        assert!(without_hidden
            .tree
            .find_by_path(&root.join(".dotfile.ini"))
            .is_none());

        // Merged trees preserve precomputed_rollups and dominant categories.
        let merged = merge_drive_trees(&[(root.to_path_buf(), Arc::new(res.tree))]);
        assert!(merged.precomputed_rollups);
        assert_eq!(
            merged.get(merged.root).unwrap().category,
            FileCategory::Media
        );
        assert_eq!(
            merged
                .get(merged.find_by_path(&root.join("code_dir")).unwrap())
                .unwrap()
                .category,
            FileCategory::Code
        );

        Ok(())
    }
}
