//! Safe file operations (copy, move, rename, recycle-bin trash, shell open, byte formatting).

use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Result type returned by safe filesystem operations.
pub type OpsResult<T> = Result<T, OpsError>;

/// Reserved Windows device names (case-insensitive, disallowed with or without extensions).
const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Illegal filename characters on Windows filesystems.
const WINDOWS_ILLEGAL_CHARS: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Maximum conflict-resolution suffix attempts before aborting.
const MAX_CONFLICT_ATTEMPTS: u32 = 100_000;

/// Errors returned by [`crate::ops`] filesystem functions.
#[derive(Debug)]
pub enum OpsError {
    /// Proposed filename violates Windows naming rules.
    InvalidName(String),
    /// Source or required parent path does not exist.
    NotFound(PathBuf),
    /// Destination path already exists when overwriting is disallowed.
    AlreadyExists(PathBuf),
    /// Operation would copy or move a directory into itself or one of its descendants.
    RecursiveSelfOperation { src: PathBuf, dst: PathBuf },
    /// Underlying filesystem I/O failure.
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// Recycle-bin deletion error reported by `trash`.
    Trash(String),
}

impl fmt::Display for OpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(reason) => write!(f, "Invalid Windows filename: {reason}"),
            Self::NotFound(path) => write!(f, "Path not found: {}", path.display()),
            Self::AlreadyExists(path) => {
                write!(f, "Destination already exists: {}", path.display())
            }
            Self::RecursiveSelfOperation { src, dst } => write!(
                f,
                "Cannot copy or move directory '{}' into its own descendant '{}'",
                src.display(),
                dst.display()
            ),
            Self::Io {
                action,
                path,
                source,
            } => write!(f, "Failed to {action} '{}': {source}", path.display()),
            Self::Trash(msg) => write!(f, "Failed to move items to Recycle Bin: {msg}"),
        }
    }
}

impl Error for OpsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Validate a single file or folder name against Windows filesystem restrictions.
///
/// Rejects empty names, `.` / `..`, trailing dots or spaces, control characters,
/// `< > : " / \ | ? *`, and Windows reserved device names (`CON`, `PRN`, `AUX`,
/// `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, including with extensions such as `CON.txt`).
pub fn validate_windows_filename(name: &str) -> OpsResult<()> {
    if name.is_empty() {
        return Err(OpsError::InvalidName("name cannot be empty".to_string()));
    }

    if name == "." || name == ".." {
        return Err(OpsError::InvalidName(format!(
            "'{name}' is a reserved directory reference"
        )));
    }

    if name.chars().all(|c| c == ' ') {
        return Err(OpsError::InvalidName(
            "name cannot consist solely of spaces".to_string(),
        ));
    }

    if name.ends_with(' ') || name.ends_with('.') {
        return Err(OpsError::InvalidName(
            "name cannot end with a space or period on Windows".to_string(),
        ));
    }

    for ch in name.chars() {
        if (ch as u32) <= 0x1F {
            return Err(OpsError::InvalidName(format!(
                "name contains ASCII control character 0x{:02X}",
                ch as u32
            )));
        }
        if WINDOWS_ILLEGAL_CHARS.contains(&ch) {
            return Err(OpsError::InvalidName(format!(
                "name contains illegal Windows character '{ch}'"
            )));
        }
    }

    let stem = name.split('.').next().unwrap_or(name);
    let upper_stem = stem.to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&upper_stem.as_str()) {
        return Err(OpsError::InvalidName(format!(
            "'{name}' uses reserved Windows device name '{upper_stem}'"
        )));
    }

    Ok(())
}

/// Format a byte count using IEC binary prefixes (`B`, `KiB`, `MiB`, `GiB`, `TiB`, `PiB`, `EiB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit_idx = 0usize;
    while value >= 1024.0 && unit_idx + 1 < UNITS.len() {
        value /= 1024.0;
        unit_idx += 1;
    }

    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit_idx])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit_idx])
    } else {
        format!("{value:.2} {}", UNITS[unit_idx])
    }
}

