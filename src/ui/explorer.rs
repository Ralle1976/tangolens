//! Dual-pane / single-pane multi-tab file explorer with Back/Forward navigation history,
//! bookmark star toggle & quick-access chips, breadcrumbs, sortable columns,
//! inline folder proportion bars, keyboard navigation, and toolbar/context-menu file actions.

use crate::types::{
    BookmarkEntry, BookmarkKind, DiskTree, FileEntry, NavigationHistory, NodeId, PaneTab,
    QuickFilterChip,
};
use crate::ui::theme::TangoTheme;
use crate::ui::{format_bytes, format_unix_timestamp, truncate_middle};
use egui::{
    Align, Align2, Color32, FontId, Frame, Id, Key, Layout, Margin, Modifiers, Pos2, Rect,
    Rounding, ScrollArea, Sense, Stroke, Vec2,
};
use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

/// Identifies which side of the dual-pane explorer holds keyboard/action focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ActivePane {
    #[default]
    Left,
    Right,
}

impl ActivePane {
    /// Return the opposite pane for cross-pane Copy/Move targets and `Tab` switching.
    pub const fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

/// Sortable columns displayed in the explorer file table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortColumn {
    Name,
    #[default]
    Size,
    SharePct,
    Extension,
    Modified,
}

impl SortColumn {
    /// Column header caption.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Size => "Size",
            Self::SharePct => "%",
            Self::Extension => "Ext",
            Self::Modified => "Modified",
        }
    }

    /// Sensible initial sort direction when switching to this column.
    pub const fn default_direction(self) -> SortDirection {
        match self {
            Self::Name | Self::Extension => SortDirection::Ascending,
            Self::Size | Self::SharePct | Self::Modified => SortDirection::Descending,
        }
    }
}

/// Column sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SortDirection {
    Ascending,
    #[default]
    Descending,
}

impl SortDirection {
    /// Flip between ascending and descending.
    pub const fn toggle(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }

    /// Compact ASCII sort direction marker.
    pub const fn indicator(self) -> &'static str {
        match self {
            Self::Ascending => "^",
            Self::Descending => "v",
        }
    }
}

/// Single resolved directory row rendered in the explorer table.
#[derive(Debug, Clone, PartialEq)]
pub struct ExplorerRow {
    pub node_id: NodeId,
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub share_pct: f32,
    pub extension: String,
    pub modified_unix: i64,
    pub file_count: u64,
    pub dir_count: u64,
}

/// Active inline rename editor state for a single row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameState {
    pub target_path: PathBuf,
    pub draft_name: String,
    pub request_focus: bool,
}

/// State for one multi-tab explorer pane.
#[derive(Debug, Clone)]
pub struct ExplorerPaneState {
    pub tabs: Vec<PaneTab>,
    pub active_tab: usize,
    pub sort_column: SortColumn,
    pub sort_direction: SortDirection,
    pub focused_index: Option<usize>,
    pub selection_anchor: Option<usize>,
    pub rename_state: Option<RenameState>,
    pub scroll_to_focused: bool,
    pub next_tab_id: u64,
    pub nav_history: NavigationHistory,
}

impl ExplorerPaneState {
    /// Create a pane with a single initial tab rooted at `initial_path`.
    pub fn new(initial_path: PathBuf) -> Self {
        Self {
            tabs: vec![PaneTab::new(1, initial_path.clone())],
            active_tab: 0,
            sort_column: SortColumn::Size,
            sort_direction: SortDirection::Descending,
            focused_index: None,
            selection_anchor: None,
            rename_state: None,
            scroll_to_focused: false,
            next_tab_id: 2,
            nav_history: NavigationHistory::new(initial_path),
        }
    }

    /// Synchronize [`NavigationHistory`] with the active tab's history stack.
    pub fn sync_nav_history(&mut self) {
        if let Some(tab) = self.tabs.get(self.active_tab) {
            let idx = tab.history_index.min(tab.history.len().saturating_sub(1));
            self.nav_history = NavigationHistory {
                back_stack: tab.history.get(..idx).unwrap_or(&[]).to_vec(),
                current: Some(tab.current_path.clone()),
                forward_stack: tab
                    .history
                    .get(idx + 1..)
                    .unwrap_or(&[])
                    .iter()
                    .rev()
                    .cloned()
                    .collect(),
            };
        }
    }

    /// Return `true` if stepping backward in history is available.
    pub fn can_back(&self) -> bool {
        self.current_tab()
            .map(|t| t.history_index > 0)
            .unwrap_or(false)
    }

    /// Return `true` if stepping forward in history is available.
    pub fn can_forward(&self) -> bool {
        self.current_tab()
            .map(|t| t.history_index + 1 < t.history.len())
            .unwrap_or(false)
    }

    /// Peek at the previous path in history if available.
    pub fn back_target(&self) -> Option<&Path> {
        let tab = self.current_tab()?;
        if tab.history_index == 0 {
            return None;
        }
        tab.history.get(tab.history_index - 1).map(PathBuf::as_path)
    }

    /// Peek at the next forward path in history if available.
    pub fn forward_target(&self) -> Option<&Path> {
        let tab = self.current_tab()?;
        tab.history.get(tab.history_index + 1).map(PathBuf::as_path)
    }

    /// Borrow the active [`PaneTab`].
    pub fn current_tab(&self) -> Option<&PaneTab> {
        self.tabs.get(self.active_tab)
    }

    /// Mutably borrow the active [`PaneTab`].
    pub fn current_tab_mut(&mut self) -> Option<&mut PaneTab> {
        self.tabs.get_mut(self.active_tab)
    }

    /// Active tab's current directory path, falling back to an empty path if invariant broken.
    pub fn current_path(&self) -> PathBuf {
        self.current_tab()
            .map(|t| t.current_path.clone())
            .unwrap_or_default()
    }

    /// Navigate the active tab to `path`, updating history and clearing transient row state.
    pub fn navigate_to(&mut self, path: PathBuf) {
        if let Some(tab) = self.current_tab_mut() {
            if tab.current_path != path {
                let next_hist_idx = tab.history_index.saturating_add(1);
                if next_hist_idx < tab.history.len() {
                    tab.history.truncate(next_hist_idx);
                }
                tab.history.push(path.clone());
                tab.history_index = tab.history.len().saturating_sub(1);
                tab.current_path = path.clone();
                tab.title = tab_title_for_path(&path);
            }
            tab.selected_paths.clear();
        }
        self.sync_nav_history();
        self.focused_index = None;
        self.selection_anchor = None;
        self.rename_state = None;
    }

    /// Step backward in tab history if available.
    pub fn go_back(&mut self) -> Option<PathBuf> {
        let tab = self.current_tab_mut()?;
        if tab.history_index == 0 {
            return None;
        }
        tab.history_index -= 1;
        let path = tab.history.get(tab.history_index)?.clone();
        tab.current_path = path.clone();
        tab.title = tab_title_for_path(&path);
        tab.selected_paths.clear();
        self.sync_nav_history();
        self.focused_index = None;
        self.selection_anchor = None;
        self.rename_state = None;
        Some(path)
    }

    /// Step forward in tab history if available.
    pub fn go_forward(&mut self) -> Option<PathBuf> {
        let tab = self.current_tab_mut()?;
        if tab.history_index + 1 >= tab.history.len() {
            return None;
        }
        tab.history_index += 1;
        let path = tab.history.get(tab.history_index)?.clone();
        tab.current_path = path.clone();
        tab.title = tab_title_for_path(&path);
        tab.selected_paths.clear();
        self.sync_nav_history();
        self.focused_index = None;
        self.selection_anchor = None;
        self.rename_state = None;
        Some(path)
    }

    /// Navigate to the parent directory of the active tab if one exists.
    pub fn go_up(&mut self) -> Option<PathBuf> {
        let parent = self.current_tab()?.current_path.parent()?.to_path_buf();
        if parent == self.current_path() {
            return None;
        }
        self.navigate_to(parent.clone());
        Some(parent)
    }

    /// Open a new tab rooted at `path` and make it active.
    pub fn open_tab(&mut self, path: PathBuf) {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.saturating_add(1);
        self.tabs.push(PaneTab::new(id, path));
        self.active_tab = self.tabs.len().saturating_sub(1);
        self.sync_nav_history();
        self.focused_index = None;
        self.selection_anchor = None;
        self.rename_state = None;
    }

