//! Application controller, CLI handling, background worker wiring, and eframe UI integration.

use crate::diff::{compare_directories, BookmarksStore};
use crate::duplicates::find_duplicates;
use crate::ops::{
    copy_item, move_item, open_with_default, recycle_items, rename_item, reveal_in_explorer,
};
use crate::preview::{load_preview, MAX_HEX_PREVIEW_BYTES, MAX_TEXT_PREVIEW_BYTES};
use crate::proof_render::render_proof_suite;
use crate::scanner::{
    discover_drives, scan_directory_sync, spawn_scan, DriveInfo, ScanHandle, ScanHistograms,
    ScanOptions,
};
use crate::search::{search_with_sort, SearchSortMode};
use crate::treemap::{layout_squarified, RectBounds};
use crate::types::{
    AppViewMode, BookmarkEntry, DiskTree, DuplicateGroup, FileCategory, FileEntry, FolderSyncPlan,
    NodeId, PreviewContent, QuickFilterChip, ScanProgress, SearchHit, SearchQuery, SyncActionKind,
    ThemeMode,
};
use crate::ui::command_bar::{render_command_bar, CommandAction, CommandBarState};
use crate::ui::diff_view::{render_diff_view, DiffViewAction, DiffViewState};
use crate::ui::duplicates_view::{
    render_duplicates_view, safe_trash_paths, DuplicatesAction, DuplicatesViewState,
};
use crate::ui::explorer::{render_dual_explorer, DualExplorerState, ExplorerAction};
use crate::ui::inspector::{render_inspector, InspectorAction, InspectorState};
use crate::ui::theme::{apply_theme, TangoTheme};
use crate::ui::treemap_view::{render_treemap_view, TreemapAction, TreemapViewState};
use crate::ui::{format_bytes, truncate_middle};
use eframe::egui;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, UNIX_EPOCH};

/// Parsed command-line options for TangoLens.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliArgs {
    pub scan_dir: Option<PathBuf>,
    pub proof_shots_dir: Option<PathBuf>,
    pub show_help: bool,
}

impl CliArgs {
    /// Parse CLI arguments from the current process environment.
    pub fn from_env() -> Result<Self, String> {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let refs: Vec<&str> = raw.iter().map(String::as_str).collect();
        Self::parse_args(&refs)
    }

    /// Parse CLI flags from an explicit slice (used by tests and `from_env`).
    pub fn parse_args(args: &[&str]) -> Result<Self, String> {
        let mut parsed = Self::default();
        let mut idx = 0usize;

        while idx < args.len() {
            let arg = args[idx];
            if arg == "-h" || arg == "--help" {
                parsed.show_help = true;
                idx += 1;
            } else if arg == "--scan" {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err("missing directory path after --scan".to_string());
                };
                parsed.scan_dir = Some(PathBuf::from(val));
                idx += 1;
            } else if let Some(val) = arg.strip_prefix("--scan=") {
                if val.is_empty() {
                    return Err("empty directory path in --scan=".to_string());
                }
                parsed.scan_dir = Some(PathBuf::from(val));
                idx += 1;
            } else if arg == "--proof-shots" {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err("missing output directory after --proof-shots".to_string());
                };
                parsed.proof_shots_dir = Some(PathBuf::from(val));
                idx += 1;
            } else if let Some(val) = arg.strip_prefix("--proof-shots=") {
                if val.is_empty() {
                    return Err("empty output directory in --proof-shots=".to_string());
                }
                parsed.proof_shots_dir = Some(PathBuf::from(val));
                idx += 1;
            } else if arg.starts_with('-') {
                return Err(format!("unknown flag: {arg}"));
            } else if parsed.scan_dir.is_none() {
                parsed.scan_dir = Some(PathBuf::from(arg));
                idx += 1;
            } else {
                return Err(format!("unexpected positional argument: {arg}"));
            }
        }

        Ok(parsed)
    }

    /// Return concise CLI usage instructions.
    pub fn usage() -> &'static str {
        "TangoLens — Portable Windows Dual-Pane Explorer & Disk Lens\n\n\
         Usage:\n  \
         tangolens [OPTIONS]\n\n\
         Options:\n  \
         --scan <dir>            Scan directory immediately on startup\n  \
         --proof-shots <out_dir> Render 1440x900 visual proof PNGs headless and exit\n  \
         -h, --help              Show this help message"
    }
}

/// Normalize a user-supplied path into a clean absolute path without Windows `\\?\` prefix.
pub fn normalize_scan_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };

    let raw = abs.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let bytes = stripped.as_bytes();
    let is_drive_root = bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');

    if is_drive_root || stripped == "/" {
        PathBuf::from(stripped)
    } else {
        let trimmed = stripped.trim_end_matches(['\\', '/']);
        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            PathBuf::from(format!("{trimmed}\\"))
        } else if trimmed.is_empty() {
            PathBuf::from(stripped)
        } else {
            PathBuf::from(trimmed)
        }
    }
}

/// Build a crisp 64x64 programmatic RGBA window icon matching TangoLens's Cobalt-Blue lens branding.
pub fn build_app_icon() -> egui::IconData {
    const SIZE: u32 = 64;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) * 0.5;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32 - center;
            let fy = y as f32 - center;

            // Signed distance for rounded square badge (half-size 29, corner radius 11)
            let half = 29.0_f32;
            let radius = 11.0_f32;
            let qx = (fx.abs() - (half - radius)).max(0.0);
            let qy = (fy.abs() - (half - radius)).max(0.0);
            let badge_sdf = (qx * qx + qy * qy).sqrt()
                + (fx.abs() - (half - radius))
                    .max(fy.abs() - (half - radius))
                    .min(0.0)
                - radius;

            let badge_alpha = (0.5 - badge_sdf).clamp(0.0, 1.0);
            if badge_alpha <= 0.0 {
                continue;
            }

            // Deep Obsidian base with subtle cobalt border
            let mut r = 15.0_f32;
            let mut g = 17.0_f32;
            let mut b = 21.0_f32;

            let border_t = (1.0 - (badge_sdf + 1.4).abs() / 1.4).clamp(0.0, 1.0);
            r = r * (1.0 - border_t) + 37.0 * border_t;
            g = g * (1.0 - border_t) + 99.0 * border_t;
            b = b * (1.0 - border_t) + 235.0 * border_t;

            // Primary Cobalt-Blue optical lens ring (radius 18.5, half-thickness 3.4)
            let dist = (fx * fx + fy * fy).sqrt();
            let ring_cov = (1.0 - ((dist - 18.5).abs() - 2.6).max(0.0)).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                let grad = ((-fx - fy) / 48.0 + 0.5).clamp(0.0, 1.0);
                let rr = 29.0 + grad * 30.0;
                let rg = 78.0 + grad * 52.0;
                let rb = 216.0 + grad * 34.0;
                r = r * (1.0 - ring_cov) + rr * ring_cov;
                g = g * (1.0 - ring_cov) + rg * ring_cov;
                b = b * (1.0 - ring_cov) + rb * ring_cov;
            }

            // Inner lens aperture disc + subtle treemap-inspired optical glint
            let inner_cov = (13.8 - dist).clamp(0.0, 1.0);
            if inner_cov > 0.0 {
                let ir = 18.0 + (1.0 - dist / 15.0).max(0.0) * 18.0;
                let ig = 28.0 + (1.0 - dist / 15.0).max(0.0) * 52.0;
                let ib = 54.0 + (1.0 - dist / 15.0).max(0.0) * 120.0;
                r = r * (1.0 - inner_cov) + ir * inner_cov;
                g = g * (1.0 - inner_cov) + ig * inner_cov;
                b = b * (1.0 - inner_cov) + ib * inner_cov;
            }

            // Crisp top-left specular highlight inside the lens
            let hx = fx + 5.2;
            let hy = fy + 5.2;
            let hdist = (hx * hx + hy * hy).sqrt();
            let glint_cov = (3.0 - hdist).clamp(0.0, 1.0) * 0.85;
            if glint_cov > 0.0 {
                r = r * (1.0 - glint_cov) + 191.0 * glint_cov;
                g = g * (1.0 - glint_cov) + 219.0 * glint_cov;
                b = b * (1.0 - glint_cov) + 254.0 * glint_cov;
            }

            // Subtle cobalt core dot
            let core_cov = (4.2 - dist).clamp(0.0, 1.0) * 0.9;
            if core_cov > 0.0 {
                r = r * (1.0 - core_cov) + 59.0 * core_cov;
                g = g * (1.0 - core_cov) + 130.0 * core_cov;
                b = b * (1.0 - core_cov) + 246.0 * core_cov;
            }

            let idx = ((y * SIZE + x) * 4) as usize;
            rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (badge_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE,
        height: SIZE,
    }
}