/// Conflict-safely copy a file or directory `src` into `dest`.
///
/// If `dest` is an existing directory, `src` is copied inside `dest` using its
/// original filename. When a target already exists, a numbered suffix such as
/// `name (1).ext` is chosen so existing data is never overwritten.
pub fn copy_item(src: &Path, dest: &Path) -> OpsResult<PathBuf> {
    let src_meta = symlink_meta(src, "inspect source")?;
    let raw_target = resolve_target_path(src, dest)?;
    let final_target = resolve_conflict_path(&raw_target, src_meta.is_dir())?;

    if src_meta.is_dir() {
        ensure_not_self_descendant(src, &final_target)?;
        copy_dir_recursive(src, &final_target)?;
    } else {
        ensure_parent_exists(&final_target)?;
        fs::copy(src, &final_target).map_err(|source| OpsError::Io {
            action: "copy file",
            path: final_target.clone(),
            source,
        })?;
    }

    Ok(final_target)
}

/// Conflict-safely move a file or directory `src` to `dest`.
///
/// If `dest` is an existing directory, `src` is moved into `dest`. If `src`
/// and the resolved target point to the exact same path, this returns `Ok(src)`
/// without altering the entry. Cross-device moves automatically fall back to a
/// copy-then-delete sequence.
pub fn move_item(src: &Path, dest: &Path) -> OpsResult<PathBuf> {
    let src_meta = symlink_meta(src, "inspect source")?;
    let raw_target = resolve_target_path(src, dest)?;

    if paths_refer_to_same_location(src, &raw_target) {
        return Ok(src.to_path_buf());
    }

    let final_target = resolve_conflict_path(&raw_target, src_meta.is_dir())?;
    if src_meta.is_dir() {
        ensure_not_self_descendant(src, &final_target)?;
    }
    ensure_parent_exists(&final_target)?;

    match fs::rename(src, &final_target) {
        Ok(()) => Ok(final_target),
        Err(err) if is_cross_device_error(&err) => {
            if src_meta.is_dir() {
                copy_dir_recursive(src, &final_target)?;
                fs::remove_dir_all(src).map_err(|source| OpsError::Io {
                    action: "remove source directory after cross-device move",
                    path: src.to_path_buf(),
                    source,
                })?;
            } else {
                fs::copy(src, &final_target).map_err(|source| OpsError::Io {
                    action: "copy file during cross-device move",
                    path: final_target.clone(),
                    source,
                })?;
                fs::remove_file(src).map_err(|source| OpsError::Io {
                    action: "remove source file after cross-device move",
                    path: src.to_path_buf(),
                    source,
                })?;
            }
            Ok(final_target)
        }
        Err(source) => Err(OpsError::Io {
            action: "move item",
            path: final_target,
            source,
        }),
    }
}

/// Rename a file or directory `src` in-place to `new_name`.
///
/// Enforces Windows filename validation via [`validate_windows_filename`] and
/// refuses to overwrite a distinct existing sibling. Case-only renames (such as
/// `notes.txt` -> `NOTES.txt`) are permitted.
pub fn rename_item(src: &Path, new_name: &str) -> OpsResult<PathBuf> {
    validate_windows_filename(new_name)?;
    let _src_meta = symlink_meta(src, "inspect source")?;

    let parent = src.parent().ok_or_else(|| {
        OpsError::InvalidName(format!(
            "cannot rename root or parentless path '{}'",
            src.display()
        ))
    })?;

    let old_name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| {
            OpsError::InvalidName(format!(
                "path '{}' has no filename component",
                src.display()
            ))
        })?;

    if old_name == new_name {
        return Ok(src.to_path_buf());
    }

    let dst = parent.join(new_name);
    let is_case_only_rename = old_name.eq_ignore_ascii_case(new_name);
    if !is_case_only_rename && path_exists_no_follow(&dst)? {
        return Err(OpsError::AlreadyExists(dst));
    }

    fs::rename(src, &dst).map_err(|source| OpsError::Io {
        action: "rename item",
        path: dst.clone(),
        source,
    })?;

    Ok(dst)
}

/// Move one or more files/directories into the OS Recycle Bin via [`trash::delete_all`].
pub fn recycle_items<P: AsRef<Path>>(paths: &[P]) -> OpsResult<()> {
    if paths.is_empty() {
        return Ok(());
    }

    for path in paths {
        let _meta = symlink_meta(path.as_ref(), "verify item before recycling")?;
    }

    trash::delete_all(paths.iter().map(|p| p.as_ref().as_os_str()))
        .map_err(|err| OpsError::Trash(err.to_string()))
}

