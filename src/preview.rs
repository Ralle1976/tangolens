//! Non-blocking bounded file and directory inspector preview generator.

use crate::scanner::{is_cloud_placeholder_path, resolve_file_sizes};
use crate::types::{ArchiveEntry, DiskTree, NodeId, PreviewContent};
use flate2::read::GzDecoder;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use tar::Archive as TarArchive;
use zip::ZipArchive;

/// Hard upper bound for UTF-8 text previews (64 KiB).
pub const MAX_TEXT_PREVIEW_BYTES: usize = 64 * 1024;

/// Hard upper bound for binary hex previews (4 KiB).
pub const MAX_HEX_PREVIEW_BYTES: usize = 4 * 1024;

/// Maximum filesystem entries visited when computing a directory rollup summary.
const MAX_DIR_SUMMARY_ENTRIES: usize = 5_000;

/// Maximum number of top children returned in [`PreviewContent::DirectorySummary`].
const MAX_TOP_CHILDREN: usize = 15;

/// Maximum number of archive entries inspected and retained in [`PreviewContent::ArchiveSummary`].
pub const MAX_ARCHIVE_PREVIEW_ENTRIES: usize = 500;

/// Maximum decompressed bytes scanned when walking TAR/TAR.GZ headers (16 MiB)
/// so an untrusted archive bomb cannot force unbounded stream decompression.
const MAX_TAR_SCAN_BYTES: u64 = 16 * 1024 * 1024;

/// Compression expansion ratio (`uncompressed / compressed`) above which an archive
/// header is flagged as a potential zip-bomb.
pub const SUSPICIOUS_COMPRESSION_RATIO: f64 = 100.0;

/// Load a bounded preview for `path` without loading unbounded files into memory.
///
/// - Directories produce [`PreviewContent::DirectorySummary`] using a bounded traversal.
/// - PNG and JPEG files produce [`PreviewContent::ImageMeta`] via [`image::image_dimensions`].
/// - Valid UTF-8 files without NUL bytes produce [`PreviewContent::Text`] (capped at `<= 64 KiB`)
///   with character-boundary-safe truncation and accurate line count.
/// - Binary files produce [`PreviewContent::Hex`] (capped at `<= 4 KiB`).
/// - Locked, missing, or unreadable paths return [`PreviewContent::Error`] and never panic.
pub fn load_preview(path: &Path, max_bytes: usize) -> PreviewContent {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) => {
            return PreviewContent::Error(format!("Cannot access '{}': {err}", path.display()));
        }
    };

    if meta.is_dir() {
        return load_directory_summary(path);
    }

    if is_cloud_placeholder_path(path) {
        return PreviewContent::Error(format!(
            "Cloud-only placeholder '{}' (0 bytes on local disk) — preview skipped to avoid downloading.",
            path.display()
        ));
    }

    if let Some(format) = image_format_from_extension(path) {
        if let Err(err) = File::open(path) {
            return PreviewContent::Error(format!("Cannot open image '{}': {err}", path.display()));
        }
        return match image::image_dimensions(path) {
            Ok((width, height)) => PreviewContent::ImageMeta {
                width,
                height,
                format: format.to_string(),
                size_bytes: meta.len(),
            },
            Err(err) => PreviewContent::Error(format!(
                "Cannot decode {format} dimensions for '{}': {err}",
                path.display()
            )),
        };
    }

    if let Some(archive_fmt) = archive_format_from_path(path) {
        return load_archive_summary(path, archive_fmt);
    }

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return PreviewContent::Error(format!("Cannot open '{}': {err}", path.display()));
        }
    };

    let total_size = meta.len();
    let text_cap = max_bytes.min(MAX_TEXT_PREVIEW_BYTES);
    let mut buf = Vec::with_capacity(text_cap.min(total_size as usize));
    if let Err(err) = (&mut file).take(text_cap as u64).read_to_end(&mut buf) {
        return PreviewContent::Error(format!("Cannot read '{}': {err}", path.display()));
    }

    let read_truncated = (buf.len() as u64) < total_size;

    if !buf.contains(&0) {
        match std::str::from_utf8(&buf) {
            Ok(text) => {
                return PreviewContent::Text {
                    line_count: count_lines(text),
                    content: text.to_owned(),
                    truncated: read_truncated,
                };
            }
            Err(err) if err.error_len().is_none() && read_truncated => {
                let valid_slice = &buf[..err.valid_up_to()];
                if let Ok(text) = std::str::from_utf8(valid_slice) {
                    return PreviewContent::Text {
                        line_count: count_lines(text),
                        content: text.to_owned(),
                        truncated: true,
                    };
                }
            }
            Err(_) => {}
        }
    }

    let hex_cap = max_bytes.min(MAX_HEX_PREVIEW_BYTES);
    buf.truncate(hex_cap);
    PreviewContent::Hex {
        bytes: buf,
        total_size,
    }
}