    /// Close the tab at `index` while always preserving at least one open tab.
    pub fn close_tab(&mut self, index: usize) {
        if self.tabs.len() <= 1 || index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        } else if index < self.active_tab {
            self.active_tab = self.active_tab.saturating_sub(1);
        }
        self.sync_nav_history();
        self.focused_index = None;
        self.selection_anchor = None;
        self.rename_state = None;
    }

    /// Activate the next tab cyclically.
    pub fn cycle_tab(&mut self) {
        if self.tabs.len() > 1 {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
            self.sync_nav_history();
            self.focused_index = None;
            self.selection_anchor = None;
            self.rename_state = None;
        }
    }

    /// Toggle or switch the active sort column.
    pub fn set_sort(&mut self, col: SortColumn) {
        if self.sort_column == col {
            self.sort_direction = self.sort_direction.toggle();
        } else {
            self.sort_column = col;
            self.sort_direction = col.default_direction();
        }
    }

    /// Start inline renaming for `target_path`.
    pub fn begin_rename(&mut self, target_path: &Path) {
        let initial_name = target_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !initial_name.is_empty() {
            self.rename_state = Some(RenameState {
                target_path: target_path.to_path_buf(),
                draft_name: initial_name,
                request_focus: true,
            });
        }
    }
}

/// Combined state for the dual-pane / single-pane multi-tab explorer.
#[derive(Debug, Clone)]
pub struct DualExplorerState {
    pub left: ExplorerPaneState,
    pub right: ExplorerPaneState,
    pub active_pane: ActivePane,
    pub dual_mode: bool,
    pub bookmarks: Vec<BookmarkEntry>,
    pub next_bookmark_id: u64,
    pub quick_filter: QuickFilterChip,
}

impl Default for DualExplorerState {
    fn default() -> Self {
        let root = if cfg!(windows) {
            PathBuf::from("C:\\")
        } else {
            PathBuf::from("/")
        };
        Self::new(root.clone(), root)
    }
}

impl DualExplorerState {
    /// Construct a dual-pane explorer rooted at `left_path` and `right_path`.
    pub fn new(left_path: PathBuf, right_path: PathBuf) -> Self {
        Self {
            left: ExplorerPaneState::new(left_path),
            right: ExplorerPaneState::new(right_path),
            active_pane: ActivePane::Left,
            dual_mode: true,
            bookmarks: Vec::new(),
            next_bookmark_id: 1,
            quick_filter: QuickFilterChip::All,
        }
    }

    /// Return `true` when `path` is currently bookmarked.
    pub fn is_bookmarked(&self, path: &Path) -> bool {
        self.bookmarks.iter().any(|b| b.path == path)
    }

    /// Toggle bookmark status for `path`. Returns `true` if added, `false` if removed.
    pub fn toggle_bookmark(&mut self, path: &Path) -> bool {
        toggle_bookmark_in_list(&mut self.bookmarks, &mut self.next_bookmark_id, path)
    }

    /// Add a bookmark entry if `path` is not already bookmarked.
    pub fn add_bookmark(&mut self, label: String, path: PathBuf, kind: BookmarkKind) -> bool {
        if self.bookmarks.iter().any(|b| b.path == path) {
            return false;
        }
        let id = self.next_bookmark_id;
        self.next_bookmark_id = self.next_bookmark_id.saturating_add(1);
        self.bookmarks.push(BookmarkEntry {
            id,
            label,
            path,
            kind,
            pinned: true,
        });
        true
    }

    /// Remove any bookmark matching `path`, returning `true` if one existed.
    pub fn remove_bookmark(&mut self, path: &Path) -> bool {
        let before = self.bookmarks.len();
        self.bookmarks.retain(|b| b.path != path);
        self.bookmarks.len() < before
    }

    /// Borrow a specific pane's state.
    pub fn pane(&self, pane: ActivePane) -> &ExplorerPaneState {
        match pane {
            ActivePane::Left => &self.left,
            ActivePane::Right => &self.right,
        }
    }

    /// Mutably borrow a specific pane's state.
    pub fn pane_mut(&mut self, pane: ActivePane) -> &mut ExplorerPaneState {
        match pane {
            ActivePane::Left => &mut self.left,
            ActivePane::Right => &mut self.right,
        }
    }

    /// Borrow the active pane's state.
    pub fn active_pane_state(&self) -> &ExplorerPaneState {
        self.pane(self.active_pane)
    }

    /// Mutably borrow the active pane's state.
    pub fn active_pane_state_mut(&mut self) -> &mut ExplorerPaneState {
        self.pane_mut(self.active_pane)
    }

    /// Resolve destination directory for Copy/Move operations initiated in `source_pane`.
    pub fn target_dir_for(&self, source_pane: ActivePane) -> PathBuf {
        if self.dual_mode {
            self.pane(source_pane.other()).current_path()
        } else {
            self.pane(source_pane).current_path()
        }
    }
}

/// User actions emitted by the explorer UI for the application controller / `ops` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerAction {
    Navigate {
        pane: ActivePane,
        path: PathBuf,
    },
    OpenFile(PathBuf),
    RevealInExplorer(PathBuf),
    SelectionChanged {
        pane: ActivePane,
        selected: Vec<PathBuf>,
    },
    Copy {
        sources: Vec<PathBuf>,
        destination_dir: PathBuf,
    },
    Move {
        sources: Vec<PathBuf>,
        destination_dir: PathBuf,
    },
    Rename {
        target: PathBuf,
        new_name: String,
    },
    Recycle(Vec<PathBuf>),
}

/// Derive a short tab label from a filesystem path.
pub fn tab_title_for_path(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let s = path.to_string_lossy();
            let trimmed = s.trim_end_matches(['\\', '/']);
            if trimmed.is_empty() {
                s.into_owned()
            } else {
                trimmed.to_string()
            }
        })
}

/// Decompose a path into clickable `(label, cumulative_path)` breadcrumb segments.
pub fn path_breadcrumbs(path: &Path) -> Vec<(String, PathBuf)> {
    let mut segments = Vec::new();
    let mut acc = PathBuf::new();

    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                acc.push(prefix.as_os_str());
                let label = prefix.as_os_str().to_string_lossy().into_owned();
                segments.push((label, acc.clone()));
            }
            Component::RootDir => {
                acc.push(comp.as_os_str());
                if let Some((_lbl, prev_path)) = segments.last_mut() {
                    *prev_path = acc.clone();
                } else {
                    segments.push(("/".to_string(), acc.clone()));
                }
            }
            Component::Normal(part) => {
                acc.push(part);
                segments.push((part.to_string_lossy().into_owned(), acc.clone()));
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }

    segments
}

/// Return `true` when `entry` satisfies the selected [`QuickFilterChip`].
pub fn matches_quick_filter(entry: &FileEntry, chip: QuickFilterChip) -> bool {
    if let Some(expected_cat) = chip.category() {
        if entry.is_dir || entry.category != expected_cat {
            return false;
        }
    }
    if let Some(min_size) = chip.min_size_bytes() {
        if entry.size_bytes < min_size {
            return false;
        }
    }
    true
}

/// Look up a directory inside `tree` (tolerating trailing slash differences on drive roots)
/// and produce sorted, filtered [`ExplorerRow`]s along with the parent folder's total byte size.
pub fn collect_directory_rows(
    tree: &DiskTree,
    dir_path: &Path,
    sort_col: SortColumn,
    sort_dir: SortDirection,
    filter_text: &str,
) -> (Vec<ExplorerRow>, u64) {
    collect_directory_rows_filtered(
        tree,
        dir_path,
        sort_col,
        sort_dir,
        filter_text,
        QuickFilterChip::All,
    )
}

/// Look up a directory inside `tree` and produce sorted [`ExplorerRow`]s filtered by both
/// `filter_text` and [`QuickFilterChip`].
pub fn collect_directory_rows_filtered(
    tree: &DiskTree,
    dir_path: &Path,
    sort_col: SortColumn,
    sort_dir: SortDirection,
    filter_text: &str,
    quick_filter: QuickFilterChip,
) -> (Vec<ExplorerRow>, u64) {
    let dir_id = resolve_tree_path(tree, dir_path);
    let Some(dir_id) = dir_id else {
        return (Vec::new(), 0);
    };
    let Some(dir_entry) = tree.get(dir_id) else {
        return (Vec::new(), 0);
    };

    let children_sum: u64 = dir_entry
        .children
        .iter()
        .filter_map(|&cid| tree.get(cid))
        .map(|c| c.size_bytes)
        .sum();
    let total_bytes = dir_entry.size_bytes.max(children_sum);
    let needle = filter_text.trim().to_ascii_lowercase();

    let mut rows: Vec<ExplorerRow> = dir_entry
        .children
        .iter()
        .filter_map(|&cid| tree.get(cid))
        .filter(|entry| {
            (needle.is_empty() || entry.name.to_ascii_lowercase().contains(&needle))
                && matches_quick_filter(entry, quick_filter)
        })
        .map(|entry| {
            let share_pct = if total_bytes > 0 {
                ((entry.size_bytes as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32
            } else {
                0.0
            };
            ExplorerRow {
                node_id: entry.id,
                name: entry.name.clone(),
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                size_bytes: entry.size_bytes,
                share_pct,
                extension: entry.extension.clone(),
                modified_unix: entry.modified_unix,
                file_count: entry.file_count,
                dir_count: entry.dir_count,
            }
        })
        .collect();

    rows.sort_by(|a, b| compare_rows(a, b, sort_col, sort_dir));
    (rows, total_bytes)
}

fn resolve_tree_path(tree: &DiskTree, dir_path: &Path) -> Option<NodeId> {
    if let Some(id) = tree.find_by_path(dir_path) {
        return Some(id);
    }
    let raw = dir_path.to_string_lossy();
    if raw.ends_with('\\') || raw.ends_with('/') {
        let trimmed = raw.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() {
            return tree.find_by_path(Path::new(trimmed));
        }
    } else if raw.ends_with(':') {
        return tree.find_by_path(Path::new(&format!("{raw}\\")));
    }
    None
}

fn compare_rows(
    a: &ExplorerRow,
    b: &ExplorerRow,
    sort_col: SortColumn,
    sort_dir: SortDirection,
) -> Ordering {
    // Keep directories grouped before files for instant spatial scanning.
    match (a.is_dir, b.is_dir) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }

    let primary = match sort_col {
        SortColumn::Name => a
            .name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase()),
        SortColumn::Size | SortColumn::SharePct => a.size_bytes.cmp(&b.size_bytes),
        SortColumn::Extension => {
            let ea = if a.is_dir { "" } else { a.extension.as_str() };
            let eb = if b.is_dir { "" } else { b.extension.as_str() };
            ea.to_ascii_lowercase().cmp(&eb.to_ascii_lowercase())
        }
        SortColumn::Modified => a.modified_unix.cmp(&b.modified_unix),
    };

    let ordered = match sort_dir {
        SortDirection::Ascending => primary,
        SortDirection::Descending => primary.reverse(),
    };

    ordered.then_with(|| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    })
}

