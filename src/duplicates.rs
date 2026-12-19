//! Size-bucketed and BLAKE3-hashed duplicate file detector.

use crate::types::{DiskTree, DuplicateGroup};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Number of leading bytes hashed in Stage 2 before streaming full files.
const PARTIAL_HASH_BYTES: usize = 4096;

/// Streaming buffer size (64 KiB) used during Stage 3 full-file hashing.
const FULL_HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Check cancellation periodically inside streaming reads (every 1 MiB).
const CANCEL_CHECK_INTERVAL_CHUNKS: usize = 16;

/// Detect duplicate files across `tree` using a 3-stage pipeline:
///
/// 1. **Stage 1 (Size Bucketing):** Groups non-directory files with `size_bytes >= min_bytes`
///    by exact `size_bytes`, discarding unique sizes immediately.
/// 2. **Stage 2 (Prefix Hash):** Computes a parallel `blake3` hash of the first
///    4096 bytes of each candidate file and discards unique prefixes.
/// 3. **Stage 3 (Full-File Stream):** Streams remaining candidates (> 4096 bytes) in parallel
///    with `rayon` through `blake3`, grouping identical content hashes and computing
///    `wasted_bytes = size_bytes * (count - 1)`, sorted highest waste first.
///
/// Returns an empty `Vec` if `cancel` is triggered before completion. Files that cannot be
/// opened or whose size changed on disk since scanning are skipped gracefully without panicking.
pub fn find_duplicates(
    tree: &DiskTree,
    min_bytes: u64,
    cancel: &AtomicBool,
) -> Vec<DuplicateGroup> {
    if cancel.load(Ordering::Relaxed) || tree.is_empty() {
        return Vec::new();
    }

    // Stage 1: Group files >= min_bytes by exact size_bytes.
    let mut size_buckets: HashMap<u64, Vec<&Path>> = HashMap::new();
    for entry in &tree.nodes {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if entry.is_dir || entry.size_bytes < min_bytes {
            continue;
        }
        size_buckets
            .entry(entry.size_bytes)
            .or_default()
            .push(entry.path.as_path());
    }

    let stage1_candidates: Vec<(u64, &Path)> = size_buckets
        .into_iter()
        .filter(|(_, paths)| paths.len() >= 2)
        .flat_map(|(size, paths)| paths.into_iter().map(move |p| (size, p)))
        .collect();

    if stage1_candidates.is_empty() || cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    // Stage 2: Parallel 4096-byte prefix hash with BLAKE3.
    let stage2_results: Vec<(u64, blake3::Hash, &Path)> = stage1_candidates
        .par_iter()
        .filter_map(|&(size_bytes, path)| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            hash_prefix_4k(path, size_bytes).map(|hash| (size_bytes, hash, path))
        })
        .collect();

    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let mut prefix_buckets: HashMap<(u64, blake3::Hash), Vec<&Path>> = HashMap::new();
    for (size_bytes, prefix_hash, path) in stage2_results {
        prefix_buckets
            .entry((size_bytes, prefix_hash))
            .or_default()
            .push(path);
    }

    // Files <= 4096 bytes were already completely hashed in Stage 2.
    let mut final_buckets: HashMap<(u64, blake3::Hash), Vec<PathBuf>> = HashMap::new();
    let mut stage3_candidates: Vec<(u64, &Path)> = Vec::new();

    for ((size_bytes, prefix_hash), paths) in prefix_buckets {
        if paths.len() < 2 {
            continue;
        }
        if size_bytes <= PARTIAL_HASH_BYTES as u64 {
            final_buckets
                .entry((size_bytes, prefix_hash))
                .or_default()
                .extend(paths.into_iter().map(Path::to_path_buf));
        } else {
            for path in paths {
                stage3_candidates.push((size_bytes, path));
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    // Stage 3: Parallel streaming full-file BLAKE3 hash for files > 4096 bytes.
    if !stage3_candidates.is_empty() {
        let stage3_results: Vec<(u64, blake3::Hash, PathBuf)> = stage3_candidates
            .par_iter()
            .filter_map(|&(size_bytes, path)| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                hash_full_stream(path, size_bytes, cancel)
                    .map(|hash| (size_bytes, hash, path.to_path_buf()))
            })
            .collect();

        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }

        for (size_bytes, full_hash, path) in stage3_results {
            final_buckets
                .entry((size_bytes, full_hash))
                .or_default()
                .push(path);
        }
    }

    let mut groups: Vec<DuplicateGroup> = final_buckets
        .into_iter()
        .filter_map(|((size_bytes, full_hash), mut paths)| {
            if paths.len() < 2 {
                return None;
            }
            paths.sort();
            paths.dedup();
            if paths.len() < 2 {
                return None;
            }
            let wasted_bytes = size_bytes.saturating_mul((paths.len() as u64).saturating_sub(1));
            Some(DuplicateGroup {
                size_bytes,
                hash_hex: full_hash.to_hex().to_string(),
                paths,
                wasted_bytes,
            })
        })
        .collect();

    groups.sort_by(|a, b| {
        b.wasted_bytes
            .cmp(&a.wasted_bytes)
            .then_with(|| b.size_bytes.cmp(&a.size_bytes))
            .then_with(|| a.hash_hex.cmp(&b.hash_hex))
            .then_with(|| a.paths.cmp(&b.paths))
    });

    groups
}