/// Render a clean 16-byte-per-row Hex + ASCII dump from a binary slice.
///
/// Each row includes an 8-digit lowercase hex offset, two 8-byte hex groups,
/// and an aligned ASCII column where non-printable bytes are shown as `.`.
pub fn format_hex_dump(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    let row_count = bytes.len().div_ceil(16);
    let mut out = String::with_capacity(row_count * 79);

    for (row_idx, chunk) in bytes.chunks(16).enumerate() {
        if row_idx > 0 {
            out.push('\n');
        }
        let offset = row_idx * 16;
        out.push_str(&format!("{offset:08x}  "));

        for col in 0..16 {
            if col == 8 {
                out.push(' ');
            }
            if let Some(&byte) = chunk.get(col) {
                out.push_str(&format!("{byte:02x} "));
            } else {
                out.push_str("   ");
            }
        }

        out.push_str(" |");
        for &byte in chunk {
            if byte.is_ascii_graphic() || byte == b' ' {
                out.push(byte as char);
            } else {
                out.push('.');
            }
        }
        out.push('|');
    }

    out
}

fn archive_format_from_path(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some("TAR.GZ")
    } else if name.ends_with(".tar") {
        Some("TAR")
    } else if name.ends_with(".zip") {
        Some("ZIP")
    } else {
        None
    }
}

/// Compression metrics computed from bounded archive header inspection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArchiveCompressionStats {
    pub total_uncompressed: u64,
    pub total_compressed: u64,
    /// Expansion ratio (`total_uncompressed / total_compressed`), or `0.0` when `total_compressed == 0`.
    pub compression_ratio: f64,
    /// Space savings percentage in `0.0..=100.0`.
    pub space_savings_pct: f64,
    /// `true` when `compression_ratio >= SUSPICIOUS_COMPRESSION_RATIO`.
    pub is_suspicious_ratio: bool,
}

/// Compute compression ratio, space savings, and zip-bomb heuristic from raw byte totals.
pub fn compute_compression_stats(
    total_uncompressed: u64,
    total_compressed: u64,
) -> ArchiveCompressionStats {
    let compression_ratio = if total_compressed > 0 {
        total_uncompressed as f64 / total_compressed as f64
    } else {
        0.0
    };
    let space_savings_pct = if total_uncompressed > 0 {
        ((1.0 - (total_compressed as f64 / total_uncompressed as f64)) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    ArchiveCompressionStats {
        total_uncompressed,
        total_compressed,
        compression_ratio,
        space_savings_pct,
        is_suspicious_ratio: compression_ratio >= SUSPICIOUS_COMPRESSION_RATIO,
    }
}

/// Compute compression statistics for a [`PreviewContent::ArchiveSummary`] at `path`.
pub fn archive_compression_stats(
    path: &Path,
    summary: &PreviewContent,
) -> Option<ArchiveCompressionStats> {
    let PreviewContent::ArchiveSummary {
        entries,
        total_uncompressed,
        format,
        ..
    } = summary
    else {
        return None;
    };

    if format == "ZIP" {
        let inspected_uncompressed: u64 = entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.uncompressed_bytes));
        let inspected_compressed: u64 = entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.compressed_bytes));
        if inspected_compressed > 0 {
            return Some(compute_compression_stats(
                inspected_uncompressed,
                inspected_compressed,
            ));
        }
    }

    let archive_file_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Some(compute_compression_stats(
        *total_uncompressed,
        archive_file_bytes,
    ))
}