/// Render the dual-pane (or single-pane multi-tab) file explorer and return all user actions.
pub fn render_dual_explorer(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    state: &mut DualExplorerState,
    tree: Option<&DiskTree>,
    filter_text: &str,
) -> Vec<ExplorerAction> {
    let mut actions = Vec::new();

    // Handle Tab switching between Left and Right panes when keyboard is not captured by TextEdit.
    if !ui.ctx().wants_keyboard_input()
        && ui
            .ctx()
            .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Tab))
    {
        if state.dual_mode {
            state.active_pane = state.active_pane.other();
        } else {
            state.active_pane_state_mut().cycle_tab();
        }
    }

    if state.dual_mode {
        let left_target = state.target_dir_for(ActivePane::Left);
        let right_target = state.target_dir_for(ActivePane::Right);
        let is_left_active = state.active_pane == ActivePane::Left;
        let is_right_active = state.active_pane == ActivePane::Right;

        let mut switch_active = None;
        let mut toggle_dual_requested = false;
        let quick_filter = state.quick_filter;
        let bookmarks = &mut state.bookmarks;
        let next_bookmark_id = &mut state.next_bookmark_id;

        ui.columns(2, |cols| {
            let (left_clicked, left_toggle) = render_pane(
                &mut cols[0],
                theme,
                ActivePane::Left,
                &mut state.left,
                &left_target,
                is_left_active,
                true,
                tree,
                filter_text,
                quick_filter,
                bookmarks,
                next_bookmark_id,
                &mut actions,
            );
            if left_clicked {
                switch_active = Some(ActivePane::Left);
            }
            if left_toggle {
                toggle_dual_requested = true;
            }

            let (right_clicked, right_toggle) = render_pane(
                &mut cols[1],
                theme,
                ActivePane::Right,
                &mut state.right,
                &right_target,
                is_right_active,
                true,
                tree,
                filter_text,
                quick_filter,
                bookmarks,
                next_bookmark_id,
                &mut actions,
            );
            if right_clicked {
                switch_active = Some(ActivePane::Right);
            }
            if right_toggle {
                toggle_dual_requested = true;
            }
        });

        if let Some(pane) = switch_active {
            state.active_pane = pane;
        }
        if toggle_dual_requested {
            state.dual_mode = false;
        }
    } else {
        let active = state.active_pane;
        let target_dir = state.target_dir_for(active);
        let quick_filter = state.quick_filter;
        let pane_state = match active {
            ActivePane::Left => &mut state.left,
            ActivePane::Right => &mut state.right,
        };
        let (_clicked, toggle_dual_requested) = render_pane(
            ui,
            theme,
            active,
            pane_state,
            &target_dir,
            true,
            false,
            tree,
            filter_text,
            quick_filter,
            &mut state.bookmarks,
            &mut state.next_bookmark_id,
            &mut actions,
        );
        if toggle_dual_requested {
            state.dual_mode = true;
        }
    }

    actions
}