/// Read and hash up to [`PARTIAL_HASH_BYTES`] from `path`.
///
/// Validates that the observed read byte count matches expectations for `expected_size`
/// so files truncated or modified after scanning are skipped cleanly.
fn hash_prefix_4k(path: &Path, expected_size: u64) -> Option<blake3::Hash> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; PARTIAL_HASH_BYTES];
    let mut total_read = 0usize;

    while total_read < PARTIAL_HASH_BYTES {
        match file.read(&mut buf[total_read..]) {
            Ok(0) => break,
            Ok(n) => total_read += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }

    if expected_size <= PARTIAL_HASH_BYTES as u64 {
        if total_read as u64 != expected_size {
            return None;
        }
        // Verify no extra bytes were appended since scanning.
        let mut extra = [0u8; 1];
        loop {
            match file.read(&mut extra) {
                Ok(0) => break,
                Ok(_) => return None,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    } else if total_read < PARTIAL_HASH_BYTES {
        return None;
    }

    Some(blake3::hash(&buf[..total_read]))
}

/// Stream the entire file at `path` through `blake3::Hasher`, checking `cancel` periodically.
fn hash_full_stream(path: &Path, expected_size: u64, cancel: &AtomicBool) -> Option<blake3::Hash> {
    let mut file = File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; FULL_HASH_CHUNK_BYTES];
    let mut total_read: u64 = 0;
    let mut chunks: usize = 0;

    loop {
        if chunks.is_multiple_of(CANCEL_CHECK_INTERVAL_CHUNKS) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total_read = total_read.saturating_add(n as u64);
                chunks += 1;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }

    if total_read != expected_size {
        return None;
    }

    Some(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, FileEntry, NodeId};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> io::Result<Self> {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "tangolens_dup_test_{}_{}_{}",
                label,
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self { path: dir })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_and_register(
        tree: &mut DiskTree,
        dir: &Path,
        name: &str,
        contents: &[u8],
    ) -> io::Result<PathBuf> {
        let path = dir.join(name);
        fs::write(&path, contents)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: name.to_string(),
            path: path.clone(),
            parent: Some(tree.root),
            is_dir: false,
            size_bytes: contents.len() as u64,
            allocated_bytes: contents.len() as u64,
            modified_unix: 1_700_000_000,
            extension: ext.clone(),
            category: FileCategory::from_extension(&ext),
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });
        Ok(path)
    }

    #[test]
    fn distinguishes_identical_files_from_prefix_matching_only_files() -> io::Result<()> {
        let guard = TempDirGuard::new("prefix_vs_identical")?;
        let mut tree = DiskTree::new(guard.path.clone());

        // Create 10 KiB payload (> 4096-byte prefix).
        let mut payload_a = vec![0xABu8; 10_240];
        let mut payload_b = payload_a.clone();
        // Keep first 4096 bytes identical, differ only near the tail!
        payload_b[9_000] = 0xCD;
        payload_a[9_000] = 0xAB;

        let a1 = write_and_register(&mut tree, &guard.path, "a1.bin", &payload_a)?;
        let a2 = write_and_register(&mut tree, &guard.path, "a2.bin", &payload_a)?;
        let _prefix_only =
            write_and_register(&mut tree, &guard.path, "prefix_only.bin", &payload_b)?;

        // Unique size file should be filtered out in Stage 1.
        let _unique = write_and_register(&mut tree, &guard.path, "unique.bin", b"short")?;

        let cancel = AtomicBool::new(false);
        let groups = find_duplicates(&tree, 1, &cancel);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].size_bytes, 10_240);
        assert_eq!(groups[0].wasted_bytes, 10_240);
        assert_eq!(groups[0].paths, vec![a1, a2]);
        assert_eq!(
            groups[0].hash_hex,
            blake3::hash(&payload_a).to_hex().as_str()
        );
        Ok(())
    }

    #[test]
    fn sorts_by_highest_wasted_bytes_and_respects_min_bytes() -> io::Result<()> {
        let guard = TempDirGuard::new("waste_sort")?;
        let mut tree = DiskTree::new(guard.path.clone());

        // Group 1: 3 copies of 2_000 bytes -> 4_000 wasted bytes.
        let small_data = vec![0x11u8; 2_000];
        write_and_register(&mut tree, &guard.path, "s1.dat", &small_data)?;
        write_and_register(&mut tree, &guard.path, "s2.dat", &small_data)?;
        write_and_register(&mut tree, &guard.path, "s3.dat", &small_data)?;

        // Group 2: 2 copies of 8_192 bytes -> 8_192 wasted bytes.
        let large_data = vec![0x22u8; 8_192];
        write_and_register(&mut tree, &guard.path, "l1.dat", &large_data)?;
        write_and_register(&mut tree, &guard.path, "l2.dat", &large_data)?;

        let cancel = AtomicBool::new(false);
        let all_groups = find_duplicates(&tree, 1_000, &cancel);
        assert_eq!(all_groups.len(), 2);
        assert_eq!(all_groups[0].wasted_bytes, 8_192);
        assert_eq!(all_groups[0].paths.len(), 2);
        assert_eq!(all_groups[1].wasted_bytes, 4_000);
        assert_eq!(all_groups[1].paths.len(), 3);

        // With min_bytes = 5_000, only the 8_192-byte group remains.
        let large_only = find_duplicates(&tree, 5_000, &cancel);
        assert_eq!(large_only.len(), 1);
        assert_eq!(large_only[0].size_bytes, 8_192);
        Ok(())
    }

    #[test]
    fn handles_cancellation_and_missing_files_gracefully() -> io::Result<()> {
        let guard = TempDirGuard::new("cancel_missing")?;
        let mut tree = DiskTree::new(guard.path.clone());

        let data = vec![0x55u8; 6_000];
        let p1 = write_and_register(&mut tree, &guard.path, "keep1.bin", &data)?;
        let p2 = write_and_register(&mut tree, &guard.path, "keep2.bin", &data)?;
        let ghost = write_and_register(&mut tree, &guard.path, "vanished.bin", &data)?;
        fs::remove_file(&ghost)?;

        let active = AtomicBool::new(false);
        let groups = find_duplicates(&tree, 1, &active);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].paths, vec![p1, p2]);

        let cancelled = AtomicBool::new(true);
        let empty = find_duplicates(&tree, 1, &cancelled);
        assert!(empty.is_empty());
        Ok(())
    }

    #[test]
    fn handles_small_files_zero_byte_files_and_modified_disk_sizes() -> io::Result<()> {
        let guard = TempDirGuard::new("small_and_stale")?;
        let mut tree = DiskTree::new(guard.path.clone());

        // Small identical files (<= 4096 bytes) resolved directly in Stage 2.
        let small = b"hello tangolens";
        let s1 = write_and_register(&mut tree, &guard.path, "small1.txt", small)?;
        let s2 = write_and_register(&mut tree, &guard.path, "small2.txt", small)?;
        let _diff = write_and_register(&mut tree, &guard.path, "diff.txt", b"hello different")?;

        // File modified on disk after scan (appended bytes) should be skipped safely.
        let stale = write_and_register(&mut tree, &guard.path, "stale.txt", small)?;
        fs::write(&stale, b"hello tangolens -- modified")?;

        // Zero-byte files produce 0 wasted_bytes when min_bytes == 0.
        let z1 = write_and_register(&mut tree, &guard.path, "zero1.empty", &[])?;
        let z2 = write_and_register(&mut tree, &guard.path, "zero2.empty", &[])?;

        let cancel = AtomicBool::new(false);
        let groups = find_duplicates(&tree, 0, &cancel);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].size_bytes, small.len() as u64);
        assert_eq!(groups[0].wasted_bytes, small.len() as u64);
        assert_eq!(groups[0].paths, vec![s1, s2]);
        assert_eq!(groups[1].size_bytes, 0);
        assert_eq!(groups[1].wasted_bytes, 0);
        assert_eq!(groups[1].paths, vec![z1, z2]);
        Ok(())
    }
}
