# TangoLens

Zero-install portable Windows dual-pane file explorer, squarified disk treemap visualizer, directory compare/sync tool, fuzzy/regex searcher, BLAKE3 duplicate finder, and safe archive inspector built in Rust with `eframe`/`egui`.

![TangoLens Split Explorer and Squarified Treemap](docs/screenshots/01_split_explorer_treemap.png)

## Features

- **Dual-Pane Multi-Tab Explorer**: Independent left/right panes, tab strips, Back/Forward/Up navigation history, clickable path breadcrumbs, pinned folder bookmarks (`BookmarksStore`), quick filter chips (`All`, `>50 MB`, `Code`, `Media`, `Archives`), sortable columns (`Name`, `Size`, `%`, `Ext`, `Modified`), inline folder share bars, and virtualized row rendering.
- **Squarified Disk Treemap**: Area-conserving Bruls-Huizing-van Wijk layout with depth shading, category colors (`Code`, `Media`, `Archive`, `Document`, `Executable`, `System`, `Other`), Top Space Hogs bar, drill-down breadcrumbs, and hover tooltips.
- **Parallel Disk Scanner (`rayon`)**: Multithreaded traversal with live progress streaming, cooperative cancellation, Windows NTFS junction/symlink cycle guards, and extension/category histograms.
- **3-Stage BLAKE3 Duplicate Finder**: Size bucketing -> 4 KiB prefix hash -> full-file streaming BLAKE3 hash with *Keep Oldest / Select Rest* and safe Recycle Bin cleanup.
- **Dual-Pane Directory Compare & Sync**: Recursive directory diff (`Only Left`, `Only Right`, `Modified Left/Right Newer`, `Size Differs`, `Identical`) with status badges, per-row action overrides, transfer byte estimates, and dry-run/apply sync plans.
- **Zip-Bomb-Safe Archive & File Inspector**: Bounded UTF-8 text preview (64 KiB cap), 16-byte aligned Hex + ASCII dump (4 KiB cap), PNG/JPEG dimensions, directory breakdown bars, and header-only ZIP/TAR/TAR.GZ inspection (capped at 500 entries, 16 MiB TAR scan cap, and `100x` expansion ratio heuristic without extraction).
- **Fuzzy & Regex Search (`Ctrl+F`)**: Multi-token fuzzy ranking and regex search (`re:` / `/pattern/` or `.* Regex` toggle) with extension (`ext:rs`, `*.png`), size (`>10MB`, `<64KB`), quick filter chip, and sort (`sort:size`, `sort:recent`, `sort:name`) filters.
- **Bookmarks & Persistent Quick Access**: JSON-backed folder bookmarks stored under `%LOCALAPPDATA%\TangoLens\bookmarks.json`.
- **Hardened Windows Shell Actions**: Conflict-safe copy/move (`name (1).ext`), Windows filename validation on rename, Recycle Bin deletion (`trash`), and direct `explorer.exe` invocation (no `cmd.exe` shell interpolation) that rejects empty paths, control characters, embedded quotes, URI schemes, and NTFS alternate data streams.

## Screenshots

Rendered headlessly at `1440x900` against a synthetic demo workspace (`D:\DemoWorkspace`):

| Split Explorer + Treemap (Dark) | Treemap Drilldown (Light) |
|---|---|
| ![Split Explorer and Treemap](docs/screenshots/01_split_explorer_treemap.png) | ![Treemap Drilldown](docs/screenshots/02_treemap_drilldown.png) |

| BLAKE3 Duplicates + Hex Inspector | Compare/Sync + Archive Inspector |
|---|---|
| ![Duplicates and Inspector](docs/screenshots/03_duplicates_inspector.png) | ![Compare Diff and Archive Inspector](docs/screenshots/04_compare_diff_archive.png) |

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+F` | Focus global fuzzy / regex search |
| `Ctrl+1` / `2` / `3` / `4` / `5` | Switch view (`Dual Explorer` / `Split` / `Treemap` / `Duplicates` / `Compare`) |
| `Tab` | Switch active explorer pane (or cycle tabs in single-pane mode) |
| `Alt+Left` / `Alt+Right` | Navigate Back / Forward in active pane history |
| `Ctrl+D` | Toggle bookmark for current folder |
| `ArrowUp` / `ArrowDown` | Move selection (`Shift` extends selection) |
| `Enter` | Open folder or launch file in default app |
| `Backspace` | Navigate to parent folder |
| `F2` | Inline rename selected item |
| `Delete` | Move selected item(s) to OS Recycle Bin |
| `Ctrl+T` / `Ctrl+W` | Open new tab / close active tab |
| `F5` or `Ctrl+R` | Rescan active drive or directory |
| `Alt+T` / `Ctrl+Shift+T` | Toggle Dark / Light theme |
| `Escape` | Clear search / return from global search view |

## Build & Verify

Requires a recent stable Rust toolchain on Windows (MSVC target).

```powershell
# Run full unit + integration test suite
cargo test --locked --all

# Lint and formatting checks
cargo clippy --all-targets -- -D warnings
cargo fmt --check

# Build optimized single-binary portable executable
cargo build --locked --release

# Run repository zero-leak hygiene check
node scripts/zero-leak-guard.mjs --worktree --history
```

## CLI Usage

```powershell
# Launch interactive GUI on default drives overview
.\target\release\tangolens.exe

# Launch GUI and immediately scan a target directory
.\target\release\tangolens.exe --scan .\src

# Render 1440x900 visual proof PNGs headlessly and exit
.\target\release\tangolens.exe --proof-shots .\proofs --scan .
```

Prebuilt Windows binaries are attached to [GitHub Releases](https://github.com/Ralle1976/tangolens/releases).

## Contributing & Security

- Contributions follow [CONTRIBUTING.md](CONTRIBUTING.md) (DCO sign-off via `git commit -s`, 1 issue = 1 focused PR, automated tests required).
- Security disclosures follow [SECURITY.md](SECURITY.md).
- Planned milestones live in [ROADMAP.md](ROADMAP.md).

## License

MIT — see [LICENSE](LICENSE).