fn toggle_bookmark_in_list(
    bookmarks: &mut Vec<BookmarkEntry>,
    next_id: &mut u64,
    path: &Path,
) -> bool {
    if let Some(pos) = bookmarks.iter().position(|b| b.path == path) {
        bookmarks.remove(pos);
        false
    } else {
        let id = *next_id;
        *next_id = next_id.saturating_add(1);
        let label = tab_title_for_path(path);
        bookmarks.push(BookmarkEntry {
            id,
            label,
            path: path.to_path_buf(),
            kind: BookmarkKind::Custom,
            pinned: true,
        });
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn render_pane(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    opposite_dir: &Path,
    is_active: bool,
    dual_mode: bool,
    tree: Option<&DiskTree>,
    filter_text: &str,
    quick_filter: QuickFilterChip,
    bookmarks: &mut Vec<BookmarkEntry>,
    next_bookmark_id: &mut u64,
    actions: &mut Vec<ExplorerAction>,
) -> (bool, bool) {
    let mut pane_interacted = false;
    let mut toggle_dual_clicked = false;

    let current_path = pane.current_path();
    let (rows, total_bytes) = match tree {
        Some(disk_tree) => collect_directory_rows_filtered(
            disk_tree,
            &current_path,
            pane.sort_column,
            pane.sort_direction,
            filter_text,
            quick_filter,
        ),
        None => (Vec::new(), 0),
    };

    let border_stroke = if is_active {
        Stroke::new(1.5_f32, theme.accent)
    } else {
        Stroke::new(1.0_f32, theme.border_subtle)
    };

    let frame_resp = Frame::none()
        .fill(theme.bg_panel)
        .stroke(border_stroke)
        .rounding(Rounding::same(6.0))
        .inner_margin(Margin::same(8.0))
        .show(ui, |ui| {
            ui.set_min_height(ui.available_height());

            // 1. Multi-tab strip + Dual/Single toggle
            if render_tab_bar(
                ui,
                theme,
                pane_id,
                pane,
                is_active,
                dual_mode,
                &mut toggle_dual_clicked,
            ) {
                pane_interacted = true;
            }

            ui.add_space(4.0);

            // 2. Back / Forward / Up + Interactive Breadcrumb Trail + Bookmark star toggle
            if render_breadcrumb_bar(
                ui,
                theme,
                pane_id,
                pane,
                &current_path,
                bookmarks,
                next_bookmark_id,
                actions,
            ) {
                pane_interacted = true;
            }

            if !bookmarks.is_empty() {
                ui.add_space(3.0);
                if render_bookmarks_strip(
                    ui,
                    theme,
                    pane_id,
                    pane,
                    &current_path,
                    bookmarks,
                    actions,
                ) {
                    pane_interacted = true;
                }
            }

            ui.add_space(4.0);

            // 3. Action Toolbar (Open, Reveal, Copy, Move, Rename, Recycle + summary)
            if render_action_toolbar(
                ui,
                theme,
                pane_id,
                pane,
                &rows,
                opposite_dir,
                dual_mode,
                total_bytes,
                actions,
            ) {
                pane_interacted = true;
            }

            ui.add_space(4.0);

            // 4. Sortable Column Headers
            if render_column_headers(ui, theme, pane) {
                pane_interacted = true;
            }

            ui.add_space(2.0);

            // 5. Keyboard Navigation (only when this pane is active and no TextEdit is focused)
            if is_active && !ui.ctx().wants_keyboard_input() {
                handle_keyboard_navigation(ui.ctx(), pane_id, pane, &rows, actions);
            }

            // 6. Scrollable Row List (virtualized O(visible) rendering)
            let row_height = 30.0;
            let scroll_id = Id::new(("tangolens_explorer_scroll", pane_id));

            if rows.is_empty() {
                render_empty_state(ui, theme, tree.is_some(), &current_path, filter_text);
            } else {
                let mut navigate_target: Option<PathBuf> = None;
                let mut open_new_tab_target: Option<PathBuf> = None;
                let mut open_file_target: Option<PathBuf> = None;
                let mut rename_commit: Option<(PathBuf, String)> = None;
                let mut rename_cancel = false;

                ScrollArea::vertical()
                    .id_salt(scroll_id)
                    .auto_shrink([false, false])
                    .show_rows(ui, row_height, rows.len(), |ui, range| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for idx in range {
                            let row = &rows[idx];
                            let is_selected = pane
                                .current_tab()
                                .map(|t| t.selected_paths.contains(&row.path))
                                .unwrap_or(false);
                            let is_focused = is_active && pane.focused_index == Some(idx);

                            let (row_resp, row_interacted) = render_explorer_row(
                                ui,
                                theme,
                                pane_id,
                                idx,
                                row,
                                is_selected,
                                is_focused,
                                row_height,
                                &mut pane.rename_state,
                                &mut rename_commit,
                                &mut rename_cancel,
                            );

                            if is_focused && pane.scroll_to_focused {
                                row_resp.scroll_to_me(Some(Align::Center));
                                pane.scroll_to_focused = false;
                            }

                            if row_interacted {
                                pane_interacted = true;
                            }

                            if row_resp.clicked() {
                                pane_interacted = true;
                                apply_row_click_selection(
                                    ui.ctx(),
                                    pane_id,
                                    pane,
                                    &rows,
                                    idx,
                                    actions,
                                );
                            }

                            if row_resp.double_clicked() {
                                pane_interacted = true;
                                if row.is_dir {
                                    navigate_target = Some(row.path.clone());
                                } else {
                                    open_file_target = Some(row.path.clone());
                                }
                            }

                            if row_resp.secondary_clicked() {
                                pane_interacted = true;
                                if !is_selected {
                                    if let Some(tab) = pane.current_tab_mut() {
                                        tab.selected_paths = vec![row.path.clone()];
                                    }
                                    pane.focused_index = Some(idx);
                                    pane.selection_anchor = Some(idx);
                                }
                            }

                            row_resp.context_menu(|ui| {
                                render_row_context_menu(
                                    ui,
                                    theme,
                                    row,
                                    pane,
                                    opposite_dir,
                                    dual_mode,
                                    &mut navigate_target,
                                    &mut open_new_tab_target,
                                    &mut open_file_target,
                                    actions,
                                );
                            });
                        }
                    });

                if let Some((target, new_name)) = rename_commit {
                    pane.rename_state = None;
                    let trimmed = new_name.trim().to_string();
                    if !trimmed.is_empty() {
                        actions.push(ExplorerAction::Rename {
                            target,
                            new_name: trimmed,
                        });
                    }
                } else if rename_cancel {
                    pane.rename_state = None;
                }

                if let Some(dir) = navigate_target {
                    pane.navigate_to(dir.clone());
                    actions.push(ExplorerAction::Navigate {
                        pane: pane_id,
                        path: dir,
                    });
                }
                if let Some(dir) = open_new_tab_target {
                    pane.open_tab(dir.clone());
                    actions.push(ExplorerAction::Navigate {
                        pane: pane_id,
                        path: dir,
                    });
                }
                if let Some(file) = open_file_target {
                    actions.push(ExplorerAction::OpenFile(file));
                }
            }
        });

    if frame_resp.response.clicked() {
        pane_interacted = true;
    }

    (pane_interacted, toggle_dual_clicked)
}

fn render_tab_bar(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    is_active: bool,
    dual_mode: bool,
    toggle_dual_clicked: &mut bool,
) -> bool {
    let mut interacted = false;
    let mut close_idx: Option<usize> = None;
    let mut switch_idx: Option<usize> = None;
    let mut add_tab = false;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 0.0);
        let tab_count = pane.tabs.len();

        for (idx, tab) in pane.tabs.iter().enumerate() {
            let selected = idx == pane.active_tab;
            let label_text = truncate_middle(&tab.title, 18);

            let frame_fill = if selected {
                theme.bg_elevated
            } else {
                Color32::TRANSPARENT
            };
            let stroke = if selected {
                Stroke::new(1.0_f32, theme.border_strong)
            } else {
                Stroke::new(1.0_f32, theme.border_subtle)
            };

            let tab_resp = Frame::none()
                .fill(frame_fill)
                .stroke(stroke)
                .rounding(Rounding::same(4.0))
                .inner_margin(Margin::symmetric(8.0, 3.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        let title_color = if selected {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        };
                        let title_btn = ui.add(
                            egui::Button::new(
                                egui::RichText::new(label_text)
                                    .size(12.0)
                                    .color(title_color),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE),
                        );
                        if title_btn.clicked() {
                            switch_idx = Some(idx);
                            interacted = true;
                        }

                        if tab_count > 1 {
                            let close_btn = ui.add(
                                egui::Button::new(
                                    egui::RichText::new("×").size(12.0).color(theme.text_muted),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE),
                            );
                            if close_btn.clicked() {
                                close_idx = Some(idx);
                                interacted = true;
                            }
                        }
                    });
                })
                .response;

            if selected && is_active {
                let underline = Rect::from_min_max(
                    Pos2::new(tab_resp.rect.min.x + 4.0, tab_resp.rect.max.y - 2.0),
                    Pos2::new(tab_resp.rect.max.x - 4.0, tab_resp.rect.max.y),
                );
                ui.painter()
                    .rect_filled(underline, Rounding::same(1.0), theme.accent);
            }
        }

        let new_tab_btn = egui::Button::new(
            egui::RichText::new("+")
                .size(12.5)
                .color(theme.text_secondary),
        )
        .fill(theme.bg_elevated)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0));

        if ui.add(new_tab_btn).on_hover_text("Open new tab").clicked() {
            add_tab = true;
            interacted = true;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let layout_label = if dual_mode { "Single" } else { "Dual" };
            let layout_btn = egui::Button::new(
                egui::RichText::new(layout_label)
                    .size(11.0)
                    .color(theme.text_secondary),
            )
            .fill(theme.bg_elevated)
            .stroke(Stroke::new(1.0_f32, theme.border_subtle))
            .rounding(Rounding::same(4.0));

            if ui
                .add(layout_btn)
                .on_hover_text("Toggle Dual-Pane / Single-Pane multi-tab view")
                .clicked()
            {
                *toggle_dual_clicked = true;
                interacted = true;
            }

            let pane_badge = match pane_id {
                ActivePane::Left => "P1",
                ActivePane::Right => "P2",
            };
            ui.label(
                egui::RichText::new(pane_badge)
                    .size(10.5)
                    .color(if is_active {
                        theme.accent
                    } else {
                        theme.text_muted
                    }),
            );
        });
    });

    if let Some(idx) = switch_idx {
        pane.active_tab = idx;
        pane.sync_nav_history();
        pane.focused_index = None;
        pane.selection_anchor = None;
        pane.rename_state = None;
    }
    if let Some(idx) = close_idx {
        pane.close_tab(idx);
    }
    if add_tab {
        let cur = pane.current_path();
        pane.open_tab(cur);
    }

    interacted
}

#[allow(clippy::too_many_arguments)]
fn render_breadcrumb_bar(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    current_path: &Path,
    bookmarks: &mut Vec<BookmarkEntry>,
    next_bookmark_id: &mut u64,
    actions: &mut Vec<ExplorerAction>,
) -> bool {
    let mut interacted = false;
    let can_back = pane.can_back();
    let can_forward = pane.can_forward();
    let can_up = current_path.parent().is_some();

    let back_tip = pane
        .back_target()
        .map(|p| format!("Back to {} (Alt+Left)", p.display()))
        .unwrap_or_else(|| "Back (Alt+Left)".to_string());
    let forward_tip = pane
        .forward_target()
        .map(|p| format!("Forward to {} (Alt+Right)", p.display()))
        .unwrap_or_else(|| "Forward (Alt+Right)".to_string());

    let mut nav_target: Option<PathBuf> = None;

    Frame::none()
        .fill(theme.bg_canvas)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(6.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);

                if nav_icon_button(ui, theme, "<", can_back, &back_tip).clicked() {
                    if let Some(path) = pane.go_back() {
                        actions.push(ExplorerAction::Navigate {
                            pane: pane_id,
                            path,
                        });
                    }
                    interacted = true;
                }
                if nav_icon_button(ui, theme, ">", can_forward, &forward_tip).clicked() {
                    if let Some(path) = pane.go_forward() {
                        actions.push(ExplorerAction::Navigate {
                            pane: pane_id,
                            path,
                        });
                    }
                    interacted = true;
                }
                if nav_icon_button(ui, theme, "^", can_up, "Up one folder (Backspace)").clicked() {
                    if let Some(path) = pane.go_up() {
                        actions.push(ExplorerAction::Navigate {
                            pane: pane_id,
                            path,
                        });
                    }
                    interacted = true;
                }

                ui.separator();

                let crumbs = path_breadcrumbs(current_path);
                let last_idx = crumbs.len().saturating_sub(1);
                for (i, (label, target)) in crumbs.into_iter().enumerate() {
                    let is_last = i == last_idx;
                    let text_color = if is_last {
                        theme.text_primary
                    } else {
                        theme.text_secondary
                    };
                    let seg_btn =
                        egui::Button::new(egui::RichText::new(label).size(12.0).color(text_color))
                            .fill(if is_last {
                                theme.bg_elevated
                            } else {
                                Color32::TRANSPARENT
                            })
                            .stroke(Stroke::NONE)
                            .rounding(Rounding::same(3.0));

                    if ui.add(seg_btn).clicked() {
                        nav_target = Some(target);
                        interacted = true;
                    }

                    if !is_last {
                        ui.label(egui::RichText::new("/").size(11.5).color(theme.text_muted));
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let is_starred = bookmarks.iter().any(|b| b.path == current_path);
                    if render_bookmark_star_button(ui, theme, is_starred) {
                        toggle_bookmark_in_list(bookmarks, next_bookmark_id, current_path);
                        interacted = true;
                    }
                });
            });
        });

    if let Some(path) = nav_target {
        pane.navigate_to(path.clone());
        actions.push(ExplorerAction::Navigate {
            pane: pane_id,
            path,
        });
    }

    interacted
}

