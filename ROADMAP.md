# Roadmap

Planned improvements kept intentionally small and verifiable:

- **v0.2.x (current)**: Dual-pane explorer, squarified treemap, BLAKE3 duplicate finder, compare/sync dry-run & apply, zip-bomb-safe archive inspector, fuzzy/regex search, bookmarks, and hardened Windows shell actions.
- **v0.3**:
  - Configurable exclude globs (e.g., `target/`, `node_modules/`, `.git/`) persisted alongside bookmarks.
  - Exportable scan/duplicate reports (CSV and JSON) from the UI and CLI.
  - Optional checksum comparison mode inside `Compare / Sync` for identical-size files.
- **v0.4**:
  - Background watcher for incremental rescanning of the active folder.
  - Additional archive header previews (e.g., `.7z` when a pure-Rust header reader fits size budgets).