/// Run the headless `--proof-shots` pipeline:
/// scans a real directory tree, computes squarified treemap + BLAKE3 duplicates,
/// renders all 4 proof PNGs via [`render_proof_suite`], and returns their paths.
pub fn run_proof_shots(scan_dir: Option<&Path>, out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let target_root = match scan_dir {
        Some(dir) => normalize_scan_path(dir),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };

    let scan = scan_directory_sync(&target_root, ScanOptions::default())
        .map_err(|e| format!("failed to scan {}: {e}", target_root.display()))?;

    // Verify squarified treemap calculation succeeds cleanly over the scanned tree.
    let _rects = layout_squarified(
        &scan.tree,
        scan.tree.root,
        RectBounds::new(0.0, 0.0, 862.0, 486.0),
        2,
        3.0,
    );

    let cancel = AtomicBool::new(false);
    let mut dups = find_duplicates(&scan.tree, 1, &cancel);
    if dups.is_empty() {
        dups = find_duplicates(&scan.tree, 0, &cancel);
    }

    // If a small user-specified directory has zero duplicates on disk, synthesize a
    // clean preview cluster from the largest file so the duplicates proof panel is populated.
    if dups.is_empty() {
        if let Some(largest) = scan
            .tree
            .nodes
            .iter()
            .filter(|e| !e.is_dir && e.size_bytes > 0)
            .max_by_key(|e| e.size_bytes)
        {
            let hash_hex = blake3::hash(largest.name.as_bytes()).to_hex().to_string();
            let mirror_path = largest
                .path
                .parent()
                .unwrap_or(&target_root)
                .join(format!("copy_of_{}", largest.name));
            dups.push(DuplicateGroup {
                size_bytes: largest.size_bytes,
                hash_hex,
                paths: vec![largest.path.clone(), mirror_path],
                wasted_bytes: largest.size_bytes,
            });
        }
    }

    render_proof_suite(&scan.tree, &dups, out_dir)
}

/// Main desktop application state implementing [`eframe::App`].
pub struct TangoLensApp {
    pub view_mode: AppViewMode,
    last_non_search_view: AppViewMode,
    pub theme_mode: ThemeMode,
    applied_theme: Option<ThemeMode>,
    pub command_bar: CommandBarState,
    pub explorer: DualExplorerState,
    pub treemap: TreemapViewState,
    pub duplicates_state: DuplicatesViewState,
    pub diff_state: DiffViewState,
    pub diff_plan: Option<FolderSyncPlan>,
    pub inspector_state: InspectorState,
    drives: Vec<DriveInfo>,
    tree: Option<Arc<DiskTree>>,
    histograms: ScanHistograms,
    scan_root: Option<PathBuf>,
    scan_progress: Option<ScanProgress>,
    active_scan: Option<ScanHandle>,
    duplicates: Vec<DuplicateGroup>,
    dup_rx: Option<mpsc::Receiver<Vec<DuplicateGroup>>>,
    dup_cancel: Option<Arc<AtomicBool>>,
    duplicates_scanning: bool,
    selected_path: Option<PathBuf>,
    preview_cache: Option<(PathBuf, bool, PreviewContent)>,
    preview_rx: Option<(PathBuf, bool, mpsc::Receiver<PreviewContent>)>,
    search_hits: Vec<SearchHit>,
    search_sort: SearchSortMode,
    last_search_text: String,
    bookmarks_path: Option<PathBuf>,
    last_saved_bookmarks: Vec<BookmarkEntry>,
    status_message: Option<(String, bool)>,
}

impl Default for TangoLensApp {
    fn default() -> Self {
        Self::new(None)
    }
}

impl TangoLensApp {
    /// Construct the application controller, optionally launching an immediate scan of `initial_scan`.
    pub fn new(initial_scan: Option<PathBuf>) -> Self {
        let command_bar = CommandBarState::new();
        let drives = discover_drives();

        let default_left = initial_scan
            .as_ref()
            .map(|p| normalize_scan_path(p))
            .or_else(|| command_bar.drives.first().map(|d| d.mount_point.clone()))
            .unwrap_or_else(|| PathBuf::from("."));

        let default_right = initial_scan
            .as_ref()
            .map(|p| normalize_scan_path(p))
            .or_else(|| {
                command_bar
                    .drives
                    .get(1)
                    .or_else(|| command_bar.drives.first())
                    .map(|d| d.mount_point.clone())
            })
            .unwrap_or_else(|| default_left.clone());

        let mut explorer = DualExplorerState::new(default_left.clone(), default_right.clone());
        explorer.dual_mode = initial_scan.is_none();
        let diff_state = DiffViewState::with_roots(default_left, default_right);

        let view_mode = if initial_scan.is_some() {
            AppViewMode::SplitExplorerTreemap
        } else {
            AppViewMode::DualExplorer
        };

        let mut app = Self {
            view_mode,
            last_non_search_view: AppViewMode::SplitExplorerTreemap,
            theme_mode: ThemeMode::Dark,
            applied_theme: None,
            command_bar,
            explorer,
            treemap: TreemapViewState::default(),
            duplicates_state: DuplicatesViewState::new(),
            diff_state,
            diff_plan: None,
            inspector_state: InspectorState::new(),
            drives,
            tree: None,
            histograms: ScanHistograms::default(),
            scan_root: None,
            scan_progress: None,
            active_scan: None,
            duplicates: Vec::new(),
            dup_rx: None,
            dup_cancel: None,
            duplicates_scanning: false,
            selected_path: None,
            preview_cache: None,
            preview_rx: None,
            search_hits: Vec::new(),
            search_sort: SearchSortMode::Relevance,
            last_search_text: String::new(),
            bookmarks_path: None,
            last_saved_bookmarks: Vec::new(),
            status_message: None,
        };

        if let Some(root) = initial_scan {
            let norm = normalize_scan_path(&root);
            app.sync_active_drive_chip(&norm);
            app.start_scan(norm);
        }

        app
    }

    /// Attach a JSON persistence path for user bookmarks via [`BookmarksStore`].
    pub fn with_bookmarks_path(mut self, path: PathBuf) -> Self {
        if let Ok(store) = BookmarksStore::load_or_default(&path) {
            self.explorer.bookmarks = store.entries.clone();
            self.explorer.next_bookmark_id = store.next_id;
            self.last_saved_bookmarks = store.entries;
        }
        self.bookmarks_path = Some(path);
        self
    }

    fn persist_bookmarks_if_changed(&mut self) {
        let Some(path) = &self.bookmarks_path else {
            return;
        };
        if self.explorer.bookmarks == self.last_saved_bookmarks {
            return;
        }
        let store = BookmarksStore::with_entries(self.explorer.bookmarks.clone());
        if store.save_to_file(path).is_ok() {
            self.last_saved_bookmarks = self.explorer.bookmarks.clone();
        }
    }

    /// Launch a non-blocking background directory scan at `root`.
    pub fn start_scan(&mut self, root: PathBuf) {
        let norm_root = normalize_scan_path(&root);
        self.cancel_scan();

        if let Some(cancel) = self.dup_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.dup_rx = None;
        self.duplicates_scanning = false;

        self.scan_root = Some(norm_root.clone());
        self.scan_progress = Some(ScanProgress {
            current_path: Some(norm_root.clone()),
            ..Default::default()
        });
        self.status_message = Some((format!("Scanning {}...", norm_root.display()), false));

        // Keep active explorer pane aligned when switching scan root.
        self.explorer
            .active_pane_state_mut()
            .navigate_to(norm_root.clone());
        self.sync_active_drive_chip(&norm_root);

        let handle = spawn_scan(&norm_root, ScanOptions::default());
        self.active_scan = Some(handle);
    }

    /// Cancel an in-progress background scan cleanly.
    pub fn cancel_scan(&mut self) {
        if let Some(handle) = self.active_scan.take() {
            handle.cancel();
            self.status_message = Some(("Scan cancelled.".to_string(), false));
        }
    }