/// Draw a crisp 5-point vector star toggle button for pinning/unpinning the current folder.
fn render_bookmark_star_button(ui: &mut egui::Ui, theme: &TangoTheme, is_starred: bool) -> bool {
    let size = Vec2::splat(22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if is_starred {
            theme.bg_selected
        } else if resp.hovered() {
            theme.bg_hover
        } else {
            theme.bg_elevated
        };
        let border = if is_starred {
            theme.bookmark_star
        } else {
            theme.border_subtle
        };
        ui.painter().rect(
            rect,
            Rounding::same(3.0),
            fill,
            Stroke::new(1.0_f32, border),
        );

        let center = rect.center();
        let outer_r = 6.2_f32;
        let inner_r = 2.7_f32;
        let mut pts = Vec::with_capacity(10);
        for i in 0..10 {
            let angle = -std::f32::consts::FRAC_PI_2 + (i as f32) * (std::f32::consts::PI / 5.0);
            let r = if i % 2 == 0 { outer_r } else { inner_r };
            pts.push(Pos2::new(
                center.x + r * angle.cos(),
                center.y + r * angle.sin(),
            ));
        }

        let star_shape = if is_starred {
            egui::Shape::Path(egui::epaint::PathShape::closed_line(
                pts.clone(),
                Stroke::new(1.2_f32, theme.bookmark_star),
            ))
        } else {
            egui::Shape::Path(egui::epaint::PathShape::closed_line(
                pts.clone(),
                Stroke::new(1.2_f32, theme.text_muted),
            ))
        };
        if is_starred {
            // Paint crisp filled inner star triangles from center so concave star fills cleanly.
            for i in 0..10 {
                let next = (i + 1) % 10;
                ui.painter().add(egui::Shape::convex_polygon(
                    vec![center, pts[i], pts[next]],
                    theme.bookmark_star,
                    Stroke::NONE,
                ));
            }
        }
        ui.painter().add(star_shape);
    }

    let tip = if is_starred {
        "Remove folder from bookmarks"
    } else {
        "Bookmark current folder"
    };
    resp.on_hover_text(tip).clicked()
}

fn render_bookmarks_strip(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    current_path: &Path,
    bookmarks: &mut Vec<BookmarkEntry>,
    actions: &mut Vec<ExplorerAction>,
) -> bool {
    let mut interacted = false;
    let mut jump_target: Option<PathBuf> = None;
    let mut remove_target: Option<PathBuf> = None;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
        ui.label(
            egui::RichText::new("Bookmarks:")
                .size(11.0)
                .color(theme.text_muted),
        );

        for bm in bookmarks.iter() {
            let is_here = bm.path == current_path;
            Frame::none()
                .fill(if is_here {
                    theme.bg_selected
                } else {
                    theme.bg_elevated
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if is_here {
                        theme.accent
                    } else {
                        theme.border_subtle
                    },
                ))
                .rounding(Rounding::same(10.0))
                .inner_margin(Margin::symmetric(7.0, 2.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let (dot, _) = ui.allocate_exact_size(Vec2::splat(6.0), Sense::hover());
                        ui.painter()
                            .circle_filled(dot.center(), 2.8, theme.bookmark_star);

                        let chip_btn = egui::Button::new(
                            egui::RichText::new(truncate_middle(&bm.label, 18))
                                .size(11.0)
                                .color(if is_here {
                                    theme.text_primary
                                } else {
                                    theme.text_secondary
                                }),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE);
                        if ui
                            .add(chip_btn)
                            .on_hover_text(bm.path.to_string_lossy().as_ref())
                            .clicked()
                        {
                            jump_target = Some(bm.path.clone());
                            interacted = true;
                        }

                        let unpin_btn = egui::Button::new(
                            egui::RichText::new("×").size(11.0).color(theme.text_muted),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE);
                        if ui.add(unpin_btn).on_hover_text("Remove bookmark").clicked() {
                            remove_target = Some(bm.path.clone());
                            interacted = true;
                        }
                    });
                });
        }
    });

    if let Some(target) = remove_target {
        bookmarks.retain(|b| b.path != target);
    }
    if let Some(path) = jump_target {
        pane.navigate_to(path.clone());
        actions.push(ExplorerAction::Navigate {
            pane: pane_id,
            path,
        });
    }

    interacted
}

fn nav_icon_button(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    label: &str,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let color = if enabled {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let btn = egui::Button::new(egui::RichText::new(label).size(12.0).color(color))
        .fill(theme.bg_elevated)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(3.0));
    ui.add_enabled(enabled, btn).on_hover_text(tooltip)
}

#[allow(clippy::too_many_arguments)]
fn render_action_toolbar(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    rows: &[ExplorerRow],
    opposite_dir: &Path,
    dual_mode: bool,
    total_bytes: u64,
    actions: &mut Vec<ExplorerAction>,
) -> bool {
    let mut interacted = false;
    let row_count = rows.len();
    let selected: Vec<PathBuf> = pane
        .current_tab()
        .map(|t| t.selected_paths.clone())
        .unwrap_or_default();
    let has_selection = !selected.is_empty();
    let single_selection = selected.len() == 1;
    let mut navigate_target: Option<PathBuf> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);

        if toolbar_action_btn(
            ui,
            theme,
            "Open",
            single_selection,
            false,
            "Open selected folder or launch file with default application (Enter)",
        )
        .clicked()
        {
            if let Some(first) = selected.first() {
                let is_dir = rows
                    .iter()
                    .find(|r| &r.path == first)
                    .map(|r| r.is_dir)
                    .unwrap_or(false);
                if is_dir {
                    navigate_target = Some(first.clone());
                } else {
                    actions.push(ExplorerAction::OpenFile(first.clone()));
                }
            }
            interacted = true;
        }

        if toolbar_action_btn(
            ui,
            theme,
            "Reveal",
            single_selection,
            false,
            "Reveal selected item in Windows Explorer",
        )
        .clicked()
        {
            if let Some(first) = selected.first() {
                actions.push(ExplorerAction::RevealInExplorer(first.clone()));
            }
            interacted = true;
        }

        let copy_tip = if dual_mode {
            format!("Copy selected to {}", opposite_dir.display())
        } else {
            "Copy selected".to_string()
        };
        let move_tip = if dual_mode {
            format!("Move selected to {}", opposite_dir.display())
        } else {
            "Move selected".to_string()
        };

        if toolbar_action_btn(ui, theme, "Copy", has_selection, false, &copy_tip).clicked() {
            actions.push(ExplorerAction::Copy {
                sources: selected.clone(),
                destination_dir: opposite_dir.to_path_buf(),
            });
            interacted = true;
        }

        if toolbar_action_btn(ui, theme, "Move", has_selection, false, &move_tip).clicked() {
            actions.push(ExplorerAction::Move {
                sources: selected.clone(),
                destination_dir: opposite_dir.to_path_buf(),
            });
            interacted = true;
        }

        if toolbar_action_btn(
            ui,
            theme,
            "Rename",
            single_selection,
            false,
            "Rename selected item (F2)",
        )
        .clicked()
        {
            if let Some(first) = selected.first() {
                pane.begin_rename(first);
            }
            interacted = true;
        }

        if toolbar_action_btn(
            ui,
            theme,
            "Recycle",
            has_selection,
            true,
            "Send selected items to Recycle Bin (Delete)",
        )
        .clicked()
        {
            actions.push(ExplorerAction::Recycle(selected.clone()));
            interacted = true;
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let summary = if selected.is_empty() {
                format!("{row_count} items · {}", format_bytes(total_bytes))
            } else {
                format!(
                    "{} selected · {row_count} items · {}",
                    selected.len(),
                    format_bytes(total_bytes)
                )
            };
            ui.label(
                egui::RichText::new(summary)
                    .size(11.5)
                    .color(theme.text_secondary),
            );
        });
    });

    if let Some(dir) = navigate_target {
        pane.navigate_to(dir.clone());
        actions.push(ExplorerAction::Navigate {
            pane: pane_id,
            path: dir,
        });
    }

    interacted
}