/// Inspect a bounded list of entries inside a `.zip`, `.tar`, or `.tar.gz`/`.tgz` archive
/// using header metadata only (never extracting or decompressing full payloads to disk).
///
/// Inspection is capped at [`MAX_ARCHIVE_PREVIEW_ENTRIES`] (500 entries), and retained entries
/// are sorted descending by uncompressed size so the largest entries appear first.
pub fn load_archive_summary(path: &Path, format: &str) -> PreviewContent {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return PreviewContent::Error(format!(
                "Cannot open archive '{}': {err}",
                path.display()
            ));
        }
    };

    match format {
        "ZIP" => {
            let mut archive = match ZipArchive::new(file) {
                Ok(a) => a,
                Err(err) => {
                    return PreviewContent::Error(format!(
                        "Cannot read ZIP '{}': {err}",
                        path.display()
                    ));
                }
            };
            let total_entries = archive.len();
            let scan_limit = total_entries.min(MAX_ARCHIVE_PREVIEW_ENTRIES);
            let mut total_uncompressed = 0u64;
            let mut entries = Vec::with_capacity(scan_limit);

            for idx in 0..scan_limit {
                if let Ok(entry) = archive.by_index_raw(idx) {
                    let size = entry.size();
                    total_uncompressed = total_uncompressed.saturating_add(size);
                    let entry_path = entry
                        .name()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw()).into_owned());
                    entries.push(ArchiveEntry {
                        path: entry_path,
                        is_dir: entry.is_dir(),
                        uncompressed_bytes: size,
                        compressed_bytes: entry.compressed_size(),
                    });
                }
            }

            sort_archive_entries_largest_first(&mut entries);

            PreviewContent::ArchiveSummary {
                entries,
                total_entries,
                total_uncompressed,
                format: "ZIP".to_string(),
            }
        }
        "TAR" => read_tar_summary(file.take(MAX_TAR_SCAN_BYTES), "TAR", path),
        "TAR.GZ" => read_tar_summary(
            GzDecoder::new(file).take(MAX_TAR_SCAN_BYTES),
            "TAR.GZ",
            path,
        ),
        _ => PreviewContent::Error(format!("Unsupported archive format: {format}")),
    }
}