/// Reveal a file or folder in Windows Explorer (`/select,<path>`) without invoking a shell.
///
/// Validates the target path against empty inputs, control characters, embedded quotes,
/// URI schemes, and NTFS alternate data streams, then canonicalizes and strips Windows
/// `\\?\` verbatim prefixes so `explorer.exe /select,<path>` handles it reliably.
pub fn reveal_in_explorer(path: &Path) -> OpsResult<()> {
    let (program, args) = build_reveal_in_explorer_args(path)?;
    spawn_shell_helper(program, &args, path)
}

/// Open a file or folder using its Windows default handler without invoking `cmd.exe`.
///
/// Validates the target path against empty inputs, control characters, embedded quotes,
/// URI schemes, and NTFS alternate data streams before launching `explorer.exe <path>`
/// directly via OS process creation (zero shell metacharacter interpretation).
pub fn open_with_default(path: &Path) -> OpsResult<()> {
    let (program, args) = build_open_with_default_args(path)?;
    spawn_shell_helper(program, &args, path)
}

/// Open a directory or reveal a file in Windows Explorer without invoking a shell.
pub fn open_in_shell(path: &Path) -> OpsResult<()> {
    let meta = symlink_meta(path, "open item in shell")?;
    if meta.is_dir() {
        open_with_default(path)
    } else {
        reveal_in_explorer(path)
    }
}

fn spawn_shell_helper(program: &str, args: &[String], original_path: &Path) -> OpsResult<()> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.spawn().map_err(|source| OpsError::Io {
        action: "launch explorer.exe",
        path: original_path.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn build_reveal_in_explorer_args(path: &Path) -> OpsResult<(&'static str, Vec<String>)> {
    let normalized = validate_shell_target(path)?;
    let arg = if normalized.file_name().is_some() {
        format!("/select,{}", normalized.display())
    } else {
        normalized.display().to_string()
    };
    Ok(("explorer.exe", vec![arg]))
}

fn build_open_with_default_args(path: &Path) -> OpsResult<(&'static str, Vec<String>)> {
    let normalized = validate_shell_target(path)?;
    Ok(("explorer.exe", vec![normalized.display().to_string()]))
}

fn validate_shell_target(path: &Path) -> OpsResult<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(OpsError::InvalidName(
            "shell target path cannot be empty".to_string(),
        ));
    }

    let raw = path.to_string_lossy();
    validate_shell_path_text(&raw)?;

    // Ensure the target exists (and if symlink, resolves cleanly) before invoking Explorer.
    let _link_meta = symlink_meta(path, "inspect shell target")?;
    let _target_meta = fs::metadata(path).map_err(|source| {
        if source.kind() == ErrorKind::NotFound {
            OpsError::NotFound(path.to_path_buf())
        } else {
            OpsError::Io {
                action: "resolve shell target",
                path: path.to_path_buf(),
                source,
            }
        }
    })?;

    let canonical = fs::canonicalize(path).map_err(|source| OpsError::Io {
        action: "canonicalize shell target",
        path: path.to_path_buf(),
        source,
    })?;
    let normalized = strip_windows_verbatim_prefix(&canonical);
    let norm_str = normalized.to_string_lossy();
    if norm_str.is_empty() || norm_str.starts_with('-') {
        return Err(OpsError::InvalidName(format!(
            "normalized shell target '{}' is unsafe",
            normalized.display()
        )));
    }
    validate_shell_path_text(&norm_str)?;

    Ok(normalized)
}