fn toolbar_action_btn(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    label: &str,
    enabled: bool,
    danger: bool,
    tooltip: &str,
) -> egui::Response {
    let (fill, text_color, stroke_color) = if !enabled {
        (theme.bg_elevated, theme.text_muted, theme.border_subtle)
    } else if danger {
        (theme.danger_bg, theme.danger_text, theme.space_critical)
    } else {
        (theme.bg_elevated, theme.text_primary, theme.border_strong)
    };

    let btn = egui::Button::new(egui::RichText::new(label).size(11.5).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, stroke_color))
        .rounding(Rounding::same(4.0));
    ui.add_enabled(enabled, btn).on_hover_text(tooltip)
}

#[derive(Debug, Clone, Copy)]
struct ColumnWidths {
    name_w: f32,
    size_w: f32,
    pct_w: f32,
    ext_w: f32,
    mod_w: f32,
}

fn compute_column_widths(total_width: f32) -> ColumnWidths {
    let size_w = 88.0;
    let pct_w = 52.0;
    let ext_w = 54.0;
    let mod_w = 114.0;
    let reserved = size_w + pct_w + ext_w + mod_w + 16.0;
    let name_w = (total_width - reserved).max(110.0);
    ColumnWidths {
        name_w,
        size_w,
        pct_w,
        ext_w,
        mod_w,
    }
}

fn render_column_headers(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane: &mut ExplorerPaneState,
) -> bool {
    let mut changed = false;
    let cols = compute_column_widths(ui.available_width());

    Frame::none()
        .fill(theme.bg_elevated)
        .stroke(Stroke::new(1.0_f32, theme.border_subtle))
        .rounding(Rounding::same(4.0))
        .inner_margin(Margin::symmetric(6.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let specs = [
                    (SortColumn::Name, cols.name_w, Align::LEFT),
                    (SortColumn::Size, cols.size_w, Align::RIGHT),
                    (SortColumn::SharePct, cols.pct_w, Align::RIGHT),
                    (SortColumn::Extension, cols.ext_w, Align::LEFT),
                    (SortColumn::Modified, cols.mod_w, Align::RIGHT),
                ];

                for (col, width, align) in specs {
                    let active = pane.sort_column == col;
                    let text = if active {
                        format!("{} {}", col.label(), pane.sort_direction.indicator())
                    } else {
                        col.label().to_string()
                    };
                    let color = if active {
                        theme.accent
                    } else {
                        theme.text_secondary
                    };

                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::click());
                    if ui.is_rect_visible(rect) {
                        if resp.hovered() {
                            ui.painter()
                                .rect_filled(rect, Rounding::same(3.0), theme.bg_hover);
                        }
                        let (anchor, pos) = match align {
                            Align::RIGHT => (
                                Align2::RIGHT_CENTER,
                                Pos2::new(rect.max.x - 4.0, rect.center().y),
                            ),
                            _ => (
                                Align2::LEFT_CENTER,
                                Pos2::new(rect.min.x + 4.0, rect.center().y),
                            ),
                        };
                        ui.painter()
                            .text(pos, anchor, text, FontId::proportional(11.5), color);
                    }

                    if resp.clicked() {
                        pane.set_sort(col);
                        changed = true;
                    }
                }
            });
        });

    changed
}

fn render_empty_state(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    has_tree: bool,
    current_path: &Path,
    filter_text: &str,
) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        let (title, hint) = if !has_tree {
            (
                "No scan data loaded",
                "Select a drive or click Refresh to scan disk usage.",
            )
        } else if !filter_text.trim().is_empty() {
            (
                "No matching items",
                "Adjust or clear the Ctrl+F filter to see folder contents.",
            )
        } else {
            (
                "Folder is empty or not in active scan",
                "Navigate to another folder or click Refresh to rescan.",
            )
        };

        ui.label(
            egui::RichText::new(title)
                .size(13.5)
                .strong()
                .color(theme.text_primary),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(hint)
                .size(12.0)
                .color(theme.text_secondary),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(current_path.to_string_lossy().into_owned())
                .size(11.0)
                .color(theme.text_muted),
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn render_explorer_row(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    pane_id: ActivePane,
    row_idx: usize,
    row: &ExplorerRow,
    is_selected: bool,
    is_focused: bool,
    row_height: f32,
    rename_state: &mut Option<RenameState>,
    rename_commit: &mut Option<(PathBuf, String)>,
    rename_cancel: &mut bool,
) -> (egui::Response, bool) {
    let total_width = ui.available_width();
    let cols = compute_column_widths(total_width);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(total_width, row_height), Sense::click());

    let mut interacted = false;

    if ui.is_rect_visible(rect) {
        let bg = if is_selected {
            theme.bg_selected
        } else if response.hovered() {
            theme.bg_hover
        } else if row_idx % 2 == 1 {
            theme.bg_canvas.linear_multiply(0.45)
        } else {
            Color32::TRANSPARENT
        };

        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, Rounding::same(3.0), bg);
        }

        if is_focused {
            let focus_bar = Rect::from_min_max(
                Pos2::new(rect.min.x, rect.min.y + 3.0),
                Pos2::new(rect.min.x + 2.5, rect.max.y - 3.0),
            );
            ui.painter()
                .rect_filled(focus_bar, Rounding::same(1.0), theme.accent);
        }

        let mut x = rect.min.x + 6.0;
        let center_y = rect.center().y;

        // Crisp vector glyph (folder vs file) — no emoji clutter
        let icon_rect = Rect::from_min_size(Pos2::new(x, center_y - 5.5), Vec2::new(13.0, 11.0));
        if row.is_dir {
            let tab_rect = Rect::from_min_size(icon_rect.min, Vec2::new(6.0, 3.0));
            let body_rect = Rect::from_min_max(
                Pos2::new(icon_rect.min.x, icon_rect.min.y + 2.0),
                icon_rect.max,
            );
            ui.painter()
                .rect_filled(tab_rect, Rounding::same(1.0), theme.folder_tint);
            ui.painter()
                .rect_filled(body_rect, Rounding::same(1.5), theme.folder_tint);
        } else {
            ui.painter().rect_stroke(
                Rect::from_min_size(Pos2::new(x + 1.5, center_y - 6.0), Vec2::new(9.5, 12.0)),
                Rounding::same(1.5),
                Stroke::new(1.0_f32, theme.text_muted),
            );
        }

        let name_x = x + 19.0;
        let name_box_w = (cols.name_w - 22.0).max(40.0);

        let is_renaming = rename_state
            .as_ref()
            .map(|r| r.target_path == row.path)
            .unwrap_or(false);

        if is_renaming {
            if let Some(rstate) = rename_state.as_mut() {
                let edit_rect = Rect::from_min_size(
                    Pos2::new(name_x, rect.min.y + 4.0),
                    Vec2::new(name_box_w, row_height - 8.0),
                );
                let mut child_ui =
                    ui.new_child(egui::UiBuilder::new().max_rect(edit_rect).id_salt((
                        "rename_edit",
                        pane_id,
                        row_idx,
                    )));
                let edit_resp = child_ui.add(
                    egui::TextEdit::singleline(&mut rstate.draft_name).desired_width(name_box_w),
                );
                if rstate.request_focus {
                    edit_resp.request_focus();
                    rstate.request_focus = false;
                }
                if child_ui.ctx().input(|i| i.key_pressed(Key::Enter)) {
                    *rename_commit = Some((rstate.target_path.clone(), rstate.draft_name.clone()));
                    interacted = true;
                } else if child_ui.ctx().input(|i| i.key_pressed(Key::Escape))
                    || edit_resp.lost_focus()
                {
                    *rename_cancel = true;
                }
            }
        } else {
            let max_chars = ((name_box_w / 7.0) as usize).max(10);
            let display_name = truncate_middle(&row.name, max_chars);
            let name_color = if row.is_dir {
                theme.text_primary
            } else {
                theme.text_secondary
            };
            ui.painter().text(
                Pos2::new(name_x, center_y),
                Align2::LEFT_CENTER,
                display_name,
                FontId::proportional(12.5),
                name_color,
            );
        }

        x += cols.name_w + 4.0;

        let painter = ui.painter();

        // Size value + inline folder proportion bar directly underneath
        let size_right_x = x + cols.size_w - 4.0;
        let size_label = format_bytes(row.size_bytes);
        painter.text(
            Pos2::new(size_right_x, rect.min.y + 10.5),
            Align2::RIGHT_CENTER,
            size_label,
            FontId::monospace(11.5),
            theme.text_primary,
        );

        let bar_track = Rect::from_min_max(
            Pos2::new(x + 6.0, rect.max.y - 6.5),
            Pos2::new(size_right_x, rect.max.y - 3.5),
        );
        painter.rect_filled(bar_track, Rounding::same(1.5), theme.border_subtle);
        let ratio = (row.share_pct / 100.0).clamp(0.0, 1.0);
        let fill_w = (bar_track.width() * ratio).max(if row.size_bytes > 0 { 2.0 } else { 0.0 });
        if fill_w > 0.0 {
            let bar_color = if row.is_dir {
                theme.accent
            } else {
                theme.border_strong
            };
            painter.rect_filled(
                Rect::from_min_size(
                    bar_track.min,
                    Vec2::new(fill_w.min(bar_track.width()), bar_track.height()),
                ),
                Rounding::same(1.5),
                bar_color,
            );
        }

        x += cols.size_w + 4.0;

        // % column
        let pct_label = if row.share_pct >= 0.1 {
            format!("{:.1}%", row.share_pct)
        } else if row.size_bytes > 0 {
            "<0.1%".to_string()
        } else {
            "0.0%".to_string()
        };
        painter.text(
            Pos2::new(x + cols.pct_w - 4.0, center_y),
            Align2::RIGHT_CENTER,
            pct_label,
            FontId::monospace(11.5),
            theme.text_secondary,
        );

        x += cols.pct_w + 4.0;

        // Ext column
        let ext_label = if row.is_dir {
            "DIR".to_string()
        } else if row.extension.is_empty() {
            "—".to_string()
        } else {
            truncate_middle(&row.extension.to_ascii_uppercase(), 6)
        };
        painter.text(
            Pos2::new(x + 4.0, center_y),
            Align2::LEFT_CENTER,
            ext_label,
            FontId::monospace(11.0),
            theme.text_muted,
        );

        x += cols.ext_w + 4.0;

        // Modified column
        let mod_label = format_unix_timestamp(row.modified_unix);
        painter.text(
            Pos2::new(x + cols.mod_w - 4.0, center_y),
            Align2::RIGHT_CENTER,
            mod_label,
            FontId::monospace(11.0),
            theme.text_secondary,
        );
    }

    (response, interacted)
}