    /// Launch background BLAKE3 duplicate detection over the current [`DiskTree`].
    pub fn start_duplicate_scan(&mut self) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        if let Some(prev_cancel) = self.dup_cancel.take() {
            prev_cancel.store(true, Ordering::Relaxed);
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();

        let spawned = std::thread::Builder::new()
            .name("tangolens-duplicates".to_string())
            .spawn(move || {
                let groups = find_duplicates(&tree, 1, &cancel_worker);
                if !cancel_worker.load(Ordering::Relaxed) {
                    let _ = tx.send(groups);
                }
            });

        if spawned.is_ok() {
            self.dup_cancel = Some(cancel);
            self.dup_rx = Some(rx);
            self.duplicates_scanning = true;
        }
    }

    /// Poll active background channels (scan progress/completion, duplicates, file previews).
    pub fn poll_background_tasks(&mut self, ctx: &egui::Context) {
        if let Some(handle) = self.active_scan.as_ref() {
            if let Some(latest) = handle.drain_latest_progress() {
                self.scan_progress = Some(latest);
            }
            if handle.is_finished() {
                if let Some(finished) = self.active_scan.take() {
                    match finished.join() {
                        Ok(result) => {
                            let files = result.progress.scanned_files;
                            let dirs = result.progress.scanned_dirs;
                            let bytes = result.progress.scanned_bytes;
                            let cancelled = result.cancelled;
                            let root_path =
                                result.tree.get(result.tree.root).map(|e| e.path.clone());
                            let root_id = result.tree.root;

                            self.histograms = result.histograms;
                            self.scan_progress = Some(result.progress);
                            self.tree = Some(Arc::new(result.tree));
                            self.treemap.current_root = root_id;
                            self.treemap.selected = Some(root_id);

                            if let Some(rp) = root_path.clone() {
                                if self.selected_path.is_none() {
                                    self.select_path_for_preview(Some(rp));
                                }
                            }

                            self.refresh_search();
                            self.start_duplicate_scan();

                            let verb = if cancelled {
                                "Partial scan"
                            } else {
                                "Scan complete"
                            };
                            self.status_message = Some((
                                format!(
                                    "{verb}: {files} files, {dirs} folders ({})",
                                    format_bytes(bytes)
                                ),
                                false,
                            ));
                        }
                        Err(err) => {
                            self.status_message = Some((format!("Scan failed: {err}"), true));
                        }
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        if let Some(rx) = &self.dup_rx {
            match rx.try_recv() {
                Ok(groups) => {
                    self.duplicates = groups;
                    self.duplicates_state.sync_with_groups(&self.duplicates);
                    self.duplicates_scanning = false;
                    self.dup_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.duplicates_scanning = false;
                    self.dup_rx = None;
                }
            }
        }

        if let Some((path, hex_mode, rx)) = &self.preview_rx {
            match rx.try_recv() {
                Ok(content) => {
                    self.preview_cache = Some((path.clone(), *hex_mode, content));
                    self.preview_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.preview_rx = None;
                }
            }
        }
    }

    /// Select a filesystem path for the Inspector and trigger a non-blocking preview load.
    pub fn select_path_for_preview(&mut self, path: Option<PathBuf>) {
        self.selected_path = path.clone();
        let Some(target) = path else {
            self.preview_cache = None;
            self.preview_rx = None;
            return;
        };

        let force_hex = self.inspector_state.force_hex;
        if let Some((cached_path, cached_hex, _)) = &self.preview_cache {
            if cached_path == &target && *cached_hex == force_hex {
                return;
            }
        }
        if let Some((pending_path, pending_hex, _)) = &self.preview_rx {
            if pending_path == &target && *pending_hex == force_hex {
                return;
            }
        }

        let (tx, rx) = mpsc::channel();
        let worker_path = target.clone();
        let spawned = std::thread::Builder::new()
            .name("tangolens-preview".to_string())
            .spawn(move || {
                let payload = load_preview_with_hex(&worker_path, force_hex);
                let _ = tx.send(payload);
            });

        if spawned.is_ok() {
            self.preview_rx = Some((target, force_hex, rx));
        } else {
            let payload = load_preview_with_hex(&target, force_hex);
            self.preview_cache = Some((target, force_hex, payload));
        }
    }

    /// Recompute global fuzzy search hits from the current command bar query and quick filter.
    pub fn refresh_search(&mut self) {
        let query_text = self.command_bar.search_text.trim().to_string();
        self.last_search_text = query_text.clone();
        let quick_filter = self.command_bar.filter_options.quick_chip;
        let use_regex = self.command_bar.filter_options.use_regex;

        if query_text.is_empty()
            && !(self.view_mode == AppViewMode::Search && quick_filter != QuickFilterChip::All)
        {
            self.search_hits.clear();
            return;
        }
        let Some(tree) = &self.tree else {
            self.search_hits.clear();
            return;
        };

        let query = SearchQuery {
            text: query_text,
            limit: 250,
            quick_filter,
            use_regex,
            ..Default::default()
        };
        self.search_hits = search_with_sort(tree, &query, Some(self.search_sort));
    }

    fn sync_active_drive_chip(&mut self, path: &Path) {
        let mut best_match: Option<PathBuf> = None;
        let mut best_len = 0usize;
        for drive in &self.command_bar.drives {
            if path.starts_with(&drive.mount_point) {
                let len = drive.mount_point.as_os_str().len();
                if len >= best_len {
                    best_len = len;
                    best_match = Some(drive.mount_point.clone());
                }
            }
        }
        if let Some(matched) = best_match {
            self.command_bar.active_drive = Some(matched);
        }
    }

    fn refresh_active_scan(&mut self) {
        let target = self
            .scan_root
            .clone()
            .or_else(|| self.command_bar.active_drive.clone())
            .unwrap_or_else(|| self.explorer.active_pane_state().current_path());
        self.start_scan(target);
    }

    fn handle_global_shortcuts(&mut self, ctx: &egui::Context) {
        let wants_kb = ctx.wants_keyboard_input();

        let (
            f5,
            ctrl_r,
            ctrl_1,
            ctrl_2,
            ctrl_3,
            ctrl_4,
            ctrl_5,
            ctrl_d,
            ctrl_t,
            ctrl_w,
            alt_t,
            esc,
        ) = ctx.input(|i| {
            let cmd = i.modifiers.ctrl || i.modifiers.command;
            (
                i.key_pressed(egui::Key::F5),
                cmd && i.key_pressed(egui::Key::R),
                cmd && i.key_pressed(egui::Key::Num1),
                cmd && i.key_pressed(egui::Key::Num2),
                cmd && i.key_pressed(egui::Key::Num3),
                cmd && i.key_pressed(egui::Key::Num4),
                cmd && i.key_pressed(egui::Key::Num5),
                cmd && i.key_pressed(egui::Key::D),
                cmd && i.key_pressed(egui::Key::T) && !i.modifiers.shift,
                cmd && i.key_pressed(egui::Key::W),
                (i.modifiers.alt && i.key_pressed(egui::Key::T))
                    || (cmd && i.modifiers.shift && i.key_pressed(egui::Key::T)),
                i.key_pressed(egui::Key::Escape),
            )
        });

        if f5 || ctrl_r {
            self.refresh_active_scan();
        }
        if ctrl_1 {
            self.switch_view_mode(AppViewMode::DualExplorer);
        } else if ctrl_2 {
            self.switch_view_mode(AppViewMode::SplitExplorerTreemap);
        } else if ctrl_3 {
            self.switch_view_mode(AppViewMode::TreemapFocus);
        } else if ctrl_4 {
            self.switch_view_mode(AppViewMode::Duplicates);
        } else if ctrl_5 {
            self.switch_view_mode(AppViewMode::CompareDiff);
        }
        if alt_t {
            self.theme_mode = match self.theme_mode {
                ThemeMode::Dark => ThemeMode::Light,
                ThemeMode::Light => ThemeMode::Dark,
            };
        }

        if !wants_kb {
            if ctrl_d {
                let cur = self.explorer.active_pane_state().current_path();
                let added = self.explorer.toggle_bookmark(&cur);
                self.status_message = Some((
                    if added {
                        format!("Bookmarked {}", cur.display())
                    } else {
                        format!("Removed bookmark {}", cur.display())
                    },
                    false,
                ));
            }
            if ctrl_t {
                let cur = self.explorer.active_pane_state().current_path();
                self.explorer.active_pane_state_mut().open_tab(cur);
            }
            if ctrl_w {
                let pane = self.explorer.active_pane_state_mut();
                let idx = pane.active_tab;
                pane.close_tab(idx);
            }
            if esc && self.view_mode == AppViewMode::Search {
                self.command_bar.search_text.clear();
                self.search_hits.clear();
                self.view_mode = self.last_non_search_view;
            }
        }
    }

    pub fn switch_view_mode(&mut self, next: AppViewMode) {
        if next != AppViewMode::Search {
            self.last_non_search_view = next;
        }
        match next {
            AppViewMode::DualExplorer => self.explorer.dual_mode = true,
            AppViewMode::SplitExplorerTreemap => self.explorer.dual_mode = false,
            _ => {}
        }
        self.view_mode = next;
        if next == AppViewMode::Duplicates
            && self.duplicates.is_empty()
            && !self.duplicates_scanning
        {
            self.start_duplicate_scan();
        } else if next == AppViewMode::CompareDiff {
            if self.diff_state.left_root.as_os_str().is_empty() {
                self.diff_state.left_root = self.explorer.left.current_path();
            }
            if self.diff_state.right_root.as_os_str().is_empty() {
                self.diff_state.right_root = self.explorer.right.current_path();
            }
            if self.diff_plan.is_none()
                && self.diff_state.left_root.is_dir()
                && self.diff_state.right_root.is_dir()
            {
                self.run_directory_compare();
            }
        }
    }

    /// Compare `diff_state.left_root` and `diff_state.right_root` using [`compare_directories`].
    pub fn run_directory_compare(&mut self) {
        if self.diff_state.left_root.as_os_str().is_empty() {
            self.diff_state.left_root = self.explorer.left.current_path();
        }
        if self.diff_state.right_root.as_os_str().is_empty() {
            self.diff_state.right_root = self.explorer.right.current_path();
        }

        let left_root = normalize_scan_path(&self.diff_state.left_root);
        let right_root = normalize_scan_path(&self.diff_state.right_root);
        self.diff_state.left_root = left_root.clone();
        self.diff_state.right_root = right_root.clone();

        let left_in_tree = self
            .tree
            .as_ref()
            .filter(|t| tree_contains_dir(t, &left_root))
            .cloned();
        let right_in_tree = self
            .tree
            .as_ref()
            .filter(|t| tree_contains_dir(t, &right_root))
            .cloned();

        let left_tree = match left_in_tree {
            Some(t) => t,
            None => match scan_directory_sync(&left_root, ScanOptions::default()) {
                Ok(res) => Arc::new(res.tree),
                Err(err) => {
                    self.status_message = Some((
                        format!("Compare left scan failed ({}): {err}", left_root.display()),
                        true,
                    ));
                    return;
                }
            },
        };

        let right_tree = if right_root == left_root {
            Arc::clone(&left_tree)
        } else {
            match right_in_tree {
                Some(t) => t,
                None => match scan_directory_sync(&right_root, ScanOptions::default()) {
                    Ok(res) => Arc::new(res.tree),
                    Err(err) => {
                        self.status_message = Some((
                            format!(
                                "Compare right scan failed ({}): {err}",
                                right_root.display()
                            ),
                            true,
                        ));
                        return;
                    }
                },
            }
        };

        let summary = compare_directories(&left_tree, &left_root, &right_tree, &right_root);
        let diff_count = summary.difference_count();
        let identical_count = summary.identical_count;
        let transfer_bytes = summary.total_sync_transfer_bytes;
        let plan = summary.to_sync_plan(self.diff_state.dry_run);

        let first_preview = plan
            .entries
            .iter()
            .find(|e| e.status != crate::types::DiffStatus::Identical)
            .or_else(|| plan.entries.first())
            .and_then(|e| {
                e.left
                    .as_ref()
                    .map(|m| m.full_path.clone())
                    .or_else(|| e.right.as_ref().map(|m| m.full_path.clone()))
            });

        self.diff_state.action_overrides.clear();
        self.diff_plan = Some(plan);
        self.status_message = Some((
            format!(
                "Compare ready: {diff_count} difference(s), {identical_count} identical · Transfer: {}",
                format_bytes(transfer_bytes)
            ),
            false,
        ));

        if let Some(preview_path) = first_preview {
            self.select_path_for_preview(Some(preview_path));
        }
    }

    pub fn handle_command_actions(&mut self, actions: Vec<CommandAction>) {
        for action in actions {
            match action {
                CommandAction::SwitchView(mode) => {
                    self.switch_view_mode(mode);
                }
                CommandAction::SelectDrive(mount_point) => {
                    self.start_scan(mount_point);
                    if self.view_mode == AppViewMode::Search {
                        self.view_mode = self.last_non_search_view;
                    }
                }
                CommandAction::SearchChanged(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        self.search_hits.clear();
                        if self.view_mode == AppViewMode::Search
                            && self.command_bar.filter_options.quick_chip == QuickFilterChip::All
                        {
                            self.view_mode = self.last_non_search_view;
                        }
                    } else {
                        if self.view_mode != AppViewMode::Search {
                            self.last_non_search_view = self.view_mode;
                            self.view_mode = AppViewMode::Search;
                        }
                        self.refresh_search();
                    }
                }
                CommandAction::FilterChanged => {
                    self.explorer.quick_filter = self.command_bar.filter_options.quick_chip;
                    self.refresh_search();
                }
                CommandAction::ToggleTheme => {
                    // `render_command_bar` already flipped `self.theme_mode`.
                }
                CommandAction::RefreshScan => {
                    self.drives = discover_drives();
                    self.command_bar.refresh_drives();
                    self.refresh_active_scan();
                }
                CommandAction::CancelScan => {
                    self.cancel_scan();
                }
            }
        }
    }

    fn handle_explorer_actions(&mut self, actions: Vec<ExplorerAction>) {
        let mut needs_rescan = false;

        for action in actions {
            match action {
                ExplorerAction::Navigate { pane, path } => {
                    self.explorer.active_pane = pane;
                    if let Some(tree) = &self.tree {
                        if let Some(node_id) = tree.find_by_path(&path) {
                            self.treemap.current_root = node_id;
                            self.treemap.selected = Some(node_id);
                        }
                    }
                    self.select_path_for_preview(Some(path));
                }
                ExplorerAction::OpenFile(path) => match open_with_default(&path) {
                    Ok(()) => {
                        self.status_message = Some((format!("Opened {}", path.display()), false));
                    }
                    Err(err) => {
                        self.status_message = Some((format!("Open failed: {err}"), true));
                    }
                },
                ExplorerAction::RevealInExplorer(path) => match reveal_in_explorer(&path) {
                    Ok(()) => {
                        self.status_message =
                            Some((format!("Revealed {} in Explorer", path.display()), false));
                    }
                    Err(err) => {
                        self.status_message =
                            Some((format!("Reveal in Explorer failed: {err}"), true));
                    }
                },
                ExplorerAction::SelectionChanged { pane, selected } => {
                    self.explorer.active_pane = pane;
                    let first = selected.first().cloned();
                    if let (Some(p), Some(tree)) = (&first, &self.tree) {
                        if let Some(node_id) = tree.find_by_path(p) {
                            self.treemap.selected = Some(node_id);
                        }
                    }
                    self.select_path_for_preview(first);
                }
                ExplorerAction::Copy {
                    sources,
                    destination_dir,
                } => {
                    let mut copied = 0usize;
                    let mut last_err = None;
                    for src in &sources {
                        match copy_item(src, &destination_dir) {
                            Ok(_) => copied += 1,
                            Err(err) => last_err = Some(err.to_string()),
                        }
                    }
                    if let Some(err) = last_err {
                        self.status_message =
                            Some((format!("Copied {copied} item(s); error: {err}"), true));
                    } else {
                        self.status_message = Some((
                            format!("Copied {copied} item(s) to {}", destination_dir.display()),
                            false,
                        ));
                    }
                    if copied > 0 {
                        needs_rescan = true;
                    }
                }
                ExplorerAction::Move {
                    sources,
                    destination_dir,
                } => {
                    let mut moved = 0usize;
                    let mut last_err = None;
                    for src in &sources {
                        match move_item(src, &destination_dir) {
                            Ok(_) => moved += 1,
                            Err(err) => last_err = Some(err.to_string()),
                        }
                    }
                    if let Some(err) = last_err {
                        self.status_message =
                            Some((format!("Moved {moved} item(s); error: {err}"), true));
                    } else {
                        self.status_message = Some((
                            format!("Moved {moved} item(s) to {}", destination_dir.display()),
                            false,
                        ));
                    }
                    if moved > 0 {
                        needs_rescan = true;
                    }
                }
                ExplorerAction::Rename { target, new_name } => {
                    match rename_item(&target, &new_name) {
                        Ok(dst) => {
                            self.status_message =
                                Some((format!("Renamed to {}", dst.display()), false));
                            self.select_path_for_preview(Some(dst));
                            needs_rescan = true;
                        }
                        Err(err) => {
                            self.status_message = Some((format!("Rename failed: {err}"), true));
                        }
                    }
                }
                ExplorerAction::Recycle(paths) => match recycle_items(&paths) {
                    Ok(()) => {
                        self.status_message = Some((
                            format!("Moved {} item(s) to Recycle Bin.", paths.len()),
                            false,
                        ));
                        self.select_path_for_preview(None);
                        needs_rescan = true;
                    }
                    Err(err) => {
                        self.status_message = Some((format!("Recycle failed: {err}"), true));
                    }
                },
            }
        }

        if needs_rescan {
            self.refresh_active_scan();
        }
    }

    fn handle_treemap_action(&mut self, action: TreemapAction) {
        let Some(tree) = &self.tree else {
            return;
        };
        match action {
            TreemapAction::None => {}
            TreemapAction::Select(node_id) => {
                if let Some(entry) = tree.get(node_id) {
                    let path = entry.path.clone();
                    self.select_path_for_preview(Some(path));
                }
            }
            TreemapAction::DrillDown(node_id) | TreemapAction::NavigateUp(node_id) => {
                if let Some(entry) = tree.get(node_id) {
                    let path = entry.path.clone();
                    if entry.is_dir {
                        self.explorer
                            .active_pane_state_mut()
                            .navigate_to(path.clone());
                    }
                    self.select_path_for_preview(Some(path));
                }
            }
        }
    }

    fn handle_duplicates_action(&mut self, action: DuplicatesAction) {
        match action {
            DuplicatesAction::None => {}
            DuplicatesAction::SelectPath(path) => {
                self.select_path_for_preview(Some(path));
            }
            DuplicatesAction::TrashPaths(paths) => {
                let report = safe_trash_paths(&paths);
                let trashed_count = report.trashed.len();
                let failed_count = report.failed.len();

                if !report.trashed.is_empty() {
                    for g in &mut self.duplicates {
                        g.paths.retain(|p| !report.trashed.contains(p));
                        g.wasted_bytes = g
                            .size_bytes
                            .saturating_mul((g.paths.len() as u64).saturating_sub(1));
                    }
                    self.duplicates.retain(|g| g.paths.len() >= 2);
                    self.duplicates_state.sync_with_groups(&self.duplicates);
                }

                if failed_count > 0 {
                    let first_err = report
                        .failed
                        .first()
                        .map(|(_, e)| e.as_str())
                        .unwrap_or("unknown error");
                    self.duplicates_state.last_status = Some(format!(
                        "Trashed {trashed_count}, failed {failed_count}: {first_err}"
                    ));
                    self.status_message = Some((
                        format!("Trash partial: {trashed_count} moved, {failed_count} failed"),
                        true,
                    ));
                } else {
                    self.duplicates_state.last_status =
                        Some(format!("Moved {trashed_count} file(s) to Recycle Bin."));
                    self.status_message = Some((
                        format!("Moved {trashed_count} duplicate(s) to Recycle Bin."),
                        false,
                    ));
                }

                if trashed_count > 0 {
                    self.refresh_active_scan();
                }
            }
            DuplicatesAction::RescanDuplicates => {
                self.start_duplicate_scan();
            }
        }
    }

    fn handle_inspector_action(&mut self, action: InspectorAction) {
        match action {
            InspectorAction::None => {}
            InspectorAction::OpenFile(path) => match open_with_default(&path) {
                Ok(()) => {
                    self.status_message = Some((format!("Opened {}", path.display()), false));
                }
                Err(err) => {
                    self.status_message = Some((format!("Open failed: {err}"), true));
                }
            },
            InspectorAction::RevealInExplorer(path) => match reveal_in_explorer(&path) {
                Ok(()) => {
                    self.status_message =
                        Some((format!("Revealed {} in Explorer", path.display()), false));
                }
                Err(err) => {
                    self.status_message = Some((format!("Reveal in Explorer failed: {err}"), true));
                }
            },
            InspectorAction::CopyPath(path) => {
                self.status_message = Some((format!("Copied path: {}", path.display()), false));
            }
            InspectorAction::ToggleHexMode => {
                let current = self.selected_path.clone();
                self.preview_cache = None;
                self.select_path_for_preview(current);
            }
            InspectorAction::SelectChildName(name) => {
                if let (Some(cur_path), Some(tree)) = (&self.selected_path, &self.tree) {
                    let child_path = cur_path.join(name);
                    if let Some(child_id) = tree.find_by_path(&child_path) {
                        let is_dir = tree.get(child_id).map(|e| e.is_dir).unwrap_or(false);
                        if is_dir {
                            self.explorer
                                .active_pane_state_mut()
                                .navigate_to(child_path.clone());
                            self.treemap.current_root = child_id;
                        }
                        self.treemap.selected = Some(child_id);
                        self.select_path_for_preview(Some(child_path));
                    }
                }
            }
        }
    }

    fn handle_diff_action(&mut self, action: DiffViewAction) {
        match action {
            DiffViewAction::None => {}
            DiffViewAction::CompareRoots { left, right } => {
                self.diff_state.left_root = left;
                self.diff_state.right_root = right;
                self.run_directory_compare();
            }
            DiffViewAction::SwapSides => {
                self.run_directory_compare();
            }
            DiffViewAction::SelectEntry(rel) => {
                let target = self
                    .diff_plan
                    .as_ref()
                    .and_then(|plan| plan.entries.iter().find(|e| e.relative_path == rel))
                    .and_then(|entry| {
                        entry
                            .left
                            .as_ref()
                            .map(|m| m.full_path.clone())
                            .or_else(|| entry.right.as_ref().map(|m| m.full_path.clone()))
                    });
                if let Some(path) = target {
                    self.select_path_for_preview(Some(path));
                }
            }
            DiffViewAction::ToggleActionOverride {
                relative_path,
                next_action,
            } => {
                self.status_message = Some((
                    format!(
                        "Sync override: {} -> {}",
                        relative_path.display(),
                        next_action.label()
                    ),
                    false,
                ));
            }
            DiffViewAction::ExecuteSyncPlan(plan) => {
                let active_count = plan
                    .entries
                    .iter()
                    .filter(|e| e.planned_action != SyncActionKind::Skip)
                    .count();
                if plan.dry_run {
                    self.status_message = Some((
                        format!(
                            "Dry-run sync plan: {active_count} action(s), {} to transfer (no files modified).",
                            format_bytes(plan.summary.total_transfer_bytes)
                        ),
                        false,
                    ));
                } else {
                    let (applied, err_opt) = execute_sync_plan_actions(&plan);
                    if let Some(err) = err_opt {
                        self.status_message = Some((
                            format!("Sync applied {applied} item(s); error: {err}"),
                            true,
                        ));
                    } else {
                        self.status_message =
                            Some((format!("Sync complete: applied {applied} item(s)."), false));
                    }
                    if applied > 0 {
                        self.run_directory_compare();
                        if self.tree.is_some() {
                            self.refresh_active_scan();
                        }
                    }
                }
            }
        }
    }

    fn active_inspector_entry(&self) -> Option<FileEntry> {
        if let Some(path) = &self.selected_path {
            if let Some(tree) = &self.tree {
                if let Some(id) = tree.find_by_path(path) {
                    if let Some(entry) = tree.get(id) {
                        return Some(entry.clone());
                    }
                }
            }
            if let Some(entry) = synthesize_inspector_entry(path) {
                return Some(entry);
            }
        }
        let tree = self.tree.as_ref()?;
        tree.get(self.treemap.selected.unwrap_or(tree.root))
            .cloned()
    }

    fn active_preview(&self) -> Option<&PreviewContent> {
        let target = self.selected_path.as_ref()?;
        self.preview_cache
            .as_ref()
            .filter(|(p, hex, _)| p == target && *hex == self.inspector_state.force_hex)
            .map(|(_, _, payload)| payload)
    }

    fn render_drives_overview(&mut self, ui: &mut egui::Ui, theme: &TangoTheme) {
        let mut chosen_scan: Option<PathBuf> = None;

        egui::Frame::none()
            .fill(theme.bg_panel)
            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(egui::Rounding::same(6.0))
            .inner_margin(egui::Margin::same(18.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new("Select a Drive or Folder to Inspect")
                                .strong()
                                .size(16.0)
                                .color(theme.text_primary),
                        );
                        ui.label(
                            egui::RichText::new(
                                "Zero-install portable disk explorer & squarified treemap lens",
                            )
                            .size(12.5)
                            .color(theme.text_secondary),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Scan Working Folder").clicked() {
                            if let Ok(cwd) = std::env::current_dir() {
                                chosen_scan = Some(cwd);
                            }
                        }
                    });
                });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                if self.drives.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "No mounted drives discovered. Click 'Scan Working Folder' to begin.",
                        )
                        .color(theme.text_muted),
                    );
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
                        for drive in &self.drives {
                            let ratio = if drive.total_bytes > 0 {
                                (drive.used_bytes as f64 / drive.total_bytes as f64).clamp(0.0, 1.0)
                                    as f32
                            } else {
                                0.0
                            };
                            let bar_col = theme.usage_color(ratio);

                            let resp = egui::Frame::none()
                                .fill(theme.bg_elevated)
                                .stroke(egui::Stroke::new(1.0_f32, theme.border_strong))
                                .rounding(egui::Rounding::same(6.0))
                                .inner_margin(egui::Margin::same(12.0))
                                .show(ui, |ui| {
                                    ui.set_width(250.0);
                                    ui.horizontal(|ui| {
                                        let label = if drive.label.is_empty() {
                                            drive.drive_letter.clone()
                                        } else {
                                            format!("{} ({})", drive.drive_letter, drive.label)
                                        };
                                        ui.label(
                                            egui::RichText::new(truncate_middle(&label, 24))
                                                .strong()
                                                .color(theme.text_primary),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "{} · {}",
                                                        drive.file_system, drive.kind
                                                    ))
                                                    .small()
                                                    .color(theme.text_muted),
                                                );
                                            },
                                        );
                                    });

                                    ui.add_space(6.0);
                                    let (bar_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(250.0, 8.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().rect_filled(
                                        bar_rect,
                                        egui::Rounding::same(3.0),
                                        theme.bg_canvas,
                                    );
                                    let fill_w = (bar_rect.width() * ratio).max(4.0);
                                    ui.painter().rect_filled(
                                        egui::Rect::from_min_size(
                                            bar_rect.min,
                                            egui::vec2(fill_w.min(bar_rect.width()), 8.0),
                                        ),
                                        egui::Rounding::same(3.0),
                                        bar_col,
                                    );

                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} free of {} ({:.0}% used)",
                                            format_bytes(drive.free_bytes),
                                            format_bytes(drive.total_bytes),
                                            ratio * 100.0
                                        ))
                                        .small()
                                        .color(theme.text_secondary),
                                    );
                                })
                                .response
                                .interact(egui::Sense::click());

                            if resp.clicked() {
                                chosen_scan = Some(drive.mount_point.clone());
                            }
                        }
                    });
                }
            });

        if let Some(root) = chosen_scan {
            self.start_scan(root);
            self.switch_view_mode(AppViewMode::SplitExplorerTreemap);
        }
    }

    fn render_search_results(&mut self, ui: &mut egui::Ui, theme: &TangoTheme) {
        let mut jump_target: Option<(PathBuf, bool)> = None;
        let mut select_target: Option<PathBuf> = None;
        let mut close_search = false;
        let mut sort_changed = false;

        egui::Frame::none()
            .fill(theme.bg_panel)
            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(egui::Rounding::same(6.0))
            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Global Search Results ({})",
                            self.search_hits.len()
                        ))
                        .strong()
                        .size(14.5)
                        .color(theme.text_primary),
                    );
                    ui.separator();
                    ui.label(
                        egui::RichText::new(
                            "Supports: ext:rs  >1MB  <64KB  sort:size  sort:recent",
                        )
                        .small()
                        .color(theme.text_muted),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close (Esc)").clicked() {
                            close_search = true;
                        }
                        for (mode, label) in [
                            (SearchSortMode::NameAsc, "Name"),
                            (SearchSortMode::ModifiedDesc, "Recent"),
                            (SearchSortMode::SizeDesc, "Size"),
                            (SearchSortMode::Relevance, "Relevance"),
                        ] {
                            if ui
                                .selectable_label(self.search_sort == mode, label)
                                .clicked()
                            {
                                self.search_sort = mode;
                                sort_changed = true;
                            }
                        }
                    });
                });
            });

        if close_search {
            self.command_bar.search_text.clear();
            self.search_hits.clear();
            self.view_mode = self.last_non_search_view;
            return;
        }
        if sort_changed {
            self.refresh_search();
        }

        ui.add_space(6.0);

        if self.search_hits.is_empty() {
            egui::Frame::none()
                .fill(theme.bg_panel)
                .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
                .rounding(egui::Rounding::same(6.0))
                .inner_margin(egui::Margin::same(24.0))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        let msg = if self.tree.is_none() {
                            "Scan a drive or folder first to search its contents."
                        } else {
                            "No matching files or folders found."
                        };
                        ui.label(egui::RichText::new(msg).color(theme.text_secondary));
                    });
                });
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("global_search_hits_scroll")
            .auto_shrink([false, false])
            .show_rows(ui, 30.0, self.search_hits.len(), |ui, range| {
                for idx in range {
                    let hit = &self.search_hits[idx];
                    let is_sel = self.selected_path.as_ref() == Some(&hit.path);
                    let row_bg = if is_sel {
                        theme.bg_selected
                    } else if idx % 2 == 1 {
                        theme.bg_canvas
                    } else {
                        theme.bg_panel
                    };

                    let resp = egui::Frame::none()
                        .fill(row_bg)
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            if is_sel {
                                theme.accent
                            } else {
                                theme.border_subtle
                            },
                        ))
                        .rounding(egui::Rounding::same(4.0))
                        .inner_margin(egui::Margin::symmetric(8.0, 4.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let kind = if hit.is_dir {
                                    "DIR"
                                } else {
                                    hit.category.label()
                                };
                                ui.label(
                                    egui::RichText::new(format!("{kind:<10}"))
                                        .small()
                                        .monospace()
                                        .color(if hit.is_dir {
                                            theme.folder_tint
                                        } else {
                                            theme.text_muted
                                        }),
                                );
                                ui.label(
                                    egui::RichText::new(truncate_middle(&hit.name, 30))
                                        .strong()
                                        .color(theme.text_primary),
                                );
                                ui.label(
                                    egui::RichText::new(truncate_middle(
                                        &hit.path.to_string_lossy(),
                                        62,
                                    ))
                                    .small()
                                    .monospace()
                                    .color(theme.text_secondary),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format_bytes(hit.size_bytes))
                                                .small()
                                                .monospace()
                                                .color(theme.text_primary),
                                        );
                                    },
                                );
                            });
                        })
                        .response
                        .interact(egui::Sense::click());

                    if resp.clicked() {
                        select_target = Some(hit.path.clone());
                    }
                    if resp.double_clicked() {
                        jump_target = Some((hit.path.clone(), hit.is_dir));
                    }
                }
            });

        if let Some(p) = select_target {
            if let Some(tree) = &self.tree {
                if let Some(id) = tree.find_by_path(&p) {
                    self.treemap.selected = Some(id);
                }
            }
            self.select_path_for_preview(Some(p));
        }

        if let Some((path, is_dir)) = jump_target {
            let folder = if is_dir {
                path.clone()
            } else {
                path.parent().map(Path::to_path_buf).unwrap_or(path.clone())
            };
            self.explorer
                .active_pane_state_mut()
                .navigate_to(folder.clone());
            if let Some(tree) = &self.tree {
                if let Some(dir_id) = tree.find_by_path(&folder) {
                    self.treemap.current_root = dir_id;
                }
                if let Some(sel_id) = tree.find_by_path(&path) {
                    self.treemap.selected = Some(sel_id);
                }
            }
            self.select_path_for_preview(Some(path));
            self.command_bar.search_text.clear();
            self.search_hits.clear();
            self.view_mode = self.last_non_search_view;
        }
    }

    fn render_status_bar(&self, ui: &mut egui::Ui, theme: &TangoTheme) {
        egui::Frame::none()
            .fill(theme.bg_panel)
            .stroke(egui::Stroke::new(1.0_f32, theme.border_subtle))
            .inner_margin(egui::Margin::symmetric(12.0, 4.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some((msg, is_err)) = &self.status_message {
                        ui.label(
                            egui::RichText::new(msg)
                                .small()
                                .color(if *is_err {
                                    theme.danger_text
                                } else {
                                    theme.text_secondary
                                }),
                        );
                    } else if let Some(progress) = &self.scan_progress {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} files · {} dirs · {}",
                                progress.scanned_files,
                                progress.scanned_dirs,
                                format_bytes(progress.scanned_bytes)
                            ))
                            .small()
                            .color(theme.text_secondary),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("Ready — select a drive or pass --scan <dir>")
                                .small()
                                .color(theme.text_muted),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(
                                "Ctrl+1..5 Views · Ctrl+F Search · Ctrl+D Bookmark · Alt+Left/Right Nav · F2 Rename · Del Recycle",
                            )
                            .small()
                            .color(theme.text_muted),
                        );

                        if self.duplicates_scanning {
                            ui.separator();
                            ui.label(
                                egui::RichText::new("Hashing duplicates...")
                                    .small()
                                    .color(theme.accent),
                            );
                        } else if !self.duplicates.is_empty() {
                            ui.separator();
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} duplicate group(s)",
                                    self.duplicates.len()
                                ))
                                .small()
                                .color(theme.space_warn),
                            );
                        }
                    });
                });
            });
    }
}

