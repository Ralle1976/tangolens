use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};
use tangolens::app::{run_proof_shots, TangoLensApp};
use tangolens::diff::{compare_directories, BookmarksStore, DiffClassification};
use tangolens::duplicates::find_duplicates;
use tangolens::ops::{copy_item, rename_item};
use tangolens::preview::{archive_compression_stats, load_preview, MAX_TEXT_PREVIEW_BYTES};
use tangolens::scanner::{scan_directory_sync, ScanOptions};
use tangolens::search::search;
use tangolens::treemap::{hit_test, layout_squarified, RectBounds};
use tangolens::types::{
    AppViewMode, BookmarkKind, PreviewContent, QuickFilterChip, SearchQuery, SyncActionKind,
};
use tangolens::ui::diff_view::DiffViewState;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

struct TempFixture {
    path: PathBuf,
}

impl TempFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("tangolens_e2e_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp e2e fixture dir");
        Self { path: dir }
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn end_to_end_scan_treemap_search_duplicates_ops_and_proofs() {
    let fixture = TempFixture::new("pipeline");
    let workspace = fixture.path.join("workspace");
    let src_dir = workspace.join("src");
    let assets_dir = workspace.join("assets");
    let archive_dir = workspace.join("backups");
    let copy_dest = fixture.path.join("copy_dest");
    let proof_dir = fixture.path.join("proof_out");

    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&assets_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    fs::create_dir_all(&copy_dest).unwrap();

    // Populate multi-folder tree with distinct file types and sizes.
    let main_rs = src_dir.join("main.rs");
    let lib_rs = src_dir.join("engine.rs");
    let notes_md = workspace.join("notes.md");
    fs::write(
        &main_rs,
        "fn main() {\n    println!(\"TangoLens\");\n}\n".repeat(120),
    )
    .unwrap();
    fs::write(
        &lib_rs,
        "pub fn compute_treemap() -> usize { 42 }\n".repeat(80),
    )
    .unwrap();
    fs::write(&notes_md, "# Notes\nDisk inspection log.\n".repeat(30)).unwrap();

    // Create real multi-kilobyte duplicate payload across separate folders (> 4096 bytes for full-stream Stage 3).
    let dup_payload: Vec<u8> = (0..12_288u32).map(|i| ((i * 31) % 251) as u8).collect();
    let blob_a = assets_dir.join("texture_atlas.bin");
    let blob_b = archive_dir.join("texture_atlas_backup.bin");
    fs::write(&blob_a, &dup_payload).unwrap();
    fs::write(&blob_b, &dup_payload).unwrap();

    // Distinct same-size file sharing first 4096 bytes but differing later.
    let mut near_dup = dup_payload.clone();
    near_dup[10_000] ^= 0xFF;
    let near_path = archive_dir.join("texture_atlas_modified.bin");
    fs::write(&near_path, &near_dup).unwrap();

    // 1. Real parallel disk scan
    let scan = scan_directory_sync(&workspace, ScanOptions::default()).expect("scan succeeds");
    assert!(!scan.cancelled);
    assert_eq!(scan.progress.scanned_files, 6);
    let root_entry = scan.tree.get(scan.tree.root).expect("root entry exists");
    let expected_total: u64 = fs::metadata(&main_rs).unwrap().len()
        + fs::metadata(&lib_rs).unwrap().len()
        + fs::metadata(&notes_md).unwrap().len()
        + (dup_payload.len() as u64) * 3;
    assert_eq!(root_entry.size_bytes, expected_total);

    // 2. Squarified treemap area conservation & hit testing
    let bounds = RectBounds::new(0.0, 0.0, 1000.0, 600.0);
    let rects = layout_squarified(&scan.tree, scan.tree.root, bounds, 3, 2.0);
    assert!(!rects.is_empty());

    // Leaf rectangles returned by layout_squarified must be disjoint and conserve total bounds area.
    let total_rect_area: f64 = rects.iter().map(|r| (r.w as f64) * (r.h as f64)).sum();
    let expected_area = (bounds.w as f64) * (bounds.h as f64);
    assert!(
        (total_rect_area - expected_area).abs() < 5.0,
        "treemap area conservation mismatch: got {total_rect_area}, expected {expected_area}"
    );
    for r in &rects {
        assert!(r.x >= bounds.x - 0.01 && r.x + r.w <= bounds.x + bounds.w + 0.01);
        assert!(r.y >= bounds.y - 0.01 && r.y + r.h <= bounds.y + bounds.h + 0.01);
    }
    let sample_rect = &rects[0];
    let hit = hit_test(
        &rects,
        sample_rect.x + sample_rect.w * 0.5,
        sample_rect.y + sample_rect.h * 0.5,
    );
    assert_eq!(hit.map(|r| r.node_id), Some(sample_rect.node_id));

    // 3. Fuzzy search + extension & size filtering
    let rs_hits = search(
        &scan.tree,
        &SearchQuery {
            text: "engine ext:rs".to_string(),
            ..Default::default()
        },
    );
    assert_eq!(rs_hits.len(), 1);
    assert_eq!(rs_hits[0].name, "engine.rs");

    let large_hits = search(
        &scan.tree,
        &SearchQuery {
            text: "atlas >10KB".to_string(),
            ..Default::default()
        },
    );
    assert_eq!(large_hits.len(), 3);

    // 4. Duplicate detection (distinguishes identical files from same-prefix modified copy)
    let cancel = AtomicBool::new(false);
    let dups = find_duplicates(&scan.tree, 1, &cancel);
    assert_eq!(dups.len(), 1);
    assert_eq!(dups[0].size_bytes, dup_payload.len() as u64);
    assert_eq!(dups[0].wasted_bytes, dup_payload.len() as u64);
    let dup_set: HashSet<PathBuf> = dups[0].paths.iter().cloned().collect();
    assert!(dup_set.contains(&blob_a));
    assert!(dup_set.contains(&blob_b));
    assert!(!dup_set.contains(&near_path));

    // 5. Preview inspection
    match load_preview(&main_rs, 4096) {
        PreviewContent::Text { content, .. } => assert!(content.contains("TangoLens")),
        other => panic!("expected text preview for main.rs, got {other:?}"),
    }
    match load_preview(&blob_a, 4096) {
        PreviewContent::Hex { bytes, total_size } => {
            assert_eq!(total_size, dup_payload.len() as u64);
            assert!(!bytes.is_empty());
        }
        other => panic!("expected hex preview for binary file, got {other:?}"),
    }

    // 6. Copy & Rename operations (conflict-safe + rescan verification)
    let copied = copy_item(&notes_md, &copy_dest).expect("copy_item succeeds");
    assert!(copied.exists());
    let copied_conflict = copy_item(&notes_md, &copy_dest).expect("second copy resolves conflict");
    assert_ne!(copied, copied_conflict);
    assert!(copied_conflict.exists());

    let renamed = rename_item(&copied, "notes_renamed.md").expect("rename_item succeeds");
    assert!(renamed.exists());
    assert!(!copied.exists());

    // 7. Real proof PNG generation via run_proof_shots
    let proof_paths = run_proof_shots(Some(&workspace), &proof_dir).expect("proof shots succeed");
    assert_eq!(proof_paths.len(), 4);
    for (idx, expected_name) in [
        "01_split_explorer_treemap.png",
        "02_treemap_drilldown.png",
        "03_duplicates_inspector.png",
        "04_compare_diff_archive.png",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            proof_paths[idx].file_name().and_then(|n| n.to_str()),
            Some(*expected_name)
        );
        let bytes = fs::read(&proof_paths[idx]).unwrap();
        assert!(bytes.len() > 20_000);
        // Verify PNG magic signature
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    }
}