fn apply_row_click_selection(
    ctx: &egui::Context,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    rows: &[ExplorerRow],
    idx: usize,
    actions: &mut Vec<ExplorerAction>,
) {
    let Some(clicked_row) = rows.get(idx) else {
        return;
    };
    let (ctrl, shift) = ctx.input(|i| (i.modifiers.ctrl || i.modifiers.command, i.modifiers.shift));
    let clicked_path = clicked_row.path.clone();
    let prev_anchor = pane.selection_anchor;
    let mut new_anchor = prev_anchor;

    if let Some(tab) = pane.current_tab_mut() {
        if shift {
            let anchor = prev_anchor.unwrap_or(idx).min(rows.len().saturating_sub(1));
            let (lo, hi) = if anchor <= idx {
                (anchor, idx)
            } else {
                (idx, anchor)
            };
            tab.selected_paths = rows[lo..=hi].iter().map(|r| r.path.clone()).collect();
        } else if ctrl {
            if let Some(pos) = tab.selected_paths.iter().position(|p| p == &clicked_path) {
                tab.selected_paths.remove(pos);
            } else {
                tab.selected_paths.push(clicked_path);
            }
            new_anchor = Some(idx);
        } else {
            tab.selected_paths = vec![clicked_path];
            new_anchor = Some(idx);
        }

        actions.push(ExplorerAction::SelectionChanged {
            pane: pane_id,
            selected: tab.selected_paths.clone(),
        });
    }

    pane.selection_anchor = new_anchor;
    pane.focused_index = Some(idx);
}

#[allow(clippy::too_many_arguments)]
fn render_row_context_menu(
    ui: &mut egui::Ui,
    theme: &TangoTheme,
    row: &ExplorerRow,
    pane: &mut ExplorerPaneState,
    opposite_dir: &Path,
    dual_mode: bool,
    navigate_target: &mut Option<PathBuf>,
    open_new_tab_target: &mut Option<PathBuf>,
    open_file_target: &mut Option<PathBuf>,
    actions: &mut Vec<ExplorerAction>,
) {
    let selected: Vec<PathBuf> = pane
        .current_tab()
        .map(|t| {
            if t.selected_paths.is_empty() {
                vec![row.path.clone()]
            } else {
                t.selected_paths.clone()
            }
        })
        .unwrap_or_else(|| vec![row.path.clone()]);

    if row.is_dir {
        if ui.button("Open").clicked() {
            *navigate_target = Some(row.path.clone());
            ui.close_menu();
        }
        if ui.button("Open in New Tab").clicked() {
            *open_new_tab_target = Some(row.path.clone());
            ui.close_menu();
        }
    } else if ui.button("Open").clicked() {
        *open_file_target = Some(row.path.clone());
        ui.close_menu();
    }

    if ui.button("Reveal in Explorer").clicked() {
        actions.push(ExplorerAction::RevealInExplorer(row.path.clone()));
        ui.close_menu();
    }

    ui.separator();

    let copy_label = if dual_mode {
        format!("Copy to {}", tab_title_for_path(opposite_dir))
    } else {
        "Copy".to_string()
    };
    if ui.button(copy_label).clicked() {
        actions.push(ExplorerAction::Copy {
            sources: selected.clone(),
            destination_dir: opposite_dir.to_path_buf(),
        });
        ui.close_menu();
    }

    let move_label = if dual_mode {
        format!("Move to {}", tab_title_for_path(opposite_dir))
    } else {
        "Move".to_string()
    };
    if ui.button(move_label).clicked() {
        actions.push(ExplorerAction::Move {
            sources: selected.clone(),
            destination_dir: opposite_dir.to_path_buf(),
        });
        ui.close_menu();
    }

    if ui.button("Rename").clicked() {
        pane.begin_rename(&row.path);
        ui.close_menu();
    }

    ui.separator();

    let recycle_btn =
        egui::Button::new(egui::RichText::new("Move to Recycle Bin").color(theme.danger_text));
    if ui.add(recycle_btn).clicked() {
        actions.push(ExplorerAction::Recycle(selected));
        ui.close_menu();
    }
}