fn validate_shell_path_text(raw: &str) -> OpsResult<()> {
    for ch in raw.chars() {
        if (ch as u32) <= 0x1F || ch == '\x7F' {
            return Err(OpsError::InvalidName(format!(
                "shell path contains control character 0x{:02X}",
                ch as u32
            )));
        }
        if ch == '"' {
            return Err(OpsError::InvalidName(
                "shell path cannot contain double quotes".to_string(),
            ));
        }
    }

    // Permit `:` only as a Windows drive-letter separator (`C:...` or `\\?\C:...`).
    // Rejects URI schemes (`https://`, `file://`, `ms-msdt:`) and NTFS alternate data streams.
    let bytes = raw.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' {
            let is_drive_colon = idx == 1 && bytes[0].is_ascii_alphabetic();
            let is_verbatim_drive_colon =
                idx == 5 && raw.starts_with(r"\\?\") && bytes[4].is_ascii_alphabetic();
            if !is_drive_colon && !is_verbatim_drive_colon {
                return Err(OpsError::InvalidName(format!(
                    "shell path '{raw}' contains disallowed ':' (URI scheme or ADS)"
                )));
            }
        }
    }

    Ok(())
}

fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc_tail) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc_tail}"))
    } else if let Some(drive_tail) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(drive_tail)
    } else {
        path.to_path_buf()
    }
}

fn symlink_meta(path: &Path, action: &'static str) -> OpsResult<fs::Metadata> {
    fs::symlink_metadata(path).map_err(|source| {
        if source.kind() == ErrorKind::NotFound {
            OpsError::NotFound(path.to_path_buf())
        } else {
            OpsError::Io {
                action,
                path: path.to_path_buf(),
                source,
            }
        }
    })
}

fn path_exists_no_follow(path: &Path) -> OpsResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(source) => Err(OpsError::Io {
            action: "check destination existence",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn resolve_target_path(src: &Path, dest: &Path) -> OpsResult<PathBuf> {
    let src_name = src.file_name().ok_or_else(|| {
        OpsError::InvalidName(format!(
            "source '{}' has no filename component",
            src.display()
        ))
    })?;

    let dest_is_dir = match fs::symlink_metadata(dest) {
        Ok(meta) => meta.is_dir(),
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(source) => {
            return Err(OpsError::Io {
                action: "inspect destination",
                path: dest.to_path_buf(),
                source,
            })
        }
    };

    if dest_is_dir {
        Ok(dest.join(src_name))
    } else {
        Ok(dest.to_path_buf())
    }
}

fn resolve_conflict_path(target: &Path, is_dir: bool) -> OpsResult<PathBuf> {
    if !path_exists_no_follow(target)? {
        return Ok(target.to_path_buf());
    }

    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());

    let (stem, ext) = if is_dir {
        (file_name.as_str(), None)
    } else {
        match (target.file_stem(), target.extension()) {
            (Some(s), Some(e)) => (
                s.to_str().unwrap_or(file_name.as_str()),
                e.to_str().filter(|x| !x.is_empty()),
            ),
            _ => (file_name.as_str(), None),
        }
    };

    for idx in 1..=MAX_CONFLICT_ATTEMPTS {
        let candidate_name = match ext {
            Some(extension) => format!("{stem} ({idx}).{extension}"),
            None => format!("{stem} ({idx})"),
        };
        let candidate = parent.join(candidate_name);
        if !path_exists_no_follow(&candidate)? {
            return Ok(candidate);
        }
    }

    Err(OpsError::AlreadyExists(target.to_path_buf()))
}

fn ensure_parent_exists(target: &Path) -> OpsResult<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            let meta = symlink_meta(parent, "verify parent directory")?;
            if !meta.is_dir() {
                return Err(OpsError::Io {
                    action: "verify parent directory",
                    path: parent.to_path_buf(),
                    source: io::Error::new(
                        ErrorKind::NotADirectory,
                        "destination parent is not a directory",
                    ),
                });
            }
        }
    }
    Ok(())
}

fn ensure_not_self_descendant(src: &Path, dst: &Path) -> OpsResult<()> {
    let Ok(src_canon) = fs::canonicalize(src) else {
        return Ok(());
    };

    let dst_parent_canon = dst.parent().and_then(|p| fs::canonicalize(p).ok());
    let dst_canon = match (dst_parent_canon, dst.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => return Ok(()),
    };

    if dst_canon.starts_with(&src_canon) {
        return Err(OpsError::RecursiveSelfOperation {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
        });
    }

    Ok(())
}

