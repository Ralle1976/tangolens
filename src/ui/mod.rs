//! Desktop UI components built with egui/eframe.

pub mod cleanup_view;
pub mod command_bar;
pub mod diff_view;
pub mod duplicates_view;
pub mod explorer;
pub mod inspector;
pub mod theme;
pub mod treemap_view;

use chrono::{DateTime, Local, Utc};

/// Format a byte count into a concise human-readable string (binary 1024 units).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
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

/// Format a UNIX epoch timestamp (seconds) into `YYYY-MM-DD HH:MM`, returning `"—"` when unset.
pub fn format_unix_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return "—".to_string();
    }
    match DateTime::<Utc>::from_timestamp(ts, 0) {
        Some(utc_dt) => {
            let local_dt: DateTime<Local> = utc_dt.with_timezone(&Local);
            local_dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => "—".to_string(),
    }
}

/// Truncate a string cleanly in the middle if it exceeds `max_chars`.
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars || max_chars < 5 {
        return text.to_string();
    }
    let keep_left = (max_chars - 1) / 2;
    let keep_right = max_chars - 1 - keep_left;
    let left: String = text.chars().take(keep_left).collect();
    let right: String = text
        .chars()
        .skip(char_count.saturating_sub(keep_right))
        .collect();
    format!("{left}…{right}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_scales_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(format_bytes(250 * 1024 * 1024 * 1024), "250 GB");
    }

    #[test]
    fn format_timestamp_handles_invalid_and_valid() {
        assert_eq!(format_unix_timestamp(0), "—");
        assert_eq!(format_unix_timestamp(-42), "—");
        let formatted = format_unix_timestamp(1_700_000_000);
        assert_eq!(formatted.len(), 16);
        assert!(formatted.contains('-'));
        assert!(formatted.contains(':'));
    }

    #[test]
    fn truncate_middle_preserves_utf8_boundaries() {
        assert_eq!(truncate_middle("short.rs", 20), "short.rs");
        let out = truncate_middle("very_long_folder_name_example.rs", 15);
        assert_eq!(out.chars().count(), 15);
        assert!(out.contains('…'));
    }
}