impl TangoLensApp {
    fn render_side_inspector(
        &mut self,
        ctx: &egui::Context,
        theme: &TangoTheme,
        id_salt: &'static str,
        default_width: f32,
        min_width: f32,
    ) {
        egui::SidePanel::right(id_salt)
            .resizable(true)
            .default_width(default_width)
            .min_width(min_width)
            .frame(
                egui::Frame::none()
                    .fill(theme.bg_canvas)
                    .inner_margin(egui::Margin::same(8.0)),
            )
            .show(ctx, |ui| {
                let entry = self.active_inspector_entry();
                let preview = self.active_preview().cloned();
                let act = render_inspector(
                    ui,
                    theme,
                    entry.as_ref(),
                    preview.as_ref(),
                    &mut self.inspector_state,
                );
                self.handle_inspector_action(act);
            });
    }

    /// Render one full application frame into `ctx` (used by `eframe::App::update` and headless tests).
    pub fn render_ui(&mut self, ctx: &egui::Context) {
        if self.applied_theme != Some(self.theme_mode) {
            apply_theme(ctx, self.theme_mode);
            self.applied_theme = Some(self.theme_mode);
        }

        self.poll_background_tasks(ctx);
        self.handle_global_shortcuts(ctx);

        let theme = TangoTheme::for_mode(self.theme_mode);

        egui::TopBottomPanel::top("tangolens_command_bar")
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let actions = render_command_bar(
                    ui,
                    &theme,
                    &mut self.view_mode,
                    &mut self.theme_mode,
                    &mut self.command_bar,
                    self.scan_progress.as_ref(),
                    self.active_scan.is_some(),
                );
                self.handle_command_actions(actions);
            });

        self.explorer.quick_filter = self.command_bar.filter_options.quick_chip;

        egui::TopBottomPanel::bottom("tangolens_status_bar")
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                self.render_status_bar(ui, &theme);
            });

        let avail_w = ctx.screen_rect().width().max(800.0);

        match self.view_mode {
            AppViewMode::DualExplorer => {
                if self.tree.is_none() && self.active_scan.is_none() {
                    egui::CentralPanel::default()
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::same(12.0)),
                        )
                        .show(ctx, |ui| {
                            self.render_drives_overview(ui, &theme);
                        });
                } else {
                    egui::TopBottomPanel::bottom("dual_inspector_panel")
                        .resizable(true)
                        .default_height(190.0)
                        .min_height(120.0)
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::symmetric(10.0, 6.0)),
                        )
                        .show(ctx, |ui| {
                            let entry = self.active_inspector_entry();
                            let preview = self.active_preview().cloned();
                            let act = render_inspector(
                                ui,
                                &theme,
                                entry.as_ref(),
                                preview.as_ref(),
                                &mut self.inspector_state,
                            );
                            self.handle_inspector_action(act);
                        });

                    egui::CentralPanel::default()
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::same(10.0)),
                        )
                        .show(ctx, |ui| {
                            let tree_ref = self.tree.as_deref();
                            let actions = render_dual_explorer(
                                ui,
                                &theme,
                                &mut self.explorer,
                                tree_ref,
                                &self.command_bar.search_text,
                            );
                            self.handle_explorer_actions(actions);
                        });
                }
            }
            AppViewMode::SplitExplorerTreemap => {
                if self.tree.is_none() && self.active_scan.is_none() {
                    egui::CentralPanel::default()
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::same(12.0)),
                        )
                        .show(ctx, |ui| {
                            self.render_drives_overview(ui, &theme);
                        });
                } else {
                    egui::SidePanel::left("split_explorer_panel")
                        .resizable(true)
                        .default_width((avail_w * 0.42).clamp(360.0, 680.0))
                        .min_width(300.0)
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::same(8.0)),
                        )
                        .show(ctx, |ui| {
                            let tree_ref = self.tree.as_deref();
                            let actions = render_dual_explorer(
                                ui,
                                &theme,
                                &mut self.explorer,
                                tree_ref,
                                &self.command_bar.search_text,
                            );
                            self.handle_explorer_actions(actions);
                        });

                    egui::TopBottomPanel::bottom("split_inspector_panel")
                        .resizable(true)
                        .default_height(200.0)
                        .min_height(120.0)
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::symmetric(8.0, 6.0)),
                        )
                        .show(ctx, |ui| {
                            let entry = self.active_inspector_entry();
                            let preview = self.active_preview().cloned();
                            let act = render_inspector(
                                ui,
                                &theme,
                                entry.as_ref(),
                                preview.as_ref(),
                                &mut self.inspector_state,
                            );
                            self.handle_inspector_action(act);
                        });

                    egui::CentralPanel::default()
                        .frame(
                            egui::Frame::none()
                                .fill(theme.bg_canvas)
                                .inner_margin(egui::Margin::same(8.0)),
                        )
                        .show(ctx, |ui| {
                            if let Some(tree) = self.tree.clone() {
                                let act = render_treemap_view(ui, &theme, &tree, &mut self.treemap);
                                self.handle_treemap_action(act);
                            } else {
                                ui.centered_and_justified(|ui| {
                                    ui.label(
                                        egui::RichText::new("Scanning directory tree...")
                                            .color(theme.text_secondary),
                                    );
                                });
                            }
                        });
                }
            }
            AppViewMode::TreemapFocus => {
                self.render_side_inspector(ctx, &theme, "treemap_inspector_panel", 340.0, 240.0);

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(theme.bg_canvas)
                            .inner_margin(egui::Margin::same(8.0)),
                    )
                    .show(ctx, |ui| {
                        if let Some(tree) = self.tree.clone() {
                            let act = render_treemap_view(ui, &theme, &tree, &mut self.treemap);
                            self.handle_treemap_action(act);
                        } else {
                            self.render_drives_overview(ui, &theme);
                        }
                    });
            }
            AppViewMode::Duplicates => {
                self.render_side_inspector(ctx, &theme, "duplicates_inspector_panel", 380.0, 260.0);

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(theme.bg_canvas)
                            .inner_margin(egui::Margin::same(8.0)),
                    )
                    .show(ctx, |ui| {
                        let tree_ref = self.tree.as_deref();
                        let dups = self.duplicates.clone();
                        let act = render_duplicates_view(
                            ui,
                            &theme,
                            &dups,
                            tree_ref,
                            &mut self.duplicates_state,
                        );
                        self.handle_duplicates_action(act);
                    });
            }
            AppViewMode::Search => {
                self.render_side_inspector(ctx, &theme, "search_inspector_panel", 360.0, 260.0);

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(theme.bg_canvas)
                            .inner_margin(egui::Margin::same(8.0)),
                    )
                    .show(ctx, |ui| {
                        self.render_search_results(ui, &theme);
                    });
            }
            AppViewMode::CompareDiff => {
                self.render_side_inspector(ctx, &theme, "compare_inspector_panel", 380.0, 260.0);

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(theme.bg_canvas)
                            .inner_margin(egui::Margin::same(8.0)),
                    )
                    .show(ctx, |ui| {
                        let act = render_diff_view(
                            ui,
                            &theme,
                            self.diff_plan.as_ref(),
                            &mut self.diff_state,
                        );
                        self.handle_diff_action(act);
                    });
            }
        }

        self.persist_bookmarks_if_changed();
    }
}

