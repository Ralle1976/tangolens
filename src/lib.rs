//! TangoLens core library exposing the shared contract and functional modules.

pub mod app;
pub mod diff;
pub mod duplicates;
pub mod ops;
pub mod preview;
pub mod proof_render;
pub mod scanner;
pub mod search;
pub mod treemap;
pub mod triage;
pub mod types;
pub mod ui;
pub mod watcher;

pub use diff::{
    compare_directories, compare_directories_top_level, BookmarksStore, DiffClassification,
    DiffItem, DirectoryDiffSummary,
};
pub use types::{
    AppViewMode, ArchiveEntry, BookmarkEntry, BookmarkKind, CompareSummary, DiffEntry,
    DiffSideMeta, DiffStatus, FilterOptions, FolderSyncPlan, NavigationHistory, PreviewContent,
    QuickFilterChip, SearchPatternMode, ShellAction, SyncActionKind,
};