fn sort_archive_entries_largest_first(entries: &mut Vec<ArchiveEntry>) {
    entries.sort_by(|a, b| {
        b.uncompressed_bytes
            .cmp(&a.uncompressed_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    entries.truncate(MAX_ARCHIVE_PREVIEW_ENTRIES);
}

fn read_tar_summary<R: Read>(reader: R, format: &str, path: &Path) -> PreviewContent {
    let mut archive = TarArchive::new(reader);
    let mut total_entries = 0usize;
    let mut total_uncompressed = 0u64;
    let mut entries = Vec::new();

    let iter = match archive.entries() {
        Ok(it) => it,
        Err(err) => {
            return PreviewContent::Error(format!(
                "Cannot read {format} '{}': {err}",
                path.display()
            ));
        }
    };

    for entry_res in iter {
        if total_entries >= MAX_ARCHIVE_PREVIEW_ENTRIES {
            break;
        }
        let Ok(entry) = entry_res else {
            break;
        };
        total_entries += 1;
        let size = entry.header().size().unwrap_or(0);
        total_uncompressed = total_uncompressed.saturating_add(size);
        let entry_path = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "<invalid utf8>".to_string());
        let is_dir = entry.header().entry_type().is_dir();
        entries.push(ArchiveEntry {
            path: entry_path,
            is_dir,
            uncompressed_bytes: size,
            compressed_bytes: size,
        });
    }

    sort_archive_entries_largest_first(&mut entries);

    PreviewContent::ArchiveSummary {
        entries,
        total_entries,
        total_uncompressed,
        format: format.to_string(),
    }
}

fn image_format_from_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("png") {
        Some("PNG")
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some("JPEG")
    } else {
        None
    }
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

/// Build an exact [`PreviewContent::DirectorySummary`] directly from a scanned [`DiskTree`]
/// node in O(children log children) time with zero disk traversal or entry-cap truncation.
pub fn build_directory_summary_from_tree(
    tree: &DiskTree,
    node_id: NodeId,
) -> Option<PreviewContent> {
    let entry = tree.get(node_id)?;
    if !entry.is_dir {
        return None;
    }

    let mut top_children: Vec<(String, u64, bool)> = entry
        .children
        .iter()
        .filter_map(|&cid| {
            let child = tree.get(cid)?;
            Some((child.name.clone(), child.size_bytes, child.is_dir))
        })
        .collect();

    top_children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_children.truncate(MAX_TOP_CHILDREN);

    Some(PreviewContent::DirectorySummary {
        total_bytes: entry.size_bytes,
        allocated_bytes: entry.allocated_bytes,
        file_count: entry.file_count,
        dir_count: entry.dir_count,
        top_children,
    })
}

fn load_directory_summary(root: &Path) -> PreviewContent {
    let entries = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(err) => {
            return PreviewContent::Error(format!(
                "Cannot read directory '{}': {err}",
                root.display()
            ));
        }
    };

    let mut total_bytes = 0u64;
    let mut allocated_bytes = 0u64;
    let mut file_count = 0u64;
    let mut dir_count = 0u64;
    let mut visited = 0usize;
    let mut top_children: Vec<(String, u64, bool)> = Vec::new();

    for entry_res in entries {
        if visited >= MAX_DIR_SUMMARY_ENTRIES {
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        visited += 1;

        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };

        if meta.file_type().is_symlink() {
            continue;
        }

        if meta.is_dir() {
            dir_count += 1;
            let rollup = bounded_subtree_rollup(&entry_path, &mut visited);
            total_bytes = total_bytes.saturating_add(rollup.total_bytes);
            allocated_bytes = allocated_bytes.saturating_add(rollup.allocated_bytes);
            file_count = file_count.saturating_add(rollup.file_count);
            dir_count = dir_count.saturating_add(rollup.dir_count);
            top_children.push((name, rollup.total_bytes, true));
        } else {
            let disk = resolve_file_sizes(&entry_path, &meta);
            file_count += 1;
            total_bytes = total_bytes.saturating_add(disk.size_bytes);
            allocated_bytes = allocated_bytes.saturating_add(disk.allocated_bytes);
            top_children.push((name, disk.size_bytes, false));
        }
    }

    top_children.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_children.truncate(MAX_TOP_CHILDREN);

    PreviewContent::DirectorySummary {
        total_bytes,
        allocated_bytes,
        file_count,
        dir_count,
        top_children,
    }
}

#[derive(Default)]
struct SubtreeRollup {
    total_bytes: u64,
    allocated_bytes: u64,
    file_count: u64,
    dir_count: u64,
}

fn bounded_subtree_rollup(start: &Path, visited: &mut usize) -> SubtreeRollup {
    let mut rollup = SubtreeRollup::default();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(start.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        if *visited >= MAX_DIR_SUMMARY_ENTRIES {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };

        for entry_res in rd {
            if *visited >= MAX_DIR_SUMMARY_ENTRIES {
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            *visited += 1;

            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                rollup.dir_count += 1;
                queue.push_back(path);
            } else {
                let disk = resolve_file_sizes(&path, &meta);
                rollup.file_count += 1;
                rollup.total_bytes = rollup.total_bytes.saturating_add(disk.size_bytes);
                rollup.allocated_bytes =
                    rollup.allocated_bytes.saturating_add(disk.allocated_bytes);
            }
        }
    }

    rollup
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "tangolens_preview_test_{label}_{}_{}",
                std::process::id(),
                unique
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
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

    #[test]
    fn utf8_truncation_splits_multibyte_chars_safely() {
        let tmp = TempDirGuard::new("utf8");
        let file_path = tmp.path().join("unicode.txt");
        // "ab" (2 bytes) + '€' (3 bytes: E2 82 AC) + "\nnext" (5 bytes) = 10 bytes total
        let payload = "ab€\nnext";
        fs::write(&file_path, payload.as_bytes()).expect("write utf8 file");

        // Cap at 4 bytes: splits right inside the 3-byte '€' sequence!
        let preview = load_preview(&file_path, 4);
        match preview {
            PreviewContent::Text {
                content,
                truncated,
                line_count,
            } => {
                assert_eq!(content, "ab");
                assert!(truncated);
                assert_eq!(line_count, 1);
            }
            other => panic!("expected Text preview, got {other:?}"),
        }

        // Full read with 64 KiB cap preserves full text and line count.
        let full = load_preview(&file_path, MAX_TEXT_PREVIEW_BYTES);
        match full {
            PreviewContent::Text {
                content,
                truncated,
                line_count,
            } => {
                assert_eq!(content, payload);
                assert!(!truncated);
                assert_eq!(line_count, 2);
            }
            other => panic!("expected Text preview, got {other:?}"),
        }
    }

    #[test]
    fn text_preview_respects_64kb_hard_cap() {
        let tmp = TempDirGuard::new("text_cap");
        let file_path = tmp.path().join("large.log");
        let big = "line123\n".repeat(10_000); // 80,000 bytes > 64 KiB
        fs::write(&file_path, big.as_bytes()).expect("write large text");

        let preview = load_preview(&file_path, 1024 * 1024);
        match preview {
            PreviewContent::Text {
                content,
                truncated,
                line_count,
            } => {
                assert!(content.len() <= MAX_TEXT_PREVIEW_BYTES);
                assert_eq!(content.len(), MAX_TEXT_PREVIEW_BYTES);
                assert!(truncated);
                assert_eq!(line_count, MAX_TEXT_PREVIEW_BYTES / 8);
            }
            other => panic!("expected capped Text preview, got {other:?}"),
        }
    }

    #[test]
    fn hex_dump_renders_16_byte_rows_and_caps_binary_preview_at_4kb() {
        let sample = b"Hello, TangoLens\x00\x01\x7f!";
        let dump = format_hex_dump(sample);
        let lines: Vec<&str> = dump.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            "00000000  48 65 6c 6c 6f 2c 20 54  61 6e 67 6f 4c 65 6e 73  |Hello, TangoLens|"
        );
        assert_eq!(
            lines[1],
            "00000010  00 01 7f 21                                       |...!|"
        );
        assert_eq!(lines[0].find('|'), lines[1].find('|'));

        let tmp = TempDirGuard::new("binary_cap");
        let bin_path = tmp.path().join("blob.bin");
        let binary_data = vec![0x00u8; 8192];
        fs::write(&bin_path, &binary_data).expect("write binary");

        let preview = load_preview(&bin_path, 65_536);
        match preview {
            PreviewContent::Hex { bytes, total_size } => {
                assert_eq!(bytes.len(), MAX_HEX_PREVIEW_BYTES);
                assert_eq!(total_size, 8192);
            }
            other => panic!("expected Hex preview, got {other:?}"),
        }
    }

    #[test]
    fn image_preview_reads_png_dimensions() {
        let tmp = TempDirGuard::new("png_meta");
        let img_path = tmp.path().join("sample.png");
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::new(32, 18);
        img.save(&img_path).expect("save sample png");

        let preview = load_preview(&img_path, MAX_TEXT_PREVIEW_BYTES);
        match preview {
            PreviewContent::ImageMeta {
                width,
                height,
                format,
                size_bytes,
            } => {
                assert_eq!(width, 32);
                assert_eq!(height, 18);
                assert_eq!(format, "PNG");
                assert!(size_bytes > 0);
            }
            other => panic!("expected ImageMeta preview, got {other:?}"),
        }
    }

    #[test]
    fn directory_summary_rolls_up_counts_and_top_children() {
        let tmp = TempDirGuard::new("dir_summary");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).expect("create sub");
        fs::write(tmp.path().join("small.txt"), vec![b'a'; 100]).expect("write small");
        fs::write(tmp.path().join("large.bin"), vec![0u8; 5000]).expect("write large");
        fs::write(sub.join("nested.txt"), vec![b'b'; 250]).expect("write nested");

        let preview = load_preview(tmp.path(), MAX_TEXT_PREVIEW_BYTES);
        match preview {
            PreviewContent::DirectorySummary {
                total_bytes,
                allocated_bytes,
                file_count,
                dir_count,
                top_children,
            } => {
                assert_eq!(total_bytes, 5350);
                assert!(allocated_bytes >= total_bytes);
                assert_eq!(file_count, 3);
                assert_eq!(dir_count, 1);
                assert_eq!(top_children[0], ("large.bin".to_string(), 5000, false));
                assert_eq!(top_children[1], ("sub".to_string(), 250, true));
                assert_eq!(top_children[2], ("small.txt".to_string(), 100, false));
            }
            other => panic!("expected DirectorySummary, got {other:?}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_returns_error_without_panicking() {
        use std::os::windows::fs::OpenOptionsExt;

        let tmp = TempDirGuard::new("locked");
        let locked_path = tmp.path().join("locked.txt");
        fs::write(&locked_path, b"secret").expect("write locked file");

        // Hold an exclusive lock (share_mode = 0) so File::open fails with sharing violation.
        let _lock_guard = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_path)
            .expect("exclusively lock file");

        let preview = load_preview(&locked_path, MAX_TEXT_PREVIEW_BYTES);
        assert!(
            matches!(preview, PreviewContent::Error(_)),
            "expected PreviewContent::Error for exclusively locked file, got {preview:?}"
        );
    }

    #[test]
    fn archive_preview_reads_zip_and_tar_gz_summaries() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        let tmp = TempDirGuard::new("archives");

        let zip_path = tmp.path().join("bundle.zip");
        {
            let file = File::create(&zip_path).expect("create zip");
            let mut writer = ZipWriter::new(file);
            writer
                .start_file("src/main.rs", SimpleFileOptions::default())
                .expect("start zip entry");
            writer
                .write_all(b"fn main() {}\n")
                .expect("write zip entry");
            writer.finish().expect("finish zip");
        }

        match load_preview(&zip_path, MAX_TEXT_PREVIEW_BYTES) {
            PreviewContent::ArchiveSummary {
                entries,
                total_entries,
                total_uncompressed,
                format,
            } => {
                assert_eq!(format, "ZIP");
                assert_eq!(total_entries, 1);
                assert_eq!(total_uncompressed, 13);
                assert_eq!(entries[0].path, "src/main.rs");
            }
            other => panic!("expected ZIP ArchiveSummary, got {other:?}"),
        }

        let tgz_path = tmp.path().join("backup.tar.gz");
        {
            let file = File::create(&tgz_path).expect("create tgz");
            let gz = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(gz);
            let payload = b"hello tar";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "notes.txt", &payload[..])
                .expect("append tar entry");
            builder
                .into_inner()
                .expect("finish tar")
                .finish()
                .expect("finish gz");
        }

        match load_preview(&tgz_path, MAX_TEXT_PREVIEW_BYTES) {
            PreviewContent::ArchiveSummary {
                entries,
                total_entries,
                total_uncompressed,
                format,
            } => {
                assert_eq!(format, "TAR.GZ");
                assert_eq!(total_entries, 1);
                assert_eq!(total_uncompressed, 9);
                assert_eq!(entries[0].path, "notes.txt");
            }
            other => panic!("expected TAR.GZ ArchiveSummary, got {other:?}"),
        }
    }

    #[test]
    fn archive_preview_caps_at_500_entries_sorts_largest_and_computes_ratio_without_extracting() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        let tmp = TempDirGuard::new("archive_limits");

        // 1) ZIP with 560 entries (> 500 cap), varying sizes, and high-compression bomb-like payload.
        let zip_path = tmp.path().join("many_entries.zip");
        {
            let file = File::create(&zip_path).expect("create zip");
            let mut writer = ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            for idx in 0..560usize {
                let name = format!("dir/file_{idx:04}.txt");
                writer.start_file(&name, opts).expect("start zip entry");
                if idx == 42 {
                    // Highly compressible 256 KiB payload that should sort first among inspected entries.
                    let payload = vec![b'Z'; 256 * 1024];
                    writer.write_all(&payload).expect("write bomb-like entry");
                } else {
                    let payload = vec![b'a'; (idx % 17) + 1];
                    writer.write_all(&payload).expect("write small entry");
                }
            }
            writer.finish().expect("finish zip");
        }

        let zip_preview = load_preview(&zip_path, MAX_TEXT_PREVIEW_BYTES);
        match &zip_preview {
            PreviewContent::ArchiveSummary {
                entries,
                total_entries,
                total_uncompressed,
                format,
            } => {
                assert_eq!(format, "ZIP");
                assert_eq!(*total_entries, 560);
                assert_eq!(entries.len(), MAX_ARCHIVE_PREVIEW_ENTRIES);
                assert_eq!(entries[0].path, "dir/file_0042.txt");
                assert_eq!(entries[0].uncompressed_bytes, 256 * 1024);
                assert!(entries
                    .windows(2)
                    .all(|w| w[0].uncompressed_bytes >= w[1].uncompressed_bytes));
                assert!(*total_uncompressed >= 256 * 1024);
            }
            other => panic!("expected ZIP ArchiveSummary, got {other:?}"),
        }

        let zip_stats = archive_compression_stats(&zip_path, &zip_preview)
            .expect("compute zip compression stats");
        assert!(zip_stats.compression_ratio > 10.0);
        assert!(zip_stats.space_savings_pct > 90.0);

        // 2) .tgz with 520 entries capped at 500 and largest entry sorted first.
        let tgz_path = tmp.path().join("many.tgz");
        {
            let file = File::create(&tgz_path).expect("create tgz");
            let gz = GzEncoder::new(file, Compression::best());
            let mut builder = tar::Builder::new(gz);
            for idx in 0..520usize {
                let payload = if idx == 15 {
                    vec![b'0'; 64 * 1024]
                } else {
                    vec![b'x'; 8]
                };
                let mut header = tar::Header::new_gnu();
                header.set_size(payload.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, format!("item_{idx:04}.bin"), &payload[..])
                    .expect("append tgz entry");
            }
            builder
                .into_inner()
                .expect("finish tar")
                .finish()
                .expect("finish gz");
        }

        let tgz_preview = load_preview(&tgz_path, MAX_TEXT_PREVIEW_BYTES);
        match &tgz_preview {
            PreviewContent::ArchiveSummary {
                entries,
                total_entries,
                total_uncompressed,
                format,
            } => {
                assert_eq!(format, "TAR.GZ");
                assert_eq!(*total_entries, MAX_ARCHIVE_PREVIEW_ENTRIES);
                assert_eq!(entries.len(), MAX_ARCHIVE_PREVIEW_ENTRIES);
                assert_eq!(entries[0].path, "item_0015.bin");
                assert_eq!(entries[0].uncompressed_bytes, 64 * 1024);
                assert!(*total_uncompressed >= 64 * 1024);
            }
            other => panic!("expected TAR.GZ ArchiveSummary, got {other:?}"),
        }

        let tgz_stats = archive_compression_stats(&tgz_path, &tgz_preview)
            .expect("compute tgz compression stats");
        assert!(tgz_stats.compression_ratio > 1.0);
        assert!(compute_compression_stats(10_000_000, 1_000).is_suspicious_ratio);
        assert!(!compute_compression_stats(10_000, 8_000).is_suspicious_ratio);

        // Verify nothing was extracted onto disk in the temp directory.
        let disk_entries: Vec<_> = fs::read_dir(tmp.path())
            .expect("read tmp dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(disk_entries.len(), 2);
    }

    #[test]
    fn corrupt_zip_returns_error_without_panicking() {
        let tmp = TempDirGuard::new("corrupt_zip");
        let bad_zip = tmp.path().join("broken.zip");
        fs::write(&bad_zip, b"not actually a zip archive").expect("write corrupt zip");

        let preview = load_preview(&bad_zip, MAX_TEXT_PREVIEW_BYTES);
        assert!(matches!(preview, PreviewContent::Error(_)));
    }

    #[test]
    fn directory_summary_from_tree_returns_exact_top_15_descending() {
        use crate::types::{FileCategory, FileEntry};

        let root_path = PathBuf::from("sample_home");
        let mut tree = DiskTree::new(root_path.clone());
        let mut expected_total = 0u64;

        // Insert 20 children alphabetically where the largest ("OneDrive", "AppData")
        // sit near the front/middle and ".android" is tiny.
        for i in 0..20u64 {
            let name = match i {
                0 => ".android".to_string(),
                18 => "AppData".to_string(),
                19 => "OneDrive".to_string(),
                n => format!("folder_{n:02}"),
            };
            let size = match i {
                0 => 100,
                18 => 500_000,
                19 => 900_000,
                n => n * 1_000,
            };
            expected_total += size;
            tree.insert_node(FileEntry {
                id: NodeId(0),
                name: name.clone(),
                path: root_path.join(&name),
                parent: Some(tree.root),
                is_dir: true,
                size_bytes: size,
                allocated_bytes: size,
                modified_unix: 0,
                extension: String::new(),
                category: FileCategory::Other,
                children: Vec::new(),
                file_count: 10,
                dir_count: 1,
            });
        }
        if let Some(root) = tree.get_mut(tree.root) {
            root.size_bytes = expected_total;
            root.allocated_bytes = expected_total + 4096;
            root.file_count = 200;
            root.dir_count = 20;
        }

        let summary = build_directory_summary_from_tree(&tree, tree.root)
            .expect("directory summary from tree");
        match summary {
            PreviewContent::DirectorySummary {
                total_bytes,
                allocated_bytes,
                file_count,
                dir_count,
                top_children,
            } => {
                assert_eq!(total_bytes, expected_total);
                assert_eq!(allocated_bytes, expected_total + 4096);
                assert_eq!(file_count, 200);
                assert_eq!(dir_count, 20);
                assert_eq!(top_children.len(), 15);
                assert_eq!(top_children[0], ("OneDrive".to_string(), 900_000, true));
                assert_eq!(top_children[1], ("AppData".to_string(), 500_000, true));
            }
            other => panic!("expected DirectorySummary, got {other:?}"),
        }
    }
}