fn paths_refer_to_same_location(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn is_cross_device_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::CrossesDevices || err.raw_os_error() == Some(17)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> OpsResult<()> {
    fs::create_dir_all(dst).map_err(|source| OpsError::Io {
        action: "create destination directory",
        path: dst.to_path_buf(),
        source,
    })?;

    let entries = fs::read_dir(src).map_err(|source| OpsError::Io {
        action: "read source directory",
        path: src.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| OpsError::Io {
            action: "iterate directory entry",
            path: src.to_path_buf(),
            source,
        })?;
        let entry_path = entry.path();
        let entry_meta = symlink_meta(&entry_path, "inspect directory entry")?;
        let target_path = dst.join(entry.file_name());

        if entry_meta.file_type().is_symlink() {
            continue;
        }
        if entry_meta.is_dir() {
            copy_dir_recursive(&entry_path, &target_path)?;
        } else {
            fs::copy(&entry_path, &target_path).map_err(|source| OpsError::Io {
                action: "copy file",
                path: target_path,
                source,
            })?;
        }
    }

    Ok(())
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
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "tangolens_ops_test_{label}_{}_{}",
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
    fn windows_filename_validation_rejects_invalid_names() {
        let invalid = [
            "",
            ".",
            "..",
            "   ",
            "trailing_space ",
            "trailing_dot.",
            "bad<name",
            "bad>name",
            "bad:name",
            "bad\"name",
            "bad/name",
            "bad\\name",
            "bad|name",
            "bad?name",
            "bad*name",
            "ctrl\x07char",
            "CON",
            "con",
            "CON.txt",
            "nul",
            "NUL.log",
            "prn.dat",
            "AUX",
            "com1",
            "COM9.ini",
            "lpt3.bin",
        ];
        for name in invalid {
            assert!(
                validate_windows_filename(name).is_err(),
                "expected '{name}' to be rejected"
            );
        }

        let valid = [
            "report.txt",
            "console.log",
            "null_bytes.bin",
            "com10.txt",
            "My Folder (1)",
            ".gitignore",
        ];
        for name in valid {
            assert!(
                validate_windows_filename(name).is_ok(),
                "expected '{name}' to be accepted"
            );
        }
    }

    #[test]
    fn format_bytes_iec_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert_eq!(format_bytes(1536), "1.50 KiB");
        assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MiB");
        assert_eq!(format_bytes(250 * 1024 * 1024 * 1024), "250 GiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024 * 1024), "2.00 TiB");
    }

    #[test]
    fn copy_item_is_conflict_safe_for_files_and_dirs() {
        let tmp = TempDirGuard::new("copy");
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        fs::create_dir_all(&src_dir).expect("create src");
        fs::create_dir_all(&dst_dir).expect("create dst");

        let src_file = src_dir.join("notes.txt");
        fs::write(&src_file, b"hello tangolens").expect("write src");

        let first = copy_item(&src_file, &dst_dir).expect("first copy");
        assert_eq!(first, dst_dir.join("notes.txt"));
        assert_eq!(fs::read(&first).expect("read first"), b"hello tangolens");

        let second = copy_item(&src_file, &dst_dir).expect("second conflict-safe copy");
        assert_eq!(second, dst_dir.join("notes (1).txt"));
        assert_eq!(fs::read(&second).expect("read second"), b"hello tangolens");

        // Directory copy into self must be rejected.
        let err = copy_item(&src_dir, &src_dir.join("nested")).expect_err("self-copy must fail");
        assert!(matches!(err, OpsError::RecursiveSelfOperation { .. }));
    }

    #[test]
    fn move_and_rename_item_handle_conflicts_and_validation() {
        let tmp = TempDirGuard::new("move_rename");
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        fs::create_dir_all(&dir_a).expect("create a");
        fs::create_dir_all(&dir_b).expect("create b");

        let existing = dir_b.join("data.log");
        fs::write(&existing, b"existing").expect("write existing");

        let moving = dir_a.join("data.log");
        fs::write(&moving, b"incoming").expect("write incoming");

        let moved_path = move_item(&moving, &dir_b).expect("conflict-safe move");
        assert_eq!(moved_path, dir_b.join("data (1).log"));
        assert!(!moving.exists());
        assert_eq!(fs::read(&existing).expect("read existing"), b"existing");
        assert_eq!(fs::read(&moved_path).expect("read moved"), b"incoming");

        // Reject invalid Windows names on rename.
        assert!(matches!(
            rename_item(&moved_path, "CON"),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            rename_item(&moved_path, "bad|name.log"),
            Err(OpsError::InvalidName(_))
        ));
        // Reject overwriting another sibling file on rename.
        assert!(matches!(
            rename_item(&moved_path, "data.log"),
            Err(OpsError::AlreadyExists(_))
        ));

        let renamed = rename_item(&moved_path, "archive.log").expect("valid rename");
        assert_eq!(renamed, dir_b.join("archive.log"));
        assert!(!moved_path.exists());
        assert!(renamed.exists());
    }

    #[test]
    fn recycle_items_trashes_temp_file_and_errors_on_missing() {
        let tmp = TempDirGuard::new("recycle");
        let missing = tmp.path().join("does_not_exist.txt");
        assert!(matches!(
            recycle_items(&[missing]),
            Err(OpsError::NotFound(_))
        ));

        assert!(recycle_items::<PathBuf>(&[]).is_ok());

        let trash_target = tmp.path().join("recycle_me.txt");
        fs::write(&trash_target, b"temporary payload").expect("write temp file");
        assert!(trash_target.exists());

        recycle_items(std::slice::from_ref(&trash_target)).expect("recycle temp file");
        assert!(
            !trash_target.exists(),
            "recycled file should no longer exist at original path"
        );
    }

    #[test]
    fn shell_helpers_validate_guardrails_and_build_safe_explorer_args() {
        let tmp = TempDirGuard::new("shell_helpers");
        let file_path = tmp.path().join("report & summary.txt");
        fs::write(&file_path, b"ok").expect("write sample file");

        // Empty path rejected
        assert!(matches!(
            open_with_default(Path::new("")),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            reveal_in_explorer(Path::new("")),
            Err(OpsError::InvalidName(_))
        ));

        // Control characters / quotes rejected
        assert!(matches!(
            open_with_default(Path::new("bad\npath.txt")),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            reveal_in_explorer(Path::new("bad\0path.txt")),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            open_with_default(Path::new("bad\"quote.txt")),
            Err(OpsError::InvalidName(_))
        ));

        // URI schemes and NTFS alternate data streams rejected before execution
        assert!(matches!(
            open_with_default(Path::new("https://example.com")),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            open_with_default(Path::new("ms-msdt:id")),
            Err(OpsError::InvalidName(_))
        ));
        assert!(matches!(
            reveal_in_explorer(Path::new("C:\\temp\\file.txt:stream")),
            Err(OpsError::InvalidName(_))
        ));

        // Missing path rejected with NotFound
        let missing = tmp.path().join("missing.txt");
        assert!(matches!(
            open_with_default(&missing),
            Err(OpsError::NotFound(_))
        ));
        assert!(matches!(
            reveal_in_explorer(&missing),
            Err(OpsError::NotFound(_))
        ));

        // Valid file builds direct explorer.exe args without verbatim \\?\ prefix or cmd.exe
        let (reveal_prog, reveal_args) =
            build_reveal_in_explorer_args(&file_path).expect("build reveal args");
        assert_eq!(reveal_prog, "explorer.exe");
        assert_eq!(reveal_args.len(), 1);
        assert!(reveal_args[0].starts_with("/select,"));
        assert!(!reveal_args[0].contains(r"\\?\"));
        assert!(reveal_args[0].ends_with("report & summary.txt"));

        let (open_prog, open_args) =
            build_open_with_default_args(&file_path).expect("build open args");
        assert_eq!(open_prog, "explorer.exe");
        assert_eq!(open_args.len(), 1);
        assert!(!open_args[0].starts_with('-'));
        assert!(!open_args[0].starts_with('/'));
        assert!(!open_args[0].contains(r"\\?\"));
        assert!(open_args[0].ends_with("report & summary.txt"));

        // Flag-like filename in real directory is neutralized via canonicalization
        let dash_file = tmp.path().join("-flag.txt");
        fs::write(&dash_file, b"dash").expect("write dash file");
        let (_, dash_open_args) =
            build_open_with_default_args(&dash_file).expect("canonicalized dash file");
        assert!(!dash_open_args[0].starts_with('-'));
    }
}