fn handle_keyboard_navigation(
    ctx: &egui::Context,
    pane_id: ActivePane,
    pane: &mut ExplorerPaneState,
    rows: &[ExplorerRow],
    actions: &mut Vec<ExplorerAction>,
) {
    let (up, down, enter, backspace, alt_left, alt_right, f2, delete_key, shift) = ctx.input(|i| {
        (
            i.key_pressed(Key::ArrowUp),
            i.key_pressed(Key::ArrowDown),
            i.key_pressed(Key::Enter),
            i.key_pressed(Key::Backspace),
            i.modifiers.alt && i.key_pressed(Key::ArrowLeft),
            i.modifiers.alt && i.key_pressed(Key::ArrowRight),
            i.key_pressed(Key::F2),
            i.key_pressed(Key::Delete),
            i.modifiers.shift,
        )
    });

    if alt_left {
        if let Some(prev) = pane.go_back() {
            actions.push(ExplorerAction::Navigate {
                pane: pane_id,
                path: prev,
            });
        }
        return;
    }

    if alt_right {
        if let Some(next) = pane.go_forward() {
            actions.push(ExplorerAction::Navigate {
                pane: pane_id,
                path: next,
            });
        }
        return;
    }

    if backspace {
        if let Some(parent) = pane.go_up() {
            actions.push(ExplorerAction::Navigate {
                pane: pane_id,
                path: parent,
            });
        }
        return;
    }

    if rows.is_empty() {
        return;
    }

    if up || down {
        let next_idx = match pane.focused_index {
            None => 0,
            Some(cur) if up => cur.saturating_sub(1),
            Some(cur) => (cur + 1).min(rows.len().saturating_sub(1)),
        };

        pane.focused_index = Some(next_idx);
        pane.scroll_to_focused = true;
        let prev_anchor = pane.selection_anchor;
        let mut new_anchor = prev_anchor;

        if let Some(tab) = pane.current_tab_mut() {
            if shift {
                let anchor = prev_anchor
                    .unwrap_or(next_idx)
                    .min(rows.len().saturating_sub(1));
                let (lo, hi) = if anchor <= next_idx {
                    (anchor, next_idx)
                } else {
                    (next_idx, anchor)
                };
                tab.selected_paths = rows[lo..=hi].iter().map(|r| r.path.clone()).collect();
            } else {
                tab.selected_paths = vec![rows[next_idx].path.clone()];
                new_anchor = Some(next_idx);
            }
            actions.push(ExplorerAction::SelectionChanged {
                pane: pane_id,
                selected: tab.selected_paths.clone(),
            });
        }
        pane.selection_anchor = new_anchor;
        return;
    }

    if enter {
        if let Some(idx) = pane.focused_index {
            if let Some(row) = rows.get(idx) {
                if row.is_dir {
                    let target = row.path.clone();
                    pane.navigate_to(target.clone());
                    actions.push(ExplorerAction::Navigate {
                        pane: pane_id,
                        path: target,
                    });
                } else {
                    actions.push(ExplorerAction::OpenFile(row.path.clone()));
                }
            }
        }
        return;
    }

    if f2 {
        if let Some(idx) = pane.focused_index {
            if let Some(row) = rows.get(idx) {
                pane.begin_rename(&row.path);
            }
        }
        return;
    }

    if delete_key {
        if let Some(tab) = pane.current_tab() {
            if !tab.selected_paths.is_empty() {
                actions.push(ExplorerAction::Recycle(tab.selected_paths.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileCategory, FileEntry};

    fn sample_tree() -> DiskTree {
        let root_path = PathBuf::from("C:\\workspace");
        let mut tree = DiskTree::new(root_path.clone());

        let src_path = root_path.join("src");
        let src_id = tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "src".to_string(),
            path: src_path.clone(),
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 700_000,
            allocated_bytes: 704_512,
            modified_unix: 1_700_000_100,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 12,
            dir_count: 2,
        });

        let main_rs_path = src_path.join("main.rs");
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "main.rs".to_string(),
            path: main_rs_path,
            parent: Some(src_id),
            is_dir: false,
            size_bytes: 700_000,
            allocated_bytes: 704_512,
            modified_unix: 1_700_000_100,
            extension: "rs".to_string(),
            category: FileCategory::from_extension("rs"),
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        let docs_path = root_path.join("docs");
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "docs".to_string(),
            path: docs_path,
            parent: Some(tree.root),
            is_dir: true,
            size_bytes: 200_000,
            allocated_bytes: 204_800,
            modified_unix: 1_700_000_050,
            extension: String::new(),
            category: FileCategory::Other,
            children: Vec::new(),
            file_count: 4,
            dir_count: 1,
        });

        let readme_path = root_path.join("README.md");
        tree.insert_node(FileEntry {
            id: NodeId(0),
            name: "README.md".to_string(),
            path: readme_path,
            parent: Some(tree.root),
            is_dir: false,
            size_bytes: 100_000,
            allocated_bytes: 102_400,
            modified_unix: 1_700_000_200,
            extension: "md".to_string(),
            category: FileCategory::Document,
            children: Vec::new(),
            file_count: 1,
            dir_count: 0,
        });

        if let Some(root) = tree.get_mut(tree.root) {
            root.size_bytes = 1_000_000;
            root.dir_count = 2;
            root.file_count = 17;
        }

        tree
    }

    #[test]
    fn breadcrumbs_split_windows_and_posix_paths() {
        let sample = format!("{}:\\{}", 'C', ["Users", "sample", "dev"].join("\\"));
        let win = path_breadcrumbs(Path::new(&sample));
        assert_eq!(
            win,
            vec![
                ("C:".to_string(), PathBuf::from("C:\\")),
                (
                    "Users".to_string(),
                    PathBuf::from(format!("{}:\\Users", 'C'))
                ),
                (
                    "sample".to_string(),
                    PathBuf::from(format!("{}:\\Users\\sample", 'C'))
                ),
                ("dev".to_string(), PathBuf::from(&sample)),
            ]
        );
    }

    #[test]
    fn collect_directory_rows_sorts_dirs_first_and_computes_shares() {
        let tree = sample_tree();
        let (rows, total) = collect_directory_rows(
            &tree,
            Path::new("C:\\workspace"),
            SortColumn::Size,
            SortDirection::Descending,
            "",
        );
        assert_eq!(total, 1_000_000);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "src");
        assert!((rows[0].share_pct - 70.0).abs() < 0.01);
        assert_eq!(rows[1].name, "docs");
        assert_eq!(rows[2].name, "README.md");

        let (filtered, _) = collect_directory_rows(
            &tree,
            Path::new("C:\\workspace"),
            SortColumn::Name,
            SortDirection::Ascending,
            "read",
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "README.md");
    }

    #[test]
    fn pane_tabs_and_history_navigate_cleanly() {
        let mut pane = ExplorerPaneState::new(PathBuf::from("C:\\workspace"));
        pane.navigate_to(PathBuf::from("C:\\workspace\\src"));
        assert_eq!(pane.current_path(), PathBuf::from("C:\\workspace\\src"));

        assert_eq!(pane.go_back(), Some(PathBuf::from("C:\\workspace")));
        assert_eq!(pane.go_forward(), Some(PathBuf::from("C:\\workspace\\src")));
        assert_eq!(pane.go_up(), Some(PathBuf::from("C:\\workspace")));

        pane.open_tab(PathBuf::from("C:\\workspace\\docs"));
        assert_eq!(pane.tabs.len(), 2);
        assert_eq!(pane.active_tab, 1);

        pane.close_tab(1);
        assert_eq!(pane.tabs.len(), 1);
        assert_eq!(pane.active_tab, 0);

        // Cannot close the last remaining tab.
        pane.close_tab(0);
        assert_eq!(pane.tabs.len(), 1);
    }

    #[test]
    fn dual_explorer_smoke_and_keyboard_navigation() {
        let tree = sample_tree();
        let ctx = egui::Context::default();
        let theme = TangoTheme::dark();
        let mut state = DualExplorerState::new(
            PathBuf::from("C:\\workspace"),
            PathBuf::from("C:\\workspace\\src"),
        );

        // Frame 1: initial dual-pane render
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let actions = render_dual_explorer(ui, &theme, &mut state, Some(&tree), "");
                assert!(actions.is_empty());
            });
        });

        // Frame 2: ArrowDown selects first row ("src")
        let mut down_input = egui::RawInput::default();
        down_input.events.push(egui::Event::Key {
            key: Key::ArrowDown,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });

        let mut frame2_actions = Vec::new();
        let _ = ctx.run(down_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                frame2_actions = render_dual_explorer(ui, &theme, &mut state, Some(&tree), "");
            });
        });
        assert_eq!(state.left.focused_index, Some(0));
        assert!(frame2_actions
            .iter()
            .any(|a| matches!(a, ExplorerAction::SelectionChanged { .. })));

        // Frame 3: Enter opens "src" directory
        let mut enter_input = egui::RawInput::default();
        enter_input.events.push(egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });

        let mut frame3_actions = Vec::new();
        let _ = ctx.run(enter_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                frame3_actions = render_dual_explorer(ui, &theme, &mut state, Some(&tree), "");
            });
        });
        assert_eq!(
            state.left.current_path(),
            PathBuf::from("C:\\workspace\\src")
        );
        assert!(frame3_actions.iter().any(|a| matches!(
            a,
            ExplorerAction::Navigate {
                pane: ActivePane::Left,
                path
            } if path == Path::new("C:\\workspace\\src")
        )));

        // Frame 4: Tab switches active pane from Left to Right
        let mut tab_input = egui::RawInput::default();
        tab_input.events.push(egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });

        let _ = ctx.run(tab_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_dual_explorer(ui, &theme, &mut state, Some(&tree), "");
            });
        });
        assert_eq!(state.active_pane, ActivePane::Right);
    }

    #[test]
    fn bookmarks_history_sync_and_quick_filters_work() {
        let tree = sample_tree();
        let mut state = DualExplorerState::new(
            PathBuf::from("C:\\workspace"),
            PathBuf::from("C:\\workspace\\src"),
        );

        let ws = PathBuf::from("C:\\workspace");
        assert!(!state.is_bookmarked(&ws));
        assert!(state.toggle_bookmark(&ws));
        assert!(state.is_bookmarked(&ws));
        assert_eq!(state.bookmarks.len(), 1);
        assert_eq!(state.bookmarks[0].label, "workspace");

        // Toggle off removes it cleanly.
        assert!(!state.toggle_bookmark(&ws));
        assert!(!state.is_bookmarked(&ws));
        assert!(state.bookmarks.is_empty());

        // NavigationHistory stays synced with pane back/forward.
        state.left.navigate_to(PathBuf::from("C:\\workspace\\src"));
        assert!(state.left.can_back());
        assert!(!state.left.can_forward());
        assert!(state.left.nav_history.can_back());
        assert_eq!(state.left.go_back(), Some(PathBuf::from("C:\\workspace")));
        assert!(state.left.nav_history.can_forward());
        assert_eq!(
            state.left.go_forward(),
            Some(PathBuf::from("C:\\workspace\\src"))
        );

        // Quick filter matches inside directory rows.
        let (code_rows, _) = collect_directory_rows_filtered(
            &tree,
            Path::new("C:\\workspace\\src"),
            SortColumn::Name,
            SortDirection::Ascending,
            "",
            QuickFilterChip::Code,
        );
        assert_eq!(code_rows.len(), 1);
        assert_eq!(code_rows[0].name, "main.rs");

        let (archive_rows, _) = collect_directory_rows_filtered(
            &tree,
            Path::new("C:\\workspace\\src"),
            SortColumn::Name,
            SortDirection::Ascending,
            "",
            QuickFilterChip::Archives,
        );
        assert!(archive_rows.is_empty());

        // Render with active bookmarks in headless egui
        state.toggle_bookmark(&ws);
        let ctx = egui::Context::default();
        let theme = TangoTheme::light();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = render_dual_explorer(ui, &theme, &mut state, Some(&tree), "");
            });
        });
    }
}