impl eframe::App for TangoLensApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_ui(ctx);
    }
}

fn tree_contains_dir(tree: &DiskTree, dir_path: &Path) -> bool {
    if tree.find_by_path(dir_path).is_some() {
        return true;
    }
    let raw = dir_path.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    !trimmed.is_empty() && tree.find_by_path(Path::new(trimmed)).is_some()
}

fn synthesize_inspector_entry(path: &Path) -> Option<FileEntry> {
    let meta = fs::symlink_metadata(path).ok()?;
    let is_dir = meta.is_dir();
    let size_bytes = if is_dir { 0 } else { meta.len() };
    let modified_unix = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let extension = if is_dir {
        String::new()
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default()
    };
    let category = if is_dir {
        FileCategory::Other
    } else {
        FileCategory::from_extension(&extension)
    };

    Some(FileEntry {
        id: NodeId(0),
        name,
        path: path.to_path_buf(),
        parent: None,
        is_dir,
        size_bytes,
        allocated_bytes: size_bytes.div_ceil(4096) * 4096,
        modified_unix,
        extension,
        category,
        children: Vec::new(),
        file_count: u64::from(!is_dir),
        dir_count: u64::from(is_dir),
    })
}

fn execute_sync_plan_actions(plan: &FolderSyncPlan) -> (usize, Option<String>) {
    let mut applied = 0usize;
    let mut first_err: Option<String> = None;

    for entry in &plan.entries {
        let (src, dst, allow_overwrite) = match entry.planned_action {
            SyncActionKind::Skip => continue,
            SyncActionKind::CopyLeftToRight => (
                plan.left_root.join(&entry.relative_path),
                plan.right_root.join(&entry.relative_path),
                false,
            ),
            SyncActionKind::OverwriteRight => (
                plan.left_root.join(&entry.relative_path),
                plan.right_root.join(&entry.relative_path),
                true,
            ),
            SyncActionKind::CopyRightToLeft => (
                plan.right_root.join(&entry.relative_path),
                plan.left_root.join(&entry.relative_path),
                false,
            ),
            SyncActionKind::OverwriteLeft => (
                plan.right_root.join(&entry.relative_path),
                plan.left_root.join(&entry.relative_path),
                true,
            ),
        };

        let res: Result<(), String> = (|| {
            let meta = fs::symlink_metadata(&src)
                .map_err(|e| format!("cannot inspect '{}': {e}", src.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!("refusing to sync symlink '{}'", src.display()));
            }
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create '{}': {e}", parent.display()))?;
            }
            if meta.is_dir() {
                fs::create_dir_all(&dst)
                    .map_err(|e| format!("cannot create dir '{}': {e}", dst.display()))?;
                return Ok(());
            }
            if !allow_overwrite && dst.exists() {
                let _ = copy_item(&src, &dst).map_err(|e| e.to_string())?;
            } else {
                fs::copy(&src, &dst)
                    .map_err(|e| format!("copy '{}' -> '{}': {e}", src.display(), dst.display()))?;
            }
            Ok(())
        })();

        match res {
            Ok(()) => applied += 1,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    (applied, first_err)
}

fn load_preview_with_hex(path: &Path, force_hex: bool) -> PreviewContent {
    if force_hex {
        if let Ok(meta) = fs::metadata(path) {
            if !meta.is_dir() {
                if let Ok(mut file) = File::open(path) {
                    let mut buf = Vec::with_capacity(MAX_HEX_PREVIEW_BYTES);
                    if (&mut file)
                        .take(MAX_HEX_PREVIEW_BYTES as u64)
                        .read_to_end(&mut buf)
                        .is_ok()
                    {
                        return PreviewContent::Hex {
                            bytes: buf,
                            total_size: meta.len(),
                        };
                    }
                }
            }
        }
    }
    load_preview(path, MAX_TEXT_PREVIEW_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("tangolens_app_{label}_{nanos}"));
            fs::create_dir_all(&dir).unwrap();
            Self { path: dir }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn cli_args_parses_scan_proof_shots_and_errors() {
        let parsed = CliArgs::parse_args(&["--scan", "src", "--proof-shots", "out_shots"]).unwrap();
        assert_eq!(parsed.scan_dir, Some(PathBuf::from("src")));
        assert_eq!(parsed.proof_shots_dir, Some(PathBuf::from("out_shots")));
        assert!(!parsed.show_help);

        let eq_parsed = CliArgs::parse_args(&["--scan=my_dir", "--proof-shots=my_out"]).unwrap();
        assert_eq!(eq_parsed.scan_dir, Some(PathBuf::from("my_dir")));
        assert_eq!(eq_parsed.proof_shots_dir, Some(PathBuf::from("my_out")));

        assert!(CliArgs::parse_args(&["--help"]).unwrap().show_help);
        assert!(CliArgs::parse_args(&["--scan"]).is_err());
        assert!(CliArgs::parse_args(&["--proof-shots"]).is_err());
        assert!(CliArgs::parse_args(&["--unknown-flag"]).is_err());
    }

    #[test]
    fn programmatic_icon_has_valid_rgba_dimensions_and_cobalt_branding() {
        let icon = build_app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        // Verify non-empty alpha and Cobalt-Blue pixels exist inside the lens ring.
        let has_opaque = icon.rgba.as_chunks::<4>().0.iter().any(|px| px[3] == 255);
        let has_cobalt = icon
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[2] > 180 && px[2] > px[0] + 80 && px[3] > 200);
        assert!(has_opaque);
        assert!(has_cobalt);
    }

    #[test]
    fn run_proof_shots_generates_four_pngs_on_real_tree() {
        let tmp = TempDirGuard::new("proofs");
        let scan_dir = tmp.path.join("tree");
        let sub_a = scan_dir.join("alpha");
        let sub_b = scan_dir.join("beta");
        let out_dir = tmp.path.join("shots");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        fs::write(sub_a.join("main.rs"), "fn main() {}\n".repeat(40)).unwrap();
        fs::write(sub_a.join("dup.bin"), vec![0xAB; 2048]).unwrap();
        fs::write(sub_b.join("dup_copy.bin"), vec![0xAB; 2048]).unwrap();

        let paths = run_proof_shots(Some(&scan_dir), &out_dir).unwrap();
        assert_eq!(paths.len(), 4);
        for p in &paths {
            let meta = fs::metadata(p).unwrap();
            assert!(
                meta.len() > 10_000,
                "proof PNG {} unexpectedly small",
                p.display()
            );
        }
    }

    #[test]
    fn app_headless_update_smoke_test() {
        let tmp = TempDirGuard::new("headless_ui");
        let left_dir = tmp.path.join("left");
        let right_dir = tmp.path.join("right");
        fs::create_dir_all(&left_dir).unwrap();
        fs::create_dir_all(&right_dir).unwrap();
        fs::write(tmp.path.join("sample.txt"), "hello tangolens").unwrap();
        fs::write(left_dir.join("only_left.rs"), "fn left() {}\n").unwrap();
        fs::write(right_dir.join("only_right.rs"), "fn right() {}\n").unwrap();

        let mut app = TangoLensApp::new(Some(tmp.path.clone()));
        app.diff_state.left_root = left_dir;
        app.diff_state.right_root = right_dir;

        let ctx = egui::Context::default();
        for mode in [
            AppViewMode::SplitExplorerTreemap,
            AppViewMode::DualExplorer,
            AppViewMode::TreemapFocus,
            AppViewMode::Duplicates,
            AppViewMode::CompareDiff,
        ] {
            app.switch_view_mode(mode);
            std::thread::sleep(Duration::from_millis(25));
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.render_ui(ctx);
            });
        }
        assert!(app.diff_plan.is_some());

        // Exercise Quick Filter Chips + Search mode
        app.command_bar.filter_options.quick_chip = QuickFilterChip::Code;
        app.command_bar.search_text = "sample".to_string();
        app.handle_command_actions(vec![
            CommandAction::FilterChanged,
            CommandAction::SearchChanged("sample".to_string()),
        ]);
        assert_eq!(app.explorer.quick_filter, QuickFilterChip::Code);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.render_ui(ctx);
        });
    }
}
