use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Arena index referencing a node inside [`DiskTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeId(pub usize);

/// Broad file classification used for color-coding, filtering, and analytics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileCategory {
    Code,
    Script,
    ConfigData,
    Model3D,
    Media,
    Archive,
    Document,
    Executable,
    System,
    Other,
}

impl FileCategory {
    /// Fixed count of all category variants for array-backed histograms.
    pub const COUNT: usize = 10;

    /// Ordered list of all file categories used by legends and aggregate counters.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Code,
        Self::Script,
        Self::ConfigData,
        Self::Model3D,
        Self::Media,
        Self::Archive,
        Self::Document,
        Self::Executable,
        Self::System,
        Self::Other,
    ];

    /// Dense array slot `0..Self::COUNT` corresponding to this category.
    pub const fn index(self) -> usize {
        match self {
            Self::Code => 0,
            Self::Script => 1,
            Self::ConfigData => 2,
            Self::Model3D => 3,
            Self::Media => 4,
            Self::Archive => 5,
            Self::Document => 6,
            Self::Executable => 7,
            Self::System => 8,
            Self::Other => 9,
        }
    }

    /// Reconstruct category from dense slot index `0..Self::COUNT`.
    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Code,
            1 => Self::Script,
            2 => Self::ConfigData,
            3 => Self::Model3D,
            4 => Self::Media,
            5 => Self::Archive,
            6 => Self::Document,
            7 => Self::Executable,
            8 => Self::System,
            _ => Self::Other,
        }
    }

    /// Classify a file from its lowercased extension (without leading dot).
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "cc" | "cxx" | "h"
            | "hpp" | "hxx" | "cs" | "go" | "java" | "kt" | "rb" | "php" | "au3" | "swift"
            | "dart" | "zig" | "asm" | "s" | "html" | "css" | "scss" => Self::Code,
            "ps1" | "psm1" | "psd1" | "bat" | "cmd" | "sh" | "bash" | "zsh" | "fish" | "vbs"
            | "vbe" | "ahk" | "lua" => Self::Script,
            "json" | "jsonc" | "toml" | "yaml" | "yml" | "xml" | "ini" | "cfg" | "conf" | "sql"
            | "sqlite" | "db" | "csv" | "tsv" | "env" => Self::ConfigData,
            "glb" | "gltf" | "obj" | "fbx" | "stl" | "step" | "stp" | "blend" | "3mf" | "ply"
            | "dae" | "usd" | "usda" | "usdz" => Self::Model3D,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "tiff" | "tif"
            | "heic" | "avif" | "mp3" | "wav" | "flac" | "ogg" | "aac" | "m4a" | "mp4" | "mkv"
            | "avi" | "mov" | "webm" | "wmv" => Self::Media,
            "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso" | "cab" | "vdi"
            | "vhdx" | "vhd" | "qcow2" | "vmdk" | "img" => Self::Archive,
            "txt" | "md" | "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "rtf"
            | "odt" | "epub" => Self::Document,
            "exe" | "msi" | "dll" | "so" | "dylib" | "appx" | "msix" | "com" => Self::Executable,
            "sys" | "reg" | "log" | "tmp" | "bak" | "dmp" | "pdb" | "lock" | "gguf"
            | "safetensors" | "onnx" | "bin" => Self::System,
            _ => Self::Other,
        }
    }

    /// Human-readable short label for UI badges and legends.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Code => "Code",
            Self::Script => "Scripts",
            Self::ConfigData => "Config/Data",
            Self::Model3D => "3D Models",
            Self::Media => "Media",
            Self::Archive => "Archives",
            Self::Document => "Documents",
            Self::Executable => "Programs",
            Self::System => "System",
            Self::Other => "Other",
        }
    }
}

/// Single file or directory entry stored inside the [`DiskTree`] arena.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub id: NodeId,
    pub name: String,
    pub path: PathBuf,
    pub parent: Option<NodeId>,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub modified_unix: i64,
    pub extension: String,
    pub category: FileCategory,
    pub children: Vec<NodeId>,
    pub file_count: u64,
    pub dir_count: u64,
}

/// Arena-backed filesystem tree with fast path and child lookups.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskTree {
    pub nodes: Vec<FileEntry>,
    pub root: NodeId,
    pub path_to_id: HashMap<PathBuf, NodeId>,
    pub name_index: HashMap<String, Vec<NodeId>>,
    /// `true` when every directory already stores bottom-up rolled-up `size_bytes` and dominant `category`.
    #[serde(default)]
    pub precomputed_rollups: bool,
}

impl DiskTree {
    /// Create a new [`DiskTree`] initialized with a root directory entry.
    pub fn new(root_path: PathBuf) -> Self {
        let root_name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| root_path.to_string_lossy().into_owned());

        let root_id = NodeId(0);
        let root_entry = FileEntry {
            id: root_id,
            name: root_name.clone(),
            path: root_path.clone(),
            parent: None,
            is_dir: true,
            size_bytes: 0,
            allocated_bytes: 0,
            modified_unix: 0,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 0,
            dir_count: 0,
        };

        let mut path_to_id = HashMap::new();
        path_to_id.insert(root_path, root_id);

        let mut name_index = HashMap::new();
        name_index.insert(root_name.to_ascii_lowercase(), vec![root_id]);

        Self {
            nodes: vec![root_entry],
            root: root_id,
            path_to_id,
            name_index,
            precomputed_rollups: false,
        }
    }

    /// Look up a node by [`NodeId`].
    pub fn get(&self, id: NodeId) -> Option<&FileEntry> {
        self.nodes.get(id.0)
    }

    /// Mutable lookup by [`NodeId`].
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut FileEntry> {
        self.nodes.get_mut(id.0)
    }

    /// Resolve a filesystem path to its [`NodeId`].
    pub fn find_by_path(&self, path: &Path) -> Option<NodeId> {
        self.path_to_id.get(path).copied()
    }

    /// Insert a node into the arena, updating parent links and lookup tables.
    pub fn insert_node(&mut self, mut entry: FileEntry) -> NodeId {
        let id = NodeId(self.nodes.len());
        entry.id = id;

        if let Some(parent_id) = entry.parent {
            if let Some(parent) = self.nodes.get_mut(parent_id.0) {
                parent.children.push(id);
            }
        }

        self.path_to_id.insert(entry.path.clone(), id);
        self.name_index
            .entry(entry.name.to_ascii_lowercase())
            .or_default()
            .push(id);
        self.nodes.push(entry);
        id
    }

    /// Total number of nodes stored in the arena.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Returns true if the tree holds no nodes.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// Live progress snapshot emitted during background directory scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ScanProgress {
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub scanned_bytes: u64,
    pub current_path: Option<PathBuf>,
    pub elapsed_ms: u64,
    pub is_complete: bool,
    pub errors: u64,
}

/// Layout rectangle produced by the squarified treemap engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreemapRect {
    pub node_id: NodeId,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub label: String,
    pub size_bytes: u64,
    pub depth: u16,
    pub category: FileCategory,
    pub share_pct: f32,
}

/// One-click quick filter chip applied in explorer and search views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum QuickFilterChip {
    #[default]
    All,
    LargeOver50Mb,
    Code,
    Media,
    Archives,
    Executables,
    Docs,
}

impl QuickFilterChip {
    /// Minimum threshold in bytes for [`QuickFilterChip::LargeOver50Mb`] (50 MiB).
    pub const LARGE_THRESHOLD_BYTES: u64 = 50 * 1024 * 1024;

    /// Canonical chip order for toolbar rendering.
    pub const ALL: [Self; 7] = [
        Self::All,
        Self::LargeOver50Mb,
        Self::Code,
        Self::Media,
        Self::Archives,
        Self::Executables,
        Self::Docs,
    ];

    /// Short human-readable chip label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::LargeOver50Mb => "Large >50MB",
            Self::Code => "Code",
            Self::Media => "Media",
            Self::Archives => "Archives",
            Self::Executables => "Executables",
            Self::Docs => "Docs",
        }
    }

    /// Optional [`FileCategory`] enforced by this chip.
    pub const fn category(self) -> Option<FileCategory> {
        match self {
            Self::Code => Some(FileCategory::Code),
            Self::Media => Some(FileCategory::Media),
            Self::Archives => Some(FileCategory::Archive),
            Self::Executables => Some(FileCategory::Executable),
            Self::Docs => Some(FileCategory::Document),
            Self::All | Self::LargeOver50Mb => None,
        }
    }

    /// Optional minimum file size enforced by this chip.
    pub const fn min_size_bytes(self) -> Option<u64> {
        match self {
            Self::LargeOver50Mb => Some(Self::LARGE_THRESHOLD_BYTES),
            _ => None,
        }
    }
}

/// Search pattern interpretation mode (`/` or `re:` prefix, or explicit toggle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SearchPatternMode {
    #[default]
    FuzzyAndToken,
    Regex,
}

/// Additive filter and regex toggle options for v0.2 explorer/search toolbars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FilterOptions {
    pub quick_chip: QuickFilterChip,
    pub use_regex: bool,
}

impl FilterOptions {
    /// Extract a regex pattern if the query explicitly uses `re:` or `/...` syntax.
    pub fn extract_regex_pattern(raw: &str) -> Option<&str> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed
            .strip_prefix("re:")
            .or_else(|| trimmed.strip_prefix("RE:"))
        {
            let pat = rest.trim();
            return (!pat.is_empty()).then_some(pat);
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            let pat = rest.strip_suffix('/').unwrap_or(rest).trim();
            return (!pat.is_empty()).then_some(pat);
        }
        None
    }
}

/// Filter parameters for instant in-memory and filesystem search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub text: String,
    pub root_scope: Option<NodeId>,
    pub category_filter: Option<FileCategory>,
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
    pub include_dirs: bool,
    pub include_files: bool,
    pub limit: usize,
    #[serde(default)]
    pub quick_filter: QuickFilterChip,
    #[serde(default)]
    pub use_regex: bool,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            root_scope: None,
            category_filter: None,
            min_size_bytes: None,
            max_size_bytes: None,
            include_dirs: true,
            include_files: true,
            limit: 250,
            quick_filter: QuickFilterChip::All,
            use_regex: false,
        }
    }
}

/// Single ranked match returned by the search engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub node_id: NodeId,
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub category: FileCategory,
    pub score: u32,
}

/// Cluster of identical files grouped by byte size and BLAKE3 content hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub size_bytes: u64,
    pub hash_hex: String,
    pub paths: Vec<PathBuf>,
    pub wasted_bytes: u64,
}

/// Single entry listed inside a bounded archive preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub path: String,
    pub is_dir: bool,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
}

/// Preview payload rendered inside the inspector pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewContent {
    Text {
        content: String,
        truncated: bool,
        line_count: usize,
    },
    Hex {
        bytes: Vec<u8>,
        total_size: u64,
    },
    ImageMeta {
        width: u32,
        height: u32,
        format: String,
        size_bytes: u64,
    },
    DirectorySummary {
        total_bytes: u64,
        allocated_bytes: u64,
        file_count: u64,
        dir_count: u64,
        top_children: Vec<(String, u64, bool)>,
    },
    ArchiveSummary {
        entries: Vec<ArchiveEntry>,
        total_entries: usize,
        total_uncompressed: u64,
        format: String,
    },
    BinaryWarning {
        extension: String,
        size_bytes: u64,
    },
    Error(String),
}

/// Navigation state for a single explorer tab inside a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTab {
    pub id: u64,
    pub title: String,
    pub current_path: PathBuf,
    pub selected_paths: Vec<PathBuf>,
    pub history: Vec<PathBuf>,
    pub history_index: usize,
}

impl PaneTab {
    /// Create a new tab rooted at `path`.
    pub fn new(id: u64, path: PathBuf) -> Self {
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());

        Self {
            id,
            title,
            current_path: path.clone(),
            selected_paths: Vec::new(),
            history: vec![path],
            history_index: 0,
        }
    }
}

/// Top-level workspace layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AppViewMode {
    DualExplorer,
    TreemapFocus,
    #[default]
    SplitExplorerTreemap,
    Duplicates,
    Cleanup,
    Search,
    CompareDiff,
}

/// Comparison classification for a relative entry across left/right directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiffStatus {
    OnlyLeft,
    OnlyRight,
    NewerLeft,
    NewerRight,
    SizeMismatch,
    Identical,
}

impl DiffStatus {
    /// Short badge label used in the Dual-Pane Compare & Diff UI.
    pub const fn label(self) -> &'static str {
        match self {
            Self::OnlyLeft => "Only Left",
            Self::OnlyRight => "Only Right",
            Self::NewerLeft => "Newer Left",
            Self::NewerRight => "Newer Right",
            Self::SizeMismatch => "Size Mismatch",
            Self::Identical => "Identical",
        }
    }
}

/// Planned synchronization action for a single compared entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SyncActionKind {
    #[default]
    Skip,
    CopyLeftToRight,
    CopyRightToLeft,
    OverwriteRight,
    OverwriteLeft,
}

impl SyncActionKind {
    /// Human-readable short caption for sync plan tables.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Skip => "Skip",
            Self::CopyLeftToRight => "Copy L -> R",
            Self::CopyRightToLeft => "Copy R -> L",
            Self::OverwriteRight => "Update R",
            Self::OverwriteLeft => "Update L",
        }
    }
}

/// Side-specific metadata snapshot for a directory diff row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffSideMeta {
    pub full_path: PathBuf,
    pub size_bytes: u64,
    pub modified_unix: i64,
    pub is_dir: bool,
}

/// Single relative entry produced by comparing two directory trees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub relative_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub status: DiffStatus,
    pub left: Option<DiffSideMeta>,
    pub right: Option<DiffSideMeta>,
    pub planned_action: SyncActionKind,
}

/// Aggregate counts and byte volume for a directory diff run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompareSummary {
    pub only_left: usize,
    pub only_right: usize,
    pub newer_left: usize,
    pub newer_right: usize,
    pub size_mismatch: usize,
    pub identical: usize,
    pub total_transfer_bytes: u64,
}

/// Actionable synchronization plan produced from a dual-pane directory diff.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FolderSyncPlan {
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub entries: Vec<DiffEntry>,
    pub summary: CompareSummary,
    pub dry_run: bool,
}

/// Origin category for a pinned bookmark or quick-access folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum BookmarkKind {
    Drive,
    QuickAccess,
    #[default]
    Custom,
}

/// Pinned drive, quick-access, or user-defined folder bookmark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkEntry {
    pub id: u64,
    pub label: String,
    pub path: PathBuf,
    pub kind: BookmarkKind,
    pub pinned: bool,
}

/// Explicit Back/Forward navigation stack snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NavigationHistory {
    pub back_stack: Vec<PathBuf>,
    pub current: Option<PathBuf>,
    pub forward_stack: Vec<PathBuf>,
}

impl NavigationHistory {
    /// Initialize navigation history anchored at `initial_path`.
    pub fn new(initial_path: PathBuf) -> Self {
        Self {
            back_stack: Vec::new(),
            current: Some(initial_path),
            forward_stack: Vec::new(),
        }
    }

    /// Push a newly visited directory onto the back stack, clearing forward history.
    pub fn visit(&mut self, next: PathBuf) {
        if self.current.as_ref() == Some(&next) {
            return;
        }
        if let Some(prev) = self.current.replace(next) {
            self.back_stack.push(prev);
        }
        self.forward_stack.clear();
    }

    /// Returns `true` if stepping backward is possible.
    pub fn can_back(&self) -> bool {
        !self.back_stack.is_empty()
    }

    /// Returns `true` if stepping forward is possible.
    pub fn can_forward(&self) -> bool {
        !self.forward_stack.is_empty()
    }

    /// Step backward and return the new current path if available.
    pub fn go_back(&mut self) -> Option<PathBuf> {
        let prev = self.back_stack.pop()?;
        if let Some(cur) = self.current.replace(prev.clone()) {
            self.forward_stack.push(cur);
        }
        Some(prev)
    }

    /// Step forward and return the new current path if available.
    pub fn go_forward(&mut self) -> Option<PathBuf> {
        let next = self.forward_stack.pop()?;
        if let Some(cur) = self.current.replace(next.clone()) {
            self.back_stack.push(cur);
        }
        Some(next)
    }
}

/// Windows shell integration and sync commands emitted by explorer, inspector, and compare views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellAction {
    RevealInExplorer(PathBuf),
    OpenWithDefaultApp(PathBuf),
    CopyFullPath(PathBuf),
    FolderSyncPlan(FolderSyncPlan),
}

/// UI color palette mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_tree_insert_and_lookup() {
        let root_path = PathBuf::from("C:/workspace");
        let mut tree = DiskTree::new(root_path.clone());
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.find_by_path(&root_path), Some(tree.root));

        let child_path = root_path.join("main.rs");
        let child_id = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "main.rs".to_string(),
            path: child_path.clone(),
            parent: Some(tree.root),
            is_dir: false,
            size_bytes: 512,
            allocated_bytes: 4096,
            modified_unix: 1_700_000_000,
            extension: "rs".to_string(),
            category: FileCategory::from_extension("rs"),
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        assert_eq!(tree.len(), 2);
        assert_eq!(tree.find_by_path(&child_path), Some(child_id));
        assert_eq!(tree.get(tree.root).unwrap().children, vec![child_id]);
        assert_eq!(tree.get(child_id).unwrap().category, FileCategory::Code);
    }

    #[test]
    fn v02_additive_types_preserve_defaults_and_navigation() {
        let q = SearchQuery {
            text: "main".to_string(),
            ..Default::default()
        };
        assert_eq!(q.quick_filter, QuickFilterChip::All);
        assert!(!q.use_regex);
        assert_eq!(
            FilterOptions::extract_regex_pattern("re:^main.*\\.rs$"),
            Some("^main.*\\.rs$")
        );
        assert_eq!(
            FilterOptions::extract_regex_pattern("/foo|bar/"),
            Some("foo|bar")
        );

        let mut nav = NavigationHistory::new(PathBuf::from("C:\\"));
        nav.visit(PathBuf::from("C:\\Users"));
        nav.visit(PathBuf::from("C:\\Users\\tango"));
        assert!(nav.can_back());
        assert!(!nav.can_forward());
        assert_eq!(nav.go_back(), Some(PathBuf::from("C:\\Users")));
        assert!(nav.can_forward());
        assert_eq!(nav.go_forward(), Some(PathBuf::from("C:\\Users\\tango")));

        let summary = PreviewContent::ArchiveSummary {
            entries: vec![ArchiveEntry {
                path: "src/lib.rs".to_string(),
                is_dir: false,
                uncompressed_bytes: 512,
                compressed_bytes: 256,
            }],
            total_entries: 1,
            total_uncompressed: 512,
            format: "ZIP".to_string(),
        };
        assert!(matches!(summary, PreviewContent::ArchiveSummary { .. }));
        assert_eq!(DiffStatus::SizeMismatch.label(), "Size Mismatch");
        assert_eq!(AppViewMode::CompareDiff, AppViewMode::CompareDiff);
    }
}