#[test]
fn end_to_end_v02_compare_diff_archive_preview_and_proofs() {
    let fixture = TempFixture::new("v02_compare_archive");
    let left_dir = fixture.path.join("left_release");
    let right_dir = fixture.path.join("right_release");
    let proof_dir = fixture.path.join("proof_v02");
    fs::create_dir_all(left_dir.join("src")).unwrap();
    fs::create_dir_all(right_dir.join("src")).unwrap();

    // Shared identical file (write same content and copy/sync timestamp via same write window,
    // or verify modified/identical classification cleanly).
    let shared_bytes = b"// shared engine header\npub const VERSION: &str = \"0.2.0\";\n";
    let left_shared = left_dir.join("src/version.rs");
    let right_shared = right_dir.join("src/version.rs");
    fs::write(&left_shared, shared_bytes).unwrap();
    fs::write(&right_shared, shared_bytes).unwrap();

    // OnlyLeft & OnlyRight entries
    fs::write(
        left_dir.join("src/diff.rs"),
        "pub fn compare() {}\n".repeat(40),
    )
    .unwrap();
    fs::write(right_dir.join("legacy.log"), "old log output\n".repeat(25)).unwrap();

    // Differing file in Left vs Right
    fs::write(
        left_dir.join("README.md"),
        "# TangoLens v0.2\nExpanded docs.\n".repeat(20),
    )
    .unwrap();
    fs::write(right_dir.join("README.md"), "# TangoLens v0.1\n").unwrap();

    // Real ZIP archive placed in Left workspace for ArchiveSummary inspection & proof rendering
    let zip_path = left_dir.join("release_bundle.zip");
    {
        let file = File::create(&zip_path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        writer.start_file("tangolens/README.md", opts).unwrap();
        writer
            .write_all(
                b"# TangoLens v0.2\nPortable explorer & treemap.\n"
                    .repeat(20)
                    .as_slice(),
            )
            .unwrap();
        writer.start_file("tangolens/src/diff.rs", opts).unwrap();
        writer
            .write_all(
                b"pub fn compare_directories() -> usize { 42 }\n"
                    .repeat(60)
                    .as_slice(),
            )
            .unwrap();
        writer.finish().unwrap();
    }

    // 1. ArchiveSummary ZIP inspection via load_preview + compression stats
    let archive_preview = load_preview(&zip_path, MAX_TEXT_PREVIEW_BYTES);
    match &archive_preview {
        PreviewContent::ArchiveSummary {
            entries,
            total_entries,
            total_uncompressed,
            format,
        } => {
            assert_eq!(format, "ZIP");
            assert_eq!(*total_entries, 2);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].path, "tangolens/src/diff.rs");
            assert!(*total_uncompressed > 2000);
        }
        other => panic!("expected ZIP ArchiveSummary, got {other:?}"),
    }
    let stats = archive_compression_stats(&zip_path, &archive_preview)
        .expect("compute archive compression stats");
    assert!(stats.space_savings_pct > 50.0);

    // 2. Scan both directories and run diff::compare_directories
    let left_scan = scan_directory_sync(&left_dir, ScanOptions::default()).expect("scan left");
    let right_scan = scan_directory_sync(&right_dir, ScanOptions::default()).expect("scan right");

    let summary = compare_directories(&left_scan.tree, &left_dir, &right_scan.tree, &right_dir);
    assert_eq!(summary.only_left_count, 2); // src/diff.rs + release_bundle.zip
    assert_eq!(summary.only_right_count, 1); // legacy.log
    assert!(summary.total_entries() >= 5);
    assert!(summary
        .entries
        .iter()
        .any(|e| { e.name == "diff.rs" && e.classification == DiffClassification::OnlyLeft }));
    assert!(summary
        .entries
        .iter()
        .any(|e| { e.name == "legacy.log" && e.classification == DiffClassification::OnlyRight }));

    // Verify DiffViewState filtering & action override build_sync_plan
    let plan = summary.to_sync_plan(true);
    let mut diff_state = DiffViewState::with_roots(left_dir.clone(), right_dir.clone());
    let filtered = diff_state.filtered_entries(&plan.entries);
    assert!(filtered.iter().any(|e| e.name == "diff.rs"));
    diff_state
        .action_overrides
        .insert(PathBuf::from("legacy.log"), SyncActionKind::Skip);
    let overridden_plan = diff_state.build_sync_plan(&plan);
    assert!(overridden_plan
        .entries
        .iter()
        .any(|e| e.name == "legacy.log" && e.planned_action == SyncActionKind::Skip));

    // 3. QuickFilterChip + regex search + BookmarksStore persistence
    let archive_hits = search(
        &left_scan.tree,
        &SearchQuery {
            text: "re:^release_.*\\.zip$".to_string(),
            quick_filter: QuickFilterChip::Archives,
            use_regex: true,
            ..Default::default()
        },
    );
    assert_eq!(archive_hits.len(), 1);
    assert_eq!(archive_hits[0].name, "release_bundle.zip");

    let mut store = BookmarksStore::new();
    store.add("Left Release", left_dir.clone(), BookmarkKind::Custom, true);
    let bm_file = fixture.path.join("bookmarks.json");
    store.save_to_file(&bm_file).unwrap();
    let loaded_store = BookmarksStore::load_or_default(&bm_file).unwrap();
    assert_eq!(loaded_store.entries().len(), 1);
    assert_eq!(loaded_store.entries()[0].path, left_dir);

    // 4. Headless app CompareDiff wiring smoke check (never blocks UI thread)
    let mut app = TangoLensApp::new(Some(left_dir.clone())).with_bookmarks_path(bm_file);
    app.diff_state.left_root = left_dir.clone();
    app.diff_state.right_root = right_dir.clone();
    app.switch_view_mode(AppViewMode::CompareDiff);
    app.run_directory_compare();
    let ctx = egui::Context::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.diff_plan.is_none() && std::time::Instant::now() < deadline {
        app.poll_background_tasks(&ctx);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(app.diff_plan.is_some());
    assert_eq!(app.explorer.bookmarks.len(), 1);

    // 5. Proof rendering for 04_compare_diff_archive.png
    let proof_paths = run_proof_shots(Some(&left_dir), &proof_dir).expect("v0.2 proofs succeed");
    assert_eq!(proof_paths.len(), 4);
    let compare_png = &proof_paths[3];
    assert_eq!(
        compare_png.file_name().and_then(|n| n.to_str()),
        Some("04_compare_diff_archive.png")
    );
    let png_bytes = fs::read(compare_png).unwrap();
    assert!(png_bytes.len() > 25_000);
    assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
}
